//! The RWKV engine: the model plus every stream's recurrent state and the feature state,
//! advanced by replaying the canonical history and cached in `mata_state.db`.
//!
//! The cache is never trusted blindly. A global record holds the replay cursor (row count,
//! last review id, chained SHA-256 of every replayed input): if the stored prefix still
//! matches the history only new rows are replayed, otherwise (undo, a sync that inserted
//! older reviews, a timezone change) everything is replayed from scratch. Each card, deck,
//! note and preset record stores the id of the last review that touched it and is used only
//! if that is still the entity's last review in the canonical history, so records left by
//! undone reviews or another model are ignored.

use std::collections::BTreeMap;
use std::sync::Arc;

use mata_core::{
    ChangeToken, Collection, MataError, MataResult, ReviewCommit, ReviewLogRecord, RwkvStateRecord,
    SidecarStore, UndoResult,
};

use crate::bundle::ModelBundle;
use crate::features::{CardFeatures, FeatureState, IdKind, ReviewInput, TorchIdRng};
use crate::history::{
    HistoryRow, SchedTiming, canonical_history, card_history, empty_history_hash,
    history_hash_after, review_inputs,
};
use crate::model::{ModuleState, ReviewHeads, STREAM_USER, SrsModel, StreamStates};

/// `rwkv_states.scope_kind` values written by the engine. Kinds below 16 belong to earlier
/// Mata state formats and are ignored.
pub const RWKV_SCOPE_CARD: i64 = 16;
pub const RWKV_SCOPE_DECK: i64 = 17;
pub const RWKV_SCOPE_NOTE: i64 = 18;
pub const RWKV_SCOPE_PRESET: i64 = 19;
pub const RWKV_SCOPE_GLOBAL: i64 = 20;

/// Entity slots: stream index equals slot (card, deck, note, preset); the user stream is
/// collection-wide and lives in the global record.
const SLOTS: [(i64, IdKind); 4] = [
    (RWKV_SCOPE_CARD, IdKind::Card),
    (RWKV_SCOPE_DECK, IdKind::Deck),
    (RWKV_SCOPE_NOTE, IdKind::Note),
    (RWKV_SCOPE_PRESET, IdKind::Preset),
];
const SLOT_CARD: usize = 0;

/// Where replay stands relative to the canonical history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryCursor {
    pub count: u64,
    pub last_review_id: i64,
    pub hash: [u8; 32],
}

impl Default for HistoryCursor {
    fn default() -> Self {
        Self {
            count: 0,
            last_review_id: 0,
            hash: empty_history_hash(),
        }
    }
}

/// A card's latest answer.
#[derive(Debug, Clone, PartialEq)]
pub struct CardMemory {
    pub last_review_id: i64,
}

/// What a sync did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOutcome {
    UpToDate,
    Appended(usize),
    Rebuilt(usize),
}

/// The ids a query or answer needs for one card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryCard {
    pub card_id: i64,
    pub note_id: i64,
    pub deck_id: i64,
    pub preset_id: i64,
}

/// Everything a backend needs to score one card at a moment.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryRow {
    pub card_id: i64,
    pub features: Vec<f32>,
    /// Card, deck, note, preset and user states (`None` = stream has no history yet).
    /// Shared with the engine: deck, preset and user states are the same allocation for
    /// every card that reads them, so a batch costs no copies and backends can dedupe by
    /// identity.
    pub states: [Option<Arc<ModuleState>>; 5],
    pub elapsed_days: Option<i64>,
    pub elapsed_seconds: Option<i64>,
}

/// An answer committed through [`RwkvEngine::commit_review`].
#[derive(Debug, Clone, PartialEq)]
pub struct CommittedReview {
    pub revlog: ReviewLogRecord,
    /// Whether the engine took the answer as an appended row (otherwise the next sync
    /// re-reads the history).
    pub followed: bool,
    /// Set when the review triggered a leech on the card.
    pub leech: Option<mata_core::LeechAction>,
}

/// Result of [`RwkvEngine::undo_last_review`].
#[derive(Debug, Clone, PartialEq)]
pub struct UndoneReview {
    pub undo: UndoResult,
    /// Whether the engine stepped back in memory from its pre-answer snapshot (otherwise
    /// the next sync rebuilds from the remaining history).
    pub rewound: bool,
}

/// Pre-answer engine state for one followed review, enabling O(1) LIFO undo without
/// replaying the whole review history.
struct UndoEntry {
    review_id: i64,
    card_id: i64,
    ids: [i64; 4],
    prev_streams: [Option<Arc<ModuleState>>; 4],
    prev_last_touch: [Option<i64>; 4],
    prev_user: Option<Arc<ModuleState>>,
    prev_card_memory: Option<CardMemory>,
    prev_cursor: HistoryCursor,
    prev_first_day_offset: Option<i64>,
    prev_previous_day_offset: Option<i64>,
    prev_today: i64,
    prev_today_reviews: i64,
    prev_today_new_cards: i64,
    prev_review_index: i64,
    prev_cards_seen: i64,
    prev_card_features: Option<CardFeatures>,
    added_id_encodings: Vec<(IdKind, i64)>,
    prev_id_rng: Option<TorchIdRng>,
}

pub struct RwkvEngine {
    model: SrsModel,
    model_hash: String,
    features: FeatureState,
    streams: [BTreeMap<i64, Arc<ModuleState>>; 4],
    user: Option<Arc<ModuleState>>,
    cards: BTreeMap<i64, CardMemory>,
    cursor: HistoryCursor,
    /// Per slot: id → last canonical review touching it (the validity key of its record).
    last_touch: [BTreeMap<i64, i64>; 4],
    /// Per slot: ids whose in-memory state is authoritative (replayed or loaded).
    resident: [BTreeMap<i64, ()>; 4],
    dirty: [BTreeMap<i64, ()>; 4],
    synced: bool,
    /// Collection fingerprint and day boundary of the last completed sync. While both are
    /// unchanged the history cannot have changed, so `sync` skips re-reading and re-hashing
    /// the whole review log (the dominant cost of every scheduling call otherwise).
    synced_at: Option<(ChangeToken, SchedTiming)>,
    /// LIFO snapshots for answers applied through [`Self::commit_review`].
    undo_stack: Vec<UndoEntry>,
}

/// Result of [`RwkvEngine::start_sync`].
pub enum SyncStart {
    Done(SyncOutcome),
    Rebuild(Rebuild),
}

/// A full replay of the history in progress (see [`RwkvEngine::start_sync`]).
pub struct Rebuild {
    rows: Vec<HistoryRow>,
    inputs: Vec<ReviewInput>,
    next: usize,
    token: ChangeToken,
    timing: SchedTiming,
}

impl Rebuild {
    /// Reviews replayed so far and in total.
    pub fn progress(&self) -> (usize, usize) {
        (self.next, self.rows.len())
    }
}

fn ids_of(input: &ReviewInput) -> [i64; 4] {
    [input.card_id, input.deck_id, input.note_id, input.preset_id]
}

impl RwkvEngine {
    pub fn new(bundle: &ModelBundle) -> MataResult<Self> {
        Ok(Self {
            model: SrsModel::new(bundle)?,
            model_hash: bundle.model_hash().to_string(),
            features: FeatureState::default(),
            streams: Default::default(),
            user: None,
            cards: BTreeMap::new(),
            cursor: HistoryCursor::default(),
            last_touch: Default::default(),
            resident: Default::default(),
            dirty: Default::default(),
            synced: false,
            synced_at: None,
            undo_stack: Vec::new(),
        })
    }

    pub fn model(&self) -> &SrsModel {
        &self.model
    }

    pub fn model_hash(&self) -> &str {
        &self.model_hash
    }

    pub fn cursor(&self) -> HistoryCursor {
        self.cursor
    }

    /// Review id of the card's latest canonical answer (complete after a sync).
    pub fn card_memory_last(&self, card_id: i64) -> Option<i64> {
        self.last_touch[SLOT_CARD].get(&card_id).copied()
    }

    fn reset(&mut self) {
        self.features = FeatureState::default();
        self.streams = Default::default();
        self.user = None;
        self.cards.clear();
        self.cursor = HistoryCursor::default();
        self.last_touch = Default::default();
        self.resident = Default::default();
        self.dirty = Default::default();
        self.synced_at = None;
        self.undo_stack.clear();
    }

    fn states_for(&self, input: &ReviewInput) -> StreamStates<'_> {
        let ids = ids_of(input);
        let mut states: StreamStates<'_> = [None; 5];
        for slot in 0..4 {
            states[slot] = self.streams[slot].get(&ids[slot]).map(|s| &**s);
        }
        states[STREAM_USER] = self.user.as_deref();
        states
    }

    /// [`Self::states_for`] as shared handles, for batches that outlive this borrow.
    fn state_handles(&self, input: &ReviewInput) -> [Option<Arc<ModuleState>>; 5] {
        let ids = ids_of(input);
        let mut states: [Option<Arc<ModuleState>>; 5] = Default::default();
        for slot in 0..4 {
            states[slot] = self.streams[slot].get(&ids[slot]).cloned();
        }
        states[STREAM_USER] = self.user.clone();
        states
    }

    /// Advances every state past one answered review.
    fn apply(&mut self, review_id: i64, input: &ReviewInput) -> MataResult<ReviewHeads> {
        let features = self.features.features_for(input);
        let heads = self.model.review(&features, self.states_for(input))?;
        self.features.store_review(input);
        let ids = ids_of(input);
        let [card, deck, note, preset, user] = heads.next_state.clone();
        for (slot, state) in [card, deck, note, preset].into_iter().enumerate() {
            self.streams[slot].insert(ids[slot], Arc::new(state));
            self.last_touch[slot].insert(ids[slot], review_id);
            self.resident[slot].insert(ids[slot], ());
            self.dirty[slot].insert(ids[slot], ());
        }
        self.user = Some(Arc::new(user));
        self.cards.insert(
            input.card_id,
            CardMemory {
                last_review_id: review_id,
            },
        );
        self.cursor = HistoryCursor {
            count: self.cursor.count + 1,
            last_review_id: self.cursor.last_review_id.max(review_id),
            hash: history_hash_after(self.cursor.hash, review_id, input),
        };
        Ok(heads)
    }

    /// Replays `rows` from an empty state, ignoring any cache.
    pub fn replay(&mut self, rows: &[HistoryRow], timing: &SchedTiming) -> MataResult<()> {
        self.reset();
        for (row, input) in rows.iter().zip(review_inputs(rows, timing)) {
            self.apply(row.review_id, &input)?;
        }
        self.synced = true;
        Ok(())
    }

    /// Brings the engine up to date with the collection's history, reusing and refreshing
    /// the sidecar cache.
    pub fn sync(&mut self, col: &Collection, timing: &SchedTiming) -> MataResult<SyncOutcome> {
        match self.start_sync(col, timing)? {
            SyncStart::Done(outcome) => Ok(outcome),
            SyncStart::Rebuild(mut rebuild) => {
                while !self.continue_rebuild(&mut rebuild, usize::MAX)? {}
                self.finish_rebuild(col, rebuild)
            }
        }
    }

    /// The first half of [`Self::sync`]: everything cheap (nothing changed, reviews were
    /// appended, the cache is current) completes here; a full replay of the history is
    /// handed back as a [`Rebuild`] for the caller to advance in slices — on a large
    /// collection it takes seconds, and the caller can keep serving other requests between
    /// slices. Until the rebuild finishes the engine is not synced and refuses predictions.
    pub fn start_sync(&mut self, col: &Collection, timing: &SchedTiming) -> MataResult<SyncStart> {
        let token = col.change_token()?;
        if self.synced && self.synced_at == Some((token, *timing)) {
            return Ok(SyncStart::Done(SyncOutcome::UpToDate));
        }
        let rows = canonical_history(col)?;
        let inputs = review_inputs(&rows, timing);
        if !self.synced {
            self.load_global(col.sidecar())?;
        }
        let count = usize::try_from(self.cursor.count).unwrap_or(usize::MAX);
        let mut prefix_touch: [BTreeMap<i64, i64>; 4] = Default::default();
        let prefix_matches = count <= rows.len() && {
            let mut hash = empty_history_hash();
            for (row, input) in rows[..count].iter().zip(&inputs) {
                hash = history_hash_after(hash, row.review_id, input);
                for (slot, id) in ids_of(input).into_iter().enumerate() {
                    prefix_touch[slot].insert(id, row.review_id);
                }
            }
            hash == self.cursor.hash
        };
        let outcome = if prefix_matches && count > 0 {
            self.last_touch = prefix_touch;
            let mut complete = true;
            for (row, input) in rows[count..].iter().zip(&inputs[count..]) {
                if !self.load_entities(col.sidecar(), input)? {
                    complete = false;
                    break;
                }
                self.apply(row.review_id, input)?;
            }
            if !complete {
                return Ok(SyncStart::Rebuild(
                    self.begin_rebuild(rows, inputs, token, *timing),
                ));
            } else if count == rows.len() {
                SyncOutcome::UpToDate
            } else {
                SyncOutcome::Appended(rows.len() - count)
            }
        } else if rows.is_empty() && count == 0 {
            SyncOutcome::UpToDate
        } else {
            return Ok(SyncStart::Rebuild(
                self.begin_rebuild(rows, inputs, token, *timing),
            ));
        };
        if outcome != SyncOutcome::UpToDate {
            self.undo_stack.clear();
            self.persist(col.sidecar())?;
        }
        self.synced = true;
        self.synced_at = Some((token, *timing));
        Ok(SyncStart::Done(outcome))
    }

    /// Commits the answer `review` to `col` and follows it without re-reading the history.
    /// [`Self::start_sync`] reads and hashes every review — most of an answer's cost on a
    /// large collection — but when the engine was synced right before this commit, the
    /// commit is the only write since, so the new canonical history is the old one plus at
    /// most this row. `followed` reports whether the engine applied it; if not (it was not
    /// synced, or the answer rewrote the card's canonical history), the next sync takes
    /// the full path, so predictions never differ from a replay.
    pub fn commit_review(
        &mut self,
        col: &mut Collection,
        review: ReviewCommit,
        timing: &SchedTiming,
    ) -> MataResult<CommittedReview> {
        self.catch_up(col, timing)?;
        // Read here, not by the caller, so no other write can slip in between.
        let before = col.change_token()?;
        let card_id = review.card_id;
        let outcome = col.commit_review_outcome(review, None)?;
        let followed = self.follow_own_answer(col, before, timing, card_id, outcome.revlog.id)?;
        Ok(CommittedReview {
            revlog: outcome.revlog,
            followed,
            leech: outcome.leech,
        })
    }

    fn follow_own_answer(
        &mut self,
        col: &Collection,
        before: ChangeToken,
        timing: &SchedTiming,
        card_id: i64,
        review_id: i64,
    ) -> MataResult<bool> {
        if !(self.synced && self.synced_at == Some((before, *timing)))
            || review_id <= self.cursor.last_review_id
        {
            return Ok(false);
        }
        // The card's canonical rows must be exactly its replayed ones plus this answer. A
        // learning start or reset drops earlier rows, and a card leaving the new queue
        // brings its old rows back; either way they no longer end at the replayed last.
        let rows = card_history(col, card_id)?;
        let Some((last, earlier)) = rows.split_last() else {
            return Ok(false);
        };
        if last.review_id != review_id
            || earlier.last().map(|r| r.review_id) != self.card_memory_last(card_id)
        {
            return Ok(false);
        }
        let Some(input) = review_inputs(&rows, timing).pop() else {
            return Ok(false);
        };
        if !self.load_entities(col.sidecar(), &input)? {
            return Ok(false);
        }
        let snapshot = self.snapshot_before_apply(review_id, &input);
        self.apply(review_id, &input)?;
        self.persist(col.sidecar())?;
        self.synced_at = Some((col.change_token()?, *timing));
        self.undo_stack.push(snapshot);
        Ok(true)
    }

    /// Re-syncs a synced engine whose collection was written since (a flag, an edit, step
    /// counts). Without it, an answer after such a write is not followed and the next sync
    /// appends it instead, dropping every undo snapshot, so the undo after it rebuilds the
    /// whole history. A write that changed the history still ends in a rebuild: the
    /// `Rebuild` is dropped with the engine reset and unsynced, and the next scheduling call
    /// starts its own.
    fn catch_up(&mut self, col: &Collection, timing: &SchedTiming) -> MataResult<()> {
        if self.synced && self.synced_at != Some((col.change_token()?, *timing)) {
            let _ = self.start_sync(col, timing)?;
        }
        Ok(())
    }

    fn snapshot_before_apply(&self, review_id: i64, input: &ReviewInput) -> UndoEntry {
        let ids = ids_of(input);
        let prev_streams = std::array::from_fn(|slot| self.streams[slot].get(&ids[slot]).cloned());
        let prev_last_touch =
            std::array::from_fn(|slot| self.last_touch[slot].get(&ids[slot]).copied());
        let added_id_encodings: Vec<(IdKind, i64)> = [
            (IdKind::Card, input.card_id),
            (IdKind::Note, input.note_id),
            (IdKind::Deck, input.deck_id),
            (IdKind::Preset, input.preset_id),
        ]
        .into_iter()
        .filter(|key| !self.features.id_encodings.contains_key(key))
        .collect();
        let prev_id_rng = (!added_id_encodings.is_empty()).then(|| self.features.id_rng.clone());
        UndoEntry {
            review_id,
            card_id: input.card_id,
            ids,
            prev_streams,
            prev_last_touch,
            prev_user: self.user.clone(),
            prev_card_memory: self.cards.get(&input.card_id).cloned(),
            prev_cursor: self.cursor,
            prev_first_day_offset: self.features.first_day_offset,
            prev_previous_day_offset: self.features.previous_day_offset,
            prev_today: self.features.today,
            prev_today_reviews: self.features.today_reviews,
            prev_today_new_cards: self.features.today_new_cards,
            prev_review_index: self.features.review_index,
            prev_cards_seen: self.features.cards_seen,
            prev_card_features: self.features.cards.get(&input.card_id).cloned(),
            added_id_encodings,
            prev_id_rng,
        }
    }

    /// Undoes the most recent answer in `col` (LIFO) and rewinds the engine in O(1) when
    /// the undone review was followed by [`Self::commit_review`] with no intervening writes.
    /// When it cannot rewind (e.g. after a restart or another write), `rewound` is `false`
    /// and the next sync rebuilds from the remaining history.
    pub fn undo_last_review(
        &mut self,
        col: &mut Collection,
        timing: &SchedTiming,
    ) -> MataResult<UndoneReview> {
        if !self.undo_stack.is_empty() {
            self.catch_up(col, timing)?;
        }
        let before = col.change_token()?;
        let undo = col.undo_last_review()?;
        let can_rewind = self.synced
            && self.synced_at == Some((before, *timing))
            && self
                .undo_stack
                .last()
                .is_some_and(|e| e.review_id == undo.removed_revlog_id);
        if !can_rewind {
            self.undo_stack.clear();
            return Ok(UndoneReview {
                undo,
                rewound: false,
            });
        }
        let entry = self
            .undo_stack
            .pop()
            .unwrap_or_else(|| unreachable!("checked above"));
        self.features.first_day_offset = entry.prev_first_day_offset;
        self.features.previous_day_offset = entry.prev_previous_day_offset;
        self.features.today = entry.prev_today;
        self.features.today_reviews = entry.prev_today_reviews;
        self.features.today_new_cards = entry.prev_today_new_cards;
        self.features.review_index = entry.prev_review_index;
        self.features.cards_seen = entry.prev_cards_seen;
        match entry.prev_card_features {
            Some(cf) => {
                self.features.cards.insert(entry.card_id, cf);
            }
            None => {
                self.features.cards.remove(&entry.card_id);
            }
        }
        for key in entry.added_id_encodings {
            self.features.id_encodings.remove(&key);
        }
        if let Some(rng) = entry.prev_id_rng {
            self.features.id_rng = rng;
        }
        for slot in 0..4 {
            let id = entry.ids[slot];
            match (
                entry.prev_streams[slot].clone(),
                entry.prev_last_touch[slot],
            ) {
                (Some(state), Some(last)) => {
                    self.streams[slot].insert(id, state);
                    self.last_touch[slot].insert(id, last);
                    self.resident[slot].insert(id, ());
                    self.dirty[slot].insert(id, ());
                }
                _ => {
                    self.streams[slot].remove(&id);
                    self.last_touch[slot].remove(&id);
                    self.resident[slot].remove(&id);
                    self.dirty[slot].remove(&id);
                }
            }
        }
        self.user = entry.prev_user;
        match entry.prev_card_memory {
            Some(mem) => {
                self.cards.insert(entry.card_id, mem);
            }
            None => {
                self.cards.remove(&entry.card_id);
            }
        }
        self.cursor = entry.prev_cursor;
        self.persist(col.sidecar())?;
        self.synced_at = Some((col.change_token()?, *timing));
        Ok(UndoneReview {
            undo,
            rewound: true,
        })
    }

    fn begin_rebuild(
        &mut self,
        rows: Vec<HistoryRow>,
        inputs: Vec<ReviewInput>,
        token: ChangeToken,
        timing: SchedTiming,
    ) -> Rebuild {
        self.reset();
        self.synced = false;
        Rebuild {
            rows,
            inputs,
            next: 0,
            token,
            timing,
        }
    }

    /// Replays up to `max_rows` more reviews of `rebuild`; true once all are replayed.
    pub fn continue_rebuild(&mut self, rebuild: &mut Rebuild, max_rows: usize) -> MataResult<bool> {
        let end = rebuild
            .next
            .saturating_add(max_rows)
            .min(rebuild.rows.len());
        for index in rebuild.next..end {
            self.apply(rebuild.rows[index].review_id, &rebuild.inputs[index])?;
        }
        rebuild.next = end;
        Ok(end == rebuild.rows.len())
    }

    /// Persists a fully replayed rebuild and marks the engine synced to the history it
    /// replayed. Anything written to the collection meanwhile changed the change token, so
    /// the next [`Self::sync`] re-checks and appends it.
    pub fn finish_rebuild(
        &mut self,
        col: &Collection,
        rebuild: Rebuild,
    ) -> MataResult<SyncOutcome> {
        if rebuild.next != rebuild.rows.len() {
            return Err(MataError::InvalidInput(format!(
                "RWKV rebuild finished after {} of {} reviews",
                rebuild.next,
                rebuild.rows.len()
            )));
        }
        self.persist(col.sidecar())?;
        self.synced = true;
        self.synced_at = Some((rebuild.token, rebuild.timing));
        Ok(SyncOutcome::Rebuilt(rebuild.rows.len()))
    }

    fn rebuild(&mut self, rows: &[HistoryRow], inputs: &[ReviewInput]) -> MataResult<SyncOutcome> {
        self.reset();
        for (row, input) in rows.iter().zip(inputs) {
            self.apply(row.review_id, input)?;
        }
        Ok(SyncOutcome::Rebuilt(rows.len()))
    }

    /// Replays the whole history and rewrites every cached record.
    fn rebuild_from(&mut self, col: &Collection, timing: &SchedTiming) -> MataResult<()> {
        let rows = canonical_history(col)?;
        let inputs = review_inputs(&rows, timing);
        self.rebuild(&rows, &inputs)?;
        self.persist(col.sidecar())?;
        self.synced_at = Some((col.change_token()?, *timing));
        Ok(())
    }

    fn require_synced(&self) -> MataResult<()> {
        if self.synced {
            Ok(())
        } else {
            Err(MataError::InvalidInput(
                "RWKV engine must sync with the collection before predicting".to_string(),
            ))
        }
    }

    /// The model input of a query (`ease == None`) or answer for `card` at `now_ms`, with
    /// the card's, deck's, note's and preset's states loaded.
    fn input_for(
        &mut self,
        col: &Collection,
        card: &QueryCard,
        now_ms: i64,
        timing: &SchedTiming,
        answer: Option<(u8, i64, i64)>,
    ) -> MataResult<ReviewInput> {
        self.require_synced()?;
        let mut input = ReviewInput {
            card_id: card.card_id,
            note_id: card.note_id,
            deck_id: card.deck_id,
            preset_id: card.preset_id,
            is_query: answer.is_none(),
            ease: answer.map(|a| a.0),
            duration_millis: answer.map(|a| a.1),
            card_type: answer.map(|a| a.2),
            day_offset: timing.day_offset(now_ms),
            elapsed_days: None,
            elapsed_seconds: None,
        };
        if !self.load_entities(col.sidecar(), &input)? {
            // A cached record went missing or stale behind the cursor's back (e.g. edited
            // or corrupted on disk): the cache is disposable, so rebuild it from revlog.
            self.rebuild_from(col, timing)?;
            if !self.load_entities(col.sidecar(), &input)? {
                unreachable!("every entity is resident after a rebuild");
            }
        }
        if let Some(last) = self.cards.get(&card.card_id).map(|m| m.last_review_id) {
            input.elapsed_days = Some((input.day_offset - timing.day_offset(last)).max(0));
            input.elapsed_seconds = Some(((now_ms - last) / 1000).max(0));
        } else if answer.is_some() {
            // Same encoding the history replay uses for a card's first answer.
            input.elapsed_days = Some(-1);
            input.elapsed_seconds = Some(-1);
        }
        Ok(input)
    }

    /// What RWKV-Instant scores for `card` at `now_ms`; no state changes.
    pub fn query(
        &mut self,
        col: &Collection,
        card: &QueryCard,
        now_ms: i64,
        timing: &SchedTiming,
    ) -> MataResult<QueryRow> {
        let input = self.input_for(col, card, now_ms, timing, None)?;
        Ok(QueryRow {
            card_id: card.card_id,
            features: self.features.features_for(&input),
            states: self.state_handles(&input),
            elapsed_days: input.elapsed_days,
            elapsed_seconds: input.elapsed_seconds,
        })
    }

    // ---- persistence -------------------------------------------------------------------

    fn record(
        &self,
        scope_kind: i64,
        scope_id: i64,
        last_revlog_id: i64,
        blob: Vec<u8>,
    ) -> RwkvStateRecord {
        RwkvStateRecord {
            scope_kind,
            scope_id,
            model_hash: self.model_hash.clone(),
            last_revlog_id,
            state_blob: blob,
        }
    }

    fn persist(&mut self, sidecar: &SidecarStore) -> MataResult<()> {
        let batch = sidecar.rwkv_state_batch()?;
        for (slot, (kind, id_kind)) in SLOTS.iter().enumerate() {
            for id in std::mem::take(&mut self.dirty[slot]).into_keys() {
                let state = &self.streams[slot][&id];
                let mut blob = Blob::default();
                blob.bytes(&state.encode());
                blob.floats(
                    self.features
                        .id_encodings
                        .get(&(*id_kind, id))
                        .map_or(&[][..], Vec::as_slice),
                );
                if slot == SLOT_CARD {
                    let card = &self.features.cards[&id];
                    blob.i64s(&[
                        card.last_new_cards,
                        card.last_index,
                        card.first_day_offset,
                        card.elapsed_days_cumulative,
                        card.elapsed_seconds_cumulative,
                    ]);
                }
                let last = self.last_touch[slot][&id];
                batch.put(&self.record(*kind, id, last, blob.0))?;
            }
        }
        let f = &self.features;
        let mut blob = Blob::default();
        blob.bytes(
            &self
                .user
                .as_deref()
                .map_or_else(Vec::new, ModuleState::encode),
        );
        blob.i64s(&[
            self.cursor.count as i64,
            f.first_day_offset.unwrap_or(i64::MIN),
            f.previous_day_offset.unwrap_or(i64::MIN),
            f.today,
            f.today_reviews,
            f.today_new_cards,
            f.review_index,
            f.cards_seen,
            f.id_rng.index as i64,
        ]);
        blob.raw(&self.cursor.hash);
        for word in f.id_rng.state {
            blob.raw(&word.to_le_bytes());
        }
        let record = self.record(RWKV_SCOPE_GLOBAL, 0, self.cursor.last_review_id, blob.0);
        batch.put(&record)?;
        batch.commit()
    }

    /// Restores the global record if this model wrote it; otherwise the engine starts empty
    /// and the sync replays everything.
    fn load_global(&mut self, sidecar: &SidecarStore) -> MataResult<()> {
        self.reset();
        let Some(record) = sidecar.get_rwkv_state(RWKV_SCOPE_GLOBAL, 0)? else {
            return Ok(());
        };
        if record.model_hash != self.model_hash {
            return Ok(());
        }
        // A malformed global record only costs a replay.
        if self.decode_global(&record).is_err() {
            self.reset();
        }
        Ok(())
    }

    fn decode_global(&mut self, record: &RwkvStateRecord) -> MataResult<()> {
        let mut r = BlobReader::new(&record.state_blob)?;
        let user = r.bytes()?;
        let v = r.i64s(9)?;
        let mut hash = [0u8; 32];
        hash.copy_from_slice(r.raw(32)?);
        let mut rng_state = [0u32; 624];
        for word in &mut rng_state {
            let b = r.raw(4)?;
            *word = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        }
        r.end()?;
        let opt = |x: i64| (x != i64::MIN).then_some(x);
        let rng_index = usize::try_from(v[8])
            .ok()
            .filter(|i| *i <= rng_state.len())
            .ok_or_else(|| corrupt("rng index"))?;
        self.user = if user.is_empty() {
            None
        } else {
            Some(Arc::new(ModuleState::decode(
                user,
                self.model.module_layers()[STREAM_USER],
            )?))
        };
        self.cursor = HistoryCursor {
            count: u64::try_from(v[0]).map_err(|_| corrupt("cursor count"))?,
            last_review_id: record.last_revlog_id,
            hash,
        };
        self.features = FeatureState {
            first_day_offset: opt(v[1]),
            previous_day_offset: opt(v[2]),
            today: v[3],
            today_reviews: v[4],
            today_new_cards: v[5],
            review_index: v[6],
            cards_seen: v[7],
            id_rng: TorchIdRng {
                state: rng_state,
                index: rng_index,
            },
            ..FeatureState::default()
        };
        Ok(())
    }

    /// Loads the cached states of `input`'s card, deck, note and preset that are not resident
    /// yet. An entity with no canonical review has no state. Returns `false` if a needed
    /// record is missing or stale (its last review is not the entity's last canonical one).
    fn load_entities(&mut self, sidecar: &SidecarStore, input: &ReviewInput) -> MataResult<bool> {
        for (slot, id) in ids_of(input).into_iter().enumerate() {
            if self.resident[slot].contains_key(&id) {
                continue;
            }
            let Some(&expected) = self.last_touch[slot].get(&id) else {
                self.resident[slot].insert(id, ());
                continue;
            };
            let (kind, id_kind) = SLOTS[slot];
            let Some(record) = sidecar
                .get_rwkv_state(kind, id)?
                .filter(|r| r.model_hash == self.model_hash && r.last_revlog_id == expected)
            else {
                return Ok(false);
            };
            let Some(decoded) = self.decode_entity(slot, &record.state_blob) else {
                return Ok(false);
            };
            let (state, encoding, card) = decoded;
            if let Some(features) = card {
                self.cards.insert(
                    id,
                    CardMemory {
                        last_review_id: expected,
                    },
                );
                self.features.cards.insert(id, features);
            }
            self.streams[slot].insert(id, Arc::new(state));
            if !encoding.is_empty() {
                self.features.id_encodings.insert((id_kind, id), encoding);
            }
            self.resident[slot].insert(id, ());
        }
        Ok(true)
    }
}

type DecodedEntity = (ModuleState, Vec<f32>, Option<CardFeatures>);

impl RwkvEngine {
    /// Decodes an entity record; `None` if it is malformed (treated like a stale record).
    fn decode_entity(&self, slot: usize, blob: &[u8]) -> Option<DecodedEntity> {
        let decode = || -> MataResult<DecodedEntity> {
            let mut r = BlobReader::new(blob)?;
            let state = ModuleState::decode(r.bytes()?, self.model.module_layers()[slot])?;
            let encoding = r.floats()?;
            let card = if slot == SLOT_CARD {
                let v = r.i64s(5)?;
                Some(CardFeatures {
                    last_new_cards: v[0],
                    last_index: v[1],
                    first_day_offset: v[2],
                    elapsed_days_cumulative: v[3],
                    elapsed_seconds_cumulative: v[4],
                })
            } else {
                None
            };
            r.end()?;
            Ok((state, encoding, card))
        };
        decode().ok()
    }
}

fn corrupt(what: &str) -> MataError {
    MataError::InvalidInput(format!("RWKV state record: invalid {what}"))
}

// EN3 dropped the per-card curve: older records fail the magic check and are replayed.
const BLOB_MAGIC: &[u8; 8] = b"MRWKVEN3";

struct Blob(Vec<u8>);

impl Default for Blob {
    fn default() -> Self {
        Self(BLOB_MAGIC.to_vec())
    }
}

impl Blob {
    fn raw(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }
    fn bytes(&mut self, bytes: &[u8]) {
        self.0.extend((bytes.len() as u32).to_le_bytes());
        self.0.extend_from_slice(bytes);
    }
    fn floats(&mut self, values: &[f32]) {
        self.0.extend((values.len() as u32).to_le_bytes());
        for v in values {
            self.0.extend(v.to_le_bytes());
        }
    }
    fn i64s(&mut self, values: &[i64]) {
        for v in values {
            self.0.extend(v.to_le_bytes());
        }
    }
}

struct BlobReader<'a> {
    rest: &'a [u8],
}

impl<'a> BlobReader<'a> {
    fn new(blob: &'a [u8]) -> MataResult<Self> {
        let rest = blob
            .strip_prefix(BLOB_MAGIC)
            .ok_or_else(|| corrupt("magic"))?;
        Ok(Self { rest })
    }
    fn raw(&mut self, len: usize) -> MataResult<&'a [u8]> {
        if self.rest.len() < len {
            return Err(corrupt("length"));
        }
        let (head, tail) = self.rest.split_at(len);
        self.rest = tail;
        Ok(head)
    }
    fn len(&mut self) -> MataResult<usize> {
        let b = self.raw(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    }
    fn bytes(&mut self) -> MataResult<&'a [u8]> {
        let len = self.len()?;
        self.raw(len)
    }
    fn floats(&mut self) -> MataResult<Vec<f32>> {
        let len = self.len()?;
        let raw = self.raw(len.checked_mul(4).ok_or_else(|| corrupt("length"))?)?;
        let values: Vec<f32> = raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect();
        if values.iter().any(|v| !v.is_finite()) {
            return Err(corrupt("float"));
        }
        Ok(values)
    }
    fn i64s(&mut self, n: usize) -> MataResult<Vec<i64>> {
        let raw = self.raw(n * 8)?;
        Ok(raw
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| i64::from_le_bytes(*c))
            .collect())
    }
    fn end(&self) -> MataResult<()> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(corrupt("trailing bytes"))
        }
    }
}

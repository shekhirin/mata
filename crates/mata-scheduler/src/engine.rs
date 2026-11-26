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

use mata_core::{Collection, MataError, MataResult, RwkvStateRecord, SidecarStore};

use crate::bundle::ModelBundle;
use crate::features::{CardFeatures, FeatureState, IdKind, ReviewInput, TorchIdRng};
use crate::history::{
    HistoryRow, SchedTiming, canonical_history, empty_history_hash, history_hash_after,
    review_inputs,
};
use crate::model::{ModuleState, ReviewCurve, ReviewHeads, STREAM_USER, SrsModel, StreamStates};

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

/// Curve predicted by a card's latest answer.
#[derive(Debug, Clone, PartialEq)]
pub struct CardMemory {
    pub last_review_id: i64,
    pub curve: ReviewCurve,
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
    pub states: [Option<ModuleState>; 5],
    /// Latest answer curve, if the card has history.
    pub curve: Option<ReviewCurve>,
    pub elapsed_days: Option<i64>,
    pub elapsed_seconds: Option<i64>,
}

pub struct RwkvEngine {
    model: SrsModel,
    model_hash: String,
    features: FeatureState,
    streams: [BTreeMap<i64, ModuleState>; 4],
    user: Option<ModuleState>,
    cards: BTreeMap<i64, CardMemory>,
    cursor: HistoryCursor,
    /// Per slot: id → last canonical review touching it (the validity key of its record).
    last_touch: [BTreeMap<i64, i64>; 4],
    /// Per slot: ids whose in-memory state is authoritative (replayed or loaded).
    resident: [BTreeMap<i64, ()>; 4],
    dirty: [BTreeMap<i64, ()>; 4],
    synced: bool,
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
    }

    fn states_for(&self, input: &ReviewInput) -> StreamStates<'_> {
        let ids = ids_of(input);
        let mut states: StreamStates<'_> = [None; 5];
        for slot in 0..4 {
            states[slot] = self.streams[slot].get(&ids[slot]);
        }
        states[STREAM_USER] = self.user.as_ref();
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
            self.streams[slot].insert(ids[slot], state);
            self.last_touch[slot].insert(ids[slot], review_id);
            self.resident[slot].insert(ids[slot], ());
            self.dirty[slot].insert(ids[slot], ());
        }
        self.user = Some(user);
        self.cards.insert(
            input.card_id,
            CardMemory {
                last_review_id: review_id,
                curve: heads.curve.clone(),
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
                self.rebuild(&rows, &inputs)?
            } else if count == rows.len() {
                SyncOutcome::UpToDate
            } else {
                SyncOutcome::Appended(rows.len() - count)
            }
        } else if rows.is_empty() && count == 0 {
            SyncOutcome::UpToDate
        } else {
            self.rebuild(&rows, &inputs)?
        };
        if outcome != SyncOutcome::UpToDate {
            self.persist(col.sidecar())?;
        }
        self.synced = true;
        Ok(outcome)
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
        self.persist(col.sidecar())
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
            states: self.states_for(&input).map(|s| s.cloned()),
            curve: self.cards.get(&card.card_id).map(|m| m.curve.clone()),
            elapsed_days: input.elapsed_days,
            elapsed_seconds: input.elapsed_seconds,
        })
    }

    /// Heads of the four hypothetical answers (Again..Easy) to `card` at `now_ms`; no state
    /// changes. `card_type` is the RWKV review state of the answer (0 = learning start,
    /// otherwise `revlog.type + 1`).
    pub fn answer_previews(
        &mut self,
        col: &Collection,
        card: &QueryCard,
        now_ms: i64,
        duration_ms: i64,
        card_type: i64,
        timing: &SchedTiming,
    ) -> MataResult<[ReviewHeads; 4]> {
        let mut heads = Vec::with_capacity(4);
        for ease in 1..=4u8 {
            let input =
                self.input_for(col, card, now_ms, timing, Some((ease, duration_ms, card_type)))?;
            let features = self.features.features_for(&input);
            heads.push(self.model.review(&features, self.states_for(&input))?);
        }
        match heads.try_into() {
            Ok(heads) => Ok(heads),
            Err(_) => unreachable!("exactly four answer previews"),
        }
    }

    // ---- persistence -------------------------------------------------------------------

    fn record(&self, scope_kind: i64, scope_id: i64, last_revlog_id: i64, blob: Vec<u8>) -> RwkvStateRecord {
        RwkvStateRecord {
            scope_kind,
            scope_id,
            model_hash: self.model_hash.clone(),
            last_revlog_id,
            state_blob: blob,
        }
    }

    fn persist(&mut self, sidecar: &SidecarStore) -> MataResult<()> {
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
                    let memory = &self.cards[&id];
                    let card = &self.features.cards[&id];
                    blob.i64s(&[
                        card.last_new_cards,
                        card.last_index,
                        card.first_day_offset,
                        card.elapsed_days_cumulative,
                        card.elapsed_seconds_cumulative,
                    ]);
                    for values in [&memory.curve.weights, &memory.curve.scales, &memory.curve.decays] {
                        blob.floats(values);
                    }
                }
                let last = self.last_touch[slot][&id];
                sidecar.put_rwkv_state(&self.record(*kind, id, last, blob.0))?;
            }
        }
        let f = &self.features;
        let mut blob = Blob::default();
        blob.bytes(&self.user.as_ref().map_or_else(Vec::new, ModuleState::encode));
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
        sidecar.put_rwkv_state(&record)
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
            Some(ModuleState::decode(user, self.model.module_layers()[STREAM_USER])?)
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
            if let Some((features, curve)) = card {
                self.cards.insert(
                    id,
                    CardMemory {
                        last_review_id: expected,
                        curve,
                    },
                );
                self.features.cards.insert(id, features);
            }
            self.streams[slot].insert(id, state);
            if !encoding.is_empty() {
                self.features.id_encodings.insert((id_kind, id), encoding);
            }
            self.resident[slot].insert(id, ());
        }
        Ok(true)
    }
}

type DecodedEntity = (ModuleState, Vec<f32>, Option<(CardFeatures, ReviewCurve)>);

impl RwkvEngine {
    /// Decodes an entity record; `None` if it is malformed (treated like a stale record).
    fn decode_entity(&self, slot: usize, blob: &[u8]) -> Option<DecodedEntity> {
        let decode = || -> MataResult<DecodedEntity> {
            let mut r = BlobReader::new(blob)?;
            let state = ModuleState::decode(r.bytes()?, self.model.module_layers()[slot])?;
            let encoding = r.floats()?;
            let card = if slot == SLOT_CARD {
                let v = r.i64s(5)?;
                let curve = ReviewCurve {
                    weights: r.floats3()?,
                    scales: r.floats3()?,
                    decays: r.floats3()?,
                };
                Some((
                    CardFeatures {
                        last_new_cards: v[0],
                        last_index: v[1],
                        first_day_offset: v[2],
                        elapsed_days_cumulative: v[3],
                        elapsed_seconds_cumulative: v[4],
                    },
                    curve,
                ))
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

const BLOB_MAGIC: &[u8; 8] = b"MRWKVEN2";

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
        let rest = blob.strip_prefix(BLOB_MAGIC).ok_or_else(|| corrupt("magic"))?;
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
    fn floats3(&mut self) -> MataResult<[f32; 3]> {
        let v = self.floats()?;
        <[f32; 3]>::try_from(v.as_slice()).map_err(|_| corrupt("curve"))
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

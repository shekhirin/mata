use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use mata_core::schema_proto::{NotetypeConfig, decode_notetype_config};
use mata_core::{
    Clock, Collection, DeterministicRng, FsMediaStore, MataError, MediaStore, NewNote,
    RenderContext, SpecialFields, card_field_map, extract_changes_since_usn, import_apkg_bytes,
    render_template,
};

use crate::ankiconnect::{AnkiConnectGuiCallbacks, AnkiConnectServer, AnkiConnectSettings};
use crate::clock::{SystemClock, entropy_seed};
use crate::error::{FfiResult, MataFfiError};
use crate::estimate;
use crate::review::ReviewSession;
use crate::scheduling::{self, ModelInfo, QueueCounts, StudyScope};
use crate::sync::{
    self, FullSyncDirection, SyncCancellation, SyncHttpTransport, SyncProgressListener, SyncReport,
    SyncSettings,
};
use crate::types::{
    BrowserSortField, CanAddNoteStatus, CardBrowsePage, CardBrowserRowInfo, CardDetailInfo,
    CardFlag, CardInfo, DeckInfo, DeleteNotesSummary, EmptyCardsNoteInfo, EmptyCardsRemovalInfo,
    FieldValue, FindReplaceSummary, ImportSummary, NewNoteInput, NoteBrowsePage,
    NoteBrowserRowInfo, NoteInfo, NotetypeInfo, RemoveDecksSummary, RenderedCard, ReviewLogEntry,
    SearchMode, SortOrder, TagUsageInfo, VocabRefreshInfo,
};
use crate::worker::{NotetypeStyle, State, Worker};

const ANKI_DB_FILE: &str = "collection.anki2";
const SIDECAR_DB_FILE: &str = "mata_state.db";
const MEDIA_DIR: &str = "collection.media";
/// Today's counts for a study scope with a rough time estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct StudyOverview {
    pub counts: QueueCounts,
    pub estimated_secs: Option<u64>,
}

/// One study day's answers and the time they took, as Anki's `revlog` records it: each
/// answer's time on screen, capped by its deck's `maxTaken`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct DayReviews {
    pub reviews: u32,
    pub answer_ms: u64,
}

/// One answer and what was left to study right after it, for charting a study day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct StudyStep {
    /// The answer's `revlog.id`: when it was given, in epoch milliseconds.
    pub answered_at_ms: i64,
    /// Anki's ease: 1 Again, 2 Hard, 3 Good, 4 Easy.
    pub rating: u8,
    /// Whether the card lives in the scope now. Answers elsewhere still move the scope's
    /// counts (RWKV states are shared), so they are steps without being the scope's answers.
    pub in_scope: bool,
    /// The scope's queue right after the answer, when the answering Mata device recorded
    /// it: `None` for answers from Anki, from before recording began, or given while the
    /// model was still catching up.
    pub left: Option<QueueCounts>,
}

/// Cards homed in each deck itself (cards in a filtered deck count there).
fn cards_per_deck(col: &Collection) -> FfiResult<BTreeMap<i64, i64>> {
    let mut stmt = col
        .anki_connection()
        .prepare("SELECT did, COUNT(*) FROM cards GROUP BY did")
        .map_err(MataError::from)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
        .map_err(MataError::from)?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (deck, n) = row.map_err(MataError::from)?;
        out.insert(deck, n);
    }
    Ok(out)
}

/// Anki `notetype.config.kind` for cloze notetypes.
const NOTETYPE_KIND_CLOZE: i32 = 1;

/// A Mata collection stored in one directory (`collection.anki2`, `mata_state.db`,
/// `collection.media/`), owned by a dedicated worker thread. Safe to use from any thread.
#[derive(uniffi::Object)]
pub struct MataCollection {
    pub(crate) worker: Worker,
    directory: PathBuf,
}

impl MataCollection {
    pub(crate) fn open_with(directory: PathBuf, clock: Box<dyn Clock + Send>) -> FfiResult<Self> {
        Self::open_configured(directory, clock, None, scheduling::BackendChoice::Device)
    }

    /// `rng_seed` replaces the entropy seed and `backend` the device's choice of compute
    /// backend; both exist for deterministic simulation (`crate::simulation`).
    pub(crate) fn open_configured(
        directory: PathBuf,
        clock: Box<dyn Clock + Send>,
        rng_seed: Option<u64>,
        backend: scheduling::BackendChoice,
    ) -> FfiResult<Self> {
        std::fs::create_dir_all(&directory)?;
        let dir = directory.clone();
        let worker = Worker::spawn(move || {
            let anki_db = dir.join(ANKI_DB_FILE);
            let is_new = !anki_db.try_exists()?;
            let mut col = Collection::open_files(&anki_db, &dir.join(SIDECAR_DB_FILE), &*clock)?;
            if is_new {
                col.add_stock_notetypes(&*clock)?;
            }
            let media = FsMediaStore::open_dir(dir.join(MEDIA_DIR))?;
            let seed = rng_seed.unwrap_or_else(|| entropy_seed(clock.now_epoch_ms()));
            let rng = Box::new(DeterministicRng::from_seed(seed));
            Ok(State {
                col,
                media,
                clock,
                rng,
                notetype_styles: None,
                model: scheduling::LoadedModel::sm113(backend)?,
                utc_offset_secs: 0,
                instant_ranking: None,
                rwkv_rebuild: None,
            })
        })?;
        Ok(Self { worker, directory })
    }
}

#[uniffi::export]
impl MataCollection {
    /// Opens the collection in `directory`, creating it (with Anki's stock notetypes) if
    /// absent. Runs SQLite setup on the calling thread; call it off the main thread.
    #[uniffi::constructor]
    pub fn open(directory: String) -> FfiResult<Arc<Self>> {
        if directory.is_empty() {
            return Err(MataFfiError::invalid("collection directory is empty"));
        }
        SystemClock::read()?;
        Ok(Arc::new(Self::open_with(
            PathBuf::from(directory),
            Box::new(SystemClock),
        )?))
    }

    pub fn directory(&self) -> String {
        self.directory.to_string_lossy().into_owned()
    }

    // ---- decks -------------------------------------------------------------------------

    /// All decks with today's counts (each including its subdecks, after deck-options daily
    /// limits), sorted by name, as a review session would queue them: the review count is
    /// the cards below their target recall now (one collection-wide ranking serves every
    /// deck).
    pub async fn decks(&self) -> FfiResult<Vec<DeckInfo>> {
        self.worker
            .call(move |state| {
                let now = state.clock.now_epoch_ms();
                let mut decks = state.col.list_decks()?;
                if state.col.default_deck_hidden()? {
                    decks.retain(|d| d.id != 1);
                }
                let paused: std::collections::BTreeSet<i64> =
                    state.col.sidecar().paused_decks()?.into_iter().collect();
                let own_cards = cards_per_deck(&state.col)?;
                let timing = scheduling::timing(state, now)?;
                let mut configs = scheduling::DeckConfigs::default();
                let mut out = Vec::with_capacity(decks.len());
                for deck in &decks {
                    let queue = scheduling::build_queue(
                        state,
                        scheduling::StudyScope::Deck { deck_id: deck.id },
                        now,
                    )?;
                    let counts = queue.counts()?;
                    let prefix = format!("{}::", deck.name);
                    let cards: i64 = decks
                        .iter()
                        .filter(|d| d.id == deck.id || d.name.starts_with(&prefix))
                        .map(|d| own_cards.get(&d.id).copied().unwrap_or(0))
                        .sum();
                    let limits =
                        scheduling::daily_limits(&state.col, &mut configs, deck.id, &timing)?;
                    out.push(DeckInfo {
                        id: deck.id,
                        name: deck.name.clone(),
                        new_count: counts.new_count,
                        learn_count: counts.learn_count,
                        review_count: counts.review_count,
                        card_count: u32::try_from(cards).map_err(|_| {
                            MataFfiError::invalid(format!("{cards} cards exceed u32"))
                        })?,
                        paused: paused.contains(&deck.id),
                        new_per_day: limits.map(|l| l.new),
                    });
                }
                out.sort_by(|a, b| a.name.cmp(&b.name));
                Ok(out)
            })
            .await
    }

    /// Today's counts for `scope` (what a session over it would queue) and roughly how long
    /// they take at this collection's mean answer time; the estimate is `None` before the
    /// first answer.
    pub async fn study_overview(&self, scope: StudyScope) -> FfiResult<StudyOverview> {
        self.worker
            .call(move |state| {
                let now = state.clock.now_epoch_ms();
                let queue = scheduling::build_queue(state, scope, now)?;
                let history = estimate::AnswerHistory::load(
                    &state.col,
                    estimate::HistoryWindow::recent(
                        now,
                        scheduling::rollover_hour(&state.col)?,
                        state.utc_offset_secs,
                    ),
                )?;
                let left: Vec<_> = queue.left().cloned().collect();
                let pending = estimate::pending(&state.col, &left)?;
                Ok(StudyOverview {
                    counts: queue.counts()?,
                    // Whole seconds; answer times are at most Anki's 60 s cap, so the
                    // product stays far inside u64.
                    estimated_secs: estimate::expected_ms(&history, &pending)
                        .map(|ms| (ms / 1000.0).round() as u64),
                })
            })
            .await
    }

    /// What `scope` will hold when the next study day starts if nothing more is studied
    /// today.
    pub async fn next_day_counts(&self, scope: StudyScope) -> FfiResult<QueueCounts> {
        self.worker
            .call(move |state| {
                let now = state.clock.now_epoch_ms();
                scheduling::forecast_next_day(state, scope, now)
            })
            .await
    }

    /// Leaves a deck (with its subdecks) out of the collection-wide daily study, or brings
    /// it back. Local to this device; studying the deck itself still works.
    pub async fn set_deck_paused(&self, deck_id: i64, paused: bool) -> FfiResult<()> {
        self.worker
            .call(move |state| Ok(state.col.set_deck_paused(deck_id, paused)?))
            .await
    }

    /// Sets a normal deck's own new cards per day (it also caps its subdecks), or with
    /// `None` returns it to its preset's limit. Syncs to Anki like upstream's deck option.
    pub async fn set_deck_new_limit(&self, deck_id: i64, limit: Option<u32>) -> FfiResult<()> {
        self.worker
            .call(move |state| {
                let State { col, clock, .. } = state;
                Ok(col.set_deck_new_limit(deck_id, limit, clock.as_ref())?)
            })
            .await
    }

    /// Sets the device's UTC offset (seconds east of UTC), which with the collection's
    /// rollover hour defines when Anki's study day starts. Call at launch and whenever the
    /// time zone changes; defaults to UTC.
    pub async fn set_utc_offset(&self, seconds_east: i32) -> FfiResult<()> {
        if !(-14 * 3600..=14 * 3600).contains(&seconds_east) {
            return Err(MataFfiError::invalid(format!(
                "UTC offset {seconds_east}s is outside ±14h"
            )));
        }
        self.worker
            .call(move |state| {
                if state.utc_offset_secs != seconds_east {
                    state.utc_offset_secs = seconds_east;
                    state.instant_ranking = None;
                    state.rwkv_rebuild = None;
                }
                Ok(())
            })
            .await
    }

    /// Creates `name` (and any missing `Parent::` decks); returns the existing deck if present.
    pub async fn create_deck(&self, name: String) -> FfiResult<i64> {
        self.worker
            .call(move |state| Ok(state.col.create_deck(&name, state.clock.as_ref())?.id))
            .await
    }

    /// Renames the deck and its subdecks as Anki does: a taken name gets `+` appended,
    /// and `::` paths create missing parents.
    pub async fn rename_deck(&self, deck_id: i64, name: String) -> FfiResult<()> {
        self.worker
            .call(move |state| {
                state
                    .col
                    .rename_deck(deck_id, &name, state.clock.as_ref())?;
                Ok(())
            })
            .await
    }

    /// Moves the decks (with their subdecks) under `new_parent`, or to the top level for
    /// `None`; returns how many moved. Moves into a deck's own subtree are skipped.
    pub async fn reparent_decks(
        &self,
        deck_ids: Vec<i64>,
        new_parent: Option<i64>,
    ) -> FfiResult<u64> {
        self.worker
            .call(move |state| {
                let moved =
                    state
                        .col
                        .reparent_decks(&deck_ids, new_parent, state.clock.as_ref())?;
                Ok(moved as u64)
            })
            .await
    }

    /// Deletes the decks, their subdecks and every card in them (notes left without cards
    /// too). The Default deck is emptied and renamed back to "Default" instead.
    pub async fn remove_decks(&self, deck_ids: Vec<i64>) -> FfiResult<RemoveDecksSummary> {
        self.worker
            .call(move |state| {
                let report = state.col.remove_decks(&deck_ids, state.clock.as_ref())?;
                Ok(RemoveDecksSummary {
                    removed_decks: report.removed_decks as u64,
                    removed_cards: report.removed_cards as u64,
                })
            })
            .await
    }

    // ---- notetypes ---------------------------------------------------------------------

    pub async fn notetypes(&self) -> FfiResult<Vec<NotetypeInfo>> {
        self.worker
            .call(|state| {
                Ok(state
                    .col
                    .list_notetypes()?
                    .into_iter()
                    .map(NotetypeInfo::from)
                    .collect())
            })
            .await
    }

    /// Parses and stores up to `max_parsed` vocab notes whose stored model is missing or
    /// stale, and drops models of deleted notes. Call until `remaining` is false (after
    /// launch, import, sync); each call holds the collection worker for one batch only.
    pub async fn refresh_vocab_models(&self, max_parsed: u32) -> FfiResult<VocabRefreshInfo> {
        self.worker
            .call(move |state| {
                let max =
                    usize::try_from(max_parsed).map_err(|_| MataFfiError::invalid("batch size"))?;
                let report = state.col.refresh_vocab_models(max)?;
                let count =
                    |n: usize| u32::try_from(n).map_err(|_| MataFfiError::invalid("refresh count"));
                Ok(VocabRefreshInfo {
                    parsed: count(report.parsed)?,
                    pruned: count(report.pruned)?,
                    remaining: report.remaining,
                })
            })
            .await
    }

    /// Notetypes the user shows with their own HTML (`mata_state.db`, never synced), ascending.
    pub async fn html_notetypes(&self) -> FfiResult<Vec<i64>> {
        self.worker
            .call(|state| Ok(state.col.sidecar().html_notetypes()?))
            .await
    }

    /// Shows an existing notetype with its own HTML (`true`) or Mata's native view.
    pub async fn set_notetype_html(&self, notetype_id: i64, html: bool) -> FfiResult<()> {
        self.worker
            .call(move |state| Ok(state.col.set_notetype_html(notetype_id, html)?))
            .await
    }

    // ---- import ------------------------------------------------------------------------

    /// Imports an `.apkg`/`.colpkg` file (legacy `anki2`/`anki21` or modern `anki21b`).
    pub async fn import_package(&self, path: String) -> FfiResult<ImportSummary> {
        self.worker
            .call(move |state| {
                let bytes = std::fs::read(&path)?;
                let report = import_apkg_bytes(
                    &bytes,
                    &mut state.col,
                    &mut state.media,
                    state.clock.as_ref(),
                )?;
                state.notetype_styles = None;
                Ok(ImportSummary::from(report))
            })
            .await
    }

    // ---- search ------------------------------------------------------------------------

    /// Note ids matching an Anki search query, ascending.
    pub async fn find_notes(&self, query: String) -> FfiResult<Vec<i64>> {
        self.worker
            .call(move |state| Ok(state.col.find_notes(&query, state.clock.as_ref())?))
            .await
    }

    /// Card ids matching an Anki search query, ascending.
    pub async fn find_cards(&self, query: String) -> FfiResult<Vec<i64>> {
        self.worker
            .call(move |state| Ok(state.col.find_cards(&query, state.clock.as_ref())?))
            .await
    }

    /// Single-call card browser projection with smart FTS5/Anki search, sorting, and pagination.
    pub async fn browse_cards(
        &self,
        query: String,
        mode: SearchMode,
        sort: BrowserSortField,
        order: SortOrder,
        offset: u64,
        limit: Option<u64>,
    ) -> FfiResult<CardBrowsePage> {
        self.worker
            .call(move |state| {
                let page = state.col.browse_cards(
                    &query,
                    mode.into(),
                    sort.into(),
                    order.into(),
                    offset as usize,
                    limit.map(|l| l as usize),
                    state.clock.as_ref(),
                )?;
                let rows = page
                    .rows
                    .into_iter()
                    .map(CardBrowserRowInfo::try_from)
                    .collect::<FfiResult<Vec<_>>>()?;
                Ok(CardBrowsePage {
                    rows,
                    total_count: page.total_count as u64,
                })
            })
            .await
    }

    /// Single-call note browser projection (Notes mode) with sorting and pagination.
    pub async fn browse_notes(
        &self,
        query: String,
        mode: SearchMode,
        sort: BrowserSortField,
        order: SortOrder,
        offset: u64,
        limit: Option<u64>,
    ) -> FfiResult<NoteBrowsePage> {
        self.worker
            .call(move |state| {
                let page = state.col.browse_notes(
                    &query,
                    mode.into(),
                    sort.into(),
                    order.into(),
                    offset as usize,
                    limit.map(|l| l as usize),
                    state.clock.as_ref(),
                )?;
                Ok(NoteBrowsePage {
                    rows: page
                        .rows
                        .into_iter()
                        .map(NoteBrowserRowInfo::from)
                        .collect(),
                    total_count: page.total_count as u64,
                })
            })
            .await
    }

    /// Groups of duplicate note ids for `notetype_id` whose folded `field_ids` match.
    pub async fn find_duplicates(
        &self,
        notetype_id: i64,
        field_ids: Vec<i64>,
    ) -> FfiResult<Vec<Vec<i64>>> {
        self.worker
            .call(move |state| Ok(state.col.find_duplicates(notetype_id, &field_ids)?))
            .await
    }

    /// Checks whether a note can be added (non-empty first field and not a duplicate).
    pub async fn can_add_note(&self, input: NewNoteInput) -> FfiResult<CanAddNoteStatus> {
        self.worker
            .call(move |state| {
                let note = NewNote {
                    deck_id: input.deck_id,
                    notetype_id: input.notetype_id,
                    fields: &input.fields,
                    tags: &input.tags,
                    allow_duplicate: input.allow_duplicate,
                };
                let status = state.col.can_add_note(
                    &note,
                    input.allow_duplicate,
                    mata_core::DuplicateScope::Collection {
                        check_all_models: false,
                    },
                )?;
                Ok(match status {
                    Ok(()) => CanAddNoteStatus {
                        can_add: true,
                        reason: None,
                    },
                    Err(reason) => CanAddNoteStatus {
                        can_add: false,
                        reason: Some(reason),
                    },
                })
            })
            .await
    }

    // ---- notes -------------------------------------------------------------------------

    /// Adds a note (duplicate check across the whole collection unless `allow_duplicate`).
    pub async fn add_note(&self, input: NewNoteInput) -> FfiResult<NoteInfo> {
        self.worker
            .call(move |state| {
                let note = NewNote {
                    deck_id: input.deck_id,
                    notetype_id: input.notetype_id,
                    fields: &input.fields,
                    tags: &input.tags,
                    allow_duplicate: input.allow_duplicate,
                };
                let (note, cards) =
                    state
                        .col
                        .add_note(&note, state.clock.as_ref(), state.rng.as_mut())?;
                Ok(NoteInfo::new(note, cards.iter().map(|c| c.id).collect()))
            })
            .await
    }

    pub async fn note(&self, note_id: i64) -> FfiResult<Option<NoteInfo>> {
        self.worker
            .call(move |state| note_info(&state.col, note_id))
            .await
    }

    /// Replaces all field values (in notetype field order).
    pub async fn update_note_fields(
        &self,
        note_id: i64,
        fields: Vec<String>,
    ) -> FfiResult<NoteInfo> {
        self.worker
            .call(move |state| {
                state
                    .col
                    .update_note_fields(note_id, &fields, state.clock.as_ref())?;
                note_info(&state.col, note_id)?
                    .ok_or_else(|| MataFfiError::not_found(format!("note {note_id}")))
            })
            .await
    }

    /// Atomically replaces a note's fields and tags in one transaction (single history revision).
    pub async fn update_note(
        &self,
        note_id: i64,
        fields: Vec<String>,
        tags: Vec<String>,
    ) -> FfiResult<NoteInfo> {
        self.worker
            .call(move |state| {
                state
                    .col
                    .update_note(note_id, &fields, &tags, state.clock.as_ref())?;
                note_info(&state.col, note_id)?
                    .ok_or_else(|| MataFfiError::not_found(format!("note {note_id}")))
            })
            .await
    }

    /// Runs literal or regex find-and-replace across `note_ids`.
    pub async fn find_and_replace(
        &self,
        note_ids: Vec<i64>,
        field_name: Option<String>,
        pattern: String,
        replacement: String,
        use_regex: bool,
        ignore_case: bool,
    ) -> FfiResult<FindReplaceSummary> {
        self.worker
            .call(move |state| {
                let report = state.col.find_and_replace(
                    &note_ids,
                    field_name.as_deref(),
                    &pattern,
                    &replacement,
                    use_regex,
                    ignore_case,
                    state.clock.as_ref(),
                )?;
                Ok(FindReplaceSummary {
                    updated_notes: report.updated_notes as u64,
                    replacements: report.replacements as u64,
                })
            })
            .await
    }

    pub async fn delete_notes(&self, note_ids: Vec<i64>) -> FfiResult<DeleteNotesSummary> {
        self.worker
            .call(move |state| {
                let report = state.col.delete_notes(&note_ids, state.clock.as_ref())?;
                Ok(DeleteNotesSummary {
                    deleted_notes: report.deleted_notes as u64,
                    deleted_cards: report.deleted_cards as u64,
                })
            })
            .await
    }

    pub async fn add_tags(&self, note_ids: Vec<i64>, tags: Vec<String>) -> FfiResult<()> {
        self.worker
            .call(move |state| Ok(state.col.add_tags(&note_ids, &tags, state.clock.as_ref())?))
            .await
    }

    pub async fn remove_tags(&self, note_ids: Vec<i64>, tags: Vec<String>) -> FfiResult<()> {
        self.worker
            .call(move |state| {
                Ok(state
                    .col
                    .remove_tags(&note_ids, &tags, state.clock.as_ref())?)
            })
            .await
    }

    /// All tags in the collection, sorted.
    pub async fn tags(&self) -> FfiResult<Vec<String>> {
        self.worker.call(|state| Ok(state.col.list_tags()?)).await
    }

    /// Every tag with how many notes `tag:NAME` finds, for the tag manager.
    pub async fn tag_usage(&self) -> FfiResult<Vec<TagUsageInfo>> {
        self.worker
            .call(|state| {
                Ok(state
                    .col
                    .tag_usage()?
                    .into_iter()
                    .map(|t| TagUsageInfo {
                        name: t.name,
                        note_count: t.note_count,
                    })
                    .collect())
            })
            .await
    }

    /// Renames `old` and the tags nested under it on every note (onto an existing tag, a
    /// merge); returns how many notes changed.
    pub async fn rename_tag(&self, old: String, new: String) -> FfiResult<u64> {
        self.worker
            .call(move |state| Ok(state.col.rename_tag(&old, &new, state.clock.as_ref())? as u64))
            .await
    }

    /// Deletes the tags and the tags nested under them from every note and the tag list;
    /// returns how many notes changed.
    pub async fn delete_tags(&self, tags: Vec<String>) -> FfiResult<u64> {
        self.worker
            .call(move |state| Ok(state.col.delete_tags(&tags, state.clock.as_ref())? as u64))
            .await
    }

    /// Drops tags no note uses from the tag list; returns how many.
    pub async fn clear_unused_tags(&self) -> FfiResult<u64> {
        self.worker
            .call(|state| Ok(state.col.clear_unused_tags(state.clock.as_ref())? as u64))
            .await
    }

    /// Cards whose template the note's fields no longer fill, by notetype then note.
    pub async fn empty_cards(&self) -> FfiResult<Vec<EmptyCardsNoteInfo>> {
        self.worker
            .call(|state| {
                let mut out = Vec::new();
                for note in state.col.empty_cards()? {
                    let notetype = state.col.get_notetype(note.notetype_id)?.ok_or_else(|| {
                        MataFfiError::not_found(format!("notetype {}", note.notetype_id))
                    })?;
                    let is_cloze = notetype_style(state, notetype.id)?.is_cloze;
                    let record = state
                        .col
                        .get_note(note.note_id)?
                        .ok_or_else(|| MataFfiError::not_found(format!("note {}", note.note_id)))?;
                    let card_names = note
                        .empty_cards
                        .iter()
                        .map(|card| match notetype.templates.get(card.ord as usize) {
                            Some(template) if !is_cloze => template.name.clone(),
                            _ if is_cloze => format!("Cloze {}", card.ord + 1),
                            _ => format!("Card {}", card.ord + 1),
                        })
                        .collect();
                    out.push(EmptyCardsNoteInfo {
                        note_id: note.note_id,
                        will_delete_note: note.will_delete_note(),
                        notetype_name: notetype.name,
                        sort_field: record.sort_field,
                        card_ids: note.empty_cards.iter().map(|card| card.card_id).collect(),
                        card_names,
                    });
                }
                Ok(out)
            })
            .await
    }

    /// Removes every empty card; with `keep_notes`, an all-empty note keeps its first.
    pub async fn remove_empty_cards(&self, keep_notes: bool) -> FfiResult<EmptyCardsRemovalInfo> {
        self.worker
            .call(move |state| {
                let removal = state
                    .col
                    .remove_empty_cards(keep_notes, state.clock.as_ref())?;
                Ok(EmptyCardsRemovalInfo {
                    removed_cards: removal.removed_cards as u64,
                    removed_notes: removal.removed_notes as u64,
                })
            })
            .await
    }

    // ---- cards & rendering -------------------------------------------------------------

    pub async fn card(&self, card_id: i64) -> FfiResult<Option<CardInfo>> {
        self.worker
            .call(move |state| {
                state
                    .col
                    .get_card(card_id)?
                    .map(CardInfo::try_from)
                    .transpose()
            })
            .await
    }

    /// Suspends the cards (Anki's "Toggle Suspend" on unsuspended cards); returns how many
    /// changed. Missing ids are skipped, as upstream's search-based lookup does.
    pub async fn suspend_cards(&self, card_ids: Vec<i64>) -> FfiResult<u64> {
        self.worker
            .call(move |state| Ok(state.col.suspend_cards(&card_ids, state.clock.as_ref())? as u64))
            .await
    }

    /// Buries the cards until the next study day; suspended cards stay suspended.
    /// Returns how many changed.
    pub async fn bury_cards(&self, card_ids: Vec<i64>) -> FfiResult<u64> {
        self.worker
            .call(move |state| Ok(state.col.bury_cards(&card_ids, state.clock.as_ref())? as u64))
            .await
    }

    /// Unsuspends and unburies the cards (upstream `restore_buried_and_suspended_cards`);
    /// returns how many changed.
    pub async fn restore_cards(&self, card_ids: Vec<i64>) -> FfiResult<u64> {
        self.worker
            .call(move |state| Ok(state.col.restore_cards(&card_ids, state.clock.as_ref())? as u64))
            .await
    }

    /// Sets the cards' user flag (`None` clears it); returns how many changed.
    pub async fn set_card_flag(&self, card_ids: Vec<i64>, flag: CardFlag) -> FfiResult<u64> {
        self.worker
            .call(move |state| {
                Ok(state
                    .col
                    .set_card_flag(&card_ids, flag.into(), state.clock.as_ref())?
                    as u64)
            })
            .await
    }

    /// Moves cards to `target_deck_id` (refuses filtered decks); returns how many changed.
    pub async fn change_deck(&self, card_ids: Vec<i64>, target_deck_id: i64) -> FfiResult<u64> {
        self.worker
            .call(move |state| {
                Ok(state
                    .col
                    .change_deck(&card_ids, target_deck_id, state.clock.as_ref())?
                    as u64)
            })
            .await
    }

    /// Resets cards back to New (preserving suspended state and revlog); returns how many changed.
    pub async fn forget_cards(
        &self,
        card_ids: Vec<i64>,
        restore_original_position: bool,
    ) -> FfiResult<u64> {
        self.worker
            .call(move |state| {
                Ok(state.col.forget_cards(
                    &card_ids,
                    restore_original_position,
                    state.clock.as_ref(),
                )? as u64)
            })
            .await
    }

    /// Repositions new cards (`type == 0`); returns how many changed.
    pub async fn reposition_new_cards(
        &self,
        card_ids: Vec<i64>,
        start: i64,
        step: i64,
        randomize: bool,
        shift: bool,
    ) -> FfiResult<u64> {
        self.worker
            .call(move |state| {
                Ok(state.col.reposition_new_cards(
                    &card_ids,
                    start,
                    step,
                    randomize,
                    shift,
                    state.rng.as_mut(),
                    state.clock.as_ref(),
                )? as u64)
            })
            .await
    }

    /// Detailed card inspector data (card state, names, typed due, and revlog).
    pub async fn card_detail(&self, card_id: i64) -> FfiResult<CardDetailInfo> {
        self.worker
            .call(move |state| {
                let info = state.col.card_info(card_id)?;
                Ok(CardDetailInfo {
                    card: CardInfo::try_from(info.card)?,
                    deck_name: info.deck_name,
                    notetype_name: info.notetype_name,
                    template_name: info.template_name,
                    due_kind: info.due_kind.into(),
                    revlog: info.revlog.into_iter().map(ReviewLogEntry::from).collect(),
                })
            })
            .await
    }

    /// Renders a card's question/answer HTML (Anki template semantics) plus its raw fields.
    pub async fn render_card(&self, card_id: i64) -> FfiResult<RenderedCard> {
        self.worker
            .call(move |state| render_card(state, card_id))
            .await
    }

    // ---- reviews -----------------------------------------------------------------------

    /// Starts a study session over `deck_id` and its subdecks.
    pub async fn review_session(&self, deck_id: i64) -> FfiResult<Arc<ReviewSession>> {
        self.study_session(StudyScope::Deck { deck_id }).await
    }

    /// Starts a study session over `scope`.
    pub async fn study_session(&self, scope: StudyScope) -> FfiResult<Arc<ReviewSession>> {
        self.worker
            .call(move |state| {
                if let StudyScope::Deck { deck_id } = scope
                    && state.col.get_deck(deck_id)?.is_none()
                {
                    return Err(MataFfiError::not_found(format!("deck {deck_id}")));
                }
                Ok(())
            })
            .await?;
        Ok(Arc::new(ReviewSession::new(self.worker.clone(), scope)))
    }

    // ---- RWKV model --------------------------------------------------------------------

    /// Brings the built-in RWKV model in sync with the collection's review history ahead of
    /// study. After a full download or a model change that means replaying every review —
    /// seconds on a large collection — so it runs in short slices on the collection worker,
    /// letting other calls (opening decks and cards) through in between. Call it after
    /// opening and after syncs; RWKV-Instant queues use calendar order until it is done.
    /// Returns at once when the model is already in sync.
    ///
    /// `true` when it replayed history: counts and queues read before it returned used
    /// calendar order, so screens showing them should read them again.
    pub async fn prepare_scheduler(
        &self,
        listener: Option<Arc<dyn scheduling::SchedulerPrepareListener>>,
    ) -> FfiResult<bool> {
        let mut replayed_any = false;
        loop {
            let step = self
                .worker
                .call(|state| {
                    let now = state.clock.now_epoch_ms();
                    scheduling::advance_rwkv_rebuild(state, now, scheduling::REBUILD_SLICE)
                })
                .await?;
            match step {
                scheduling::RebuildStep::Synced => return Ok(replayed_any),
                scheduling::RebuildStep::Finished => return Ok(true),
                scheduling::RebuildStep::Pending { replayed, total } => {
                    replayed_any = true;
                    if let Some(listener) = &listener {
                        listener.on_progress(replayed, total);
                    }
                }
            }
        }
    }

    // ---- statistics --------------------------------------------------------------------

    /// The local hour at which the collection's study day starts (Anki's `rollover`).
    pub async fn rollover_hour(&self) -> FfiResult<u8> {
        self.worker
            .call(|state| scheduling::rollover_hour(&state.col))
            .await
    }

    /// Answers and their time on each study day between consecutive `day_starts` (epoch
    /// seconds, strictly increasing), so n + 1 boundaries cover n days. The caller supplies
    /// the boundaries because a study day spans 23 or 25 hours across a DST change, and the
    /// core only knows the device's current UTC offset, not its zone's rules.
    pub async fn daily_reviews(&self, day_starts: Vec<i64>) -> FfiResult<Vec<DayReviews>> {
        validate_day_starts(&day_starts)?;
        self.worker
            .call(move |state| collection_daily_reviews(&state.col, &day_starts))
            .await
    }

    /// Reviews and learning cards left at the end of each study day bounded by
    /// `day_starts` (as for `daily_reviews`), named by `civil_days` (days since 1970-01-01
    /// of each day's local start date). Days a device recorded since tracking began use
    /// the fewest it saw, and `None` when no Mata device studied; earlier days, or every
    /// day when the sync server keeps none, are rebuilt from the review log.
    pub async fn cards_left(
        &self,
        day_starts: Vec<i64>,
        civil_days: Vec<i32>,
    ) -> FfiResult<Vec<Option<u32>>> {
        if civil_days.len() + 1 != day_starts.len() {
            return Err(MataFfiError::invalid(format!(
                "{} day starts bound {} days, but {} civil days name them",
                day_starts.len(),
                day_starts.len().saturating_sub(1),
                civil_days.len()
            )));
        }
        if let Some(pair) = civil_days.windows(2).find(|pair| pair[0] >= pair[1]) {
            return Err(MataFfiError::invalid(format!(
                "civil days must increase, but {} is followed by {}",
                pair[0], pair[1]
            )));
        }
        self.worker
            .call(move |state| daily_cards_left(&state.col, &day_starts, &civil_days))
            .await
    }

    /// As `daily_reviews`, for one deck and its subdecks: answers on cards that live there
    /// now (a filtered deck's cards count in their home deck). Deleted cards' answers are
    /// gone from every deck.
    pub async fn deck_daily_reviews(
        &self,
        deck_id: i64,
        day_starts: Vec<i64>,
    ) -> FfiResult<Vec<DayReviews>> {
        validate_day_starts(&day_starts)?;
        self.worker
            .call(move |state| {
                let cards = deck_cards(&state.col, deck_id, false)?;
                deck_daily_reviews(&state.col, &cards, &day_starts)
            })
            .await
    }

    /// As `cards_left`, for one deck and its subdecks. Recorded days count the whole
    /// collection, so every day here is rebuilt from the review log.
    pub async fn deck_cards_left(&self, deck_id: i64, day_starts: Vec<i64>) -> FfiResult<Vec<u32>> {
        validate_day_starts(&day_starts)?;
        self.worker
            .call(move |state| {
                let cards = deck_cards(&state.col, deck_id, true)?;
                Ok(mata_core::replay_cards_left(
                    &day_starts,
                    logged_reviews(&state.col)?,
                    &cards,
                )?)
            })
            .await
    }

    /// Every answer in `[from_ms, to_ms)` that concerns `scope`, oldest first: the scope's
    /// own answers, and answers elsewhere after which the scope's queue was recorded.
    pub async fn study_steps(
        &self,
        scope: StudyScope,
        from_ms: i64,
        to_ms: i64,
    ) -> FfiResult<Vec<StudyStep>> {
        if to_ms < from_ms {
            return Err(MataFfiError::invalid(format!(
                "study step range [{from_ms}, {to_ms}) is inverted"
            )));
        }
        self.worker
            .call(move |state| study_steps(&state.col, scope, from_ms, to_ms))
            .await
    }

    /// The built-in model (SM113) and the backend it runs on: Metal when the device has it,
    /// the CPU reference otherwise.
    pub async fn model(&self) -> FfiResult<ModelInfo> {
        self.worker
            .call(|state| Ok(scheduling::model_info(state)))
            .await
    }

    // ---- media -------------------------------------------------------------------------

    /// Refuses (`InvalidInput`) a name that differs from an existing file only by letter
    /// case or Unicode normalization: Apple filesystems store both as one file.
    pub async fn store_media(&self, filename: String, data: Vec<u8>) -> FfiResult<()> {
        self.worker
            .call(move |state| {
                let State {
                    col, media, clock, ..
                } = state;
                col.store_media(media, &filename, &data, clock.as_ref())
                    .map_err(mata_core::MataError::from)?;
                Ok(())
            })
            .await
    }

    pub async fn media(&self, filename: String) -> FfiResult<Option<Vec<u8>>> {
        self.worker
            .call(move |state| Ok(state.media.get_media(&filename)?))
            .await
    }

    /// Media filenames, sorted.
    pub async fn media_names(&self) -> FfiResult<Vec<String>> {
        self.worker
            .call(|state| Ok(state.media.list_media()?))
            .await
    }

    /// Returns whether the file existed.
    pub async fn delete_media(&self, filename: String) -> FfiResult<bool> {
        self.worker
            .call(move |state| {
                let existed = state.media.delete_media(&filename)?;
                state.col.forget_media(&filename, state.clock.as_ref())?;
                Ok(existed)
            })
            .await
    }

    /// Absolute path of the media folder, for `WKURLSchemeHandler` file serving.
    pub fn media_directory(&self) -> String {
        self.directory
            .join(MEDIA_DIR)
            .to_string_lossy()
            .into_owned()
    }

    // ---- AnkiConnect -------------------------------------------------------------------

    /// Starts the embedded AnkiConnect HTTP server (Yomitan etc.) on `settings.bind_address`.
    /// Requests are served by this collection's worker, so app edits and AnkiConnect writes
    /// are serialized. Stop it with [`AnkiConnectServer::stop`].
    pub fn start_anki_connect(
        &self,
        settings: AnkiConnectSettings,
        gui: Option<Arc<dyn AnkiConnectGuiCallbacks>>,
    ) -> FfiResult<Arc<AnkiConnectServer>> {
        AnkiConnectServer::start(self.worker.clone(), settings, gui).map(Arc::new)
    }

    // ---- sync --------------------------------------------------------------------------

    /// What the sync server offers beyond Anki's protocol, as the last sync found.
    pub async fn server_features(&self) -> FfiResult<sync::ServerFeatures> {
        self.worker.call(|state| sync::server_features(state)).await
    }

    /// Per study day, the fewest cards left; `None` while this device records none.
    pub async fn study_days(&self) -> FfiResult<Option<sync::StudyDaysInfo>> {
        self.worker.call(|state| sync::study_days(state)).await
    }

    /// Call on logout: drops the study days held for the account and stops recording
    /// them until a sync reaches a Mata server again.
    pub async fn forget_study_days(&self) -> FfiResult<()> {
        self.worker
            .call(|state| Ok(state.col.sidecar().forget_study_days()?))
            .await
    }

    /// Incremental Anki Sync v11, then media if `settings.sync_media`. When the server
    /// demands a full sync the result says so and nothing changes locally: ask the user,
    /// then call [`Self::full_sync`]. Other collection calls wait while a sync runs; on any
    /// failure (including cancellation) the collection is restored to its pre-sync state.
    /// `transport` is required for HTTPS servers (e.g. AnkiWeb); `None` uses the built-in
    /// plain-HTTP client.
    pub async fn sync(
        &self,
        settings: SyncSettings,
        transport: Option<Arc<dyn SyncHttpTransport>>,
        listener: Option<Arc<dyn SyncProgressListener>>,
        cancellation: Option<Arc<SyncCancellation>>,
    ) -> FfiResult<SyncReport> {
        let phase = {
            let (settings, transport, listener, cancellation) = (
                settings.clone(),
                transport.clone(),
                listener.clone(),
                cancellation.clone(),
            );
            self.worker
                .call(move |state| {
                    sync::sync(
                        state,
                        &settings,
                        transport,
                        listener.as_deref(),
                        cancellation.as_deref(),
                    )
                })
                .await?
        };
        self.finish_media(phase, settings, transport, listener, cancellation)
            .await
    }

    /// Replaces the server's collection with ours (`Upload`) or ours with the server's
    /// (`Download`), then syncs media if requested. Clears undo history.
    pub async fn full_sync(
        &self,
        settings: SyncSettings,
        direction: FullSyncDirection,
        transport: Option<Arc<dyn SyncHttpTransport>>,
        listener: Option<Arc<dyn SyncProgressListener>>,
        cancellation: Option<Arc<SyncCancellation>>,
    ) -> FfiResult<SyncReport> {
        let phase = {
            let (settings, transport, listener, cancellation) = (
                settings.clone(),
                transport.clone(),
                listener.clone(),
                cancellation.clone(),
            );
            self.worker
                .call(move |state| {
                    sync::full_sync(
                        state,
                        &settings,
                        direction,
                        transport,
                        listener.as_deref(),
                        cancellation.as_deref(),
                    )
                })
                .await?
        };
        self.finish_media(phase, settings, transport, listener, cancellation)
            .await
    }
}

impl MataCollection {
    /// Runs the media phase off the collection worker so the collection stays usable
    /// (opening decks, reviewing) while files download; only loading and saving the
    /// media sync state touch the worker.
    async fn finish_media(
        &self,
        phase: sync::CollectionPhase,
        settings: SyncSettings,
        transport: Option<Arc<dyn SyncHttpTransport>>,
        listener: Option<Arc<dyn SyncProgressListener>>,
        cancellation: Option<Arc<SyncCancellation>>,
    ) -> FfiResult<SyncReport> {
        let sync::CollectionPhase { mut report, media } = phase;
        let Some(mut plan) = media else {
            return Ok(report);
        };
        let root = std::path::PathBuf::from(self.media_directory());
        let (plan, result) = sync::on_thread("mata-media-sync", move || {
            let result = sync::sync_media_detached(
                &root,
                &settings,
                &mut plan,
                transport,
                listener.as_deref(),
                cancellation.as_deref(),
            );
            Ok((plan, result))
        })
        .await?;
        // Persist progress even on failure: the client only advances past completed
        // batches, and the folder holds whatever those batches wrote.
        let sync::MediaPlan {
            state: media_state,
            index,
            ..
        } = plan;
        self.worker
            .call(move |state| {
                sync::record_media_index(state, &index)?;
                sync::store_media_state(state, &media_state)
            })
            .await?;
        result?;
        report.media_synced = true;
        Ok(report)
    }
}

pub(crate) fn note_info(col: &Collection, note_id: i64) -> FfiResult<Option<NoteInfo>> {
    let Some(note) = col.get_note(note_id)? else {
        return Ok(None);
    };
    let card_ids = col
        .list_cards_for_note(note_id)?
        .iter()
        .map(|c| c.id)
        .collect();
    Ok(Some(NoteInfo::new(note, card_ids)))
}

/// Answers and their time per day between consecutive `day_starts` (validated as
/// increasing). Ease 0 marks upstream's manual and rescheduled entries, which are not
/// answers. Reviews stamped after the last boundary (another device's clock running ahead)
/// belong to no day yet.
fn collection_daily_reviews(col: &Collection, day_starts: &[i64]) -> FfiResult<Vec<DayReviews>> {
    // Revlog ids are epoch milliseconds; the primary key makes each range a seek.
    let mut stmt = col
        .anki_connection()
        .prepare(
            "SELECT COUNT(*), COALESCE(SUM(time), 0), MIN(time) FROM revlog
             WHERE id >= ?1 AND id < ?2 AND ease > 0",
        )
        .map_err(MataError::from)?;
    day_starts
        .windows(2)
        .map(|day| {
            let (count, total, shortest): (i64, i64, Option<i64>) = stmt
                .query_row([revlog_id_at(day[0])?, revlog_id_at(day[1])?], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .map_err(MataError::from)?;
            if let Some(time) = shortest {
                answer_ms(time)?;
            }
            Ok(DayReviews {
                reviews: u32::try_from(count)
                    .map_err(|_| MataFfiError::invalid(format!("{count} reviews on one day")))?,
                answer_ms: answer_ms(total)?,
            })
        })
        .collect()
}

fn revlog_id_at(secs: i64) -> FfiResult<i64> {
    secs.checked_mul(1000)
        .ok_or_else(|| MataFfiError::invalid(format!("day start {secs} is out of range")))
}

/// Upstream reads `revlog.time` as unsigned milliseconds, so a negative one is corrupt.
fn answer_ms(time: i64) -> FfiResult<u64> {
    u64::try_from(time)
        .map_err(|_| MataFfiError::invalid(format!("review log time {time} ms is negative")))
}

fn daily_cards_left(
    col: &Collection,
    day_starts: &[i64],
    civil_days: &[i32],
) -> FfiResult<Vec<Option<u32>>> {
    let conn = col.anki_connection();
    let eligible = {
        let mut stmt = conn
            .prepare("SELECT id FROM cards WHERE queue != -1")
            .map_err(MataError::from)?;
        let ids = stmt
            .query_map([], |row| row.get::<_, i64>(0))
            .map_err(MataError::from)?;
        ids.collect::<Result<BTreeSet<i64>, _>>()
            .map_err(MataError::from)?
    };
    let replayed = mata_core::replay_cards_left(day_starts, logged_reviews(col)?, &eligible)?;
    let tracked = col.sidecar().study_days()?;
    Ok(civil_days
        .iter()
        .zip(replayed)
        .map(|(&day, replayed)| match &tracked {
            Some(tracked) if day >= tracked.since.0 => tracked
                .records
                .binary_search_by_key(&day, |record| record.day.0)
                .ok()
                .map(|at| tracked.records[at].cards_left),
            _ => Some(replayed),
        })
        .collect())
}

fn validate_day_starts(day_starts: &[i64]) -> FfiResult<()> {
    if day_starts.len() < 2 {
        return Err(MataFfiError::invalid(
            "daily statistics need the start and end of at least one day",
        ));
    }
    if let Some(pair) = day_starts.windows(2).find(|pair| pair[0] >= pair[1]) {
        return Err(MataFfiError::invalid(format!(
            "day starts must increase, but {} is followed by {}",
            pair[0], pair[1]
        )));
    }
    Ok(())
}

fn logged_reviews(col: &Collection) -> FfiResult<Vec<mata_core::LoggedReview>> {
    let mut stmt = col
        .anki_connection()
        .prepare("SELECT id, cid, type, ivl FROM revlog ORDER BY id")
        .map_err(MataError::from)?;
    let rows = stmt
        .query_map([], |row| {
            Ok(mata_core::LoggedReview {
                id_ms: row.get(0)?,
                card_id: row.get(1)?,
                kind: row.get(2)?,
                interval: row.get(3)?,
            })
        })
        .map_err(MataError::from)?;
    Ok(rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(MataError::from)?)
}

/// The cards whose home deck is `deck_id` or one of its subdecks; a card in a filtered
/// deck belongs to the deck it came from (`odid`). `unsuspended_only` leaves out cards
/// suspended now, which owe nothing.
fn deck_cards(col: &Collection, deck_id: i64, unsuspended_only: bool) -> FfiResult<BTreeSet<i64>> {
    let subtree = deck_subtree(col, deck_id)?;
    let mut stmt = col
        .anki_connection()
        .prepare("SELECT id, CASE WHEN odid != 0 THEN odid ELSE did END, queue FROM cards")
        .map_err(MataError::from)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(MataError::from)?;
    let mut cards = BTreeSet::new();
    for row in rows {
        let (id, home, queue) = row.map_err(MataError::from)?;
        if subtree.contains(&home) && !(unsuspended_only && queue == -1) {
            cards.insert(id);
        }
    }
    Ok(cards)
}

fn study_steps(
    col: &Collection,
    scope: StudyScope,
    from_ms: i64,
    to_ms: i64,
) -> FfiResult<Vec<StudyStep>> {
    let to_counts = |new_count: u32, learn_count: u32, review_count: u32| QueueCounts {
        new_count,
        learn_count,
        review_count,
    };
    // Per scope: which cards are its own, and the queue left after each recorded answer.
    let (cards, left): (Option<BTreeSet<i64>>, BTreeMap<i64, QueueCounts>) = match scope {
        StudyScope::Collection => (
            None,
            col.step_counts_in_range(from_ms, to_ms)?
                .into_iter()
                .map(|s| {
                    (
                        s.revlog_id,
                        to_counts(s.new_count, s.learn_count, s.review_count),
                    )
                })
                .collect(),
        ),
        StudyScope::Deck { deck_id } => {
            let subtree = deck_subtree(col, deck_id)?;
            let mut left = BTreeMap::new();
            for step in col.deck_step_counts_in_range(from_ms, to_ms)? {
                let mut sum = to_counts(0, 0, 0);
                for deck in step.decks.iter().filter(|d| subtree.contains(&d.deck_id)) {
                    let add = |a: u32, b: u32| {
                        a.checked_add(b).ok_or_else(|| {
                            MataFfiError::invalid(format!(
                                "deck {deck_id} queues more than u32 cards after revlog {}",
                                step.revlog_id
                            ))
                        })
                    };
                    sum = to_counts(
                        add(sum.new_count, deck.new_count)?,
                        add(sum.learn_count, deck.learn_count)?,
                        add(sum.review_count, deck.review_count)?,
                    );
                }
                left.insert(step.revlog_id, sum);
            }
            (Some(deck_cards(col, deck_id, false)?), left)
        }
    };
    let mut stmt = col
        .anki_connection()
        .prepare(
            "SELECT id, cid, ease FROM revlog WHERE id >= ?1 AND id < ?2 AND ease > 0 ORDER BY id",
        )
        .map_err(MataError::from)?;
    let rows = stmt
        .query_map([from_ms, to_ms], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(MataError::from)?;
    let mut steps = Vec::new();
    for row in rows {
        let (id, card, ease) = row.map_err(MataError::from)?;
        let rating = u8::try_from(ease)
            .ok()
            .filter(|e| (1..=4).contains(e))
            .ok_or_else(|| MataFfiError::invalid(format!("revlog {id} has ease {ease}")))?;
        let in_scope = cards.as_ref().is_none_or(|cards| cards.contains(&card));
        let left = left.get(&id).copied();
        if in_scope || left.is_some() {
            steps.push(StudyStep {
                answered_at_ms: id,
                rating,
                in_scope,
                left,
            });
        }
    }
    Ok(steps)
}

/// `deck_id` and every deck under it, by name as Anki nests them.
fn deck_subtree(col: &Collection, deck_id: i64) -> FfiResult<BTreeSet<i64>> {
    let decks = col.list_decks()?;
    let root = decks
        .iter()
        .find(|deck| deck.id == deck_id)
        .ok_or_else(|| MataFfiError::not_found(format!("deck {deck_id}")))?;
    let prefix = format!("{}::", root.name);
    Ok(decks
        .iter()
        .filter(|deck| deck.id == deck_id || deck.name.starts_with(&prefix))
        .map(|deck| deck.id)
        .collect())
}

fn deck_daily_reviews(
    col: &Collection,
    cards: &BTreeSet<i64>,
    day_starts: &[i64],
) -> FfiResult<Vec<DayReviews>> {
    let (first, last) = (
        revlog_id_at(day_starts[0])?,
        revlog_id_at(day_starts[day_starts.len() - 1])?,
    );
    let mut stmt = col
        .anki_connection()
        .prepare("SELECT id, cid, time FROM revlog WHERE id >= ?1 AND id < ?2 AND ease > 0")
        .map_err(MataError::from)?;
    let rows = stmt
        .query_map([first, last], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(MataError::from)?;
    let mut days = vec![
        DayReviews {
            reviews: 0,
            answer_ms: 0,
        };
        day_starts.len() - 1
    ];
    for row in rows {
        let (id_ms, card, time) = row.map_err(MataError::from)?;
        if !cards.contains(&card) {
            continue;
        }
        let secs = id_ms.div_euclid(1000);
        let day = &mut days[day_starts.partition_point(|&start| start <= secs) - 1];
        day.reviews = day
            .reviews
            .checked_add(1)
            .ok_or_else(|| MataFfiError::invalid("more than u32::MAX reviews on one day"))?;
        day.answer_ms = day
            .answer_ms
            .checked_add(answer_ms(time)?)
            .ok_or_else(|| MataFfiError::invalid("one day's review time overflows u64 ms"))?;
    }
    Ok(days)
}

/// Styling for `notetype_id`, loading every notetype config once per cache generation.
fn notetype_style(state: &mut State, notetype_id: i64) -> FfiResult<NotetypeStyle> {
    if state.notetype_styles.is_none() {
        let mut styles = BTreeMap::new();
        for nt in extract_changes_since_usn(&state.col, -1)?.notetypes {
            let cfg = decode_notetype_config(&nt.config)?;
            styles.insert(nt.id, NotetypeStyle::from_config(&cfg));
        }
        state.notetype_styles = Some(styles);
    }
    let cached = state
        .notetype_styles
        .as_ref()
        .and_then(|styles| styles.get(&notetype_id).cloned());
    Ok(cached.unwrap_or_else(|| NotetypeStyle::from_config(&NotetypeConfig::default_preset())))
}

impl NotetypeStyle {
    fn from_config(cfg: &NotetypeConfig) -> Self {
        Self {
            css: cfg.css.clone(),
            is_cloze: cfg.kind == NOTETYPE_KIND_CLOZE,
        }
    }
}

pub(crate) fn render_card(state: &mut State, card_id: i64) -> FfiResult<RenderedCard> {
    let col = &state.col;
    let card = col
        .get_card(card_id)?
        .ok_or_else(|| MataFfiError::not_found(format!("card {card_id}")))?;
    let note = col
        .get_note(card.note_id)?
        .ok_or_else(|| MataFfiError::not_found(format!("note {}", card.note_id)))?;
    let notetype = col
        .get_notetype(note.notetype_id)?
        .ok_or_else(|| MataFfiError::not_found(format!("notetype {}", note.notetype_id)))?;

    let style = notetype_style(state, notetype.id)?;
    let is_cloze = style.is_cloze;

    // Cloze notetypes have one template; `ord` selects the cloze number instead.
    let template_index = if is_cloze { 0 } else { card.ord };
    let template = usize::try_from(template_index)
        .ok()
        .and_then(|i| notetype.templates.get(i))
        .ok_or_else(|| {
            MataFfiError::invalid(format!(
                "card {card_id} ordinal {} has no template in notetype {}",
                card.ord, notetype.name
            ))
        })?;
    let cloze_ordinal = if is_cloze {
        Some(u32::try_from(card.ord + 1).map_err(|_| {
            MataFfiError::invalid(format!("card {card_id} has invalid ordinal {}", card.ord))
        })?)
    } else {
        None
    };

    let deck_id = if card.odid != 0 {
        card.odid
    } else {
        card.deck_id
    };
    let deck_name = state.col.get_deck(deck_id)?.map(|deck| deck.name);
    let fields = card_field_map(
        &notetype.fields,
        &note.fields,
        &SpecialFields {
            tags: &note.tags,
            notetype_name: &notetype.name,
            deck_name: deck_name.as_deref(),
            template_name: &template.name,
            card_id,
            card_flags: card.flags,
        },
    );
    let vocab_json = state.col.vocab_model_json(note.id)?;
    let rendered = render_template(
        &template.qfmt,
        &RenderContext {
            fields: &fields,
            front_side: None,
            cloze_ordinal,
            reveal_cloze: false,
        },
    )
    .and_then(|question| {
        let answer = render_template(
            &template.afmt,
            &RenderContext {
                fields: &fields,
                front_side: Some(&question),
                cloze_ordinal,
                reveal_cloze: true,
            },
        )?;
        Ok((question, answer))
    });
    // A vocab note still renders natively when its template does not; other notes have
    // nothing to show without the HTML.
    let (question, answer, template_error) = match rendered {
        Ok((question, answer)) => (question, answer, None),
        Err(error) if vocab_json.is_some() => {
            (String::new(), String::new(), Some(error.to_string()))
        }
        Err(error) => return Err(error.into()),
    };

    Ok(RenderedCard {
        card_id,
        note_id: note.id,
        notetype_id: notetype.id,
        notetype_name: notetype.name.clone(),
        template_name: template.name.clone(),
        is_cloze,
        cloze_ordinal,
        question_html: question,
        answer_html: answer,
        css: style.css,
        fields: notetype
            .fields
            .iter()
            .zip(&note.fields)
            .map(|(name, value)| FieldValue {
                name: name.clone(),
                value: value.clone(),
            })
            .collect(),
        tags: note.tags,
        vocab_json,
        template_error,
    })
}

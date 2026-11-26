use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use mata_core::schema_proto::{NotetypeConfig, decode_notetype_config};
use mata_core::{
    Clock, Collection, DeterministicRng, FsMediaStore, MediaStore, NewNote, RenderContext,
    extract_changes_since_usn, import_apkg_bytes, render_template,
};

use crate::ankiconnect::{AnkiConnectGuiCallbacks, AnkiConnectServer, AnkiConnectSettings};
use crate::clock::{SystemClock, entropy_seed};
use crate::error::{FfiResult, MataFfiError};
use crate::review::{ReviewSession, SchedulerKind, deck_with_children};
use crate::sync::{SyncProgressListener, SyncSettings};
use crate::types::{
    CardInfo, DeckInfo, DeleteNotesSummary, FieldValue, ImportSummary, NewNoteInput, NoteInfo,
    NotetypeInfo, RenderedCard,
};
use crate::worker::{NotetypeStyle, State, Worker};

const ANKI_DB_FILE: &str = "collection.anki2";
const SIDECAR_DB_FILE: &str = "mata_state.db";
const MEDIA_DIR: &str = "collection.media";
/// Anki `notetype.config.kind` for cloze notetypes.
const NOTETYPE_KIND_CLOZE: i32 = 1;

/// A Mata collection stored in one directory (`collection.anki2`, `mata_state.db`,
/// `collection.media/`), owned by a dedicated worker thread. Safe to use from any thread.
#[derive(uniffi::Object)]
pub struct MataCollection {
    worker: Worker,
    directory: PathBuf,
}

impl MataCollection {
    pub(crate) fn open_with(directory: PathBuf, clock: Box<dyn Clock + Send>) -> FfiResult<Self> {
        std::fs::create_dir_all(&directory)?;
        let anki_db = directory.join(ANKI_DB_FILE);
        let is_new = !anki_db.try_exists()?;
        let mut col = Collection::open_files(&anki_db, &directory.join(SIDECAR_DB_FILE), &*clock)?;
        if is_new {
            col.add_stock_notetypes(&*clock)?;
        }
        let media = FsMediaStore::open_dir(directory.join(MEDIA_DIR))?;
        let rng = Box::new(DeterministicRng::from_seed(entropy_seed(
            clock.now_epoch_ms(),
        )));
        let worker = Worker::spawn(State {
            col,
            media,
            clock,
            rng,
            notetype_styles: None,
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

    /// All decks with today's counts (each including its subdecks), sorted by name.
    pub async fn decks(&self) -> FfiResult<Vec<DeckInfo>> {
        self.worker
            .call(|state| {
                let col = &state.col;
                let clock = state.clock.as_ref();
                let mut per_deck: BTreeMap<i64, (u32, u32, u32)> = BTreeMap::new();
                for id in col.find_cards("is:new", clock)? {
                    if let Some(card) = col.get_card(id)?
                        && card.queue == 0
                    {
                        per_deck.entry(card.deck_id).or_default().0 += 1;
                    }
                }
                for id in col.find_cards("is:due", clock)? {
                    if let Some(card) = col.get_card(id)? {
                        let entry = per_deck.entry(card.deck_id).or_default();
                        if card.queue == 2 {
                            entry.2 += 1;
                        } else {
                            entry.1 += 1;
                        }
                    }
                }
                let decks = col.list_decks()?;
                let mut out = Vec::with_capacity(decks.len());
                for deck in &decks {
                    let prefix = format!("{}::", deck.name);
                    let (mut n, mut l, mut r) = (0, 0, 0);
                    for other in &decks {
                        if other.id == deck.id || other.name.starts_with(&prefix) {
                            let (dn, dl, dr) = per_deck.get(&other.id).copied().unwrap_or_default();
                            n += dn;
                            l += dl;
                            r += dr;
                        }
                    }
                    out.push(DeckInfo {
                        id: deck.id,
                        name: deck.name.clone(),
                        new_count: n,
                        learn_count: l,
                        review_count: r,
                    });
                }
                out.sort_by(|a, b| a.name.cmp(&b.name));
                Ok(out)
            })
            .await
    }

    /// Creates `name` (and any missing `Parent::` decks); returns the existing deck if present.
    pub async fn create_deck(&self, name: String) -> FfiResult<i64> {
        self.worker
            .call(move |state| Ok(state.col.create_deck(&name, state.clock.as_ref())?.id))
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

    /// Renders a card's question/answer HTML (Anki template semantics) plus its raw fields.
    pub async fn render_card(&self, card_id: i64) -> FfiResult<RenderedCard> {
        self.worker
            .call(move |state| render_card(state, card_id))
            .await
    }

    // ---- reviews -----------------------------------------------------------------------

    /// Starts a study session over `deck_id` and its subdecks.
    pub async fn review_session(
        &self,
        deck_id: i64,
        scheduler: SchedulerKind,
    ) -> FfiResult<Arc<ReviewSession>> {
        let deck_ids = self
            .worker
            .call(move |state| deck_with_children(&state.col, deck_id))
            .await?;
        Ok(Arc::new(ReviewSession::new(
            self.worker.clone(),
            deck_ids,
            scheduler,
        )?))
    }

    // ---- media -------------------------------------------------------------------------

    pub async fn store_media(&self, filename: String, data: Vec<u8>) -> FfiResult<()> {
        self.worker
            .call(move |state| Ok(state.media.put_media(&filename, &data)?))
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
            .call(move |state| Ok(state.media.delete_media(&filename)?))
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

    /// Anki Sync v11 collection + media sync. Not implemented yet.
    // TODO(sync): drive mata-sync's client state machine once M4 lands, reporting progress
    // through `listener` and clearing undo checkpoints on success.
    pub async fn sync(
        &self,
        settings: SyncSettings,
        listener: Arc<dyn SyncProgressListener>,
    ) -> FfiResult<()> {
        let _ = (settings, listener);
        Err(MataFfiError::Unsupported {
            message: "Anki Sync v11 is not implemented yet".to_string(),
        })
    }
}

fn note_info(col: &Collection, note_id: i64) -> FfiResult<Option<NoteInfo>> {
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

fn render_card(state: &mut State, card_id: i64) -> FfiResult<RenderedCard> {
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

    let fields: BTreeMap<String, String> = notetype
        .fields
        .iter()
        .cloned()
        .zip(note.fields.iter().cloned())
        .collect();
    let question = render_template(
        &template.qfmt,
        &RenderContext {
            fields: &fields,
            front_side: None,
            cloze_ordinal,
            reveal_cloze: false,
        },
    )?;
    let answer = render_template(
        &template.afmt,
        &RenderContext {
            fields: &fields,
            front_side: Some(&question),
            cloze_ordinal,
            reveal_cloze: true,
        },
    )?;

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
    })
}

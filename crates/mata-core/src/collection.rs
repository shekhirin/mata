use std::collections::BTreeSet;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::cardgen::{CardGenRequest, GeneratedCard, generate_cards};
use crate::error::{MataError, MataResult};
use crate::format::history::{self, NoteRevision};
use crate::format::{self, MataDbLocation};
use crate::platform::{Clock, DeterministicClock, IdGenerator, MonotonicIdGenerator, Rng};
use crate::revlog::{ReviewKind, RevlogInterval, current_step_delay_secs};
use crate::schema::{init_schema_v18, open_anki_file, open_anki_in_memory, sanity_check_conn};
use crate::schema_proto::{
    CARD_REQUIREMENT_ALL, CARD_REQUIREMENT_ANY, CARD_REQUIREMENT_NONE, CardRequirement,
    DeckConfigProto, FieldConfig, LEECH_ACTION_SUSPEND, LEECH_ACTION_TAG_ONLY, NotetypeConfig,
    OriginalStockKind, TemplateConfig, deck_kind, decode_deck_config, decode_deck_kind,
    decode_field_config, decode_notetype_config, decode_template_config, encode_field_config,
    encode_notetype_config, encode_template_config, template_config_from_spec,
};
use crate::schema11::{DECK_NAME_SEPARATOR, human_deck_name, native_deck_name};
use crate::sidecar::{RWKV_STATE_BYTES_MAX, RwkvStateRecord, SidecarStore};
use crate::template::renders_with_fields;

mod browser;
mod card_ops;
mod card_states;
mod conflict_resolution;
mod decks;
mod empty_cards;
mod field_types;
mod history_retention;
mod links;
mod media_index;
mod noop_writes;
mod notetype_ops;
mod schema_ops;
mod search_index;
mod step_counts;
mod tag_ops;
mod upstream;

pub use browser::{
    BrowsePage, BrowserSortField, CardBrowserRow, CardInfoRecord, DueKind, NoteBrowserRow,
    SearchMode, SortOrder,
};
pub use card_ops::FindReplaceReport;
pub use card_states::CardFlag;
pub use conflict_resolution::conflict_restorable;
pub use decks::RemoveDecksReport;
pub use empty_cards::EmptyCardsRemoval;
pub use history_retention::HistoryRetention;
pub use notetype_ops::{ChangeNotetypeReport, NotetypeChangeMap};
pub use tag_ops::TagUsage;

/// Upstream's per-template card requirements (`Notetype.Config.reqs`), which older
/// clients use to decide which cards a note generates: upstream's
/// `renders_with_fields_for_reqs` over single fields (Any), then over all fields minus
/// one (All). Templates that do not parse get no requirement.
pub fn card_requirements(fields: &[String], templates: &[TemplateSpec]) -> Vec<CardRequirement> {
    let renders = |qfmt: &str, filled: &BTreeSet<usize>| -> Option<bool> {
        let nonempty: BTreeSet<&str> = filled
            .iter()
            .filter_map(|ord| fields.get(*ord).map(String::as_str))
            .collect();
        renders_with_fields(qfmt, &nonempty, false).ok()
    };
    templates
        .iter()
        .enumerate()
        .map(|(card_ord, template)| {
            let card_ord = card_ord as u32;
            let none = CardRequirement {
                card_ord,
                kind: CARD_REQUIREMENT_NONE,
                field_ords: Vec::new(),
            };
            let all: BTreeSet<usize> = (0..fields.len()).collect();
            let Some(renders_all) = renders(&template.qfmt, &all) else {
                return none;
            };
            let any: Vec<u32> = (0..fields.len())
                .filter(|ord| renders(&template.qfmt, &BTreeSet::from([*ord])) == Some(true))
                .map(|ord| ord as u32)
                .collect();
            if !any.is_empty() {
                return CardRequirement {
                    card_ord,
                    kind: CARD_REQUIREMENT_ANY,
                    field_ords: any,
                };
            }
            // Fields the question cannot render without.
            let required: Vec<u32> = (0..fields.len())
                .filter(|ord| {
                    let mut without = all.clone();
                    without.remove(ord);
                    renders(&template.qfmt, &without) != Some(true)
                })
                .map(|ord| ord as u32)
                .collect();
            if !required.is_empty() && renders_all {
                CardRequirement {
                    card_ord,
                    kind: CARD_REQUIREMENT_ALL,
                    field_ords: required,
                }
            } else {
                none
            }
        })
        .collect()
}

/// Reads `notes.sfld`. Upstream declares it `integer` so numeric sort fields sort
/// numerically, which means SQLite stores them as INTEGER or REAL, not TEXT.
pub fn read_sort_field(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<String> {
    use rusqlite::types::ValueRef;
    Ok(match row.get_ref(idx)? {
        ValueRef::Integer(n) => n.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) | ValueRef::Blob(t) => String::from_utf8_lossy(t).into_owned(),
        ValueRef::Null => String::new(),
    })
}

/// Anki's standard unit separator (`\x1f`) joining note fields in `notes.flds`.
pub const ANKI_FIELD_SEPARATOR: char = '\x1f';

/// Maximum number of fields per Anki note type (caller/sanity bound).
pub const NOTETYPE_FIELDS_MAX: usize = 128;

/// Maximum number of card templates per Anki note type.
pub const NOTETYPE_TEMPLATES_MAX: usize = 64;

/// Minimum ease permille value permitted on Anki review cards (130%).
pub const CARD_FACTOR_MIN: i64 = 1300;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckRecord {
    pub id: i64,
    /// `::`-separated, as users see it; storage uses the native `\x1f` form.
    pub name: String,
    pub mtime_secs: i64,
    pub usn: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotetypeRecord {
    pub id: i64,
    pub name: String,
    pub fields: Vec<String>,
    /// Anki's stable per-field id (`FieldConfig.id`), parallel to `fields`; `None` for
    /// fields written by clients that predate field ids. Survives renames and reorders.
    pub field_ids: Vec<Option<i64>>,
    pub templates: Vec<TemplateSpec>,
}

/// See [`Collection::change_token`]. Equal tokens mean no row changed in between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeToken {
    total_changes: u64,
    modified: i64,
    reviews: i64,
    newest_review: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateSpec {
    pub name: String,
    pub qfmt: String,
    pub afmt: String,
}

#[derive(Debug, Clone)]
pub struct NewNote<'a> {
    pub deck_id: i64,
    pub notetype_id: i64,
    pub fields: &'a [String],
    pub tags: &'a [String],
    pub allow_duplicate: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DuplicateScope {
    Collection {
        check_all_models: bool,
    },
    Deck {
        deck_name: Option<String>,
        check_children: bool,
        check_all_models: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteRecord {
    pub id: i64,
    pub guid: String,
    pub notetype_id: i64,
    pub mod_secs: i64,
    pub usn: i64,
    pub tags: Vec<String>,
    pub fields: Vec<String>,
    pub sort_field: String,
    pub checksum: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardRecord {
    pub id: i64,
    pub note_id: i64,
    pub deck_id: i64,
    pub ord: i64,
    pub mod_secs: i64,
    pub usn: i64,
    pub card_type: i64,
    pub queue: i64,
    pub due: i64,
    pub ivl: i64,
    pub factor: i64,
    pub reps: i64,
    pub lapses: i64,
    pub left: i64,
    pub odue: i64,
    pub odid: i64,
    pub flags: i64,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewLogRecord {
    pub id: i64,
    pub card_id: i64,
    pub usn: i64,
    pub ease: i64,
    pub ivl: i64,
    pub last_ivl: i64,
    pub factor: i64,
    pub time_ms: i64,
    pub rev_type: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteNotesReport {
    pub deleted_notes: usize,
    pub deleted_cards: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewCommit {
    pub card_id: i64,
    pub now_epoch_ms: i64,
    pub ease: i64,
    /// Kind of the state the card was answered in (`revlog.type`).
    pub kind: ReviewKind,
    /// Raw answer time; capped to the home deck's `cap_answer_time_to_secs` on commit.
    pub time_ms: i64,
    /// Interval of the state the answer moves the card to (`revlog.ivl`).
    pub revlog_ivl: RevlogInterval,
    /// Interval of the state the card was answered in (`revlog.lastIvl`).
    pub revlog_last_ivl: RevlogInterval,
    pub next_card_type: i64,
    pub next_queue: i64,
    pub next_due: i64,
    pub next_ivl: i64,
    pub next_factor: i64,
    pub next_reps: i64,
    pub next_lapses: i64,
    pub next_left: i64,
}

/// Action taken when a review card hits its deck preset's leech threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeechAction {
    /// Tag the note `leech` and suspend the card (`queue = -1`).
    Suspend,
    /// Tag the note `leech` and keep the card in the queue.
    TagOnly,
}

impl LeechAction {
    pub fn from_proto(raw: i32) -> MataResult<Self> {
        match raw {
            LEECH_ACTION_SUSPEND => Ok(Self::Suspend),
            LEECH_ACTION_TAG_ONLY => Ok(Self::TagOnly),
            other => Err(MataError::InvalidInput(format!(
                "invalid deck config leech_action {other} (expected {LEECH_ACTION_SUSPEND} or {LEECH_ACTION_TAG_ONLY})"
            ))),
        }
    }
}

/// Upstream Anki triggers a leech at `threshold` lapses and again every `max(1, threshold / 2)`
/// lapses thereafter; `threshold == 0` disables leech detection.
pub fn is_leech_lapse(lapses: i64, threshold: u32) -> bool {
    if threshold == 0 {
        return false;
    }
    let threshold = i64::from(threshold);
    if lapses < threshold {
        return false;
    }
    let half = (threshold / 2).max(1);
    (lapses - threshold) % half == 0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewCommitOutcome {
    pub revlog: ReviewLogRecord,
    pub leech: Option<LeechAction>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoResult {
    pub restored_card: CardRecord,
    pub removed_revlog_id: i64,
    pub restored_rwkv_state: Option<RwkvStateRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
struct UndoNoteTags {
    note_id: i64,
    tags: String,
    mod_secs: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct UndoSnapshot {
    card: CardRecord,
    rwkv_target: Option<(i64, i64)>,
    previous_rwkv_state: Option<RwkvStateRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_note_tags: Option<UndoNoteTags>,
}

pub fn validate_card_state(card: &CardRecord) -> MataResult<()> {
    if !(0..=3).contains(&card.card_type) {
        return Err(MataError::InvalidInput(format!(
            "invalid card type {} (expected 0..=3)",
            card.card_type
        )));
    }
    if !(-3..=4).contains(&card.queue) {
        return Err(MataError::InvalidInput(format!(
            "invalid card queue {} (expected -3..=4)",
            card.queue
        )));
    }
    if card.factor != 0 && card.factor < CARD_FACTOR_MIN {
        return Err(MataError::InvalidInput(format!(
            "invalid card factor {} (expected 0 or >= {CARD_FACTOR_MIN})",
            card.factor
        )));
    }
    if card.reps < 0 || card.lapses < 0 || card.left < 0 || card.flags < 0 || card.odid < 0 {
        return Err(MataError::InvalidInput(
            "card counters (reps/lapses/left/flags/odid) must be non-negative".to_string(),
        ));
    }
    Ok(())
}

pub struct Collection {
    anki_conn: Connection,
    sidecar: SidecarStore,
    id_gen: MonotonicIdGenerator,
    current_deck_id: i64,
}

impl Collection {
    pub fn open_in_memory(clock: &dyn Clock) -> MataResult<Self> {
        let anki_conn = open_anki_in_memory()?;
        init_schema_v18(&anki_conn, clock.now_epoch_secs(), clock.now_epoch_ms())?;
        format::attach(&anki_conn, MataDbLocation::Memory)?;
        format::convert(&anki_conn)?;
        let sidecar = SidecarStore::open_in_memory()?;
        let mut col = Self {
            anki_conn,
            sidecar,
            id_gen: MonotonicIdGenerator::default(),
            current_deck_id: 1,
        };
        col.refresh_id_floor()?;
        Ok(col)
    }

    /// Opens (creating when absent) the collection at `anki_db_path`, its Mata layer at
    /// [`format::mata_db_path`] and device-local state at `sidecar_db_path`.
    pub fn open_files(
        anki_db_path: &Path,
        sidecar_db_path: &Path,
        clock: &dyn Clock,
    ) -> MataResult<Self> {
        let anki_conn = open_anki_file(anki_db_path)?;
        init_schema_v18(&anki_conn, clock.now_epoch_secs(), clock.now_epoch_ms())?;
        let mata_db = format::mata_db_path(anki_db_path);
        format::attach(&anki_conn, MataDbLocation::File(&mata_db))?;
        // Every adopt step is incremental, so a collection last written by Anki (or by an
        // older Mata) is brought up to date on open.
        format::convert(&anki_conn)?;
        let sidecar = SidecarStore::open_file(sidecar_db_path)?;
        let mut col = Self {
            anki_conn,
            sidecar,
            id_gen: MonotonicIdGenerator::default(),
            current_deck_id: 1,
        };
        col.refresh_id_floor()?;
        Ok(col)
    }

    /// A cheap fingerprint that changes whenever the collection's rows may have changed,
    /// for caches derived from it (the RWKV state cache, a session's ranked queue).
    ///
    /// `total_changes` counts every row this connection has written — the collection is
    /// owned by a single connection, so that covers every edit, answer, undo and sync
    /// write — and `col.mod` plus the review log's size and newest id also catch a
    /// collection replaced wholesale (full download) behind a fresh counter.
    pub fn change_token(&self) -> MataResult<ChangeToken> {
        let (modified, reviews, newest_review) = self.anki_conn.query_row(
            "SELECT (SELECT mod FROM col WHERE id = 1),
                    (SELECT COUNT(*) FROM revlog),
                    (SELECT COALESCE(MAX(id), 0) FROM revlog)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        Ok(ChangeToken {
            total_changes: self.anki_conn.total_changes(),
            modified,
            reviews,
            newest_review,
        })
    }

    pub fn sidecar(&self) -> &SidecarStore {
        &self.sidecar
    }

    /// Exposes the underlying Anki SQLite connection strictly for low-level
    /// integrity checks and simulator fault injection.
    pub fn anki_connection(&self) -> &Connection {
        &self.anki_conn
    }

    pub(crate) fn anki_connection_mut(&mut self) -> &mut Connection {
        &mut self.anki_conn
    }

    pub(crate) fn refresh_id_floor(&mut self) -> MataResult<()> {
        let max_id: i64 = self.anki_conn.query_row(
            "SELECT COALESCE(MAX(m), 0) FROM (
                SELECT COALESCE(MAX(id), 0) AS m FROM decks
                UNION ALL
                SELECT COALESCE(MAX(id), 0) AS m FROM notetypes
                UNION ALL
                SELECT COALESCE(MAX(id), 0) AS m FROM notes
                UNION ALL
                SELECT COALESCE(MAX(id), 0) AS m FROM cards
                UNION ALL
                SELECT COALESCE(MAX(id), 0) AS m FROM revlog
            )",
            [],
            |row| row.get(0),
        )?;
        self.id_gen.ensure_floor(max_id);
        Ok(())
    }

    pub fn current_deck_id(&self) -> i64 {
        self.current_deck_id
    }

    pub fn set_current_deck(&mut self, deck_id: i64) -> MataResult<()> {
        if self.get_deck(deck_id)?.is_none() {
            return Err(MataError::NotFound(format!("deck {deck_id}")));
        }
        self.current_deck_id = deck_id;
        Ok(())
    }

    pub fn sanity_check(&self) -> MataResult<()> {
        sanity_check_conn(&self.anki_conn)
    }

    /// Upstream `get_or_create_normal_deck`: the name is normalized (empty components
    /// become `blank`), existing parents lend their stored case, missing ones are created.
    pub fn create_deck(&mut self, name: &str, clock: &dyn Clock) -> MataResult<DeckRecord> {
        let native = native_deck_name(name);
        let mut current: Option<String> = None;
        let mut last_deck: Option<DeckRecord> = None;
        for segment in native.split(DECK_NAME_SEPARATOR) {
            let path = match &current {
                Some(parent) => format!("{parent}{DECK_NAME_SEPARATOR}{segment}"),
                None => segment.to_string(),
            };
            if let Some(existing) = self.get_deck_by_native_name(&path)? {
                current = Some(native_deck_name(&existing.name));
                last_deck = Some(existing);
                continue;
            }
            last_deck = Some(decks::insert_normal_deck(
                &self.anki_conn,
                &mut self.id_gen,
                &path,
                clock,
            )?);
            current = Some(path);
        }
        Ok(last_deck.unwrap_or_else(|| unreachable!("split always yields a component")))
    }

    pub fn get_deck(&self, deck_id: i64) -> MataResult<Option<DeckRecord>> {
        self.anki_conn
            .query_row(
                "SELECT id, name, mtime_secs, usn FROM decks WHERE id = ?1",
                [deck_id],
                |row| {
                    Ok(DeckRecord {
                        id: row.get(0)?,
                        name: human_deck_name(&row.get::<_, String>(1)?),
                        mtime_secs: row.get(2)?,
                        usn: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(MataError::Storage)
    }

    /// Looks a deck up by its `::`-separated name, normalized as upstream's `get_deck_id`
    /// does. `decks.name` is declared `COLLATE unicase`, so the comparison is Unicode
    /// case-insensitive, as in Anki.
    pub fn get_deck_by_name(&self, name: &str) -> MataResult<Option<DeckRecord>> {
        self.get_deck_by_native_name(&native_deck_name(name))
    }

    fn get_deck_by_native_name(&self, native: &str) -> MataResult<Option<DeckRecord>> {
        self.anki_conn
            .query_row(
                "SELECT id, name, mtime_secs, usn FROM decks WHERE name = ?1 LIMIT 1",
                [native],
                |row| {
                    Ok(DeckRecord {
                        id: row.get(0)?,
                        name: human_deck_name(&row.get::<_, String>(1)?),
                        mtime_secs: row.get(2)?,
                        usn: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(MataError::Storage)
    }

    pub fn list_decks(&self) -> MataResult<Vec<DeckRecord>> {
        let mut stmt = self
            .anki_conn
            .prepare("SELECT id, name, mtime_secs, usn FROM decks ORDER BY name ASC, id ASC")?;
        let rows = stmt.query_map([], |row| {
            Ok(DeckRecord {
                id: row.get(0)?,
                name: human_deck_name(&row.get::<_, String>(1)?),
                mtime_secs: row.get(2)?,
                usn: row.get(3)?,
            })
        })?;

        let mut decks = Vec::new();
        for row in rows {
            decks.push(row?);
        }
        Ok(decks)
    }

    /// Adds Anki's stock notetypes, mirroring what Anki creates for a brand-new collection.
    ///
    /// Callers invoke this only when they create a collection: AnkiConnect clients
    /// (Yomitan, Hoshi Reader) and official Anki clients assume `Basic` and `Cloze`
    /// exist, but re-adding them to an existing collection would duplicate user data.
    pub fn add_stock_notetypes(&mut self, clock: &dyn Clock) -> MataResult<Vec<NotetypeRecord>> {
        const BASIC_ANSWER: &str = "{{FrontSide}}\n\n<hr id=answer>\n\n{{Back}}";
        const REVERSE_ANSWER: &str = "{{FrontSide}}\n\n<hr id=answer>\n\n{{Front}}";
        let tpl = |name: &str, qfmt: &str, afmt: &str| TemplateSpec {
            name: name.to_string(),
            qfmt: qfmt.to_string(),
            afmt: afmt.to_string(),
        };
        let front_back = ["Front".to_string(), "Back".to_string()];
        let stock: [(&str, Vec<String>, Vec<TemplateSpec>, OriginalStockKind); 6] = [
            (
                "Basic",
                front_back.to_vec(),
                vec![tpl("Card 1", "{{Front}}", BASIC_ANSWER)],
                OriginalStockKind::Basic,
            ),
            (
                "Basic (and reversed card)",
                front_back.to_vec(),
                vec![
                    tpl("Card 1", "{{Front}}", BASIC_ANSWER),
                    tpl("Card 2", "{{Back}}", REVERSE_ANSWER),
                ],
                OriginalStockKind::BasicAndReversed,
            ),
            (
                "Basic (optional reversed card)",
                vec![
                    "Front".to_string(),
                    "Back".to_string(),
                    "Add Reverse".to_string(),
                ],
                vec![
                    tpl("Card 1", "{{Front}}", BASIC_ANSWER),
                    tpl(
                        "Card 2",
                        "{{#Add Reverse}}{{Back}}{{/Add Reverse}}",
                        REVERSE_ANSWER,
                    ),
                ],
                OriginalStockKind::BasicOptionalReversed,
            ),
            (
                "Basic (type in the answer)",
                front_back.to_vec(),
                vec![tpl(
                    "Card 1",
                    "{{Front}}\n\n{{type:Back}}",
                    "{{Front}}\n\n<hr id=answer>\n\n{{type:Back}}",
                )],
                OriginalStockKind::BasicTyping,
            ),
            (
                "Cloze",
                vec!["Text".to_string(), "Back Extra".to_string()],
                vec![tpl(
                    "Cloze",
                    "{{cloze:Text}}",
                    "{{cloze:Text}}<br>\n{{Back Extra}}",
                )],
                OriginalStockKind::Cloze,
            ),
            (
                "Image Occlusion",
                ["Occlusion", "Image", "Header", "Back Extra", "Comments"]
                    .map(str::to_string)
                    .to_vec(),
                vec![tpl(
                    "Image Occlusion",
                    include_str!("stock/image_occlusion_front.html"),
                    include_str!("stock/image_occlusion_back.html"),
                )],
                OriginalStockKind::ImageOcclusion,
            ),
        ];

        let mut created = Vec::with_capacity(stock.len());
        for (name, fields, templates, kind) in &stock {
            // Upstream creates these with the collection, before its first sync: usn 0.
            let record = self.insert_notetype(name, fields, templates, *kind, 0, clock)?;
            if *kind == OriginalStockKind::ImageOcclusion {
                // Upstream `image_occlusion_notetype`: its own CSS replaces the cloze CSS,
                // and every field but Comments is tagged and protected.
                self.rewrite_notetype_config(record.id, |cfg| {
                    cfg.css = include_str!("stock/image_occlusion.css").to_string();
                })?;
                for ord in 0..5u32 {
                    self.rewrite_field_config(record.id, ord, |field| {
                        field.tag = Some(ord);
                        field.prevent_deletion = ord != 4;
                    })?;
                }
            }
            if *kind == OriginalStockKind::Cloze {
                // Upstream tags the cloze fields (`ClozeField::Text` = 0, `BackExtra` = 1)
                // so they can be recognised after renames, and protects Text.
                for (ord, prevent_deletion) in [(0u32, true), (1u32, false)] {
                    self.rewrite_field_config(record.id, ord, |field| {
                        field.tag = Some(ord);
                        field.prevent_deletion = prevent_deletion;
                    })?;
                }
            }
            created.push(record);
        }
        // A new upstream collection's current notetype is the first stock one (Basic).
        if let Some(basic) = created.first() {
            set_config_json(&self.anki_conn, "curModel", &basic.id.to_string(), clock)?;
        }
        Ok(created)
    }

    fn rewrite_notetype_config(
        &mut self,
        notetype_id: i64,
        edit: impl FnOnce(&mut NotetypeConfig),
    ) -> MataResult<()> {
        let blob: Vec<u8> = self.anki_conn.query_row(
            "SELECT config FROM notetypes WHERE id = ?1",
            [notetype_id],
            |r| r.get(0),
        )?;
        let mut cfg = decode_notetype_config(&blob)?;
        edit(&mut cfg);
        self.anki_conn.execute(
            "UPDATE notetypes SET config = ?1 WHERE id = ?2",
            (encode_notetype_config(&cfg), notetype_id),
        )?;
        Ok(())
    }

    fn rewrite_field_config(
        &mut self,
        notetype_id: i64,
        ord: u32,
        edit: impl FnOnce(&mut FieldConfig),
    ) -> MataResult<()> {
        let blob: Vec<u8> = self.anki_conn.query_row(
            "SELECT config FROM fields WHERE ntid = ?1 AND ord = ?2",
            (notetype_id, ord),
            |r| r.get(0),
        )?;
        let mut cfg = decode_field_config(&blob)?;
        edit(&mut cfg);
        self.anki_conn.execute(
            "UPDATE fields SET config = ?1 WHERE ntid = ?2 AND ord = ?3",
            (encode_field_config(&cfg), notetype_id, ord),
        )?;
        Ok(())
    }

    pub fn create_notetype(
        &mut self,
        name: &str,
        fields: &[String],
        templates: &[TemplateSpec],
        clock: &dyn Clock,
    ) -> MataResult<NotetypeRecord> {
        // Upstream builds new notetypes from stock Basic (pylib `models.new`, which
        // AnkiConnect's `createModel` and the desktop "Add note type" use), so that is
        // their recorded origin.
        self.create_notetype_with_stock_kind(
            name,
            fields,
            templates,
            OriginalStockKind::Basic,
            clock,
        )
    }

    /// `create_notetype` recording a specific stock origin (`original_stock_kind`).
    pub fn create_notetype_with_stock_kind(
        &mut self,
        name: &str,
        fields: &[String],
        templates: &[TemplateSpec],
        stock_kind: OriginalStockKind,
        clock: &dyn Clock,
    ) -> MataResult<NotetypeRecord> {
        let record = self.insert_notetype(name, fields, templates, stock_kind, -1, clock)?;
        // Upstream `add_notetype_inner` makes a new notetype the current one.
        set_config_json(&self.anki_conn, "curModel", &record.id.to_string(), clock)?;
        Ok(record)
    }

    fn insert_notetype(
        &mut self,
        name: &str,
        fields: &[String],
        templates: &[TemplateSpec],
        stock_kind: OriginalStockKind,
        usn: i64,
        clock: &dyn Clock,
    ) -> MataResult<NotetypeRecord> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(MataError::InvalidInput(
                "notetype name cannot be empty".to_string(),
            ));
        }
        if fields.is_empty() {
            return Err(MataError::InvalidInput(
                "notetype must declare at least one field".to_string(),
            ));
        }
        if fields.len() > NOTETYPE_FIELDS_MAX {
            return Err(MataError::BoundExceeded {
                name: "notetype_fields",
                limit: NOTETYPE_FIELDS_MAX,
            });
        }
        if templates.is_empty() {
            return Err(MataError::InvalidInput(
                "notetype must declare at least one template".to_string(),
            ));
        }
        if templates.len() > NOTETYPE_TEMPLATES_MAX {
            return Err(MataError::BoundExceeded {
                name: "notetype_templates",
                limit: NOTETYPE_TEMPLATES_MAX,
            });
        }

        ensure_template_fronts_unique(trimmed, templates)?;

        let is_cloze = templates
            .iter()
            .any(|t| t.qfmt.contains("{{cloze:") || t.afmt.contains("{{cloze:"));

        let id = self.id_gen.next_id(clock);
        let mtime_secs = clock.now_epoch_secs();
        let mut cfg = if is_cloze {
            NotetypeConfig::cloze_preset()
        } else {
            NotetypeConfig::default_preset()
        };
        cfg.original_stock_kind = stock_kind as i32;
        let field_names: Vec<String> = fields.iter().map(|f| f.trim().to_string()).collect();
        cfg.reqs = card_requirements(&field_names, templates);
        let nt_config = encode_notetype_config(&cfg);

        let tx = self.anki_conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO notetypes (id, name, mtime_secs, usn, config)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            (id, trimmed, mtime_secs, usn, nt_config),
        )?;

        let mut clean_fields = Vec::with_capacity(fields.len());
        let mut field_ids = Vec::with_capacity(fields.len());
        for (ord, field_name) in fields.iter().enumerate() {
            let field_name = field_name.trim();
            if field_name.is_empty() {
                return Err(MataError::InvalidInput(
                    "notetype field name cannot be empty".to_string(),
                ));
            }
            clean_fields.push(field_name.to_string());
            let config = FieldConfig {
                id: Some(stable_schema_id(id, SchemaIdKind::Field, ord)),
                ..FieldConfig::default_preset()
            };
            field_ids.push(config.id);
            tx.execute(
                "INSERT INTO fields (ntid, ord, name, config) VALUES (?1, ?2, ?3, ?4)",
                (id, ord as i64, field_name, encode_field_config(&config)),
            )?;
        }

        for (ord, tpl) in templates.iter().enumerate() {
            let config = encode_template_config(&TemplateConfig {
                id: Some(stable_schema_id(id, SchemaIdKind::Template, ord)),
                ..template_config_from_spec(tpl)
            });
            // Upstream `CardTemplate::new`: templates of a new notetype carry mtime 0 and
            // usn 0; the notetype row's usn is what sync and schema changes track.
            tx.execute(
                "INSERT INTO templates (ntid, ord, name, mtime_secs, usn, config)
                 VALUES (?1, ?2, ?3, 0, 0, ?4)",
                (id, ord as i64, &tpl.name, config),
            )?;
        }

        tx.commit()?;

        Ok(NotetypeRecord {
            id,
            name: trimmed.to_string(),
            fields: clean_fields,
            field_ids,
            templates: templates.to_vec(),
        })
    }

    /// Whether `notetype_id` shows its own HTML instead of Mata's native view; kept in the
    /// sidecar. The notetype must exist now; marks of notetypes later removed by sync stay
    /// behind unused, since ids are never reused.
    pub fn set_notetype_html(&self, notetype_id: i64, html: bool) -> MataResult<()> {
        if self.get_notetype(notetype_id)?.is_none() {
            return Err(MataError::NotFound(format!("notetype {notetype_id}")));
        }
        self.sidecar.set_notetype_html(notetype_id, html)
    }

    /// Pauses or resumes a deck in Mata's collection-wide daily study; kept in the sidecar.
    /// The deck must exist now; marks of decks later removed stay behind unused, since
    /// ids are never reused.
    pub fn set_deck_paused(&self, deck_id: i64, paused: bool) -> MataResult<()> {
        if self.get_deck(deck_id)?.is_none() {
            return Err(MataError::NotFound(format!("deck {deck_id}")));
        }
        self.sidecar.set_deck_paused(deck_id, paused)
    }

    pub fn get_notetype(&self, notetype_id: i64) -> MataResult<Option<NotetypeRecord>> {
        let row: Option<(i64, String)> = self
            .anki_conn
            .query_row(
                "SELECT id, name FROM notetypes WHERE id = ?1",
                [notetype_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((id, name)) = row else {
            return Ok(None);
        };
        Ok(Some(self.load_notetype_details(id, name)?))
    }

    pub fn get_notetype_by_name(&self, name: &str) -> MataResult<Option<NotetypeRecord>> {
        let trimmed = name.trim();
        let row: Option<(i64, String)> = self
            .anki_conn
            .query_row(
                "SELECT id, name FROM notetypes WHERE LOWER(name) = LOWER(?1) LIMIT 1",
                [trimmed],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((id, actual_name)) = row else {
            return Ok(None);
        };
        Ok(Some(self.load_notetype_details(id, actual_name)?))
    }

    pub fn list_notetypes(&self) -> MataResult<Vec<NotetypeRecord>> {
        let mut stmt = self
            .anki_conn
            .prepare("SELECT id, name FROM notetypes ORDER BY name ASC, id ASC")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut list = Vec::new();
        for row in rows {
            let (id, name) = row?;
            list.push(self.load_notetype_details(id, name)?);
        }
        Ok(list)
    }

    fn load_notetype_details(&self, id: i64, name: String) -> MataResult<NotetypeRecord> {
        let mut field_stmt = self
            .anki_conn
            .prepare("SELECT name, config FROM fields WHERE ntid = ?1 ORDER BY ord ASC")?;
        let field_rows = field_stmt.query_map([id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        let mut fields = Vec::new();
        let mut field_ids = Vec::new();
        for row in field_rows {
            let (field_name, blob) = row?;
            field_ids.push(decode_field_config(&blob)?.id);
            fields.push(field_name);
        }

        let mut tpl_stmt = self
            .anki_conn
            .prepare("SELECT name, config FROM templates WHERE ntid = ?1 ORDER BY ord ASC")?;
        let tpl_rows = tpl_stmt.query_map([id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        let mut templates = Vec::new();
        for row in tpl_rows {
            let (tpl_name, blob) = row?;
            let (_, spec) = decode_template_config(&tpl_name, &blob)?;
            templates.push(spec);
        }

        Ok(NotetypeRecord {
            id,
            name,
            fields,
            field_ids,
            templates,
        })
    }

    fn validate_new_note_inputs(&self, input: &NewNote<'_>) -> MataResult<NoteKeys> {
        let deck_exists: i64 = self.anki_conn.query_row(
            "SELECT COUNT(*) FROM decks WHERE id = ?1",
            [input.deck_id],
            |row| row.get(0),
        )?;
        if deck_exists == 0 {
            return Err(MataError::NotFound(format!("deck {}", input.deck_id)));
        }

        let expected_field_count: i64 = self.anki_conn.query_row(
            "SELECT COUNT(*) FROM fields WHERE ntid = ?1",
            [input.notetype_id],
            |row| row.get(0),
        )?;
        if expected_field_count == 0 {
            return Err(MataError::NotFound(format!(
                "notetype {}",
                input.notetype_id
            )));
        }
        if input.fields.len() != expected_field_count as usize {
            return Err(MataError::InvalidInput(format!(
                "expected {expected_field_count} fields for notetype {}, got {}",
                input.notetype_id,
                input.fields.len()
            )));
        }
        for field in input.fields {
            if field.contains(ANKI_FIELD_SEPARATOR) {
                return Err(MataError::InvalidInput(
                    "field value cannot contain ASCII unit separator (0x1f)".to_string(),
                ));
            }
        }

        let template_count: i64 = self.anki_conn.query_row(
            "SELECT COUNT(*) FROM templates WHERE ntid = ?1",
            [input.notetype_id],
            |row| row.get(0),
        )?;
        assert!(
            template_count > 0,
            "notetype {} must have at least one template",
            input.notetype_id
        );

        derive_note_keys(&self.anki_conn, input.notetype_id, input.fields)
    }

    /// Upstream's duplicate test: a note with the same notetype (unless
    /// `check_all_models`) whose stripped *first* field equals ours. `csum` narrows the
    /// candidates; `sfld` cannot be used because it follows the sort field, which may
    /// not be the first field.
    fn has_duplicate_for_scope(
        &self,
        input: &NewNote<'_>,
        first_field: &str,
        checksum: i64,
        scope: &DuplicateScope,
    ) -> MataResult<bool> {
        use rusqlite::types::Value;

        let (check_all_models, deck_filter) = match scope {
            DuplicateScope::Collection { check_all_models } => (*check_all_models, None),
            DuplicateScope::Deck {
                deck_name,
                check_children,
                check_all_models,
            } => {
                let target_deck_name = native_deck_name(&match deck_name {
                    Some(name) => name.trim().to_string(),
                    None => {
                        self.get_deck(input.deck_id)?
                            .ok_or_else(|| MataError::NotFound(format!("deck {}", input.deck_id)))?
                            .name
                    }
                });
                (*check_all_models, Some((target_deck_name, *check_children)))
            }
        };

        let mut sql = String::from("SELECT DISTINCT n.flds FROM notes n");
        let mut params: Vec<Value> = vec![Value::Integer(checksum)];
        let mut conditions = vec!["n.csum = ?1".to_string()];
        if !check_all_models {
            params.push(Value::Integer(input.notetype_id));
            // Unary `+` keeps `idx_notes_mid` out of the plan: without statistics SQLite
            // prefers it to `ix_notes_csum` and scans every note of the notetype.
            conditions.push(format!("+n.mid = ?{}", params.len()));
        }
        if let Some((deck, check_children)) = deck_filter {
            sql.push_str(" JOIN cards c ON c.nid = n.id JOIN decks d ON d.id = c.did");
            params.push(Value::Text(deck.clone()));
            let deck_param = params.len();
            if check_children {
                params.push(Value::Text(format!("{deck}{DECK_NAME_SEPARATOR}")));
                let prefix_param = params.len();
                conditions.push(format!(
                    "(LOWER(d.name) = LOWER(?{deck_param}) OR \
                     SUBSTR(LOWER(d.name), 1, LENGTH(?{prefix_param})) = LOWER(?{prefix_param}))"
                ));
            } else {
                conditions.push(format!("LOWER(d.name) = LOWER(?{deck_param})"));
            }
        }
        sql.push_str(" WHERE ");
        sql.push_str(&conditions.join(" AND "));

        let mut stmt = self.anki_conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(params))?;
        while let Some(row) = rows.next()? {
            let flds: String = row.get(0)?;
            let candidate = flds.split(ANKI_FIELD_SEPARATOR).next().unwrap_or("");
            if strip_html_for_checksum(candidate) == first_field {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn can_add_note(
        &self,
        note: &NewNote<'_>,
        allow_duplicate: bool,
        scope: DuplicateScope,
    ) -> MataResult<Result<(), String>> {
        let keys = self.validate_new_note_inputs(note)?;
        if keys.first_field.trim().is_empty() {
            return Ok(Err("cannot create note because it is empty".to_string()));
        }
        if !allow_duplicate
            && self.has_duplicate_for_scope(note, &keys.first_field, keys.checksum, &scope)?
        {
            return Ok(Err(
                "cannot create note because it is a duplicate".to_string()
            ));
        }
        Ok(Ok(()))
    }

    pub fn add_note(
        &mut self,
        input: &NewNote<'_>,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> MataResult<(NoteRecord, Vec<CardRecord>)> {
        self.add_note_with_scope(
            input,
            DuplicateScope::Collection {
                check_all_models: false,
            },
            clock,
            rng,
        )
    }

    pub fn add_note_with_scope(
        &mut self,
        input: &NewNote<'_>,
        scope: DuplicateScope,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> MataResult<(NoteRecord, Vec<CardRecord>)> {
        let keys = self.validate_new_note_inputs(input)?;

        if !input.allow_duplicate
            && self.has_duplicate_for_scope(input, &keys.first_field, keys.checksum, &scope)?
        {
            return Err(MataError::DuplicateNote {
                deck_id: input.deck_id,
                checksum: keys.checksum,
            });
        }

        let note_id = self.id_gen.next_id(clock);
        let guid = generate_guid(rng);
        let mod_secs = clock.now_epoch_secs();
        let usn = -1i64;
        let joined_fields = input.fields.join(&ANKI_FIELD_SEPARATOR.to_string());
        let tx = self.anki_conn.unchecked_transaction()?;
        let parsed_tags = crate::tags::canonify_tags(&tx, input.tags, usn)?;
        let formatted_tags = format_anki_tags(&parsed_tags);
        tx.execute(
            "INSERT INTO notes (id, guid, mid, mod, usn, tags, flds, sfld, csum, flags, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, '')",
            (
                note_id,
                &guid,
                input.notetype_id,
                mod_secs,
                usn,
                &formatted_tags,
                &joined_fields,
                &keys.sort_field,
                keys.checksum,
            ),
        )?;

        let generated = generate_cards(
            &tx,
            &mut self.id_gen,
            clock,
            &CardGenRequest {
                note_id,
                notetype_id: input.notetype_id,
                fields: input.fields,
                has_tags: !parsed_tags.is_empty(),
                target_deck_id: Some(input.deck_id),
                mod_secs,
            },
        )?;
        // Upstream `add_note_inner` remembers these for the next add (Anki's Add
        // dialog and AnkiConnect's defaults read them).
        set_config_json(
            &tx,
            &format!("_nt_{}_lastDeck", input.notetype_id),
            &input.deck_id.to_string(),
            clock,
        )?;
        set_config_json(
            &tx,
            &format!("_deck_{}_lastNotetype", input.deck_id),
            &input.notetype_id.to_string(),
            clock,
        )?;
        set_config_json(&tx, "curModel", &input.notetype_id.to_string(), clock)?;
        tx.commit()?;
        assert!(
            !generated.is_empty(),
            "a new note always gets at least one card"
        );
        let cards = generated
            .into_iter()
            .map(|card| new_card_record(note_id, mod_secs, card))
            .collect();

        let note = NoteRecord {
            id: note_id,
            guid,
            notetype_id: input.notetype_id,
            mod_secs,
            usn,
            tags: parsed_tags,
            fields: input.fields.to_vec(),
            sort_field: keys.sort_field,
            checksum: keys.checksum,
        };
        Ok((note, cards))
    }

    pub fn get_note(&self, note_id: i64) -> MataResult<Option<NoteRecord>> {
        let mut stmt = self.anki_conn.prepare(
            "SELECT id, guid, mid, mod, usn, tags, flds, sfld, csum FROM notes WHERE id = ?1",
        )?;
        let mut rows = stmt.query([note_id])?;
        match rows.next()? {
            Some(row) => {
                let raw_tags: String = row.get(5)?;
                let raw_flds: String = row.get(6)?;
                Ok(Some(NoteRecord {
                    id: row.get(0)?,
                    guid: row.get(1)?,
                    notetype_id: row.get(2)?,
                    mod_secs: row.get(3)?,
                    usn: row.get(4)?,
                    tags: parse_anki_tags(&raw_tags),
                    fields: raw_flds
                        .split(ANKI_FIELD_SEPARATOR)
                        .map(str::to_string)
                        .collect(),
                    sort_field: read_sort_field(row, 7)?,
                    checksum: row.get(8)?,
                }))
            }
            None => Ok(None),
        }
    }

    pub fn update_note_fields(
        &mut self,
        note_id: i64,
        fields: &[String],
        clock: &dyn Clock,
    ) -> MataResult<NoteRecord> {
        let existing = self
            .get_note(note_id)?
            .ok_or_else(|| MataError::NotFound(format!("note {note_id}")))?;
        let expected_field_count: i64 = self.anki_conn.query_row(
            "SELECT COUNT(*) FROM fields WHERE ntid = ?1",
            [existing.notetype_id],
            |row| row.get(0),
        )?;
        if fields.len() != expected_field_count as usize {
            return Err(MataError::InvalidInput(format!(
                "expected {expected_field_count} fields for notetype {}, got {}",
                existing.notetype_id,
                fields.len()
            )));
        }
        for field in fields {
            if field.contains(ANKI_FIELD_SEPARATOR) {
                return Err(MataError::InvalidInput(
                    "field value cannot contain ASCII unit separator (0x1f)".to_string(),
                ));
            }
        }
        // Upstream `note_differs_from_db`: an unchanged note is not written, so its
        // usn stays and the next sync does not carry it again.
        if existing.fields == fields {
            return Ok(existing);
        }

        let joined_fields = fields.join(&ANKI_FIELD_SEPARATOR.to_string());
        let keys = derive_note_keys(&self.anki_conn, existing.notetype_id, fields)?;
        let mod_secs = clock.now_epoch_secs();
        let mod_ms = clock.now_epoch_ms();

        let tx = self.anki_conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE notes SET flds = ?1, sfld = ?2, csum = ?3, mod = ?4, usn = -1 WHERE id = ?5",
            (
                &joined_fields,
                &keys.sort_field,
                keys.checksum,
                mod_secs,
                note_id,
            ),
        )?;
        // Upstream regenerates cards on every edit: newly non-empty templates or new
        // cloze numbers get cards; existing cards are never removed.
        generate_cards(
            &tx,
            &mut self.id_gen,
            clock,
            &CardGenRequest {
                note_id,
                notetype_id: existing.notetype_id,
                fields,
                has_tags: !existing.tags.is_empty(),
                target_deck_id: None,
                mod_secs,
            },
        )?;
        tx.execute("UPDATE col SET mod = ?1 WHERE id = 1", [mod_ms])?;
        tx.commit()?;

        Ok(NoteRecord {
            id: existing.id,
            guid: existing.guid,
            notetype_id: existing.notetype_id,
            mod_secs,
            usn: -1,
            tags: existing.tags,
            fields: fields.to_vec(),
            sort_field: keys.sort_field,
            checksum: keys.checksum,
        })
    }

    pub fn delete_notes(
        &mut self,
        note_ids: &[i64],
        clock: &dyn Clock,
    ) -> MataResult<DeleteNotesReport> {
        let mod_ms = clock.now_epoch_ms();
        let tx = self.anki_conn.unchecked_transaction()?;
        let mut deleted_notes = 0usize;
        let mut deleted_cards = 0usize;
        let mut deleted_card_ids = Vec::new();

        for &note_id in note_ids {
            let exists: Option<i64> = tx
                .query_row("SELECT 1 FROM notes WHERE id = ?1", [note_id], |r| r.get(0))
                .optional()?;
            if exists.is_none() {
                continue;
            }

            let card_ids: Vec<i64> = {
                let mut stmt = tx.prepare("SELECT id FROM cards WHERE nid = ?1 ORDER BY id ASC")?;
                let rows = stmt.query_map([note_id], |r| r.get::<_, i64>(0))?;
                let mut ids = Vec::new();
                for r in rows {
                    ids.push(r?);
                }
                ids
            };

            for card_id in &card_ids {
                tx.execute(
                    "INSERT OR REPLACE INTO graves (oid, type, usn) VALUES (?1, 0, -1)",
                    [card_id],
                )?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO graves (oid, type, usn) VALUES (?1, 1, -1)",
                [note_id],
            )?;

            deleted_cards += tx.execute("DELETE FROM cards WHERE nid = ?1", [note_id])?;
            deleted_notes += tx.execute("DELETE FROM notes WHERE id = ?1", [note_id])?;
            deleted_card_ids.extend_from_slice(&card_ids);
        }

        if deleted_notes > 0 {
            tx.execute("UPDATE col SET mod = ?1 WHERE id = 1", [mod_ms])?;
        }
        tx.commit()?;

        self.sidecar
            .delete_undo_checkpoints_for_cards(&deleted_card_ids)?;

        Ok(DeleteNotesReport {
            deleted_notes,
            deleted_cards,
        })
    }

    pub fn add_tags(
        &mut self,
        note_ids: &[i64],
        tags: &[String],
        clock: &dyn Clock,
    ) -> MataResult<()> {
        let mod_secs = clock.now_epoch_secs();
        let mod_ms = clock.now_epoch_ms();
        let tx = self.anki_conn.unchecked_transaction()?;
        let registered = crate::tags::register_all(&tx, tags, -1)?;
        let mut modified = false;
        for &note_id in note_ids {
            let existing: Option<String> = tx
                .query_row("SELECT tags FROM notes WHERE id = ?1", [note_id], |r| {
                    r.get(0)
                })
                .optional()?;
            let Some(raw_tags) = existing else {
                continue;
            };
            let Some(merged) = crate::tags::add_missing(&raw_tags, &registered) else {
                continue;
            };
            tx.execute(
                "UPDATE notes SET tags = ?1, mod = ?2, usn = -1 WHERE id = ?3",
                (&format_anki_tags(&merged), mod_secs, note_id),
            )?;
            modified = true;
        }
        if modified {
            tx.execute("UPDATE col SET mod = ?1 WHERE id = 1", [mod_ms])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Like upstream, removes tags from notes only: the `tags` table keeps them until
    /// "clear unused tags".
    pub fn remove_tags(
        &mut self,
        note_ids: &[i64],
        tags: &[String],
        clock: &dyn Clock,
    ) -> MataResult<()> {
        let mod_secs = clock.now_epoch_secs();
        let mod_ms = clock.now_epoch_ms();
        let tx = self.anki_conn.unchecked_transaction()?;
        let mut modified = false;
        for &note_id in note_ids {
            let existing: Option<String> = tx
                .query_row("SELECT tags FROM notes WHERE id = ?1", [note_id], |r| {
                    r.get(0)
                })
                .optional()?;
            let Some(raw_tags) = existing else {
                continue;
            };
            let Some(remaining) = crate::tags::remove_matching(&raw_tags, tags) else {
                continue;
            };
            tx.execute(
                "UPDATE notes SET tags = ?1, mod = ?2, usn = -1 WHERE id = ?3",
                (&format_anki_tags(&remaining), mod_secs, note_id),
            )?;
            modified = true;
        }
        if modified {
            tx.execute("UPDATE col SET mod = ?1 WHERE id = 1", [mod_ms])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_tags(&self) -> MataResult<Vec<String>> {
        let mut set = BTreeSet::new();
        {
            let mut stmt = self.anki_conn.prepare("SELECT tag FROM tags")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for row in rows {
                let tag = row?;
                if !tag.is_empty() {
                    set.insert(tag);
                }
            }
        }
        {
            let mut stmt = self.anki_conn.prepare("SELECT tags FROM notes")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for row in rows {
                for token in parse_anki_tags(&row?) {
                    set.insert(token);
                }
            }
        }
        Ok(set.into_iter().collect())
    }

    pub fn get_card(&self, card_id: i64) -> MataResult<Option<CardRecord>> {
        let mut stmt = self.anki_conn.prepare(
            "SELECT id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data
             FROM cards WHERE id = ?1",
        )?;
        let mut rows = stmt.query([card_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(card_from_row(row)?)),
            None => Ok(None),
        }
    }

    pub fn list_cards_for_note(&self, note_id: i64) -> MataResult<Vec<CardRecord>> {
        let mut stmt = self.anki_conn.prepare(
            "SELECT id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data
             FROM cards WHERE nid = ?1 ORDER BY ord ASC, id ASC",
        )?;
        let rows = stmt.query_map([note_id], card_from_row)?;
        let mut cards = Vec::new();
        for row in rows {
            cards.push(row?);
        }
        Ok(cards)
    }

    /// Options that govern answering `card`: its home deck's (a card in a filtered deck
    /// keeps its home deck's options). Like upstream, a deck whose options row is gone
    /// falls back to the default preset.
    fn home_deck_config(&self, card: &CardRecord) -> MataResult<DeckConfigProto> {
        let home_deck = if card.odid != 0 {
            card.odid
        } else {
            card.deck_id
        };
        let kind: Option<Vec<u8>> = self
            .anki_conn
            .query_row("SELECT kind FROM decks WHERE id = ?1", [home_deck], |r| {
                r.get(0)
            })
            .optional()?;
        let config_id = match kind {
            Some(blob) => match decode_deck_kind(&blob)?.kind {
                Some(deck_kind::Kind::Normal(normal)) => Some(normal.config_id),
                _ => None,
            },
            None => None,
        };
        let blob: Option<Vec<u8>> = match config_id {
            Some(id) => self
                .anki_conn
                .query_row("SELECT config FROM deck_config WHERE id = ?1", [id], |r| {
                    r.get(0)
                })
                .optional()?,
            None => None,
        };
        match blob {
            Some(blob) => decode_deck_config(&blob),
            None => Ok(DeckConfigProto::default_preset()),
        }
    }

    /// Interval of the state `card` is in now, as upstream records it in `revlog.lastIvl`
    /// before day conversion: new cards `Seconds(0)`, (re)learning cards the delay of
    /// their current step, review cards their interval in days. Callers apply
    /// [`RevlogInterval::maybe_as_days`] with their day boundary, as upstream does.
    pub fn answered_state_interval(&self, card: &CardRecord) -> MataResult<RevlogInterval> {
        Ok(match card.card_type {
            0 => RevlogInterval::Seconds(0),
            1 => {
                let cfg = self.home_deck_config(card)?;
                RevlogInterval::Seconds(current_step_delay_secs(&cfg.learn_steps, card.left))
            }
            3 => {
                let cfg = self.home_deck_config(card)?;
                RevlogInterval::Seconds(current_step_delay_secs(&cfg.relearn_steps, card.left))
            }
            _ => RevlogInterval::Days(u32::try_from(card.ivl.max(0)).unwrap_or(u32::MAX)),
        })
    }

    pub fn commit_review(
        &mut self,
        review: ReviewCommit,
        rwkv_state: Option<&RwkvStateRecord>,
    ) -> MataResult<ReviewLogRecord> {
        Ok(self.commit_review_outcome(review, rwkv_state)?.revlog)
    }

    pub fn commit_review_outcome(
        &mut self,
        review: ReviewCommit,
        rwkv_state: Option<&RwkvStateRecord>,
    ) -> MataResult<ReviewCommitOutcome> {
        if !(1..=4).contains(&review.ease) {
            return Err(MataError::InvalidInput(format!(
                "invalid review ease {} (expected 1..=4)",
                review.ease
            )));
        }
        if review.time_ms < 0 || review.now_epoch_ms < 0 {
            return Err(MataError::InvalidInput(
                "review time_ms and now_epoch_ms must be non-negative".to_string(),
            ));
        }
        if let Some(state) = rwkv_state {
            if state.state_blob.len() > RWKV_STATE_BYTES_MAX {
                return Err(MataError::BoundExceeded {
                    name: "rwkv_state_bytes",
                    limit: RWKV_STATE_BYTES_MAX,
                });
            }
            if state.last_revlog_id < 0 {
                return Err(MataError::InvalidInput(
                    "rwkv_state.last_revlog_id must be non-negative".to_string(),
                ));
            }
        }

        let prev_card = self
            .get_card(review.card_id)?
            .ok_or_else(|| MataError::NotFound(format!("card {}", review.card_id)))?;
        let deck_cfg = self.home_deck_config(&prev_card)?;
        let leech = if review.next_lapses > prev_card.lapses
            && is_leech_lapse(review.next_lapses, deck_cfg.leech_threshold)
        {
            Some(LeechAction::from_proto(deck_cfg.leech_action)?)
        } else {
            None
        };

        let mod_secs = review.now_epoch_ms / 1_000;
        let next_queue = if leech == Some(LeechAction::Suspend) {
            -1
        } else {
            review.next_queue
        };
        let next_card = CardRecord {
            id: prev_card.id,
            note_id: prev_card.note_id,
            deck_id: prev_card.deck_id,
            ord: prev_card.ord,
            mod_secs,
            usn: -1,
            card_type: review.next_card_type,
            queue: next_queue,
            due: review.next_due,
            ivl: review.next_ivl,
            factor: review.next_factor,
            reps: review.next_reps,
            lapses: review.next_lapses,
            left: review.next_left,
            odue: prev_card.odue,
            odid: prev_card.odid,
            flags: prev_card.flags,
            data: prev_card.data.clone(),
        };
        validate_card_state(&next_card)?;

        let (rwkv_target, previous_rwkv_state) = match rwkv_state {
            Some(state) => (
                Some((state.scope_kind, state.scope_id)),
                self.sidecar
                    .get_rwkv_state(state.scope_kind, state.scope_id)?,
            ),
            None => (None, None),
        };

        let max_revlog_id: i64 =
            self.anki_conn
                .query_row("SELECT COALESCE(MAX(id), 0) FROM revlog", [], |r| r.get(0))?;
        self.id_gen.ensure_floor(max_revlog_id);
        let revlog_clock = DeterministicClock::new(review.now_epoch_ms);
        let revlog_id = self.id_gen.next_id(&revlog_clock);

        let time_cap_ms = i64::from(deck_cfg.cap_answer_time_to_secs) * 1_000;
        let revlog = ReviewLogRecord {
            id: revlog_id,
            card_id: review.card_id,
            usn: -1,
            ease: review.ease,
            ivl: review.revlog_ivl.revlog_value(),
            last_ivl: review.revlog_last_ivl.revlog_value(),
            factor: review.next_factor,
            time_ms: review.time_ms.min(time_cap_ms),
            rev_type: review.kind.revlog_type(),
        };

        let tx = self.anki_conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE cards
             SET mod = ?1, usn = -1, type = ?2, queue = ?3, due = ?4,
                 ivl = ?5, factor = ?6, reps = ?7, lapses = ?8, left = ?9
             WHERE id = ?10",
            (
                next_card.mod_secs,
                next_card.card_type,
                next_card.queue,
                next_card.due,
                next_card.ivl,
                next_card.factor,
                next_card.reps,
                next_card.lapses,
                next_card.left,
                next_card.id,
            ),
        )?;
        tx.execute(
            "INSERT INTO revlog (id, cid, usn, ease, ivl, lastIvl, factor, time, type)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            (
                revlog.id,
                revlog.card_id,
                revlog.usn,
                revlog.ease,
                revlog.ivl,
                revlog.last_ivl,
                revlog.factor,
                revlog.time_ms,
                revlog.rev_type,
            ),
        )?;
        let mut previous_note_tags = None;
        if leech.is_some() {
            let registered = crate::tags::register_all(&tx, &["leech".to_string()], -1)?;
            let existing: Option<(String, i64)> = tx
                .query_row(
                    "SELECT tags, mod FROM notes WHERE id = ?1",
                    [prev_card.note_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((raw_tags, prev_mod_secs)) = existing
                && let Some(merged) = crate::tags::add_missing(&raw_tags, &registered)
            {
                tx.execute(
                    "UPDATE notes SET tags = ?1, mod = ?2, usn = -1 WHERE id = ?3",
                    (&format_anki_tags(&merged), mod_secs, prev_card.note_id),
                )?;
                previous_note_tags = Some(UndoNoteTags {
                    note_id: prev_card.note_id,
                    tags: raw_tags,
                    mod_secs: prev_mod_secs,
                });
            }
        }
        tx.execute(
            "UPDATE col SET mod = ?1 WHERE id = 1",
            [review.now_epoch_ms],
        )?;

        let snapshot = UndoSnapshot {
            card: prev_card,
            rwkv_target,
            previous_rwkv_state: previous_rwkv_state.clone(),
            previous_note_tags,
        };
        let snapshot_json = serde_json::to_string(&snapshot)?;

        let checkpoint_id = self.sidecar.apply_review_checkpoint(
            revlog_id,
            review.card_id,
            &snapshot_json,
            rwkv_state,
        )?;

        if let Err(err) = tx.commit() {
            let _rollback = self.sidecar.restore_rwkv_checkpoint(
                checkpoint_id,
                rwkv_target,
                previous_rwkv_state.as_ref(),
            );
            return Err(MataError::Storage(err));
        }

        Ok(ReviewCommitOutcome { revlog, leech })
    }

    pub fn undo_last_review(&mut self) -> MataResult<UndoResult> {
        let Some(checkpoint) = self.sidecar.peek_undo_checkpoint()? else {
            return Err(MataError::NotFound(
                "no undo checkpoint available".to_string(),
            ));
        };

        let snapshot: UndoSnapshot = serde_json::from_str(&checkpoint.snapshot_json)?;
        let revlog_usn: Option<i64> = self
            .anki_conn
            .query_row(
                "SELECT usn FROM revlog WHERE id = ?1",
                [checkpoint.revlog_id],
                |r| r.get(0),
            )
            .optional()?;
        match revlog_usn {
            None => {
                return Err(MataError::NotFound(format!(
                    "revlog {} not found for undo",
                    checkpoint.revlog_id
                )));
            }
            Some(usn) if usn != -1 => {
                return Err(MataError::InvalidInput(format!(
                    "cannot undo synced revlog {} (usn={usn})",
                    checkpoint.revlog_id
                )));
            }
            Some(_) => {}
        }

        if self.get_card(checkpoint.card_id)?.is_none() {
            return Err(MataError::NotFound(format!(
                "card {} not found for undo",
                checkpoint.card_id
            )));
        }

        let mut restored_card = snapshot.card.clone();
        restored_card.usn = -1;

        let tx = self.anki_conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE cards
             SET nid = ?1, did = ?2, ord = ?3, mod = ?4, usn = -1,
                 type = ?5, queue = ?6, due = ?7, ivl = ?8, factor = ?9,
                 reps = ?10, lapses = ?11, left = ?12, odue = ?13, odid = ?14,
                 flags = ?15, data = ?16
             WHERE id = ?17",
            rusqlite::params![
                restored_card.note_id,
                restored_card.deck_id,
                restored_card.ord,
                restored_card.mod_secs,
                restored_card.card_type,
                restored_card.queue,
                restored_card.due,
                restored_card.ivl,
                restored_card.factor,
                restored_card.reps,
                restored_card.lapses,
                restored_card.left,
                restored_card.odue,
                restored_card.odid,
                restored_card.flags,
                &restored_card.data,
                restored_card.id,
            ],
        )?;
        let removed = tx.execute("DELETE FROM revlog WHERE id = ?1", [checkpoint.revlog_id])?;
        assert_eq!(
            removed, 1,
            "expected exactly one revlog row deleted on undo"
        );
        if let Some(prev_note) = &snapshot.previous_note_tags {
            tx.execute(
                "UPDATE notes SET tags = ?1, mod = ?2, usn = -1 WHERE id = ?3",
                (&prev_note.tags, prev_note.mod_secs, prev_note.note_id),
            )?;
        }
        tx.commit()?;

        self.sidecar.restore_rwkv_checkpoint(
            checkpoint.checkpoint_id,
            snapshot.rwkv_target,
            snapshot.previous_rwkv_state.as_ref(),
        )?;

        Ok(UndoResult {
            restored_card,
            removed_revlog_id: checkpoint.revlog_id,
            restored_rwkv_state: snapshot.previous_rwkv_state,
        })
    }

    pub fn clear_undo_checkpoints(&mut self) -> MataResult<usize> {
        self.sidecar.clear_undo_checkpoints()
    }

    /// Earlier versions of a note, oldest first (see [`crate::format::history`]).
    pub fn note_history(&self, note_id: i64) -> MataResult<Vec<NoteRevision>> {
        history::note_revisions(&self.anki_conn, note_id)
    }

    /// Notes that were deleted, with their last content, most recently deleted first.
    pub fn deleted_notes(&self) -> MataResult<Vec<NoteRevision>> {
        history::deleted_notes(&self.anki_conn)
    }

    /// Puts an earlier version's fields and tags back as a new edit of the note, so the
    /// version being replaced is itself kept in history and the change syncs as usual.
    pub fn restore_note_revision(
        &mut self,
        revision_id: i64,
        clock: &dyn Clock,
    ) -> MataResult<NoteRecord> {
        let revision = history::note_revision(&self.anki_conn, revision_id)?
            .ok_or_else(|| MataError::NotFound(format!("note revision {revision_id}")))?;
        let current = self
            .get_note(revision.note_id)?
            .ok_or_else(|| MataError::NotFound(format!("note {}", revision.note_id)))?;
        if current.notetype_id != revision.notetype_id {
            return Err(MataError::InvalidInput(format!(
                "revision {revision_id} is of notetype {}, the note is now {}",
                revision.notetype_id, current.notetype_id
            )));
        }
        let expected_fields = self
            .get_notetype(current.notetype_id)?
            .map_or(0, |nt| nt.fields.len());
        if revision.fields.len() != expected_fields {
            return Err(MataError::InvalidInput(format!(
                "revision {revision_id} has {} fields, notetype {} now has {expected_fields}",
                revision.fields.len(),
                current.notetype_id
            )));
        }
        self.replace_note_content(current, &revision.fields, &revision.tags, clock)
    }

    /// Writes a note's fields and tags as one edit, so the version it replaces is recorded
    /// once in history. `fields` must already match the notetype.
    pub(crate) fn replace_note_content(
        &mut self,
        current: NoteRecord,
        fields: &[String],
        tags: &[String],
        clock: &dyn Clock,
    ) -> MataResult<NoteRecord> {
        // Writing the content the note already has would only mark it for sync.
        if current.fields == fields && current.tags == tags {
            return Ok(current);
        }
        let keys = derive_note_keys(&self.anki_conn, current.notetype_id, fields)?;
        let mod_secs = clock.now_epoch_secs();
        let tx = self.anki_conn.unchecked_transaction()?;
        let tags = crate::tags::canonify_tags(&tx, tags, -1)?;
        tx.execute(
            "UPDATE notes SET flds = ?1, sfld = ?2, csum = ?3, tags = ?4, mod = ?5, usn = -1
             WHERE id = ?6",
            (
                fields.join(&ANKI_FIELD_SEPARATOR.to_string()),
                &keys.sort_field,
                keys.checksum,
                format_anki_tags(&tags),
                mod_secs,
                current.id,
            ),
        )?;
        generate_cards(
            &tx,
            &mut self.id_gen,
            clock,
            &CardGenRequest {
                note_id: current.id,
                notetype_id: current.notetype_id,
                fields,
                has_tags: !tags.is_empty(),
                target_deck_id: None,
                mod_secs,
            },
        )?;
        tx.execute(
            "UPDATE col SET mod = ?1 WHERE id = 1",
            [clock.now_epoch_ms()],
        )?;
        tx.commit()?;
        self.get_note(current.id)?
            .ok_or_else(|| MataError::NotFound(format!("note {}", current.id)))
    }

    /// Re-adds a deleted note's last content as a new note in `deck_id`. It gets new ids
    /// and new cards: the old ids are in Anki's graves, which every client applies.
    pub fn undelete_note(
        &mut self,
        revision_id: i64,
        deck_id: i64,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> MataResult<(NoteRecord, Vec<CardRecord>)> {
        let revision = history::note_revision(&self.anki_conn, revision_id)?
            .ok_or_else(|| MataError::NotFound(format!("note revision {revision_id}")))?;
        if !revision.deleted {
            return Err(MataError::InvalidInput(format!(
                "revision {revision_id} is not a deleted note"
            )));
        }
        if self.get_note(revision.note_id)?.is_some() {
            return Err(MataError::InvalidInput(format!(
                "note {} exists again",
                revision.note_id
            )));
        }
        self.add_note_with_scope(
            &NewNote {
                deck_id,
                notetype_id: revision.notetype_id,
                fields: &revision.fields,
                tags: &revision.tags,
                allow_duplicate: true,
            },
            DuplicateScope::Collection {
                check_all_models: false,
            },
            clock,
            rng,
        )
    }

    /// What syncs merged with a collision, newest first; see [`crate::format::conflicts`].
    pub fn sync_conflicts(&self) -> MataResult<Vec<crate::format::conflicts::SyncConflict>> {
        crate::format::conflicts::list(&self.anki_conn)
    }

    pub fn dismiss_sync_conflict(&self, conflict_id: i64) -> MataResult<()> {
        crate::format::conflicts::dismiss(&self.anki_conn, conflict_id)
    }

    /// Forgets history older than `before_mod_secs`; see [`history::prune_note_revisions`].
    pub fn prune_note_history(&self, before_mod_secs: i64) -> MataResult<usize> {
        history::prune_note_revisions(&self.anki_conn, before_mod_secs)
    }

    pub fn find_notes(&self, query: &str, clock: &dyn Clock) -> MataResult<Vec<i64>> {
        crate::search::find_notes(self, query, clock)
    }

    pub fn find_cards(&self, query: &str, clock: &dyn Clock) -> MataResult<Vec<i64>> {
        crate::search::find_cards(self, query, clock)
    }
}

pub(crate) fn card_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CardRecord> {
    Ok(CardRecord {
        id: row.get(0)?,
        note_id: row.get(1)?,
        deck_id: row.get(2)?,
        ord: row.get(3)?,
        mod_secs: row.get(4)?,
        usn: row.get(5)?,
        card_type: row.get(6)?,
        queue: row.get(7)?,
        due: row.get(8)?,
        ivl: row.get(9)?,
        factor: row.get(10)?,
        reps: row.get(11)?,
        lapses: row.get(12)?,
        left: row.get(13)?,
        odue: row.get(14)?,
        odid: row.get(15)?,
        flags: row.get(16)?,
        data: row.get(17)?,
    })
}

/// Normalises a field for `sfld`, `csum`, duplicate and empty-note checks exactly as
/// upstream Anki does; see [`crate::html_text`] for the rules.
pub fn strip_html_for_checksum(input: &str) -> String {
    crate::html_text::strip_html_preserving_media_filenames(input)
}

/// A note's derived lookup columns, as upstream derives them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteKeys {
    /// Stripped first field: what duplicate checks and "empty note" checks compare.
    pub first_field: String,
    /// `notes.sfld`: the stripped field at the notetype's sort index.
    pub sort_field: String,
    /// `notes.csum`: always the checksum of the *first* field, whatever the sort field.
    pub checksum: i64,
}

/// Derives `sfld`/`csum` for a note of `notetype_id`. Used on add, edit, import and sync
/// apply so every path stores the same bytes upstream would.
pub fn derive_note_keys<S: AsRef<str>>(
    conn: &Connection,
    notetype_id: i64,
    fields: &[S],
) -> MataResult<NoteKeys> {
    let config: Vec<u8> = conn
        .query_row(
            "SELECT config FROM notetypes WHERE id = ?1",
            [notetype_id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| MataError::NotFound(format!("notetype {notetype_id}")))?;
    let sort_idx = decode_notetype_config(&config)?.sort_field_idx as usize;
    let first_raw = fields.first().map_or("", AsRef::as_ref);
    let first_field = strip_html_for_checksum(first_raw);
    let sort_field = if sort_idx == 0 {
        first_field.clone()
    } else {
        // Upstream tolerates an out-of-range sort index by sorting on "".
        strip_html_for_checksum(fields.get(sort_idx).map_or("", AsRef::as_ref))
    };
    Ok(NoteKeys {
        first_field,
        sort_field,
        checksum: compute_field_checksum(first_raw),
    })
}

fn new_card_record(note_id: i64, mod_secs: i64, card: GeneratedCard) -> CardRecord {
    CardRecord {
        id: card.id,
        note_id,
        deck_id: card.deck_id,
        ord: card.ord,
        mod_secs,
        usn: -1,
        card_type: 0,
        queue: 0,
        due: card.due,
        ivl: 0,
        factor: 0,
        reps: 0,
        lapses: 0,
        left: 0,
        odue: 0,
        odid: 0,
        flags: 0,
        data: EMPTY_CARD_DATA.to_string(),
    }
}

/// Upstream writes `data` as serialized `CardData`, which is `{}` when empty.
pub(crate) const EMPTY_CARD_DATA: &str = "{}";

/// Anki SHA-1 sort-field checksum: first 4 bytes of SHA-1(strip_html(sfld))
/// interpreted as a big-endian unsigned 32-bit integer stored in `i64`.
pub fn compute_field_checksum(sort_field: &str) -> i64 {
    let stripped = strip_html_for_checksum(sort_field);
    let digest = Sha1::digest(stripped.as_bytes());
    let prefix = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    i64::from(prefix)
}

fn generate_guid(rng: &mut dyn Rng) -> String {
    const BASE91_CHARS: &[u8] =
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+,-./:;<=>?@[]^_`{|}~";
    let mut out = String::with_capacity(10);
    let mut n = rng.next_u64();
    for _ in 0..10 {
        let idx = (n % BASE91_CHARS.len() as u64) as usize;
        out.push(BASE91_CHARS[idx] as char);
        n /= BASE91_CHARS.len() as u64;
        if n == 0 {
            n = rng.next_u64();
        }
    }
    assert_eq!(out.len(), 10, "anki guid must be 10 characters");
    out
}

#[derive(Clone, Copy)]
pub(crate) enum SchemaIdKind {
    Field = 1,
    Template = 2,
}

/// Upstream gives every field and template a random `id` (rslib `NoteField::new`,
/// `CardTemplate::new`) so they can be matched across renames and package imports.
/// Mata derives it from the notetype id and position instead: equally unique within a
/// collection, and deterministic without an injected `Rng` in the notetype APIs.
pub(crate) fn stable_schema_id(notetype_id: i64, kind: SchemaIdKind, ord: usize) -> i64 {
    // splitmix64: a bijective mix, so distinct inputs never collide.
    let mut z = (notetype_id as u64)
        .wrapping_mul(16)
        .wrapping_add((kind as u64) << 12)
        .wrapping_add(ord as u64)
        .wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (z ^ (z >> 31)) as i64
}

/// Upstream `ensure_template_fronts_unique`: two templates with the same front would
/// produce indistinguishable cards, unless the front names the card (`{{Card}}`).
fn ensure_template_fronts_unique(notetype: &str, templates: &[TemplateSpec]) -> MataResult<()> {
    let names_card = |qfmt: &str| {
        qfmt.split("{{")
            .skip(1)
            .filter_map(|rest| rest.split_once("}}"))
            .any(|(inner, _)| inner.trim() == "Card")
    };
    for (ord, template) in templates.iter().enumerate() {
        if let Some(first) = templates[..ord]
            .iter()
            .position(|t| t.qfmt == template.qfmt)
            && !names_card(&template.qfmt)
        {
            return Err(MataError::InvalidInput(format!(
                "card template {} in notetype '{notetype}' has the same front side as card template {}",
                ord + 1,
                first + 1
            )));
        }
    }
    Ok(())
}

/// Writes a JSON config value as upstream's `set_config` does: untouched when equal,
/// otherwise usn -1 and the current mtime.
fn set_config_json(
    conn: &rusqlite::Connection,
    key: &str,
    json: &str,
    clock: &dyn Clock,
) -> MataResult<()> {
    let current: Option<Vec<u8>> = conn
        .query_row("SELECT val FROM config WHERE KEY = ?1", [key], |r| r.get(0))
        .optional()?;
    if current.as_deref() == Some(json.as_bytes()) {
        return Ok(());
    }
    conn.execute(
        "INSERT OR REPLACE INTO config (KEY, usn, mtime_secs, val) VALUES (?1, -1, ?2, ?3)",
        (key, clock.now_epoch_secs(), json.as_bytes()),
    )?;
    Ok(())
}

pub(crate) fn format_anki_tags(tags: &[String]) -> String {
    let cleaned: Vec<&str> = tags
        .iter()
        .map(|tag| tag.trim())
        .filter(|tag| !tag.is_empty())
        .collect();
    if cleaned.is_empty() {
        String::new()
    } else {
        format!(" {} ", cleaned.join(" "))
    }
}

pub(crate) fn parse_anki_tags(raw: &str) -> Vec<String> {
    raw.split_whitespace().map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::DeterministicRng;
    use crate::schema::verify_schema_v18;

    fn config_text(col: &Collection, key: &str) -> MataResult<Option<String>> {
        Ok(col
            .anki_connection()
            .query_row(
                "SELECT CAST(val AS TEXT) FROM config WHERE KEY = ?1",
                [key],
                |r| r.get(0),
            )
            .optional()?)
    }

    #[test]
    fn deck_names_normalize_and_adopt_parent_case_like_upstream() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut col = Collection::open_in_memory(&clock)?;
        assert_eq!(col.create_deck("x::", &clock)?.name, "x::blank");
        assert_eq!(col.create_deck("A::::B", &clock)?.name, "A::blank::B");
        col.create_deck("Japanese", &clock)?;
        assert_eq!(
            col.create_deck("japanese::vocab", &clock)?.name,
            "Japanese::vocab"
        );
        assert!(
            col.get_deck_by_name("x::")?.is_some(),
            "lookup normalizes too"
        );
        Ok(())
    }

    #[test]
    fn field_ids_survive_reload_and_html_marks_need_a_real_notetype() -> MataResult<()> {
        let (col, _, _, nt) = setup_basic_collection()?;
        assert_eq!(nt.field_ids.len(), nt.fields.len());
        assert!(nt.field_ids.iter().all(Option::is_some));
        let loaded = col
            .get_notetype(nt.id)?
            .ok_or_else(|| MataError::NotFound("nt".into()))?;
        assert_eq!(loaded.field_ids, nt.field_ids);

        col.set_notetype_html(nt.id, true)?;
        assert!(matches!(
            col.set_notetype_html(-nt.id, true),
            Err(MataError::NotFound(_))
        ));
        assert_eq!(col.sidecar().html_notetypes()?, vec![nt.id]);
        col.set_notetype_html(nt.id, false)?;
        assert!(col.sidecar().html_notetypes()?.is_empty());
        verify_schema_v18(col.anki_connection())?;
        Ok(())
    }

    #[test]
    fn notetypes_get_ids_unique_fronts_and_become_current() -> MataResult<()> {
        let (mut col, clock, _, nt) = setup_basic_collection()?;
        let tpl = |q: &str| TemplateSpec {
            name: q.to_string(),
            qfmt: q.to_string(),
            afmt: String::new(),
        };
        let err = col.create_notetype(
            "Dup",
            &["F".to_string()],
            &[tpl("{{F}}"), tpl("{{F}}")],
            &clock,
        );
        assert!(matches!(err, Err(MataError::InvalidInput(_))), "{err:?}");
        let card = |q: &str| TemplateSpec {
            name: q.to_string(),
            ..tpl("{{F}} {{Card}}")
        };
        col.create_notetype("Named", &["F".to_string()], &[card("1"), card("2")], &clock)?;
        assert_eq!(
            config_text(&col, "curModel")?.map(|v| v != nt.id.to_string()),
            Some(true)
        );
        let blob: Vec<u8> = col.anki_connection().query_row(
            "SELECT config FROM fields WHERE ntid = ?1 AND ord = 0",
            [nt.id],
            |r| r.get(0),
        )?;
        assert!(
            decode_field_config(&blob)?.id.is_some(),
            "fields carry an id like upstream"
        );
        Ok(())
    }

    #[test]
    fn stock_notetypes_and_new_notes_match_a_fresh_upstream_collection() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(1);
        let mut col = Collection::open_in_memory(&clock)?;
        let stock = col.add_stock_notetypes(&clock)?;
        let names: Vec<&str> = stock.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names.last(), Some(&"Image Occlusion"));
        assert_eq!(
            config_text(&col, "curModel")?,
            Some(stock[0].id.to_string())
        );
        let usns: i64 = col.anki_connection().query_row(
            "SELECT count(*) FROM notetypes WHERE usn != 0",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(usns, 0, "created with the collection");
        let (_, cards) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: stock[1].id,
                fields: &["a".to_string(), "b".to_string()],
                tags: &[],
                allow_duplicate: true,
            },
            &clock,
            &mut rng,
        )?;
        assert!(cards.iter().all(|c| c.data == "{}"));
        assert_eq!(
            config_text(&col, "curModel")?,
            Some(stock[1].id.to_string())
        );
        assert_eq!(
            config_text(&col, &format!("_nt_{}_lastDeck", stock[1].id))?,
            Some("1".to_string())
        );
        assert_eq!(
            config_text(&col, "_deck_1_lastNotetype")?,
            Some(stock[1].id.to_string())
        );
        Ok(())
    }

    fn setup_basic_collection() -> MataResult<(
        Collection,
        DeterministicClock,
        DeterministicRng,
        NotetypeRecord,
    )> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let rng = DeterministicRng::from_seed(42);
        let mut col = Collection::open_in_memory(&clock)?;
        let nt = col.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{FrontSide}}<hr>{{Back}}".to_string(),
            }],
            &clock,
        )?;
        Ok((col, clock, rng, nt))
    }

    #[test]
    fn default_deck_and_hierarchy_are_idempotent() -> MataResult<()> {
        let (mut col, mut clock, _, _) = setup_basic_collection()?;
        let default_deck = col
            .get_deck(1)?
            .ok_or_else(|| MataError::NotFound("default deck".to_string()))?;
        assert_eq!(default_deck.name, "Default");

        let again = col.create_deck("Default", &clock)?;
        assert_eq!(again.id, 1);

        clock.advance_ms(1000);
        let leaf = col.create_deck("Japanese::Mining::Lapis", &clock)?;
        assert_eq!(leaf.name, "Japanese::Mining::Lapis");
        assert!(col.get_deck_by_name("japanese")?.is_some());
        assert!(col.get_deck_by_name("Japanese::Mining")?.is_some());

        let leaf_again = col.create_deck("japanese::mining::lapis", &clock)?;
        assert_eq!(leaf_again.id, leaf.id);
        Ok(())
    }

    #[test]
    fn sha1_checksum_strips_html_and_decodes_entities() {
        let plain = compute_field_checksum("Hello & World");
        let html = compute_field_checksum("<style>.x{color:red}</style><b>Hello</b> &amp; World");
        assert_eq!(plain, html);
        assert_eq!(
            compute_field_checksum("<b>食べる</b>"),
            compute_field_checksum("食べる")
        );
        // Official SHA-1("食べる") = 8e5332d7... -> 0x8e5332d7 = 2387817175
        let expected = i64::from(u32::from_be_bytes({
            let d = Sha1::digest("食べる".as_bytes());
            [d[0], d[1], d[2], d[3]]
        }));
        assert_eq!(compute_field_checksum("食べる"), expected);
    }

    #[test]
    fn card_state_validation_enforces_anki_bounds() {
        let valid = CardRecord {
            id: 1,
            note_id: 1,
            deck_id: 1,
            ord: 0,
            mod_secs: 0,
            usn: -1,
            card_type: 2,
            queue: 2,
            due: 10,
            ivl: 5,
            factor: 2500,
            reps: 3,
            lapses: 0,
            left: 0,
            odue: 0,
            odid: 0,
            flags: 1,
            data: String::new(),
        };
        assert!(validate_card_state(&valid).is_ok());

        let mut bad_type = valid.clone();
        bad_type.card_type = 4;
        assert!(matches!(
            validate_card_state(&bad_type),
            Err(MataError::InvalidInput(_))
        ));

        let mut bad_queue = valid.clone();
        bad_queue.queue = -4;
        assert!(matches!(
            validate_card_state(&bad_queue),
            Err(MataError::InvalidInput(_))
        ));

        let mut bad_factor = valid.clone();
        bad_factor.factor = 1299;
        assert!(matches!(
            validate_card_state(&bad_factor),
            Err(MataError::InvalidInput(_))
        ));
    }

    #[test]
    fn duplicate_scopes_crud_tags_and_graves() -> MataResult<()> {
        let (mut col, mut clock, mut rng, nt) = setup_basic_collection()?;
        let nt2 = col.create_notetype(
            "Basic2",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        clock.advance_ms(1000);
        let parent = col.create_deck("Parent", &clock)?;
        clock.advance_ms(1000);
        let child = col.create_deck("Parent::Child", &clock)?;

        let fields = vec!["食べる".to_string(), "eat".to_string()];
        let (note1, cards1) = col.add_note(
            &NewNote {
                deck_id: child.id,
                notetype_id: nt.id,
                fields: &fields,
                tags: &["jlpt".to_string()],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;

        // Empty check
        let empty_fields = vec!["  <b></b> ".to_string(), "back".to_string()];
        let empty_res = col.can_add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &empty_fields,
                tags: &[],
                allow_duplicate: false,
            },
            false,
            DuplicateScope::Collection {
                check_all_models: false,
            },
        )?;
        assert_eq!(
            empty_res,
            Err("cannot create note because it is empty".to_string())
        );

        // Same deck (Parent, check_children=false) allows duplicate; check_children=true rejects
        assert_eq!(
            col.can_add_note(
                &NewNote {
                    deck_id: parent.id,
                    notetype_id: nt.id,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: false,
                },
                false,
                DuplicateScope::Deck {
                    deck_name: Some("Parent".to_string()),
                    check_children: false,
                    check_all_models: false,
                },
            )?,
            Ok(())
        );
        assert!(
            col.can_add_note(
                &NewNote {
                    deck_id: parent.id,
                    notetype_id: nt2.id,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: false,
                },
                false,
                DuplicateScope::Deck {
                    deck_name: Some("Parent".to_string()),
                    check_children: true,
                    check_all_models: true,
                },
            )?
            .is_err()
        );

        // Update fields & tags
        clock.advance_ms(1000);
        let updated =
            col.update_note_fields(note1.id, &["飲む".to_string(), "drink".to_string()], &clock)?;
        assert_eq!(updated.sort_field, "飲む");
        col.add_tags(
            &[note1.id],
            &["verb".to_string(), "JLPT".to_string()],
            &clock,
        )?;
        assert_eq!(col.list_tags()?, vec!["jlpt", "verb"]);
        col.remove_tags(&[note1.id], &["jlpt".to_string()], &clock)?;
        let reloaded = col
            .get_note(note1.id)?
            .ok_or_else(|| MataError::NotFound("note".to_string()))?;
        assert_eq!(reloaded.tags, vec!["verb"]);

        // Delete creates graves
        let del = col.delete_notes(&[note1.id], &clock)?;
        assert_eq!(del.deleted_notes, 1);
        assert_eq!(del.deleted_cards, cards1.len());
        assert!(col.get_note(note1.id)?.is_none());
        let grave_count: i64 = col.anki_connection().query_row(
            "SELECT COUNT(*) FROM graves WHERE usn = -1",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(grave_count, 2);
        Ok(())
    }

    #[test]
    fn revlog_rows_use_upstream_interval_and_kind_encoding() -> MataResult<()> {
        let (mut col, mut clock, mut rng, nt) = setup_basic_collection()?;
        let fields = vec!["火".to_string(), "fire".to_string()];
        let (_, cards) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &fields,
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        let card_id = cards[0].id;
        let answer = |col: &mut Collection,
                      clock: &mut DeterministicClock,
                      ease: i64,
                      kind: ReviewKind,
                      time_ms: i64,
                      ivl: RevlogInterval,
                      last: RevlogInterval,
                      (card_type, queue, card_ivl, left): (i64, i64, i64, i64)|
         -> MataResult<(i64, i64, i64, i64, i64)> {
            clock.advance_ms(1_000);
            let rec = col.commit_review(
                ReviewCommit {
                    card_id,
                    now_epoch_ms: clock.now_epoch_ms(),
                    ease,
                    kind,
                    time_ms,
                    revlog_ivl: ivl,
                    revlog_last_ivl: last,
                    next_card_type: card_type,
                    next_queue: queue,
                    next_due: 1,
                    next_ivl: card_ivl,
                    next_factor: 2500,
                    next_reps: 1,
                    next_lapses: 0,
                    next_left: left,
                },
                None,
            )?;
            Ok(col.anki_connection().query_row(
                "SELECT ivl, lastIvl, type, time, ease FROM revlog WHERE id = ?1",
                [rec.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?)
        };

        // New card → first learning step (1 min): ivl -60, lastIvl 0, type learn.
        let row = answer(
            &mut col,
            &mut clock,
            1,
            ReviewKind::Learning,
            4_000,
            RevlogInterval::Seconds(60),
            RevlogInterval::Seconds(0),
            (1, 1, 0, 2),
        )?;
        assert_eq!(row, (-60, 0, 0, 4_000, 1));

        // Learning (1 min) → graduate to 3 days; the answer time is capped at the
        // default preset's 60 s.
        let row = answer(
            &mut col,
            &mut clock,
            3,
            ReviewKind::Learning,
            95_000,
            RevlogInterval::Days(3),
            RevlogInterval::Seconds(60),
            (2, 2, 3, 0),
        )?;
        assert_eq!(row, (3, -60, 0, 60_000, 3));

        // Review lapse → relearning step of 10 minutes.
        let row = answer(
            &mut col,
            &mut clock,
            1,
            ReviewKind::Review,
            2_000,
            RevlogInterval::Seconds(600),
            RevlogInterval::Days(3),
            (3, 1, 1, 1),
        )?;
        assert_eq!(row, (-600, 3, 1, 2_000, 1));

        // Relearning step → back to review at 1 day.
        let row = answer(
            &mut col,
            &mut clock,
            3,
            ReviewKind::Relearning,
            1_500,
            RevlogInterval::Days(1),
            RevlogInterval::Seconds(600),
            (2, 2, 1, 0),
        )?;
        assert_eq!(row, (1, -600, 2, 1_500, 3));
        Ok(())
    }

    #[test]
    fn answer_time_cap_follows_the_home_deck_options() -> MataResult<()> {
        let (mut col, mut clock, mut rng, nt) = setup_basic_collection()?;
        let mut cfg = DeckConfigProto::default_preset();
        cfg.cap_answer_time_to_secs = 15;
        col.anki_connection().execute(
            "UPDATE deck_config SET config = ?1 WHERE id = 1",
            [crate::schema_proto::encode_deck_config(&cfg)],
        )?;
        let fields = vec!["風".to_string(), "wind".to_string()];
        let (_, cards) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &fields,
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        clock.advance_ms(1_000);
        let rec = col.commit_review(
            ReviewCommit {
                card_id: cards[0].id,
                now_epoch_ms: clock.now_epoch_ms(),
                ease: 3,
                kind: ReviewKind::Learning,
                time_ms: 40_000,
                revlog_ivl: RevlogInterval::Days(1),
                revlog_last_ivl: RevlogInterval::Seconds(0),
                next_card_type: 2,
                next_queue: 2,
                next_due: 1,
                next_ivl: 1,
                next_factor: 2500,
                next_reps: 1,
                next_lapses: 0,
                next_left: 0,
            },
            None,
        )?;
        assert_eq!(rec.time_ms, 15_000);
        Ok(())
    }

    #[test]
    fn commit_review_and_lifo_undo_with_rwkv_and_sync_guard() -> MataResult<()> {
        let (mut col, mut clock, mut rng, nt) = setup_basic_collection()?;
        let fields = vec!["水".to_string(), "water".to_string()];
        let (_, cards) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &fields,
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        let card0 = cards[0].clone();

        clock.advance_ms(5_000);
        let rwkv1 = RwkvStateRecord {
            scope_kind: 1,
            scope_id: card0.id,
            model_hash: "m1".to_string(),
            last_revlog_id: 1,
            state_blob: vec![1, 2, 3],
        };
        let rev1 = col.commit_review(
            ReviewCommit {
                card_id: card0.id,
                now_epoch_ms: clock.now_epoch_ms(),
                ease: 3,
                kind: ReviewKind::Learning,
                revlog_ivl: RevlogInterval::Days(1),
                revlog_last_ivl: RevlogInterval::Seconds(0),
                time_ms: 1200,
                next_card_type: 2,
                next_queue: 2,
                next_due: 5,
                next_ivl: 1,
                next_factor: 2500,
                next_reps: 1,
                next_lapses: 0,
                next_left: 0,
            },
            Some(&rwkv1),
        )?;

        clock.advance_ms(5_000);
        let rwkv2 = RwkvStateRecord {
            scope_kind: 1,
            scope_id: card0.id,
            model_hash: "m1".to_string(),
            last_revlog_id: 2,
            state_blob: vec![4, 5, 6],
        };
        let rev2 = col.commit_review(
            ReviewCommit {
                card_id: card0.id,
                now_epoch_ms: clock.now_epoch_ms(),
                ease: 4,
                kind: ReviewKind::Review,
                revlog_ivl: RevlogInterval::Days(4),
                revlog_last_ivl: RevlogInterval::Days(1),
                time_ms: 900,
                next_card_type: 2,
                next_queue: 2,
                next_due: 10,
                next_ivl: 4,
                next_factor: 2650,
                next_reps: 2,
                next_lapses: 0,
                next_left: 0,
            },
            Some(&rwkv2),
        )?;

        let undo2 = col.undo_last_review()?;
        assert_eq!(undo2.removed_revlog_id, rev2.id);
        assert_eq!(undo2.restored_card.ivl, 1);
        assert_eq!(undo2.restored_rwkv_state, Some(rwkv1.clone()));
        assert_eq!(col.sidecar().get_rwkv_state(1, card0.id)?, Some(rwkv1));

        // Simulate synced revlog blocking undo
        col.anki_connection()
            .execute("UPDATE revlog SET usn = 10 WHERE id = ?1", [rev1.id])?;
        assert!(matches!(
            col.undo_last_review(),
            Err(MataError::InvalidInput(_))
        ));
        col.anki_connection()
            .execute("UPDATE revlog SET usn = -1 WHERE id = ?1", [rev1.id])?;

        let undo1 = col.undo_last_review()?;
        assert_eq!(undo1.removed_revlog_id, rev1.id);
        assert_eq!(undo1.restored_card, card0);
        assert_eq!(undo1.restored_rwkv_state, None);
        assert_eq!(col.sidecar().get_rwkv_state(1, card0.id)?, None);
        assert!(matches!(
            col.undo_last_review(),
            Err(MataError::NotFound(_))
        ));
        verify_schema_v18(col.anki_connection())?;
        Ok(())
    }

    #[test]
    fn duplicate_scope_deck_treats_like_wildcards_literally() -> MataResult<()> {
        let (mut col, mut clock, mut rng, nt) = setup_basic_collection()?;
        let nt2 = col.create_notetype(
            "Basic2",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        clock.advance_ms(1_000);
        let deck_underscore = col.create_deck("Deck_1", &clock)?;
        let deck_underscore_child = col.create_deck("Deck_1::Child", &clock)?;
        let deck_x1_sub = col.create_deck("DeckX1::Sub", &clock)?;

        let deck_pct = col.create_deck("100%", &clock)?;
        let deck_pct_child = col.create_deck("100%::Child", &clock)?;
        let deck_pct_other = col.create_deck("100other::Sub", &clock)?;

        let f_underscore = vec!["alpha_word".to_string(), "a".to_string()];
        col.add_note(
            &NewNote {
                deck_id: deck_x1_sub.id,
                notetype_id: nt.id,
                fields: &f_underscore,
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;

        let f_pct = vec!["pct_word".to_string(), "p".to_string()];
        col.add_note(
            &NewNote {
                deck_id: deck_pct_other.id,
                notetype_id: nt.id,
                fields: &f_pct,
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;

        for check_all_models in [false, true] {
            let model_id = if check_all_models { nt2.id } else { nt.id };
            assert_eq!(
                col.can_add_note(
                    &NewNote {
                        deck_id: deck_underscore.id,
                        notetype_id: model_id,
                        fields: &f_underscore,
                        tags: &[],
                        allow_duplicate: false,
                    },
                    false,
                    DuplicateScope::Deck {
                        deck_name: Some("Deck_1".to_string()),
                        check_children: true,
                        check_all_models,
                    },
                )?,
                Ok(())
            );
            assert_eq!(
                col.can_add_note(
                    &NewNote {
                        deck_id: deck_pct.id,
                        notetype_id: model_id,
                        fields: &f_pct,
                        tags: &[],
                        allow_duplicate: false,
                    },
                    false,
                    DuplicateScope::Deck {
                        deck_name: Some("100%".to_string()),
                        check_children: true,
                        check_all_models,
                    },
                )?,
                Ok(())
            );
        }

        // Now add to real children Deck_1::Child and 100%::Child -> must reject parent scopes.
        let f_underscore_child = vec!["real_child_u".to_string(), "a".to_string()];
        col.add_note(
            &NewNote {
                deck_id: deck_underscore_child.id,
                notetype_id: nt.id,
                fields: &f_underscore_child,
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        let f_pct_child = vec!["real_child_p".to_string(), "p".to_string()];
        col.add_note(
            &NewNote {
                deck_id: deck_pct_child.id,
                notetype_id: nt.id,
                fields: &f_pct_child,
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;

        assert!(
            col.can_add_note(
                &NewNote {
                    deck_id: deck_underscore.id,
                    notetype_id: nt2.id,
                    fields: &f_underscore_child,
                    tags: &[],
                    allow_duplicate: false,
                },
                false,
                DuplicateScope::Deck {
                    deck_name: Some("Deck_1".to_string()),
                    check_children: true,
                    check_all_models: true,
                },
            )?
            .is_err()
        );
        assert!(
            col.can_add_note(
                &NewNote {
                    deck_id: deck_pct.id,
                    notetype_id: nt.id,
                    fields: &f_pct_child,
                    tags: &[],
                    allow_duplicate: false,
                },
                false,
                DuplicateScope::Deck {
                    deck_name: Some("100%".to_string()),
                    check_children: true,
                    check_all_models: false,
                },
            )?
            .is_err()
        );

        Ok(())
    }

    #[test]
    fn delete_notes_prunes_undo_checkpoints_without_wedging_stack() -> MataResult<()> {
        let (mut col, mut clock, mut rng, nt) = setup_basic_collection()?;
        let (_, cards1) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["one".to_string(), "1".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        clock.advance_ms(1_000);
        let (note2, cards2) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["two".to_string(), "2".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;

        let c1 = cards1[0].clone();
        let c2 = cards2[0].clone();

        clock.advance_ms(1_000);
        let rev1 = col.commit_review(
            ReviewCommit {
                card_id: c1.id,
                now_epoch_ms: clock.now_epoch_ms(),
                ease: 3,
                kind: ReviewKind::Learning,
                revlog_ivl: RevlogInterval::Days(1),
                revlog_last_ivl: RevlogInterval::Seconds(0),
                time_ms: 500,
                next_card_type: 2,
                next_queue: 2,
                next_due: 5,
                next_ivl: 1,
                next_factor: 2500,
                next_reps: 1,
                next_lapses: 0,
                next_left: 0,
            },
            None,
        )?;

        clock.advance_ms(1_000);
        col.commit_review(
            ReviewCommit {
                card_id: c2.id,
                now_epoch_ms: clock.now_epoch_ms(),
                ease: 3,
                kind: ReviewKind::Learning,
                revlog_ivl: RevlogInterval::Days(2),
                revlog_last_ivl: RevlogInterval::Seconds(0),
                time_ms: 600,
                next_card_type: 2,
                next_queue: 2,
                next_due: 6,
                next_ivl: 2,
                next_factor: 2500,
                next_reps: 1,
                next_lapses: 0,
                next_left: 0,
            },
            None,
        )?;
        assert_eq!(col.sidecar().undo_checkpoint_count()?, 2);

        clock.advance_ms(1_000);
        col.delete_notes(&[note2.id], &clock)?;
        assert_eq!(col.sidecar().undo_checkpoint_count()?, 1);

        let undo = col.undo_last_review()?;
        assert_eq!(undo.removed_revlog_id, rev1.id);
        assert_eq!(undo.restored_card, c1);
        assert_eq!(col.sidecar().undo_checkpoint_count()?, 0);
        Ok(())
    }

    #[test]
    fn strip_html_for_checksum_keeps_sound_tags_like_upstream() -> MataResult<()> {
        // Upstream treats `[sound:...]` as plain text for sfld/csum/dupe/empty checks.
        assert_eq!(
            strip_html_for_checksum("食べる[sound:eat.mp3]"),
            "食べる[sound:eat.mp3]"
        );
        assert_eq!(
            strip_html_for_checksum("<b>alpha</b> &amp; [sound:a.mp3]beta"),
            "alpha & [sound:a.mp3]beta"
        );
        assert_eq!(
            compute_field_checksum("<b>食べる</b>"),
            compute_field_checksum("食べる")
        );
        assert_ne!(
            compute_field_checksum("<b>食べる</b>[sound:eat.mp3]"),
            compute_field_checksum("食べる")
        );
        // Media filenames survive (padded), so image-only fields are not empty.
        assert_eq!(
            strip_html_for_checksum("<img src=\"cat.jpg\">"),
            " cat.jpg "
        );

        let (mut col, clock, mut rng, nt) = setup_basic_collection()?;
        col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["食べる".to_string(), "eat".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        let dup = col.can_add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["<b>食べる</b>".to_string(), "eat2".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            false,
            DuplicateScope::Collection {
                check_all_models: false,
            },
        )?;
        assert!(dup.is_err(), "formatting-only difference is a duplicate");

        let with_sound = col.can_add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["食べる[sound:eat.mp3]".to_string(), "eat3".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            false,
            DuplicateScope::Collection {
                check_all_models: false,
            },
        )?;
        assert_eq!(
            with_sound,
            Ok(()),
            "a sound tag makes the first field differ"
        );

        let sound_only = col.can_add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["[sound:only.mp3]".to_string(), "back".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            false,
            DuplicateScope::Collection {
                check_all_models: false,
            },
        )?;
        assert_eq!(
            sound_only,
            Ok(()),
            "a sound-only first field is not empty upstream"
        );
        Ok(())
    }

    #[test]
    fn remove_tags_and_delete_notes_keep_tags_table_entries_like_upstream() -> MataResult<()> {
        let (mut col, mut clock, mut rng, nt) = setup_basic_collection()?;
        let (n1, _) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["one".to_string(), "1".to_string()],
                tags: &["shared".to_string(), "only_n1".to_string()],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        clock.advance_ms(1_000);
        let (n2, _) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["two".to_string(), "2".to_string()],
                tags: &["shared".to_string(), "only_n2".to_string()],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        let rows = |col: &Collection| -> MataResult<Vec<String>> {
            let mut stmt = col
                .anki_connection()
                .prepare("SELECT tag FROM tags ORDER BY tag")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        };
        clock.advance_ms(1_000);
        col.remove_tags(
            &[n1.id],
            &["ONLY_N1".to_string(), "SHARED".to_string()],
            &clock,
        )?;
        assert_eq!(col.get_note(n1.id)?.map(|n| n.tags), Some(Vec::new()));
        // Upstream's tag list keeps unused tags until "clear unused tags".
        assert_eq!(rows(&col)?, vec!["only_n1", "only_n2", "shared"]);
        clock.advance_ms(1_000);
        col.delete_notes(&[n2.id], &clock)?;
        assert_eq!(rows(&col)?, vec!["only_n1", "only_n2", "shared"]);
        Ok(())
    }

    fn stock(
        col: &mut Collection,
        clock: &DeterministicClock,
        name: &str,
    ) -> MataResult<NotetypeRecord> {
        col.add_stock_notetypes(clock)?
            .into_iter()
            .find(|nt| nt.name == name)
            .ok_or_else(|| MataError::NotFound(name.to_string()))
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    fn card_ords(col: &Collection, note_id: i64) -> MataResult<Vec<(i64, i64, i64)>> {
        let mut stmt = col
            .anki_conn
            .prepare("SELECT ord, did, due FROM cards WHERE nid = ?1 ORDER BY ord")?;
        let rows = stmt
            .query_map([note_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn add(
        col: &mut Collection,
        clock: &DeterministicClock,
        rng: &mut DeterministicRng,
        deck_id: i64,
        notetype_id: i64,
        fields: &[String],
    ) -> MataResult<(NoteRecord, Vec<CardRecord>)> {
        col.add_note(
            &NewNote {
                deck_id,
                notetype_id,
                fields,
                tags: &[],
                allow_duplicate: true,
            },
            clock,
            rng,
        )
    }

    #[test]
    fn cloze_notes_get_one_card_per_cloze_number_and_keep_cards_on_edit() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(7);
        let mut col = Collection::open_in_memory(&clock)?;
        let cloze = stock(&mut col, &clock, "Cloze")?;

        let fields = strings(&["{{c1::犬}} and {{c2,3::猫}}", "{{c1::dup}}"]);
        let (note, cards) = add(&mut col, &clock, &mut rng, 1, cloze.id, &fields)?;
        assert_eq!(
            cards.iter().map(|c| c.ord).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        // Siblings added together share one new-queue position.
        assert!(cards.iter().all(|c| c.due == cards[0].due));

        // Adding c5 creates its card; dropping c2/c3 never deletes cards.
        col.update_note_fields(note.id, &strings(&["{{c1::犬}} {{c5::鳥}}", ""]), &clock)?;
        let after = card_ords(&col, note.id)?;
        assert_eq!(
            after.iter().map(|c| c.0).collect::<Vec<_>>(),
            vec![0, 1, 2, 4]
        );
        assert!(
            after.iter().all(|c| c.2 == cards[0].due),
            "new sibling reuses position"
        );

        // A cloze note without any cloze still gets card 0, as upstream does.
        let (_, lone) = add(
            &mut col,
            &clock,
            &mut rng,
            1,
            cloze.id,
            &strings(&["plain", ""]),
        )?;
        assert_eq!(lone.iter().map(|c| c.ord).collect::<Vec<_>>(), vec![0]);
        Ok(())
    }

    #[test]
    fn standard_notes_skip_empty_fronts_and_gain_cards_on_edit() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(7);
        let mut col = Collection::open_in_memory(&clock)?;
        let stock_types = col.add_stock_notetypes(&clock)?;
        let by_name = |name: &str| {
            stock_types
                .iter()
                .find(|nt| nt.name == name)
                .map(|nt| nt.id)
        };
        let optional_id = by_name("Basic (optional reversed card)")
            .ok_or_else(|| MataError::NotFound("optional".into()))?;
        let basic_id = by_name("Basic").ok_or_else(|| MataError::NotFound("basic".into()))?;
        let deck = col.create_deck("Mining", &clock)?;

        let (note, cards) = add(
            &mut col,
            &clock,
            &mut rng,
            deck.id,
            optional_id,
            &strings(&["食べる", "eat", "<br>"]),
        )?;
        assert_eq!(
            cards.iter().map(|c| (c.ord, c.deck_id)).collect::<Vec<_>>(),
            vec![(0, deck.id)]
        );

        col.update_note_fields(note.id, &strings(&["食べる", "eat", "y"]), &clock)?;
        let after = card_ords(&col, note.id)?;
        assert_eq!(
            after,
            vec![(0, deck.id, cards[0].due), (1, deck.id, cards[0].due)]
        );

        // Clearing the field again keeps the generated card.
        col.update_note_fields(note.id, &strings(&["食べる", "eat", ""]), &clock)?;
        assert_eq!(card_ords(&col, note.id)?.len(), 2);

        // A note whose every front is empty still gets card 0.
        let (_, empty) = add(
            &mut col,
            &clock,
            &mut rng,
            1,
            basic_id,
            &strings(&["", "back"]),
        )?;
        assert_eq!(empty.iter().map(|c| c.ord).collect::<Vec<_>>(), vec![0]);
        Ok(())
    }

    #[test]
    fn new_cards_take_positions_from_next_pos_and_template_deck_overrides() -> MataResult<()> {
        let (mut col, clock, mut rng, nt) = setup_basic_collection()?;
        let (_, first) = add(&mut col, &clock, &mut rng, 1, nt.id, &strings(&["a", "b"]))?;
        let (_, second) = add(&mut col, &clock, &mut rng, 1, nt.id, &strings(&["c", "d"]))?;
        assert_eq!((first[0].due, second[0].due), (1, 2));
        let next: Vec<u8> =
            col.anki_conn
                .query_row("SELECT val FROM config WHERE KEY = 'nextPos'", [], |r| {
                    r.get(0)
                })?;
        assert_eq!(next, b"3");

        let target = col.create_deck("Override", &clock)?;
        let blob: Vec<u8> = col.anki_conn.query_row(
            "SELECT config FROM templates WHERE ntid = ?1 AND ord = 0",
            [nt.id],
            |r| r.get(0),
        )?;
        let (mut cfg, _) = decode_template_config("Card 1", &blob)?;
        cfg.target_deck_id = target.id;
        col.anki_conn.execute(
            "UPDATE templates SET config = ?1 WHERE ntid = ?2 AND ord = 0",
            (crate::schema_proto::encode_template_config(&cfg), nt.id),
        )?;
        let (_, overridden) = add(&mut col, &clock, &mut rng, 1, nt.id, &strings(&["e", "f"]))?;
        assert_eq!(overridden[0].deck_id, target.id);
        Ok(())
    }

    #[test]
    fn sort_field_follows_notetype_index_while_csum_and_dupes_use_first_field() -> MataResult<()> {
        let (mut col, clock, mut rng, nt) = setup_basic_collection()?;
        let blob: Vec<u8> = col.anki_conn.query_row(
            "SELECT config FROM notetypes WHERE id = ?1",
            [nt.id],
            |r| r.get(0),
        )?;
        let mut cfg = decode_notetype_config(&blob)?;
        cfg.sort_field_idx = 1;
        col.anki_conn.execute(
            "UPDATE notetypes SET config = ?1 WHERE id = ?2",
            (encode_notetype_config(&cfg), nt.id),
        )?;

        let (note, _) = add(
            &mut col,
            &clock,
            &mut rng,
            1,
            nt.id,
            &strings(&["<b>犬</b>", "Zed"]),
        )?;
        assert_eq!(note.sort_field, "Zed");
        assert_eq!(note.checksum, compute_field_checksum("犬"));
        let stored: String =
            col.anki_conn
                .query_row("SELECT sfld FROM notes WHERE id = ?1", [note.id], |r| {
                    read_sort_field(r, 0)
                })?;
        assert_eq!(stored, "Zed");

        let dup_fields = strings(&["犬", "other"]);
        let candidate = NewNote {
            deck_id: 1,
            notetype_id: nt.id,
            fields: &dup_fields,
            tags: &[],
            allow_duplicate: false,
        };
        let scope = DuplicateScope::Collection {
            check_all_models: false,
        };
        assert!(col.can_add_note(&candidate, false, scope)?.is_err());

        let updated = col.update_note_fields(note.id, &strings(&["猫", "<i>Ant</i>"]), &clock)?;
        assert_eq!(updated.sort_field, "Ant");
        assert_eq!(updated.checksum, compute_field_checksum("猫"));
        Ok(())
    }

    #[test]
    fn leech_lapse_threshold_matches_anki() {
        assert!(!is_leech_lapse(8, 0));
        assert!(!is_leech_lapse(1, 0));
        assert!(is_leech_lapse(1, 1));
        assert!(is_leech_lapse(2, 1));
        let hits: Vec<i64> = (1..=20).filter(|&l| is_leech_lapse(l, 8)).collect();
        assert_eq!(hits, vec![8, 12, 16, 20]);
        let hits_odd: Vec<i64> = (1..=12).filter(|&l| is_leech_lapse(l, 5)).collect();
        assert_eq!(hits_odd, vec![5, 7, 9, 11]);
    }

    #[test]
    fn commit_review_leech_tag_only_suspend_and_undo() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(77);
        let mut col = Collection::open_in_memory(&clock)?;
        let nt = col
            .add_stock_notetypes(&clock)?
            .into_iter()
            .find(|n| n.name == "Basic")
            .ok_or_else(|| MataError::NotFound("Basic".to_string()))?;
        let (note, cards) = add(&mut col, &clock, &mut rng, 1, nt.id, &strings(&["Q", "A"]))?;
        let card_id = cards[0].id;
        let card_of = |c: &Collection| -> MataResult<CardRecord> {
            c.get_card(card_id)?
                .ok_or_else(|| MataError::NotFound("card".to_string()))
        };
        let tags_of = |c: &Collection| -> MataResult<Vec<String>> {
            Ok(c.get_note(note.id)?
                .ok_or_else(|| MataError::NotFound("note".to_string()))?
                .tags)
        };

        // Default preset has leech_threshold = 8, leech_action = TAG_ONLY.
        // Set card to 7 lapses in review queue so the next lapse hits 8.
        col.anki_conn.execute(
            "UPDATE cards SET type = 2, queue = 2, ivl = 10, lapses = 7, reps = 10 WHERE id = ?1",
            [card_id],
        )?;
        let lapse_review = |lapses: i64, now_ms: i64| ReviewCommit {
            card_id,
            now_epoch_ms: now_ms,
            ease: 1,
            kind: ReviewKind::Review,
            time_ms: 2_000,
            revlog_ivl: RevlogInterval::Seconds(600),
            revlog_last_ivl: RevlogInterval::Days(10),
            next_card_type: 3,
            next_queue: 1,
            next_due: now_ms / 1_000 + 600,
            next_ivl: 1,
            next_factor: 2_300,
            next_reps: 11,
            next_lapses: lapses,
            next_left: 1_001,
        };

        let first = col.commit_review_outcome(lapse_review(8, 1_700_000_010_000), None)?;
        assert_eq!(first.leech, Some(LeechAction::TagOnly));
        assert_eq!(card_of(&col)?.queue, 1);
        assert_eq!(tags_of(&col)?, vec!["leech".to_string()]);
        assert!(col.list_tags()?.contains(&"leech".to_string()));

        // Undo removes the leech tag that this review added.
        col.undo_last_review()?;
        assert!(tags_of(&col)?.is_empty());
        assert_eq!(card_of(&col)?.lapses, 7);

        // Switch preset to SUSPEND with threshold 4.
        let mut cfg = DeckConfigProto::default_preset();
        cfg.leech_action = LEECH_ACTION_SUSPEND;
        cfg.leech_threshold = 4;
        col.anki_conn.execute(
            "UPDATE deck_config SET config = ?1 WHERE id = 1",
            [crate::schema_proto::encode_deck_config(&cfg)],
        )?;
        col.anki_conn.execute(
            "UPDATE cards SET type = 2, queue = 2, lapses = 3 WHERE id = ?1",
            [card_id],
        )?;

        let suspended = col.commit_review_outcome(lapse_review(4, 1_700_000_020_000), None)?;
        assert_eq!(suspended.leech, Some(LeechAction::Suspend));
        assert_eq!(card_of(&col)?.queue, -1);
        assert_eq!(tags_of(&col)?, vec!["leech".to_string()]);

        // Undo unsuspends the card and removes the leech tag.
        col.undo_last_review()?;
        assert_eq!(card_of(&col)?.queue, 2);
        assert!(tags_of(&col)?.is_empty());

        // When the note already had `leech`, undoing a subsequent leech (lapse 6) keeps the tag.
        col.add_tags(&[note.id], &strings(&["leech"]), &clock)?;
        col.anki_conn.execute(
            "UPDATE cards SET type = 2, queue = 2, lapses = 5 WHERE id = ?1",
            [card_id],
        )?;
        let repeat = col.commit_review_outcome(lapse_review(6, 1_700_000_030_000), None)?;
        assert_eq!(repeat.leech, Some(LeechAction::Suspend));
        assert_eq!(card_of(&col)?.queue, -1);
        col.undo_last_review()?;
        assert_eq!(card_of(&col)?.queue, 2);
        assert_eq!(tags_of(&col)?, vec!["leech".to_string()]);

        // Non-leech lapse (lapse 5 with threshold 4, half 2 -> hits 4, 6, 8) does not trigger.
        col.anki_conn.execute(
            "UPDATE cards SET type = 2, queue = 2, lapses = 4 WHERE id = ?1",
            [card_id],
        )?;
        let non_leech = col.commit_review_outcome(lapse_review(5, 1_700_000_040_000), None)?;
        assert_eq!(non_leech.leech, None);
        assert_eq!(card_of(&col)?.queue, 1);
        Ok(())
    }
}

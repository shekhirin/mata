//! Plain records crossing the FFI boundary (Swift structs/enums).

use mata_core::{CardRecord, ImportReport, NoteRecord, NotetypeRecord, PackageFormat};

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MataVersions {
    pub anki_schema: i64,
    pub anki_sync_protocol: u32,
    pub ankiconnect_api: u32,
}

/// A deck with today's study counts, including its subdecks (as Anki's deck list shows them).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DeckInfo {
    pub id: i64,
    /// Full `Parent::Child` name.
    pub name: String,
    pub new_count: u32,
    pub learn_count: u32,
    pub review_count: u32,
    /// Cards in the deck and its subdecks.
    pub card_count: u32,
    /// Left out of the collection-wide daily study (this deck's own mark; its subdecks
    /// follow it).
    pub paused: bool,
    /// New cards per day in force today: the deck's own limit or its preset's. `None` for
    /// filtered decks, which have no daily limits.
    pub new_per_day: Option<u32>,
}

/// A note's cards its fields no longer fill (Tools ▸ Empty Cards).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct EmptyCardsNoteInfo {
    pub note_id: i64,
    pub notetype_name: String,
    /// The note's sort field, for the list.
    pub sort_field: String,
    pub card_ids: Vec<i64>,
    /// Template names ("Card 2"), or "Cloze N" for cloze notes, parallel to `card_ids`.
    pub card_names: Vec<String>,
    /// Every one of the note's cards is empty; removing them all removes the note.
    pub will_delete_note: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct EmptyCardsRemovalInfo {
    pub removed_cards: u64,
    pub removed_notes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TagUsageInfo {
    pub name: String,
    /// Notes with the tag or a tag nested under it.
    pub note_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CardTemplateInfo {
    pub name: String,
    pub question_format: String,
    pub answer_format: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct NotetypeInfo {
    pub id: i64,
    pub name: String,
    pub fields: Vec<String>,
    /// Stable Anki field ids parallel to `fields` (`None` when the notetype predates them).
    pub field_ids: Vec<Option<i64>>,
    pub templates: Vec<CardTemplateInfo>,
    /// The vocab reader that recognises this notetype ("Lapis", "Kaishi 1.5k"); its notes
    /// carry a parsed model in [`RenderedCard::vocab_json`].
    pub vocab_notetype: Option<String>,
}

impl From<NotetypeRecord> for NotetypeInfo {
    fn from(nt: NotetypeRecord) -> Self {
        let vocab_notetype = mata_core::vocab::VocabNotetype::recognise(&nt.name, &nt.fields)
            .map(|kind| kind.display_name().to_string());
        Self {
            vocab_notetype,
            id: nt.id,
            name: nt.name,
            fields: nt.fields,
            field_ids: nt.field_ids,
            templates: nt
                .templates
                .into_iter()
                .map(|t| CardTemplateInfo {
                    name: t.name,
                    question_format: t.qfmt,
                    answer_format: t.afmt,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct NoteInfo {
    pub id: i64,
    pub guid: String,
    pub notetype_id: i64,
    pub modified_secs: i64,
    pub tags: Vec<String>,
    /// Field values in notetype field order.
    pub fields: Vec<String>,
    pub card_ids: Vec<i64>,
}

impl NoteInfo {
    pub(crate) fn new(note: NoteRecord, card_ids: Vec<i64>) -> Self {
        Self {
            id: note.id,
            guid: note.guid,
            notetype_id: note.notetype_id,
            modified_secs: note.mod_secs,
            tags: note.tags,
            fields: note.fields,
            card_ids,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct NewNoteInput {
    pub deck_id: i64,
    pub notetype_id: i64,
    pub fields: Vec<String>,
    pub tags: Vec<String>,
    pub allow_duplicate: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DeleteNotesSummary {
    pub deleted_notes: u64,
    pub deleted_cards: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RemoveDecksSummary {
    /// Subdecks included; the Default deck is emptied rather than removed, and not counted.
    pub removed_decks: u64,
    pub removed_cards: u64,
}

/// Anki's user flag (the low three bits of `cards.flags`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum CardFlag {
    None,
    Red,
    Orange,
    Green,
    Blue,
    Pink,
    Turquoise,
    Purple,
}

impl From<CardFlag> for mata_core::CardFlag {
    fn from(flag: CardFlag) -> Self {
        match flag {
            CardFlag::None => Self::None,
            CardFlag::Red => Self::Red,
            CardFlag::Orange => Self::Orange,
            CardFlag::Green => Self::Green,
            CardFlag::Blue => Self::Blue,
            CardFlag::Pink => Self::Pink,
            CardFlag::Turquoise => Self::Turquoise,
            CardFlag::Purple => Self::Purple,
        }
    }
}

impl From<mata_core::CardFlag> for CardFlag {
    fn from(flag: mata_core::CardFlag) -> Self {
        match flag {
            mata_core::CardFlag::None => Self::None,
            mata_core::CardFlag::Red => Self::Red,
            mata_core::CardFlag::Orange => Self::Orange,
            mata_core::CardFlag::Green => Self::Green,
            mata_core::CardFlag::Blue => Self::Blue,
            mata_core::CardFlag::Pink => Self::Pink,
            mata_core::CardFlag::Turquoise => Self::Turquoise,
            mata_core::CardFlag::Purple => Self::Purple,
        }
    }
}

/// Anki card lifecycle (`cards.type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum CardKind {
    New,
    Learning,
    Review,
    Relearning,
}

/// Anki card queue (`cards.queue`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum CardQueue {
    UserBuried,
    SchedulerBuried,
    Suspended,
    New,
    Learning,
    Review,
    DayLearning,
    Preview,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CardInfo {
    pub id: i64,
    pub note_id: i64,
    pub deck_id: i64,
    pub ordinal: i64,
    pub kind: CardKind,
    pub queue: CardQueue,
    /// `cards.due`: new-card position, epoch seconds (learning) or day number (review).
    pub due: i64,
    pub interval_days: i64,
    pub ease_permille: i64,
    pub reps: i64,
    pub lapses: i64,
    pub flags: i64,
}

impl TryFrom<CardRecord> for CardInfo {
    type Error = crate::error::MataFfiError;

    fn try_from(card: CardRecord) -> Result<Self, Self::Error> {
        // `validate_card_state` guarantees these ranges for rows written by Mata; rows from a
        // foreign client that violate them are reported instead of silently remapped.
        let kind = match card.card_type {
            0 => CardKind::New,
            1 => CardKind::Learning,
            2 => CardKind::Review,
            3 => CardKind::Relearning,
            other => {
                return Err(crate::error::MataFfiError::invalid(format!(
                    "card {} has unknown type {other}",
                    card.id
                )));
            }
        };
        let queue = match card.queue {
            -3 => CardQueue::UserBuried,
            -2 => CardQueue::SchedulerBuried,
            -1 => CardQueue::Suspended,
            0 => CardQueue::New,
            1 => CardQueue::Learning,
            2 => CardQueue::Review,
            3 => CardQueue::DayLearning,
            4 => CardQueue::Preview,
            other => {
                return Err(crate::error::MataFfiError::invalid(format!(
                    "card {} has unknown queue {other}",
                    card.id
                )));
            }
        };
        Ok(Self {
            id: card.id,
            note_id: card.note_id,
            deck_id: card.deck_id,
            ordinal: card.ord,
            kind,
            queue,
            due: card.due,
            interval_days: card.ivl,
            ease_permille: card.factor,
            reps: card.reps,
            lapses: card.lapses,
            flags: card.flags,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FieldValue {
    pub name: String,
    pub value: String,
}

/// Everything a renderer needs: Anki HTML for the `WKWebView` fallback plus raw fields for
/// native SwiftUI renderers (Kaishi 1.5k, Lapis, Basic, Cloze).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RenderedCard {
    pub card_id: i64,
    pub note_id: i64,
    pub notetype_id: i64,
    pub notetype_name: String,
    pub template_name: String,
    pub is_cloze: bool,
    /// 1-based cloze number for cloze notetypes; `None` otherwise.
    pub cloze_ordinal: Option<u32>,
    pub question_html: String,
    pub answer_html: String,
    pub css: String,
    pub fields: Vec<FieldValue>,
    pub tags: Vec<String>,
    /// The parsed vocab model (`mata_core::vocab::VocabNote`) as JSON, for notes of a
    /// recognised vocab notetype; the apps decode it with a mirror of those types.
    pub vocab_json: Option<String>,
    /// Why the template HTML could not be rendered. Only vocab notes get here instead of
    /// an error, since their native view does not need the HTML; both HTML fields are
    /// then empty.
    pub template_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PackageKind {
    /// `collection.anki21` (or `collection.anki2`) with a JSON media map.
    Legacy,
    /// zstd `collection.anki21b` with protobuf `meta` and media entries.
    Modern,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ImportSummary {
    pub package: PackageKind,
    pub notes: u64,
    pub cards: u64,
    pub review_logs: u64,
    pub decks: u64,
    pub notetypes: u64,
    pub media_files: u64,
}

impl From<ImportReport> for ImportSummary {
    fn from(report: ImportReport) -> Self {
        Self {
            package: match report.format {
                PackageFormat::LegacyAnki21 => PackageKind::Legacy,
                PackageFormat::Anki21b => PackageKind::Modern,
            },
            notes: report.notes_imported as u64,
            cards: report.cards_imported as u64,
            review_logs: report.revlog_imported as u64,
            decks: report.decks_imported as u64,
            notetypes: report.notetypes_imported as u64,
            media_files: report.media_imported as u64,
        }
    }
}

/// What [`crate::MataCollection::refresh_vocab_models`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct VocabRefreshInfo {
    pub parsed: u32,
    pub pruned: u32,
    /// Call again: the batch bound was reached.
    pub remaining: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SearchMode {
    Smart,
    Anki,
}

impl From<SearchMode> for mata_core::SearchMode {
    fn from(mode: SearchMode) -> Self {
        match mode {
            SearchMode::Smart => Self::Smart,
            SearchMode::Anki => Self::Anki,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum BrowserSortField {
    Relevance,
    SortField,
    Deck,
    Notetype,
    Due,
    Interval,
    Lapses,
    Reps,
    Modified,
    Created,
    Flag,
}

impl From<BrowserSortField> for mata_core::BrowserSortField {
    fn from(sort: BrowserSortField) -> Self {
        match sort {
            BrowserSortField::Relevance => Self::Relevance,
            BrowserSortField::SortField => Self::SortField,
            BrowserSortField::Deck => Self::Deck,
            BrowserSortField::Notetype => Self::Notetype,
            BrowserSortField::Due => Self::Due,
            BrowserSortField::Interval => Self::Interval,
            BrowserSortField::Lapses => Self::Lapses,
            BrowserSortField::Reps => Self::Reps,
            BrowserSortField::Modified => Self::Modified,
            BrowserSortField::Created => Self::Created,
            BrowserSortField::Flag => Self::Flag,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SortOrder {
    Asc,
    Desc,
}

impl From<SortOrder> for mata_core::SortOrder {
    fn from(order: SortOrder) -> Self {
        match order {
            SortOrder::Asc => Self::Asc,
            SortOrder::Desc => Self::Desc,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum DueKind {
    NewPosition {
        position: i64,
    },
    LearningEpochSecs {
        epoch_secs: i64,
    },
    ReviewDay {
        days_since_crt: i64,
        epoch_secs: i64,
    },
}

impl From<mata_core::DueKind> for DueKind {
    fn from(kind: mata_core::DueKind) -> Self {
        match kind {
            mata_core::DueKind::NewPosition(position) => Self::NewPosition { position },
            mata_core::DueKind::LearningEpochSecs(epoch_secs) => {
                Self::LearningEpochSecs { epoch_secs }
            }
            mata_core::DueKind::ReviewDay {
                days_since_crt,
                epoch_secs,
            } => Self::ReviewDay {
                days_since_crt,
                epoch_secs,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CardBrowserRowInfo {
    pub card_id: i64,
    pub note_id: i64,
    pub deck_id: i64,
    pub deck_name: String,
    pub notetype_id: i64,
    pub notetype_name: String,
    pub template_name: String,
    pub sort_field: String,
    pub tags: Vec<String>,
    pub kind: CardKind,
    pub queue: CardQueue,
    pub flag: CardFlag,
    pub due: i64,
    pub due_kind: DueKind,
    pub interval_days: i64,
    pub reps: i64,
    pub lapses: i64,
    pub modified_secs: i64,
    pub created_secs: i64,
}

impl TryFrom<mata_core::CardBrowserRow> for CardBrowserRowInfo {
    type Error = crate::error::MataFfiError;

    fn try_from(row: mata_core::CardBrowserRow) -> Result<Self, Self::Error> {
        let kind = match row.card_type {
            0 => CardKind::New,
            1 => CardKind::Learning,
            2 => CardKind::Review,
            3 => CardKind::Relearning,
            other => {
                return Err(crate::error::MataFfiError::invalid(format!(
                    "card {} has unknown type {other}",
                    row.card_id
                )));
            }
        };
        let queue = match row.queue {
            -3 => CardQueue::UserBuried,
            -2 => CardQueue::SchedulerBuried,
            -1 => CardQueue::Suspended,
            0 => CardQueue::New,
            1 => CardQueue::Learning,
            2 => CardQueue::Review,
            3 => CardQueue::DayLearning,
            4 => CardQueue::Preview,
            other => {
                return Err(crate::error::MataFfiError::invalid(format!(
                    "card {} has unknown queue {other}",
                    row.card_id
                )));
            }
        };
        Ok(Self {
            card_id: row.card_id,
            note_id: row.note_id,
            deck_id: row.deck_id,
            deck_name: row.deck_name,
            notetype_id: row.notetype_id,
            notetype_name: row.notetype_name,
            template_name: row.template_name,
            sort_field: row.sort_field,
            tags: row.tags,
            kind,
            queue,
            flag: row.flag.into(),
            due: row.due,
            due_kind: row.due_kind.into(),
            interval_days: row.ivl,
            reps: row.reps,
            lapses: row.lapses,
            modified_secs: row.mod_secs,
            created_secs: row.created_secs,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CardBrowsePage {
    pub rows: Vec<CardBrowserRowInfo>,
    pub total_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct NoteBrowserRowInfo {
    pub note_id: i64,
    pub notetype_id: i64,
    pub notetype_name: String,
    pub sort_field: String,
    pub tags: Vec<String>,
    pub card_count: u32,
    pub deck_names: Vec<String>,
    pub modified_secs: i64,
    pub created_secs: i64,
}

impl From<mata_core::NoteBrowserRow> for NoteBrowserRowInfo {
    fn from(row: mata_core::NoteBrowserRow) -> Self {
        Self {
            note_id: row.note_id,
            notetype_id: row.notetype_id,
            notetype_name: row.notetype_name,
            sort_field: row.sort_field,
            tags: row.tags,
            card_count: row.card_count,
            deck_names: row.deck_names,
            modified_secs: row.mod_secs,
            created_secs: row.created_secs,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct NoteBrowsePage {
    pub rows: Vec<NoteBrowserRowInfo>,
    pub total_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ReviewLogEntry {
    pub id: i64,
    pub card_id: i64,
    pub ease: i64,
    pub interval: i64,
    pub last_interval: i64,
    pub ease_permille: i64,
    pub time_ms: i64,
    pub review_type: i64,
}

impl From<mata_core::ReviewLogRecord> for ReviewLogEntry {
    fn from(r: mata_core::ReviewLogRecord) -> Self {
        Self {
            id: r.id,
            card_id: r.card_id,
            ease: r.ease,
            interval: r.ivl,
            last_interval: r.last_ivl,
            ease_permille: r.factor,
            time_ms: r.time_ms,
            review_type: r.rev_type,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CardDetailInfo {
    pub card: CardInfo,
    pub deck_name: String,
    pub notetype_name: String,
    pub template_name: String,
    pub due_kind: DueKind,
    pub revlog: Vec<ReviewLogEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct FindReplaceSummary {
    pub updated_notes: u64,
    pub replacements: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CanAddNoteStatus {
    pub can_add: bool,
    pub reason: Option<String>,
}

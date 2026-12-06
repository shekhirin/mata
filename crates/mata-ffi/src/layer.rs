//! The Mata layer on the app side: note history, sync conflicts, typed notetype fields,
//! note links and how long history is kept ([`mata_core::format`]).

use std::num::NonZeroU32;

use mata_core::collection::{HistoryRetention, TemplateSpec, conflict_restorable};
use mata_core::format::conflicts::{ConflictPart, LostValue, SyncConflict};
use mata_core::format::field_types::{FieldKind, FieldType, GroupField, ScalarKind};
use mata_core::format::links::{LinkKind, NoteLink};
use mata_core::format::merge::{CardPart, NoteConflictPart, Side};
use mata_core::{CardRecord, Collection, NoteRevision, StepCounts, strip_html_for_checksum};

use crate::collection::{MataCollection, note_info};
use crate::error::{FfiResult, MataFfiError};
use crate::types::{CardFlag, CardTemplateInfo, DeleteNotesSummary, NoteInfo, NotetypeInfo};
use crate::worker::State;

/// Collection-wide queue counts recorded immediately after one review step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct ReviewStepCounts {
    pub revlog_id: i64,
    pub new_count: u32,
    pub learn_count: u32,
    pub review_count: u32,
}

impl From<StepCounts> for ReviewStepCounts {
    fn from(s: StepCounts) -> Self {
        Self {
            revlog_id: s.revlog_id,
            new_count: s.new_count,
            learn_count: s.learn_count,
            review_count: s.review_count,
        }
    }
}

/// A version of a note that was replaced or deleted.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct NoteRevisionInfo {
    pub id: i64,
    pub note_id: i64,
    pub notetype_id: i64,
    /// When this version was written, not when it was replaced.
    pub modified_secs: i64,
    pub tags: Vec<String>,
    pub fields: Vec<String>,
    /// The note was deleted; this is its last content.
    pub deleted: bool,
    /// This version had reached a sync server.
    pub synced: bool,
}

impl From<NoteRevision> for NoteRevisionInfo {
    fn from(r: NoteRevision) -> Self {
        Self {
            id: r.id,
            note_id: r.note_id,
            notetype_id: r.notetype_id,
            modified_secs: r.mod_secs,
            synced: r.was_synced(),
            tags: r.tags,
            fields: r.fields,
            deleted: r.deleted,
        }
    }
}

/// What a sync merge decided between two sides.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ConflictSubject {
    NoteField {
        ord: u32,
    },
    /// The notetype or field count differed, so the whole note was decided at once.
    WholeNote,
    CardSchedule,
    CardDeck,
    /// Suspended or buried.
    CardHidden,
    CardFlag,
}

/// Whether a card is suspended or buried, as a conflict lost or keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum CardHiddenState {
    Shown,
    Suspended,
    Buried,
}

/// One side of a conflict, shaped for display.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ConflictValue {
    Field {
        value: String,
    },
    Note {
        fields: Vec<String>,
        tags: Vec<String>,
    },
    Schedule {
        due: i64,
        interval_days: i64,
        reps: i64,
        lapses: i64,
    },
    Deck {
        deck_id: i64,
        name: Option<String>,
    },
    Hidden {
        state: CardHiddenState,
    },
    Flag {
        flag: CardFlag,
    },
    /// The note or card no longer exists.
    Gone,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SyncConflictInfo {
    pub id: i64,
    pub subject: ConflictSubject,
    /// The note the conflict is about (a card conflict's note); `None` once deleted.
    pub note_id: Option<i64>,
    pub card_id: Option<i64>,
    /// The merge kept this device's side (otherwise the server's).
    pub kept_local: bool,
    /// What the collection holds now, which later edits may have changed since.
    pub current: ConflictValue,
    pub lost: ConflictValue,
    pub modified_secs: i64,
    /// [`MataCollection::take_lost_value`] can bring `lost` back.
    pub restorable: bool,
}

/// A notetype field's kind (`mata_core::format::field_types`).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FieldKindInfo {
    Text,
    Html,
    Audio,
    Image,
    Furigana,
    List { separator: String },
    RepeatableGroup { fields: Vec<GroupFieldInfo> },
}

/// A kind a repeatable group's sub-field may have: every kind but a group.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ScalarKindInfo {
    Text,
    Html,
    Audio,
    Image,
    Furigana,
    List { separator: String },
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct GroupFieldInfo {
    pub name: String,
    pub kind: ScalarKindInfo,
}

/// How notes move to another notetype: for each new field, the old field it takes; for
/// each new card type, the old card type whose cards it takes. `templates` is `None`
/// exactly when either notetype is cloze, whose cards keep their ordinals.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct NotetypeChangeMapInfo {
    pub fields: Vec<Option<u32>>,
    pub templates: Option<Vec<Option<u32>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct ChangeNotetypeSummary {
    pub changed_notes: u64,
    pub removed_cards: u64,
    pub added_cards: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct NotetypeFieldInfo {
    pub field_id: i64,
    pub ord: u32,
    pub name: String,
    pub kind: FieldKindInfo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum NoteLinkKind {
    /// This note mentions the other one.
    Reference,
    /// The two notes study the same thing and bury each other. Symmetric.
    Sibling,
    /// This note's new cards wait until the other note is learned.
    Prerequisite,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct NoteLinkInfo {
    pub id: String,
    pub kind: NoteLinkKind,
    pub other_note_id: i64,
    /// The link points from this note to the other (meaningless for symmetric kinds).
    pub outgoing: bool,
    /// The other note's sort field as plain text.
    pub other_preview: String,
    pub modified_secs: i64,
}

impl From<ScalarKind> for ScalarKindInfo {
    fn from(kind: ScalarKind) -> Self {
        match kind {
            ScalarKind::Text => Self::Text,
            ScalarKind::Html => Self::Html,
            ScalarKind::Audio => Self::Audio,
            ScalarKind::Image => Self::Image,
            ScalarKind::Furigana => Self::Furigana,
            ScalarKind::List { separator } => Self::List { separator },
        }
    }
}

impl From<ScalarKindInfo> for ScalarKind {
    fn from(kind: ScalarKindInfo) -> Self {
        match kind {
            ScalarKindInfo::Text => Self::Text,
            ScalarKindInfo::Html => Self::Html,
            ScalarKindInfo::Audio => Self::Audio,
            ScalarKindInfo::Image => Self::Image,
            ScalarKindInfo::Furigana => Self::Furigana,
            ScalarKindInfo::List { separator } => Self::List { separator },
        }
    }
}

impl From<FieldKind> for FieldKindInfo {
    fn from(kind: FieldKind) -> Self {
        match kind {
            FieldKind::Text => Self::Text,
            FieldKind::Html => Self::Html,
            FieldKind::Audio => Self::Audio,
            FieldKind::Image => Self::Image,
            FieldKind::Furigana => Self::Furigana,
            FieldKind::List { separator } => Self::List { separator },
            FieldKind::RepeatableGroup { fields } => Self::RepeatableGroup {
                fields: fields
                    .into_iter()
                    .map(|f| GroupFieldInfo {
                        name: f.name,
                        kind: f.kind.into(),
                    })
                    .collect(),
            },
        }
    }
}

impl From<FieldKindInfo> for FieldKind {
    fn from(kind: FieldKindInfo) -> Self {
        match kind {
            FieldKindInfo::Text => Self::Text,
            FieldKindInfo::Html => Self::Html,
            FieldKindInfo::Audio => Self::Audio,
            FieldKindInfo::Image => Self::Image,
            FieldKindInfo::Furigana => Self::Furigana,
            FieldKindInfo::List { separator } => Self::List { separator },
            FieldKindInfo::RepeatableGroup { fields } => Self::RepeatableGroup {
                fields: fields
                    .into_iter()
                    .map(|f| GroupField {
                        name: f.name,
                        kind: f.kind.into(),
                    })
                    .collect(),
            },
        }
    }
}

impl From<NoteLinkKind> for LinkKind {
    fn from(kind: NoteLinkKind) -> Self {
        match kind {
            NoteLinkKind::Reference => Self::Reference,
            NoteLinkKind::Sibling => Self::Sibling,
            NoteLinkKind::Prerequisite => Self::Prerequisite,
        }
    }
}

impl From<LinkKind> for NoteLinkKind {
    fn from(kind: LinkKind) -> Self {
        match kind {
            LinkKind::Reference => Self::Reference,
            LinkKind::Sibling => Self::Sibling,
            LinkKind::Prerequisite => Self::Prerequisite,
        }
    }
}

fn u32_of(n: usize, what: &str) -> FfiResult<u32> {
    u32::try_from(n).map_err(|_| MataFfiError::invalid(format!("{what} {n} exceeds u32")))
}

fn field_info(f: FieldType) -> FfiResult<NotetypeFieldInfo> {
    Ok(NotetypeFieldInfo {
        field_id: f.field_id,
        ord: u32_of(f.ord, "field ordinal")?,
        name: f.name,
        kind: f.kind.into(),
    })
}

fn notetype_fields(col: &Collection, notetype_id: i64) -> FfiResult<Vec<NotetypeFieldInfo>> {
    col.field_kinds(notetype_id)?
        .into_iter()
        .map(field_info)
        .collect()
}

fn flag_of(flags: i64) -> CardFlag {
    match mata_core::CardFlag::of(flags) {
        mata_core::CardFlag::None => CardFlag::None,
        mata_core::CardFlag::Red => CardFlag::Red,
        mata_core::CardFlag::Orange => CardFlag::Orange,
        mata_core::CardFlag::Green => CardFlag::Green,
        mata_core::CardFlag::Blue => CardFlag::Blue,
        mata_core::CardFlag::Pink => CardFlag::Pink,
        mata_core::CardFlag::Turquoise => CardFlag::Turquoise,
        mata_core::CardFlag::Purple => CardFlag::Purple,
    }
}

/// Anki's `cards.queue`: -1 suspended, -2 and -3 buried (by the scheduler, by hand).
fn hidden_state(queue: i64) -> CardHiddenState {
    match queue {
        -1 => CardHiddenState::Suspended,
        q if q < -1 => CardHiddenState::Buried,
        _ => CardHiddenState::Shown,
    }
}

fn home_deck(card: &CardRecord) -> i64 {
    if card.odid != 0 {
        card.odid
    } else {
        card.deck_id
    }
}

fn card_value(col: &Collection, part: CardPart, card: &CardRecord) -> FfiResult<ConflictValue> {
    Ok(match part {
        CardPart::Schedule => ConflictValue::Schedule {
            due: card.due,
            interval_days: card.ivl,
            reps: card.reps,
            lapses: card.lapses,
        },
        CardPart::Deck => {
            let deck_id = home_deck(card);
            ConflictValue::Deck {
                deck_id,
                name: col.get_deck(deck_id)?.map(|d| d.name),
            }
        }
        CardPart::Override => ConflictValue::Hidden {
            state: hidden_state(card.queue),
        },
        CardPart::Flags => ConflictValue::Flag {
            flag: flag_of(card.flags),
        },
    })
}

fn note_value(part: &NoteConflictPart, fields: &[String], tags: &[String]) -> ConflictValue {
    match part {
        NoteConflictPart::Field { ord } => match fields.get(*ord) {
            Some(value) => ConflictValue::Field {
                value: value.clone(),
            },
            None => ConflictValue::Gone,
        },
        NoteConflictPart::WholeNote => ConflictValue::Note {
            fields: fields.to_vec(),
            tags: tags.to_vec(),
        },
    }
}

fn conflict_info(col: &Collection, c: SyncConflict) -> FfiResult<SyncConflictInfo> {
    let restorable = conflict_restorable(&c.part);
    let (subject, note_id, card_id, current, lost) = match (&c.part, &c.lost) {
        (ConflictPart::Note(part), LostValue::Note(lost)) => {
            let note = col.get_note(c.entity_id)?;
            let subject = match part {
                NoteConflictPart::Field { ord } => ConflictSubject::NoteField {
                    ord: u32_of(*ord, "field ordinal")?,
                },
                NoteConflictPart::WholeNote => ConflictSubject::WholeNote,
            };
            let current = match &note {
                Some(n) => note_value(part, &n.fields, &n.tags),
                None => ConflictValue::Gone,
            };
            (
                subject,
                note.map(|n| n.id),
                None,
                current,
                note_value(part, &lost.fields, &lost.tags),
            )
        }
        (ConflictPart::Card(part), LostValue::Card(lost)) => {
            let card = col.get_card(c.entity_id)?;
            let subject = match part {
                CardPart::Schedule => ConflictSubject::CardSchedule,
                CardPart::Deck => ConflictSubject::CardDeck,
                CardPart::Override => ConflictSubject::CardHidden,
                CardPart::Flags => ConflictSubject::CardFlag,
            };
            let current = match &card {
                Some(card) => card_value(col, *part, card)?,
                None => ConflictValue::Gone,
            };
            let lost = card_value(col, *part, lost)?;
            (
                subject,
                card.as_ref().map(|c| c.note_id),
                Some(c.entity_id),
                current,
                lost,
            )
        }
        (part, _) => {
            return Err(MataFfiError::invalid(format!(
                "sync conflict {} records {part:?} with a lost value of another kind",
                c.id
            )));
        }
    };
    Ok(SyncConflictInfo {
        id: c.id,
        subject,
        note_id,
        card_id,
        kept_local: c.kept == Side::Local,
        current,
        lost,
        modified_secs: c.mod_secs,
        restorable,
    })
}

fn link_info(col: &Collection, note_id: i64, link: NoteLink) -> FfiResult<NoteLinkInfo> {
    let outgoing = link.src_note_id == note_id;
    let other_note_id = if outgoing {
        link.dst_note_id
    } else {
        link.src_note_id
    };
    let preview = match col.get_note(other_note_id)? {
        Some(note) => note
            .fields
            .first()
            .map(|f| strip_html_for_checksum(f))
            .unwrap_or_default(),
        None => return Err(MataFfiError::not_found(format!("note {other_note_id}"))),
    };
    Ok(NoteLinkInfo {
        id: link.id,
        kind: link.kind.into(),
        other_note_id,
        outgoing,
        other_preview: preview,
        modified_secs: link.mod_secs,
    })
}

fn template_spec(t: CardTemplateInfo) -> TemplateSpec {
    TemplateSpec {
        name: t.name,
        qfmt: t.question_format,
        afmt: t.answer_format,
    }
}

/// A schema change rewrites templates and field lists, so cached styles go stale.
fn after_schema_change(state: &mut State) {
    state.notetype_styles = None;
}

#[uniffi::export]
impl MataCollection {
    // ---- note history ------------------------------------------------------------------

    /// Earlier versions of a note, oldest first.
    pub async fn note_history(&self, note_id: i64) -> FfiResult<Vec<NoteRevisionInfo>> {
        self.worker
            .call(move |state| {
                Ok(state
                    .col
                    .note_history(note_id)?
                    .into_iter()
                    .map(Into::into)
                    .collect())
            })
            .await
    }

    /// Deleted notes with their last content, most recently deleted first.
    pub async fn deleted_notes(&self) -> FfiResult<Vec<NoteRevisionInfo>> {
        self.worker
            .call(|state| {
                Ok(state
                    .col
                    .deleted_notes()?
                    .into_iter()
                    .map(Into::into)
                    .collect())
            })
            .await
    }

    /// Puts an earlier version back as a new edit; what it replaces becomes history.
    pub async fn restore_note_revision(&self, revision_id: i64) -> FfiResult<NoteInfo> {
        self.worker
            .call(move |state| {
                let note = state
                    .col
                    .restore_note_revision(revision_id, state.clock.as_ref())?;
                note_info(&state.col, note.id)?
                    .ok_or_else(|| MataFfiError::not_found(format!("note {}", note.id)))
            })
            .await
    }

    /// Re-adds a deleted note as a new note with new cards in `deck_id`.
    pub async fn undelete_note(&self, revision_id: i64, deck_id: i64) -> FfiResult<NoteInfo> {
        self.worker
            .call(move |state| {
                let (note, cards) = state.col.undelete_note(
                    revision_id,
                    deck_id,
                    state.clock.as_ref(),
                    state.rng.as_mut(),
                )?;
                Ok(NoteInfo::new(note, cards.iter().map(|c| c.id).collect()))
            })
            .await
    }

    /// `None` keeps history forever (the default); otherwise versions written more than
    /// that many days ago are pruned by [`Self::apply_history_retention`].
    pub async fn history_retention_days(&self) -> FfiResult<Option<u32>> {
        self.worker
            .call(|state| {
                Ok(match state.col.history_retention()? {
                    HistoryRetention::Forever => None,
                    HistoryRetention::Days(days) => Some(days.get()),
                })
            })
            .await
    }

    pub async fn set_history_retention_days(&self, days: Option<u32>) -> FfiResult<()> {
        self.worker
            .call(move |state| {
                let retention = match days {
                    None => HistoryRetention::Forever,
                    Some(days) => {
                        HistoryRetention::Days(NonZeroU32::new(days).ok_or_else(|| {
                            MataFfiError::invalid("history must be kept for at least one day")
                        })?)
                    }
                };
                Ok(state.col.set_history_retention(retention)?)
            })
            .await
    }

    /// Prunes history the retention setting no longer keeps (call on launch and after a
    /// sync); returns how many versions went.
    pub async fn apply_history_retention(&self) -> FfiResult<u64> {
        self.worker
            .call(|state| Ok(state.col.apply_history_retention(state.clock.as_ref())? as u64))
            .await
    }

    // ---- sync conflicts ----------------------------------------------------------------

    /// What syncs merged with a collision, newest first.
    pub async fn sync_conflicts(&self) -> FfiResult<Vec<SyncConflictInfo>> {
        self.worker
            .call(|state| {
                state
                    .col
                    .sync_conflicts()?
                    .into_iter()
                    .map(|c| conflict_info(&state.col, c))
                    .collect()
            })
            .await
    }

    /// Brings the lost value back as a new edit (it syncs as one) and dismisses the conflict.
    pub async fn take_lost_value(&self, conflict_id: i64) -> FfiResult<()> {
        self.worker
            .call(move |state| {
                Ok(state
                    .col
                    .take_lost_value(conflict_id, state.clock.as_ref())?)
            })
            .await
    }

    pub async fn dismiss_sync_conflict(&self, conflict_id: i64) -> FfiResult<()> {
        self.worker
            .call(move |state| Ok(state.col.dismiss_sync_conflict(conflict_id)?))
            .await
    }

    // ---- notetype fields ---------------------------------------------------------------

    /// The notetype's fields in order, with their kinds.
    pub async fn notetype_fields(&self, notetype_id: i64) -> FfiResult<Vec<NotetypeFieldInfo>> {
        self.worker
            .call(move |state| notetype_fields(&state.col, notetype_id))
            .await
    }

    /// Adds an empty field at `ord`. Mata servers replay field changes on other devices;
    /// with an Anki server the next sync is a full sync, as after Anki's own field edits.
    pub async fn add_field(
        &self,
        notetype_id: i64,
        name: String,
        ord: u32,
    ) -> FfiResult<Vec<NotetypeFieldInfo>> {
        self.worker
            .call(move |state| {
                state.col.add_field(
                    notetype_id,
                    &name,
                    ord,
                    state.clock.as_ref(),
                    state.rng.as_mut(),
                )?;
                after_schema_change(state);
                notetype_fields(&state.col, notetype_id)
            })
            .await
    }

    /// Renames a field and the templates that use it.
    pub async fn rename_field(
        &self,
        notetype_id: i64,
        field_id: i64,
        name: String,
    ) -> FfiResult<Vec<NotetypeFieldInfo>> {
        self.worker
            .call(move |state| {
                state
                    .col
                    .rename_field(notetype_id, field_id, &name, state.clock.as_ref())?;
                after_schema_change(state);
                notetype_fields(&state.col, notetype_id)
            })
            .await
    }

    pub async fn move_field(
        &self,
        notetype_id: i64,
        field_id: i64,
        ord: u32,
    ) -> FfiResult<Vec<NotetypeFieldInfo>> {
        self.worker
            .call(move |state| {
                state.col.move_field(
                    notetype_id,
                    field_id,
                    ord,
                    state.clock.as_ref(),
                    state.rng.as_mut(),
                )?;
                after_schema_change(state);
                notetype_fields(&state.col, notetype_id)
            })
            .await
    }

    /// Removes a field and its content from every note; refused while a template uses it.
    pub async fn remove_field(
        &self,
        notetype_id: i64,
        field_id: i64,
    ) -> FfiResult<Vec<NotetypeFieldInfo>> {
        self.worker
            .call(move |state| {
                state.col.remove_field(
                    notetype_id,
                    field_id,
                    state.clock.as_ref(),
                    state.rng.as_mut(),
                )?;
                after_schema_change(state);
                notetype_fields(&state.col, notetype_id)
            })
            .await
    }

    /// Sets a field's kind; `Html` is Anki's own, so it clears any Mata kind.
    pub async fn set_field_kind(
        &self,
        notetype_id: i64,
        field_id: i64,
        kind: FieldKindInfo,
    ) -> FfiResult<Vec<NotetypeFieldInfo>> {
        self.worker
            .call(move |state| {
                match kind {
                    FieldKindInfo::Html => {
                        state
                            .col
                            .clear_field_kind(notetype_id, field_id, state.clock.as_ref())?;
                    }
                    kind => {
                        state.col.set_field_kind(
                            notetype_id,
                            field_id,
                            &kind.into(),
                            state.clock.as_ref(),
                        )?;
                    }
                }
                notetype_fields(&state.col, notetype_id)
            })
            .await
    }

    // ---- card templates & styling ------------------------------------------------------

    /// The notetype's shared CSS, which every card type of it renders with.
    pub async fn notetype_css(&self, notetype_id: i64) -> FfiResult<String> {
        self.worker
            .call(move |state| Ok(state.col.notetype_css(notetype_id)?))
            .await
    }

    /// Like Anki's styling edits this is a schema change: an Anki server's next sync is full.
    pub async fn set_notetype_css(&self, notetype_id: i64, css: String) -> FfiResult<()> {
        self.worker
            .call(move |state| {
                state
                    .col
                    .set_notetype_css(notetype_id, &css, state.clock.as_ref())?;
                after_schema_change(state);
                Ok(())
            })
            .await
    }

    pub async fn rename_notetype(&self, notetype_id: i64, name: String) -> FfiResult<NotetypeInfo> {
        self.worker
            .call(move |state| {
                let nt = state.col.rename_notetype(
                    notetype_id,
                    &name,
                    state.clock.as_ref(),
                    state.rng.as_mut(),
                )?;
                after_schema_change(state);
                Ok(nt.into())
            })
            .await
    }

    /// Saves a card type's name and templates; notes gain the cards the new front asks for,
    /// as in Anki, but existing cards stay even when their front now renders empty.
    pub async fn update_card_template(
        &self,
        notetype_id: i64,
        ord: u32,
        template: CardTemplateInfo,
    ) -> FfiResult<NotetypeInfo> {
        self.worker
            .call(move |state| {
                let nt = state.col.update_card_template(
                    notetype_id,
                    ord,
                    &template_spec(template),
                    state.clock.as_ref(),
                )?;
                after_schema_change(state);
                Ok(nt.into())
            })
            .await
    }

    pub async fn add_card_template(
        &self,
        notetype_id: i64,
        template: CardTemplateInfo,
    ) -> FfiResult<NotetypeInfo> {
        self.worker
            .call(move |state| {
                let nt = state.col.add_card_template(
                    notetype_id,
                    &template_spec(template),
                    state.clock.as_ref(),
                    state.rng.as_mut(),
                )?;
                after_schema_change(state);
                Ok(nt.into())
            })
            .await
    }

    /// Deletes the card type and every card made from it; refused for the last one.
    pub async fn remove_card_template(
        &self,
        notetype_id: i64,
        ord: u32,
    ) -> FfiResult<NotetypeInfo> {
        self.worker
            .call(move |state| {
                let nt = state
                    .col
                    .remove_card_template(notetype_id, ord, state.clock.as_ref())?;
                after_schema_change(state);
                Ok(nt.into())
            })
            .await
    }

    /// A copy of the notetype under `name`, without its notes.
    pub async fn clone_notetype(&self, notetype_id: i64, name: String) -> FfiResult<NotetypeInfo> {
        self.worker
            .call(move |state| {
                let nt = state.col.clone_notetype(
                    notetype_id,
                    &name,
                    state.clock.as_ref(),
                    state.rng.as_mut(),
                )?;
                after_schema_change(state);
                Ok(nt.into())
            })
            .await
    }

    /// Deletes the notetype with all its notes and cards; refused for the last notetype.
    pub async fn delete_notetype(&self, notetype_id: i64) -> FfiResult<DeleteNotesSummary> {
        self.worker
            .call(move |state| {
                let report = state
                    .col
                    .delete_notetype(notetype_id, state.clock.as_ref())?;
                after_schema_change(state);
                Ok(DeleteNotesSummary {
                    deleted_notes: report.deleted_notes as u64,
                    deleted_cards: report.deleted_cards as u64,
                })
            })
            .await
    }

    /// Upstream's default map for moving notes from one notetype to another: same names
    /// first, then the unclaimed old fields and card types in order.
    pub async fn default_notetype_change(
        &self,
        old_notetype_id: i64,
        new_notetype_id: i64,
    ) -> FfiResult<NotetypeChangeMapInfo> {
        self.worker
            .call(move |state| {
                let map = state
                    .col
                    .default_notetype_change(old_notetype_id, new_notetype_id)?;
                Ok(NotetypeChangeMapInfo {
                    fields: map.fields,
                    templates: map.templates,
                })
            })
            .await
    }

    /// Moves notes of `old_notetype_id` to `new_notetype_id` along `map` (Browse ▸
    /// Change Note Type). A schema change: the next sync is a full one.
    pub async fn change_notetype(
        &self,
        note_ids: Vec<i64>,
        old_notetype_id: i64,
        new_notetype_id: i64,
        map: NotetypeChangeMapInfo,
    ) -> FfiResult<ChangeNotetypeSummary> {
        self.worker
            .call(move |state| {
                let report = state.col.change_notetype(
                    &note_ids,
                    old_notetype_id,
                    new_notetype_id,
                    &mata_core::NotetypeChangeMap {
                        fields: map.fields,
                        templates: map.templates,
                    },
                    state.clock.as_ref(),
                )?;
                after_schema_change(state);
                Ok(ChangeNotetypeSummary {
                    changed_notes: report.changed_notes as u64,
                    removed_cards: report.removed_cards as u64,
                    added_cards: report.added_cards as u64,
                })
            })
            .await
    }

    // ---- note links --------------------------------------------------------------------

    /// Links from or to the note whose other note still exists.
    pub async fn note_links(&self, note_id: i64) -> FfiResult<Vec<NoteLinkInfo>> {
        self.worker
            .call(move |state| {
                state
                    .col
                    .note_links(note_id)?
                    .into_iter()
                    .map(|l| link_info(&state.col, note_id, l))
                    .collect()
            })
            .await
    }

    /// Links `note_id` to `other_note_id`; linking an already linked pair changes nothing.
    pub async fn link_notes(
        &self,
        note_id: i64,
        other_note_id: i64,
        kind: NoteLinkKind,
    ) -> FfiResult<NoteLinkInfo> {
        self.worker
            .call(move |state| {
                let link = state.col.link_notes(
                    note_id,
                    other_note_id,
                    kind.into(),
                    state.clock.as_ref(),
                )?;
                link_info(&state.col, note_id, link)
            })
            .await
    }

    /// Removes the link from `src_note_id` to `dst_note_id` (either order for symmetric
    /// kinds); `false` if the notes were not linked so.
    pub async fn unlink_notes(
        &self,
        src_note_id: i64,
        dst_note_id: i64,
        kind: NoteLinkKind,
    ) -> FfiResult<bool> {
        self.worker
            .call(move |state| {
                Ok(state.col.unlink_notes(
                    src_note_id,
                    dst_note_id,
                    kind.into(),
                    state.clock.as_ref(),
                )?)
            })
            .await
    }

    // ---- review step counts ------------------------------------------------------------

    /// Collection-wide queue counts recorded after each review in `[from_ms, to_ms)`.
    pub async fn review_step_counts(
        &self,
        from_ms: i64,
        to_ms: i64,
    ) -> FfiResult<Vec<ReviewStepCounts>> {
        self.worker
            .call(move |state| {
                Ok(state
                    .col
                    .step_counts_in_range(from_ms, to_ms)?
                    .into_iter()
                    .map(ReviewStepCounts::from)
                    .collect())
            })
            .await
    }
}

//! The Mata layer through the FFI: history, conflicts, field editing, links, retention.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use mata_core::Clock;
use mata_core::collection::ANKI_FIELD_SEPARATOR;
use mata_core::sync_support::{
    SyncChunkData, SyncNoteRow, apply_chunk_merging_pending, mark_synced,
};

use crate::collection::MataCollection;
use crate::error::MataFfiError;
use crate::layer::{
    ChangeNotetypeSummary, ConflictSubject, ConflictValue, FieldKindInfo, NoteLinkKind,
    NotetypeChangeMapInfo,
};
use crate::types::{CardTemplateInfo, NewNoteInput, NoteInfo};

const START_MS: i64 = 1_700_000_000_000;
const DAY_MS: i64 = 86_400_000;

#[derive(Clone)]
struct TestClock(Arc<AtomicI64>);

impl TestClock {
    fn advance_ms(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now_epoch_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mata-ffi-layer-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    _dir: TempDir,
    col: MataCollection,
    clock: TestClock,
    basic: i64,
}

fn fixture(name: &str) -> Result<Fixture, MataFfiError> {
    let dir = TempDir::new(name);
    let clock = TestClock(Arc::new(AtomicI64::new(START_MS)));
    let col = MataCollection::open_with(dir.0.clone(), Box::new(clock.clone()))?;
    Ok(Fixture {
        _dir: dir,
        col,
        clock,
        basic: 0,
    })
}

async fn with_basic(name: &str) -> Result<Fixture, MataFfiError> {
    let mut f = fixture(name)?;
    f.basic = f
        .col
        .notetypes()
        .await?
        .into_iter()
        .find(|nt| nt.name == "Basic")
        .map(|nt| nt.id)
        .ok_or_else(|| MataFfiError::not_found("Basic"))?;
    Ok(f)
}

impl Fixture {
    async fn add(&self, front: &str, back: &str) -> Result<NoteInfo, MataFfiError> {
        self.col
            .add_note(NewNoteInput {
                deck_id: 1,
                notetype_id: self.basic,
                fields: vec![front.to_string(), back.to_string()],
                tags: vec![],
                allow_duplicate: false,
            })
            .await
    }

    async fn edit(&self, note_id: i64, front: &str, back: &str) -> Result<(), MataFfiError> {
        self.clock.advance_ms(1_000);
        self.col
            .update_note_fields(note_id, vec![front.to_string(), back.to_string()])
            .await?;
        Ok(())
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn history_lists_restores_and_undeletes() -> Result<(), MataFfiError> {
    let f = with_basic("history").await?;
    let note = f.add("犬", "dog").await?;
    f.edit(note.id, "犬", "a dog").await?;
    let history = f.col.note_history(note.id).await?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].fields, strings(&["犬", "dog"]));
    assert!(!history[0].deleted && !history[0].synced);

    let restored = f.col.restore_note_revision(history[0].id).await?;
    assert_eq!(restored.fields, strings(&["犬", "dog"]));
    assert_eq!(
        f.col.note_history(note.id).await?.len(),
        2,
        "the replaced version is kept"
    );

    let deck = f.col.create_deck("Restored".to_string()).await?;
    f.col.delete_notes(vec![note.id]).await?;
    let deleted = f.col.deleted_notes().await?;
    assert_eq!(deleted.len(), 1);
    assert!(deleted[0].deleted);
    let back = f.col.undelete_note(deleted[0].id, deck).await?;
    assert_ne!(back.id, note.id, "undelete adds a new note");
    let card = f
        .col
        .card(back.card_ids[0])
        .await?
        .ok_or_else(|| MataFfiError::not_found("card"))?;
    assert_eq!(card.deck_id, deck);
    Ok(())
}

#[tokio::test]
async fn retention_defaults_to_forever_and_prunes_when_set() -> Result<(), MataFfiError> {
    let f = with_basic("retention").await?;
    assert_eq!(f.col.history_retention_days().await?, None);
    let note = f.add("木", "tree").await?;
    f.edit(note.id, "木", "a tree").await?;
    f.clock.advance_ms(40 * DAY_MS);
    assert_eq!(f.col.apply_history_retention().await?, 0);
    assert!(matches!(
        f.col.set_history_retention_days(Some(0)).await,
        Err(MataFfiError::InvalidInput { .. })
    ));
    f.col.set_history_retention_days(Some(30)).await?;
    assert_eq!(f.col.history_retention_days().await?, Some(30));
    assert_eq!(f.col.apply_history_retention().await?, 1);
    assert!(f.col.note_history(note.id).await?.is_empty());
    f.col.set_history_retention_days(None).await?;
    assert_eq!(f.col.history_retention_days().await?, None);
    Ok(())
}

#[tokio::test]
async fn conflicts_show_both_sides_and_take_back_the_lost_one() -> Result<(), MataFfiError> {
    let f = with_basic("conflicts").await?;
    let note = f.add("空", "sky").await?;
    let guid = f
        .col
        .worker
        .call(move |state| {
            mark_synced(&mut state.col, 4, state.clock.now_epoch_ms())?;
            let note = state
                .col
                .get_note(note.id)?
                .ok_or_else(|| MataFfiError::not_found("note"))?;
            Ok(note.guid)
        })
        .await?;
    f.edit(note.id, "空", "mine").await?;
    let remote_mod = f.clock.now_epoch_ms() / 1_000 + 60;
    let basic = f.basic;
    f.col
        .worker
        .call(move |state| {
            let flds = ["空", "theirs"].join(&ANKI_FIELD_SEPARATOR.to_string());
            let row = SyncNoteRow {
                id: note.id,
                guid,
                mid: basic,
                mod_secs: remote_mod,
                usn: 5,
                tags: String::new(),
                flds,
                sfld: "空".to_string(),
                csum: 0,
                flags: 0,
                data: String::new(),
            };
            apply_chunk_merging_pending(
                &mut state.col,
                &SyncChunkData {
                    notes: vec![row],
                    ..SyncChunkData::default()
                },
            )?;
            Ok(())
        })
        .await?;

    let conflicts = f.col.sync_conflicts().await?;
    assert_eq!(conflicts.len(), 1);
    let c = &conflicts[0];
    assert_eq!(c.subject, ConflictSubject::NoteField { ord: 1 });
    assert_eq!(c.note_id, Some(note.id));
    assert!(!c.kept_local && c.restorable);
    assert_eq!(
        c.current,
        ConflictValue::Field {
            value: "theirs".to_string()
        }
    );
    assert_eq!(
        c.lost,
        ConflictValue::Field {
            value: "mine".to_string()
        }
    );

    f.col.take_lost_value(c.id).await?;
    assert!(f.col.sync_conflicts().await?.is_empty());
    let now = f
        .col
        .note(note.id)
        .await?
        .ok_or_else(|| MataFfiError::not_found("note"))?;
    assert_eq!(now.fields[1], "mine");
    assert!(matches!(
        f.col.dismiss_sync_conflict(c.id).await,
        Err(MataFfiError::NotFound { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn field_editor_round_trip() -> Result<(), MataFfiError> {
    let f = with_basic("fields").await?;
    let note = f.add("山", "mountain").await?;
    let fields = f.col.notetype_fields(f.basic).await?;
    assert_eq!(
        fields.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(),
        ["Front", "Back"]
    );
    assert!(fields.iter().all(|x| x.kind == FieldKindInfo::Html));

    let fields = f.col.add_field(f.basic, "Reading".to_string(), 1).await?;
    assert_eq!(
        fields.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(),
        ["Front", "Reading", "Back"]
    );
    let reading = fields[1].field_id;
    let fields = f
        .col
        .set_field_kind(f.basic, reading, FieldKindInfo::Furigana)
        .await?;
    assert_eq!(fields[1].kind, FieldKindInfo::Furigana);
    let fields = f
        .col
        .rename_field(f.basic, reading, "Kana".to_string())
        .await?;
    assert_eq!(fields[1].name, "Kana");
    let fields = f.col.move_field(f.basic, reading, 2).await?;
    assert_eq!(
        fields.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(),
        ["Front", "Back", "Kana"]
    );
    assert_eq!(
        fields[2].kind,
        FieldKindInfo::Furigana,
        "the kind follows the field id"
    );
    let fields = f
        .col
        .set_field_kind(f.basic, reading, FieldKindInfo::Html)
        .await?;
    assert_eq!(fields[2].kind, FieldKindInfo::Html);

    let shown = f
        .col
        .note(note.id)
        .await?
        .ok_or_else(|| MataFfiError::not_found("note"))?;
    assert_eq!(shown.fields, strings(&["山", "mountain", ""]));
    let fields = f.col.remove_field(f.basic, reading).await?;
    assert_eq!(fields.len(), 2);
    let front = fields[0].field_id;
    assert!(
        matches!(
            f.col.remove_field(f.basic, front).await,
            Err(MataFfiError::InvalidInput { .. })
        ),
        "a field a template uses cannot go"
    );
    Ok(())
}

#[tokio::test]
async fn links_both_directions() -> Result<(), MataFfiError> {
    let f = with_basic("links").await?;
    let a = f.add("<b>雨</b>", "rain").await?;
    let b = f.add("雪", "snow").await?;
    let link = f
        .col
        .link_notes(a.id, b.id, NoteLinkKind::Prerequisite)
        .await?;
    assert!(link.outgoing);
    assert_eq!(link.other_note_id, b.id);
    assert_eq!(link.other_preview, "雪");
    let from_b = f.col.note_links(b.id).await?;
    assert_eq!(from_b.len(), 1);
    assert!(!from_b[0].outgoing);
    assert_eq!(from_b[0].other_preview, "雨", "previews are plain text");
    assert!(matches!(
        f.col.link_notes(a.id, a.id, NoteLinkKind::Reference).await,
        Err(MataFfiError::InvalidInput { .. })
    ));
    assert!(
        !f.col
            .unlink_notes(b.id, a.id, NoteLinkKind::Prerequisite)
            .await?,
        "direction matters"
    );
    assert!(
        f.col
            .unlink_notes(a.id, b.id, NoteLinkKind::Prerequisite)
            .await?
    );
    assert!(f.col.note_links(a.id).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn card_template_editor_round_trip() -> Result<(), MataFfiError> {
    let f = with_basic("templates").await?;
    let note = f.add("山", "mountain").await?;
    let card = f.col.find_cards(format!("nid:{}", note.id)).await?[0];
    let before = f.col.render_card(card).await?;
    assert!(before.question_html.contains("山"));

    f.col
        .set_notetype_css(f.basic, ".card { color: teal; }".to_string())
        .await?;
    assert_eq!(f.col.notetype_css(f.basic).await?, ".card { color: teal; }");
    assert!(
        f.col.render_card(card).await?.css.contains("teal"),
        "the render cache picks up the new styling"
    );

    let nt = f
        .col
        .update_card_template(
            f.basic,
            0,
            CardTemplateInfo {
                name: "Recognition".to_string(),
                question_format: "Q: {{Front}}".to_string(),
                answer_format: "{{FrontSide}}<hr id=answer>{{Back}}".to_string(),
            },
        )
        .await?;
    assert_eq!(nt.templates[0].name, "Recognition");
    let shown = f.col.render_card(card).await?;
    assert!(shown.question_html.contains("Q: 山"));
    assert_eq!(shown.template_name, "Recognition");

    let nt = f
        .col
        .add_card_template(
            f.basic,
            CardTemplateInfo {
                name: "Recall".to_string(),
                question_format: "{{Back}}".to_string(),
                answer_format: "{{Front}}".to_string(),
            },
        )
        .await?;
    assert_eq!(nt.templates.len(), 2);
    let cards = f.col.find_cards(format!("nid:{}", note.id)).await?;
    assert_eq!(
        cards.len(),
        2,
        "the new card type makes a card for the note"
    );

    let nt = f.col.remove_card_template(f.basic, 0).await?;
    assert_eq!(nt.templates.len(), 1);
    assert_eq!(nt.templates[0].name, "Recall");
    let cards = f.col.find_cards(format!("nid:{}", note.id)).await?;
    assert_eq!(cards.len(), 1);
    assert!(
        f.col
            .render_card(cards[0])
            .await?
            .question_html
            .contains("mountain"),
        "the remaining card renders with the remaining card type"
    );
    assert!(matches!(
        f.col.remove_card_template(f.basic, 0).await,
        Err(MataFfiError::InvalidInput { .. })
    ));

    let renamed = f.col.rename_notetype(f.basic, "Vocab".to_string()).await?;
    assert_eq!(renamed.name, "Vocab");
    let copy = f
        .col
        .clone_notetype(f.basic, "Vocab copy".to_string())
        .await?;
    assert_ne!(copy.id, f.basic);
    assert_eq!(copy.templates, renamed.templates);
    assert_eq!(f.col.notetype_css(copy.id).await?, ".card { color: teal; }");
    let deleted = f.col.delete_notetype(f.basic).await?;
    assert_eq!(deleted.deleted_notes, 1);
    assert_eq!(deleted.deleted_cards, 1);
    let names: Vec<String> = f
        .col
        .notetypes()
        .await?
        .into_iter()
        .map(|n| n.name)
        .collect();
    assert!(names.contains(&"Vocab copy".to_string()));
    assert!(!names.contains(&"Vocab".to_string()));
    Ok(())
}

#[tokio::test]
async fn change_notetype_round_trip() -> Result<(), MataFfiError> {
    let f = with_basic("change-notetype").await?;
    let note = f.add("山", "mountain").await?;
    let two_way = f.col.clone_notetype(f.basic, "Two way".to_string()).await?;
    f.col
        .add_card_template(
            two_way.id,
            CardTemplateInfo {
                name: "Recall".to_string(),
                question_format: "{{Back}}".to_string(),
                answer_format: "{{Front}}".to_string(),
            },
        )
        .await?;
    let map = f.col.default_notetype_change(f.basic, two_way.id).await?;
    assert_eq!(
        map,
        NotetypeChangeMapInfo {
            fields: vec![Some(0), Some(1)],
            templates: Some(vec![Some(0), None]),
        }
    );
    let summary = f
        .col
        .change_notetype(vec![note.id], f.basic, two_way.id, map)
        .await?;
    assert_eq!(
        summary,
        ChangeNotetypeSummary {
            changed_notes: 1,
            removed_cards: 0,
            added_cards: 1,
        }
    );
    let moved = f
        .col
        .note(note.id)
        .await?
        .ok_or_else(|| MataFfiError::not_found("note"))?;
    assert_eq!(moved.notetype_id, two_way.id);
    assert_eq!(f.col.find_cards(format!("nid:{}", note.id)).await?.len(), 2);

    // Back to Basic with the fields swapped, keeping only the Recall card.
    let summary = f
        .col
        .change_notetype(
            vec![note.id],
            two_way.id,
            f.basic,
            NotetypeChangeMapInfo {
                fields: vec![Some(1), Some(0)],
                templates: Some(vec![Some(1)]),
            },
        )
        .await?;
    assert_eq!(summary.removed_cards, 1);
    let back = f
        .col
        .note(note.id)
        .await?
        .ok_or_else(|| MataFfiError::not_found("note"))?;
    assert_eq!(back.fields, vec!["mountain".to_string(), "山".to_string()]);
    let cards = f.col.find_cards(format!("nid:{}", note.id)).await?;
    assert_eq!(cards.len(), 1);
    assert!(
        f.col
            .render_card(cards[0])
            .await?
            .question_html
            .contains("mountain"),
        "the kept card renders with Basic's card type and the swapped fields"
    );
    assert!(matches!(
        f.col
            .change_notetype(
                vec![note.id],
                two_way.id,
                f.basic,
                NotetypeChangeMapInfo {
                    fields: vec![Some(0), Some(1)],
                    templates: Some(vec![Some(0)]),
                },
            )
            .await,
        Err(MataFfiError::InvalidInput { .. })
    ));
    Ok(())
}

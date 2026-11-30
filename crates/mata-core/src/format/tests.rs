use crate::collection::{ANKI_FIELD_SEPARATOR, CardFlag, Collection, NewNote, TemplateSpec};
use crate::error::MataResult;
use crate::format::conflicts::{ConflictPart, LostValue};
use crate::format::merge::{NoteConflictPart, Side};
use crate::platform::{DeterministicClock, DeterministicRng};
use crate::sync_support::{
    CollectionSnapshot, SyncCardRow, SyncChunkData, SyncNoteRow, apply_chunk_merging_pending,
    mark_synced,
};

struct Fixture {
    clock: DeterministicClock,
    rng: DeterministicRng,
    col: Collection,
    deck: i64,
    notetype: i64,
}

fn fixture() -> MataResult<Fixture> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut col = Collection::open_in_memory(&clock)?;
    let deck = col.create_deck("D", &clock)?.id;
    let notetype = col
        .create_notetype(
            "Two",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?
        .id;
    Ok(Fixture { clock, rng: DeterministicRng::from_seed(3), col, deck, notetype })
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| s.to_string()).collect()
}

impl Fixture {
    fn add(&mut self, fields: &[&str], tags: &[&str]) -> MataResult<(i64, i64)> {
        let fields = strings(fields);
        let tags = strings(tags);
        let (note, cards) = self.col.add_note(
            &NewNote {
                deck_id: self.deck,
                notetype_id: self.notetype,
                fields: &fields,
                tags: &tags,
                allow_duplicate: false,
            },
            &self.clock,
            &mut self.rng,
        )?;
        Ok((note.id, cards[0].id))
    }

    fn tick(&mut self) {
        self.clock.advance_ms(1_000);
    }

    fn sync_at(&mut self, usn: i64) -> MataResult<()> {
        mark_synced(&mut self.col, usn, self.clock.now_epoch_ms())
    }

    fn remote_note(&self, note_id: i64, fields: &[&str], tags: &str, mod_secs: i64, usn: i64) -> MataResult<SyncNoteRow> {
        let note = self.col.get_note(note_id)?.expect("note");
        Ok(SyncNoteRow {
            id: note_id,
            guid: note.guid,
            mid: note.notetype_id,
            mod_secs,
            usn,
            tags: tags.to_string(),
            flds: fields.join(&ANKI_FIELD_SEPARATOR.to_string()),
            sfld: fields[0].to_string(),
            csum: 0,
            flags: 0,
            data: String::new(),
        })
    }
}

use crate::platform::Clock;

#[test]
fn edits_and_deletes_are_kept_and_restorable() -> MataResult<()> {
    let mut f = fixture()?;
    let (note, _) = f.add(&["one", "uno"], &["a"])?;
    f.tick();
    f.col.update_note_fields(note, &strings(&["two", "dos"]), &f.clock)?;
    f.tick();
    f.col.update_note_fields(note, &strings(&["three", "tres"]), &f.clock)?;

    let history = f.col.note_history(note)?;
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].fields, strings(&["one", "uno"]));
    assert_eq!(history[1].fields, strings(&["two", "dos"]));

    f.tick();
    let restored = f.col.restore_note_revision(history[0].id, &f.clock)?;
    assert_eq!(restored.fields, strings(&["one", "uno"]));
    assert_eq!(restored.tags, strings(&["a"]));
    // Restoring is itself an edit: what it replaced is history now.
    assert_eq!(f.col.note_history(note)?.last().map(|r| r.fields.clone()), Some(strings(&["three", "tres"])));

    f.col.delete_notes(&[note], &f.clock)?;
    let deleted = f.col.deleted_notes()?;
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0].fields, strings(&["one", "uno"]));
    let (back, cards) = f.col.undelete_note(deleted[0].id, f.deck, &f.clock, &mut f.rng)?;
    assert_ne!(back.id, note);
    assert_eq!(back.fields, strings(&["one", "uno"]));
    assert_eq!(cards.len(), 1);
    f.col.sanity_check()?;
    Ok(())
}

#[test]
fn tag_only_and_unchanged_writes_record_once() -> MataResult<()> {
    let mut f = fixture()?;
    let (note, _) = f.add(&["x", "y"], &[])?;
    f.col.update_note_fields(note, &strings(&["x", "y"]), &f.clock)?;
    assert!(f.col.note_history(note)?.is_empty(), "an unchanged write is not a revision");
    f.col.add_tags(&[note], &strings(&["t"]), &f.clock)?;
    assert_eq!(f.col.note_history(note)?.len(), 1);
    Ok(())
}

#[test]
fn pruning_keeps_the_base_of_pending_notes() -> MataResult<()> {
    let mut f = fixture()?;
    let (note, _) = f.add(&["base", "b"], &[])?;
    f.sync_at(4)?;
    f.tick();
    f.col.update_note_fields(note, &strings(&["edit1", "b"]), &f.clock)?;
    f.tick();
    f.col.update_note_fields(note, &strings(&["edit2", "b"]), &f.clock)?;
    let pruned = f.col.prune_note_history(f.clock.now_epoch_secs() + 1)?;
    assert_eq!(pruned, 1);
    let left = f.col.note_history(note)?;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].fields, strings(&["base", "b"]));
    assert!(left[0].was_synced());
    Ok(())
}

#[test]
fn incoming_edit_of_another_field_merges_and_stays_pending() -> MataResult<()> {
    let mut f = fixture()?;
    let (note, _) = f.add(&["front", "back"], &["shared", "gone"])?;
    f.sync_at(4)?;
    f.tick();
    f.col.update_note_fields(note, &strings(&["front (local)", "back"]), &f.clock)?;
    f.col.add_tags(&[note], &strings(&["mine"]), &f.clock)?;
    // The server's version edited the other field, later, and removed a tag.
    let remote_mod = f.clock.now_epoch_secs() + 60;
    let remote = f.remote_note(note, &["front", "back (remote)"], " shared ", remote_mod, 5)?;
    apply_chunk_merging_pending(&mut f.col, &SyncChunkData { notes: vec![remote], ..SyncChunkData::default() })?;

    let merged = f.col.get_note(note)?.expect("note");
    assert_eq!(merged.fields, strings(&["front (local)", "back (remote)"]));
    assert_eq!(merged.tags, strings(&["mine", "shared"]));
    assert_eq!(merged.usn, -1, "the merge must be uploaded");
    assert!(f.col.sync_conflicts()?.is_empty());
    // Anki would have kept only the newer (remote) row; the base for the next merge is it.
    let base = crate::format::history::note_base(f.col.anki_connection(), note)?.expect("base");
    assert_eq!(base.fields, strings(&["front", "back (remote)"]));
    Ok(())
}

#[test]
fn same_field_collision_keeps_newer_and_records_the_loser() -> MataResult<()> {
    let mut f = fixture()?;
    let (note, _) = f.add(&["front", "back"], &[])?;
    f.sync_at(4)?;
    f.tick();
    f.col.update_note_fields(note, &strings(&["mine", "back"]), &f.clock)?;
    let remote_mod = f.clock.now_epoch_secs() + 60;
    let remote = f.remote_note(note, &["theirs", "back"], "", remote_mod, 5)?;
    apply_chunk_merging_pending(&mut f.col, &SyncChunkData { notes: vec![remote], ..SyncChunkData::default() })?;

    let note_now = f.col.get_note(note)?.expect("note");
    assert_eq!(note_now.fields, strings(&["theirs", "back"]));
    assert_eq!(note_now.usn, 5, "the incoming row won outright: nothing to upload");
    let conflicts = f.col.sync_conflicts()?;
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].part, ConflictPart::Note(NoteConflictPart::Field { ord: 0 }));
    assert_eq!(conflicts[0].kept, Side::Remote);
    match &conflicts[0].lost {
        LostValue::Note(lost) => assert_eq!(lost.fields, strings(&["mine", "back"])),
        other => panic!("{other:?}"),
    }
    f.col.dismiss_sync_conflict(conflicts[0].id)?;
    assert!(f.col.sync_conflicts()?.is_empty());
    Ok(())
}

#[test]
fn incoming_review_and_local_flag_both_survive() -> MataResult<()> {
    let mut f = fixture()?;
    let (_, card_id) = f.add(&["q", "a"], &[])?;
    f.sync_at(4)?;
    f.tick();
    f.col.set_card_flag(&[card_id], CardFlag::Red, &f.clock)?;
    let card = f.col.get_card(card_id)?.expect("card");
    let remote = SyncCardRow {
        id: card.id,
        nid: card.note_id,
        did: card.deck_id,
        ord: card.ord,
        mod_secs: card.mod_secs + 60,
        usn: 5,
        card_type: 2,
        queue: 2,
        due: 30,
        ivl: 4,
        factor: 2500,
        reps: 1,
        lapses: 0,
        left: 0,
        odue: 0,
        odid: 0,
        flags: 0,
        data: String::new(),
    };
    apply_chunk_merging_pending(&mut f.col, &SyncChunkData { cards: vec![remote], ..SyncChunkData::default() })?;
    let merged = f.col.get_card(card_id)?.expect("card");
    assert_eq!((merged.card_type, merged.queue, merged.due, merged.ivl), (2, 2, 30, 4));
    assert_eq!(merged.flags & 0b111, 1);
    assert_eq!(merged.usn, -1);
    assert!(f.col.sync_conflicts()?.is_empty());
    f.col.sanity_check()?;
    Ok(())
}

#[test]
fn snapshot_rolls_back_history_and_conflicts_too() -> MataResult<()> {
    let mut f = fixture()?;
    let (note, _) = f.add(&["front", "back"], &[])?;
    f.sync_at(4)?;
    f.tick();
    f.col.update_note_fields(note, &strings(&["mine", "back"]), &f.clock)?;
    let snapshot = CollectionSnapshot::take(&f.col)?;
    let remote = f.remote_note(note, &["theirs", "back"], "", f.clock.now_epoch_secs() + 60, 5)?;
    apply_chunk_merging_pending(&mut f.col, &SyncChunkData { notes: vec![remote], ..SyncChunkData::default() })?;
    assert_eq!(f.col.sync_conflicts()?.len(), 1);

    snapshot.restore(&mut f.col)?;
    assert!(f.col.sync_conflicts()?.is_empty());
    assert_eq!(f.col.get_note(note)?.expect("note").fields, strings(&["mine", "back"]));
    let base = crate::format::history::note_base(f.col.anki_connection(), note)?.expect("base");
    assert_eq!(base.fields, strings(&["front", "back"]));
    Ok(())
}

#[test]
fn conversion_gives_every_field_and_template_a_unique_id() -> MataResult<()> {
    let f = fixture()?;
    let conn = f.col.anki_connection();
    // As written by a client that predates field ids, with one id left in place that
    // the derived id for ord 0 would collide with.
    let kept = crate::collection::stable_schema_id(f.notetype, crate::collection::SchemaIdKind::Field, 0);
    let strip = |table: &str, ord: i64, id: Option<i64>| -> MataResult<()> {
        let blob: Vec<u8> = conn.query_row(
            &format!("SELECT config FROM {table} WHERE ntid = ?1 AND ord = ?2"),
            (f.notetype, ord),
            |r| r.get(0),
        )?;
        let encoded = if table == "fields" {
            let mut cfg = crate::schema_proto::decode_field_config(&blob)?;
            cfg.id = id;
            crate::schema_proto::encode_field_config(&cfg)
        } else {
            let (mut cfg, _) = crate::schema_proto::decode_template_config("", &blob)?;
            cfg.id = id;
            crate::schema_proto::encode_template_config(&cfg)
        };
        conn.execute(
            &format!("UPDATE {table} SET config = ?1 WHERE ntid = ?2 AND ord = ?3"),
            (encoded, f.notetype, ord),
        )?;
        Ok(())
    };
    strip("fields", 0, None)?;
    strip("fields", 1, Some(kept))?;
    strip("templates", 0, None)?;
    crate::format::convert(conn)?;
    crate::format::convert(conn)?;

    let nt = f.col.get_notetype(f.notetype)?.expect("notetype");
    let ids: Vec<i64> = nt.field_ids.iter().map(|id| id.expect("field id")).collect();
    assert_eq!(ids[1], kept, "existing ids are never changed");
    assert_ne!(ids[0], ids[1]);
    let template_blob: Vec<u8> =
        conn.query_row("SELECT config FROM templates WHERE ntid = ?1", [f.notetype], |r| r.get(0))?;
    assert!(crate::schema_proto::decode_template_config("", &template_blob)?.0.id.is_some());
    Ok(())
}

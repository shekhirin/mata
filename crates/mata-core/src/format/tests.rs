use crate::collection::{ANKI_FIELD_SEPARATOR, CardFlag, Collection, NewNote, TemplateSpec};
use crate::error::MataResult;
use crate::format::conflicts::{ConflictPart, LostValue};
use crate::format::merge::{NoteConflictPart, Side};
use crate::platform::{DeterministicClock, DeterministicRng};
use crate::sync_support::{
    CollectionSnapshot, SyncCardRow, SyncChunkData, SyncNoteRow, apply_chunk_merging_pending,
    mark_synced,
};

trait Must<T> {
    fn must(self, what: &str) -> MataResult<T>;
}

impl<T> Must<T> for Option<T> {
    fn must(self, what: &str) -> MataResult<T> {
        self.ok_or_else(|| crate::error::MataError::NotFound(what.to_string()))
    }
}

type Snapshot = (
    i64,
    Vec<(i64, String, String, i64, i64)>,
    Vec<(String, Vec<u8>)>,
);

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
    Ok(Fixture {
        clock,
        rng: DeterministicRng::from_seed(3),
        col,
        deck,
        notetype,
    })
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

    fn remote_note(
        &self,
        note_id: i64,
        fields: &[&str],
        tags: &str,
        mod_secs: i64,
        usn: i64,
    ) -> MataResult<SyncNoteRow> {
        let note = self.col.get_note(note_id)?.must("note")?;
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
    f.col
        .update_note_fields(note, &strings(&["two", "dos"]), &f.clock)?;
    f.tick();
    f.col
        .update_note_fields(note, &strings(&["three", "tres"]), &f.clock)?;

    let history = f.col.note_history(note)?;
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].fields, strings(&["one", "uno"]));
    assert_eq!(history[1].fields, strings(&["two", "dos"]));

    f.tick();
    let restored = f.col.restore_note_revision(history[0].id, &f.clock)?;
    assert_eq!(restored.fields, strings(&["one", "uno"]));
    assert_eq!(restored.tags, strings(&["a"]));
    // Restoring is itself an edit: what it replaced is history now.
    assert_eq!(
        f.col.note_history(note)?.last().map(|r| r.fields.clone()),
        Some(strings(&["three", "tres"]))
    );

    f.col.delete_notes(&[note], &f.clock)?;
    let deleted = f.col.deleted_notes()?;
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0].fields, strings(&["one", "uno"]));
    let (back, cards) = f
        .col
        .undelete_note(deleted[0].id, f.deck, &f.clock, &mut f.rng)?;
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
    f.col
        .update_note_fields(note, &strings(&["x", "y"]), &f.clock)?;
    assert!(
        f.col.note_history(note)?.is_empty(),
        "an unchanged write is not a revision"
    );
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
    f.col
        .update_note_fields(note, &strings(&["edit1", "b"]), &f.clock)?;
    f.tick();
    f.col
        .update_note_fields(note, &strings(&["edit2", "b"]), &f.clock)?;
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
    f.col
        .update_note_fields(note, &strings(&["front (local)", "back"]), &f.clock)?;
    f.col.add_tags(&[note], &strings(&["mine"]), &f.clock)?;
    // The server's version edited the other field, later, and removed a tag.
    let remote_mod = f.clock.now_epoch_secs() + 60;
    let remote = f.remote_note(note, &["front", "back (remote)"], " shared ", remote_mod, 5)?;
    apply_chunk_merging_pending(
        &mut f.col,
        &SyncChunkData {
            notes: vec![remote],
            ..SyncChunkData::default()
        },
    )?;

    let merged = f.col.get_note(note)?.must("note")?;
    assert_eq!(merged.fields, strings(&["front (local)", "back (remote)"]));
    assert_eq!(merged.tags, strings(&["mine", "shared"]));
    assert_eq!(merged.usn, -1, "the merge must be uploaded");
    assert!(f.col.sync_conflicts()?.is_empty());
    // Anki would have kept only the newer (remote) row; the base for the next merge is it.
    let base = crate::format::history::note_base(f.col.anki_connection(), note)?.must("base")?;
    assert_eq!(base.fields, strings(&["front", "back (remote)"]));
    Ok(())
}

#[test]
fn same_field_collision_keeps_newer_and_records_the_loser() -> MataResult<()> {
    let mut f = fixture()?;
    let (note, _) = f.add(&["front", "back"], &[])?;
    f.sync_at(4)?;
    f.tick();
    f.col
        .update_note_fields(note, &strings(&["mine", "back"]), &f.clock)?;
    let remote_mod = f.clock.now_epoch_secs() + 60;
    let remote = f.remote_note(note, &["theirs", "back"], "", remote_mod, 5)?;
    apply_chunk_merging_pending(
        &mut f.col,
        &SyncChunkData {
            notes: vec![remote],
            ..SyncChunkData::default()
        },
    )?;

    let note_now = f.col.get_note(note)?.must("note")?;
    assert_eq!(note_now.fields, strings(&["theirs", "back"]));
    assert_eq!(
        note_now.usn, 5,
        "the incoming row won outright: nothing to upload"
    );
    let conflicts = f.col.sync_conflicts()?;
    assert_eq!(conflicts.len(), 1);
    assert_eq!(
        conflicts[0].part,
        ConflictPart::Note(NoteConflictPart::Field { ord: 0 })
    );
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
    let card = f.col.get_card(card_id)?.must("card")?;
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
    apply_chunk_merging_pending(
        &mut f.col,
        &SyncChunkData {
            cards: vec![remote],
            ..SyncChunkData::default()
        },
    )?;
    let merged = f.col.get_card(card_id)?.must("card")?;
    assert_eq!(
        (merged.card_type, merged.queue, merged.due, merged.ivl),
        (2, 2, 30, 4)
    );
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
    f.col
        .update_note_fields(note, &strings(&["mine", "back"]), &f.clock)?;
    let snapshot = CollectionSnapshot::take(&f.col)?;
    let remote = f.remote_note(
        note,
        &["theirs", "back"],
        "",
        f.clock.now_epoch_secs() + 60,
        5,
    )?;
    apply_chunk_merging_pending(
        &mut f.col,
        &SyncChunkData {
            notes: vec![remote],
            ..SyncChunkData::default()
        },
    )?;
    assert_eq!(f.col.sync_conflicts()?.len(), 1);

    snapshot.restore(&mut f.col)?;
    assert!(f.col.sync_conflicts()?.is_empty());
    assert_eq!(
        f.col.get_note(note)?.must("note")?.fields,
        strings(&["mine", "back"])
    );
    let base = crate::format::history::note_base(f.col.anki_connection(), note)?.must("base")?;
    assert_eq!(base.fields, strings(&["front", "back"]));
    Ok(())
}

#[test]
fn conversion_gives_every_field_and_template_a_unique_id() -> MataResult<()> {
    let f = fixture()?;
    let conn = f.col.anki_connection();
    // As written by a client that predates field ids, with one id left in place that
    // the derived id for ord 0 would collide with.
    let kept =
        crate::collection::stable_schema_id(f.notetype, crate::collection::SchemaIdKind::Field, 0);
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

    let nt = f.col.get_notetype(f.notetype)?.must("notetype")?;
    let ids: Vec<i64> = nt
        .field_ids
        .iter()
        .map(|id| id.must("field id"))
        .collect::<MataResult<_>>()?;
    assert_eq!(ids[1], kept, "existing ids are never changed");
    assert_ne!(ids[0], ids[1]);
    let template_blob: Vec<u8> = conn.query_row(
        "SELECT config FROM templates WHERE ntid = ?1",
        [f.notetype],
        |r| r.get(0),
    )?;
    assert!(
        crate::schema_proto::decode_template_config("", &template_blob)?
            .0
            .id
            .is_some()
    );
    Ok(())
}

fn twin(f: &Fixture) -> MataResult<Collection> {
    let mut other = Collection::open_in_memory(&f.clock)?;
    let bytes = crate::sync_support::export_sqlite_bytes(&f.col)?;
    crate::sync_support::replace_from_sqlite_bytes(&mut other, &bytes)?;
    Ok(other)
}

fn notes_and_schema(col: &Collection) -> MataResult<Snapshot> {
    let conn = col.anki_connection();
    let scm = crate::format::schema::current_scm(conn)?;
    let mut stmt = conn.prepare("SELECT id, flds, sfld, mod, usn FROM notes ORDER BY id")?;
    let notes = stmt
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut stmt = conn.prepare("SELECT name, config FROM fields ORDER BY ntid, ord")?;
    let fields = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok((scm, notes, fields))
}

#[test]
fn schema_ops_replay_to_identical_collections() -> MataResult<()> {
    let mut f = fixture()?;
    let (note, _) = f.add(&["front", "back"], &[])?;
    f.sync_at(4)?;
    let peer = twin(&f)?;
    let ids = f.col.get_notetype(f.notetype)?.must("nt")?.field_ids;
    let back_id = ids[1].must("id")?;

    f.tick();
    f.col
        .add_field(f.notetype, "Notes", 1, &f.clock, &mut f.rng)?;
    f.tick();
    f.col
        .move_field(f.notetype, back_id, 0, &f.clock, &mut f.rng)?;
    let nt = f.col.get_notetype(f.notetype)?.must("nt")?;
    assert_eq!(nt.fields, strings(&["Back", "Front", "Notes"]));
    let moved = f.col.get_note(note)?.must("note")?;
    assert_eq!(moved.fields, strings(&["back", "front", ""]));
    assert_eq!(moved.usn, 4, "a re-layout is not an edit");
    assert!(f.col.note_history(note)?.is_empty());

    let ops = f.col.pending_schema_ops()?;
    assert_eq!(ops.len(), 2);
    for op in &ops {
        crate::format::schema::replay(
            peer.anki_connection(),
            op,
            crate::format::schema::NotetypeUsn::Keep,
            7,
            f.clock.now_epoch_ms(),
        )?;
    }
    let (scm_a, notes_a, fields_a) = notes_and_schema(&f.col)?;
    let (scm_b, notes_b, fields_b) = notes_and_schema(&peer)?;
    assert_eq!((scm_a, &notes_a, &fields_a), (scm_b, &notes_b, &fields_b));

    // Out of order, the op does not apply.
    let stale = twin(&f)?;
    let err = crate::format::schema::replay(
        stale.anki_connection(),
        &ops[0],
        crate::format::schema::NotetypeUsn::Keep,
        7,
        0,
    );
    assert!(err.is_err());
    let chain = crate::format::schema::chain_from(f.col.anki_connection(), ops[0].before_scm)?
        .must("chain")?;
    assert_eq!(chain, ops);
    f.col.sanity_check()?;
    peer.sanity_check()?;
    Ok(())
}

#[test]
fn replayed_schema_ops_keep_the_notetype_mtime() -> MataResult<()> {
    use crate::format::schema::{self, NotetypeUsn};
    let mut f = fixture()?;
    f.sync_at(4)?;
    let server = twin(&f)?;
    let notetype = f.notetype;
    let mtime = |col: &Collection| -> MataResult<i64> {
        Ok(col.anki_connection().query_row(
            "SELECT mtime_secs FROM notetypes WHERE id = ?1",
            [notetype],
            |r| r.get(0),
        )?)
    };
    let before = mtime(&server)?;
    f.tick();
    f.col
        .add_field(f.notetype, "Notes", 1, &f.clock, &mut f.rng)?;
    let made = mtime(&f.col)?;
    assert!(made > before);
    for op in f.col.pending_schema_ops()? {
        schema::replay(
            server.anki_connection(),
            &op,
            NotetypeUsn::Server,
            7,
            f.clock.now_epoch_ms(),
        )?;
    }
    // The author's upload, stamped `made`, must be strictly newer than the server's
    // copy, or Anki's sync swaps the two (each end takes the other's on a tie).
    assert_eq!(mtime(&server)?, before);
    assert_eq!(
        server.get_notetype(f.notetype)?.must("nt")?.fields,
        strings(&["Front", "Notes", "Back"])
    );
    server.sanity_check()?;
    Ok(())
}

#[test]
fn replayed_schema_ops_do_not_bump_collection_mod() -> MataResult<()> {
    use crate::format::schema::{self, NotetypeUsn};
    let mut f = fixture()?;
    f.sync_at(4)?;
    let peer = twin(&f)?;
    let server = twin(&f)?;
    let col_mod = |col: &Collection| -> MataResult<i64> {
        Ok(col
            .anki_connection()
            .query_row("SELECT mod FROM col WHERE id = 1", [], |r| r.get(0))?)
    };
    let before_peer = col_mod(&peer)?;
    let before_server = col_mod(&server)?;
    f.tick();
    f.col
        .add_field(f.notetype, "Notes", 1, &f.clock, &mut f.rng)?;
    let ops = f.col.pending_schema_ops()?;
    let later = f.clock.now_epoch_ms() + 60_000;
    for op in &ops {
        schema::replay(server.anki_connection(), op, NotetypeUsn::Server, 7, later)?;
        schema::replay(peer.anki_connection(), op, NotetypeUsn::Keep, 7, later)?;
    }
    assert_eq!(col_mod(&server)?, before_server);
    assert_eq!(col_mod(&peer)?, before_peer);
    assert_eq!(
        schema::current_scm(peer.anki_connection())?,
        schema::current_scm(f.col.anki_connection())?
    );
    Ok(())
}

#[test]
fn a_schema_op_that_does_not_advance_the_stamp_is_refused() -> MataResult<()> {
    use crate::format::schema::{self, NotetypeUsn, SchemaOp, SchemaOpRecord};
    let f = fixture()?;
    let peer = twin(&f)?;
    let scm = schema::current_scm(peer.anki_connection())?;
    for after_scm in [scm, scm - 1] {
        let op = SchemaOpRecord {
            id: format!("stuck-{after_scm}"),
            before_scm: scm,
            after_scm,
            op: SchemaOp::AddField {
                notetype_id: f.notetype,
                field_id: 1,
                name: "Stuck".into(),
                ord: 2,
            },
            mod_secs: 0,
        };
        assert!(schema::replay(peer.anki_connection(), &op, NotetypeUsn::Keep, 7, 0).is_err());
        assert_eq!(schema::current_scm(peer.anki_connection())?, scm);
        assert_eq!(
            peer.get_notetype(f.notetype)?.must("nt")?.fields,
            strings(&["Front", "Back"])
        );
    }
    peer.sanity_check()?;
    Ok(())
}

#[test]
fn removing_a_used_field_is_refused_and_rename_rewrites_templates() -> MataResult<()> {
    let mut f = fixture()?;
    let ids = f.col.get_notetype(f.notetype)?.must("nt")?.field_ids;
    let back = ids[1].must("id")?;
    assert!(
        f.col
            .remove_field(f.notetype, back, &f.clock, &mut f.rng)
            .is_err()
    );
    f.col.rename_field(f.notetype, back, "Answer", &f.clock)?;
    let nt = f.col.get_notetype(f.notetype)?.must("nt")?;
    assert_eq!(nt.fields, strings(&["Front", "Answer"]));
    assert_eq!(nt.templates[0].afmt, "{{Answer}}");
    assert!(
        f.col
            .rename_field(f.notetype, back, "a:b", &f.clock)
            .is_err()
    );
    let added = f
        .col
        .add_field(f.notetype, "Extra", 2, &f.clock, &mut f.rng)?;
    let extra = added.field_ids[2].must("id")?;
    let removed = f
        .col
        .remove_field(f.notetype, extra, &f.clock, &mut f.rng)?;
    assert_eq!(removed.fields, strings(&["Front", "Answer"]));
    Ok(())
}

fn exchange_page(
    device: &Collection,
    server: &Collection,
    budget: usize,
    now_ms: i64,
) -> MataResult<crate::format::exchange::Applied> {
    use crate::format::exchange;
    let (req, unsent) = exchange::request(
        device.anki_connection(),
        "test-server",
        budget,
        &mut exchange::Outbox::none(),
    )?;
    // Through JSON, as on the wire.
    let req: exchange::LayerRequest = serde_json::from_str(&serde_json::to_string(&req)?)?;
    let (resp, _) = exchange::serve(server.anki_connection(), &req, budget, now_ms)?;
    let resp: exchange::LayerResponse = serde_json::from_str(&serde_json::to_string(&resp)?)?;
    exchange::apply(
        device.anki_connection(),
        "test-server",
        &req,
        unsent,
        &resp,
        now_ms,
        &mut exchange::Outbox::none(),
    )
}

fn exchange(
    device: &Collection,
    server: &Collection,
    now_ms: i64,
) -> MataResult<crate::format::exchange::Applied> {
    exchange_page(device, server, usize::MAX / 2, now_ms)
}

#[test]
fn layer_exchange_carries_schema_ops_and_history_between_devices() -> MataResult<()> {
    let mut f = fixture()?;
    let (note, _) = f.add(&["front", "back"], &[])?;
    f.sync_at(4)?;
    let server = twin(&f)?;
    let other = twin(&f)?;
    let now = f.clock.now_epoch_ms();

    f.tick();
    f.col
        .update_note_fields(note, &strings(&["front v2", "back"]), &f.clock)?;
    f.col
        .add_field(f.notetype, "Notes", 2, &f.clock, &mut f.rng)?;
    let applied = exchange(&f.col, &server, now)?;
    assert!(applied.schema_in_sync);
    assert!(f.col.pending_schema_ops()?.is_empty());

    let applied = exchange(&other, &server, now)?;
    assert_eq!(applied.ops_replayed, 1);
    assert!(applied.schema_in_sync);
    assert_eq!(notes_and_schema(&other)?.2, notes_and_schema(&f.col)?.2);
    // The other device now holds the first device's history of the note.
    let history = other.note_history(note)?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].fields, strings(&["front", "back"]));
    // Exchanging again moves nothing.
    let again = exchange(&other, &server, now)?;
    assert_eq!((again.ops_replayed, again.rows_changed), (0, 0));
    Ok(())
}

#[test]
fn concurrent_schema_changes_still_need_a_full_sync() -> MataResult<()> {
    let mut f = fixture()?;
    f.sync_at(4)?;
    let server = twin(&f)?;
    let mut other = twin(&f)?;
    let now = f.clock.now_epoch_ms();
    f.tick();
    f.col.add_field(f.notetype, "A", 2, &f.clock, &mut f.rng)?;
    other.add_field(f.notetype, "B", 2, &f.clock, &mut f.rng)?;
    assert!(exchange(&f.col, &server, now)?.schema_in_sync);
    let applied = exchange(&other, &server, now)?;
    assert!(!applied.schema_in_sync);
    assert_eq!(
        other.pending_schema_ops()?.len(),
        1,
        "a refused op stays pending"
    );
    Ok(())
}

#[test]
fn small_budgets_page_rows_without_losing_any() -> MataResult<()> {
    let mut f = fixture()?;
    let mut notes = Vec::new();
    for i in 0..6 {
        notes.push(f.add(&[&format!("n{i}"), "b"], &[])?.0);
    }
    f.sync_at(4)?;
    let server = twin(&f)?;
    let other = twin(&f)?;
    let now = f.clock.now_epoch_ms();
    for (i, note) in notes.iter().enumerate() {
        f.tick();
        f.col
            .update_note_fields(*note, &strings(&[&format!("n{i} v2"), "b"]), &f.clock)?;
    }
    // Room for about one revision per message besides the envelope.
    let budget = 520;
    let mut rounds = 0;
    while exchange_page(&f.col, &server, budget, now)?.more {
        rounds += 1;
        assert!(rounds < 50);
    }
    assert!(
        rounds >= 2,
        "the budget must have forced paging, took {rounds}"
    );
    let mut rounds = 0;
    while exchange_page(&other, &server, budget, now)?.more {
        rounds += 1;
        assert!(rounds < 50);
    }
    for note in notes {
        assert_eq!(other.note_history(note)?.len(), 1, "note {note}");
    }
    Ok(())
}

#[test]
fn field_types_and_links_replicate_last_writer_wins() -> MataResult<()> {
    use crate::format::field_types::FieldKind;
    use crate::format::links::LinkKind;
    let mut f = fixture()?;
    let (a, _) = f.add(&["a", "1"], &[])?;
    let (b, _) = f.add(&["b", "2"], &[])?;
    f.sync_at(4)?;
    let server = twin(&f)?;
    let mut other = twin(&f)?;
    let now = f.clock.now_epoch_ms();
    let back = f.col.get_notetype(f.notetype)?.must("nt")?.field_ids[1].must("id")?;

    f.tick();
    f.col
        .set_field_kind(f.notetype, back, &FieldKind::Audio, &f.clock)?;
    f.col.link_notes(a, b, LinkKind::Sibling, &f.clock)?;
    exchange(&f.col, &server, now)?;
    exchange(&other, &server, now)?;
    assert_eq!(
        other.field_kinds(f.notetype)?,
        f.col.field_kinds(f.notetype)?
    );
    assert_eq!(other.note_links(a)?, f.col.note_links(a)?);
    assert_eq!(other.note_links(a)?.len(), 1);

    // A later change on the other device wins on both.
    f.tick();
    f.tick();
    other.set_field_kind(f.notetype, back, &FieldKind::Image, &f.clock)?;
    exchange(&other, &server, now)?;
    exchange(&f.col, &server, now)?;
    assert_eq!(
        f.col.field_kinds(f.notetype)?,
        other.field_kinds(f.notetype)?
    );
    assert!(format!("{:?}", f.col.field_kinds(f.notetype)?).contains("Image"));
    Ok(())
}

#[test]
fn same_second_lww_edits_advance_mod_and_replicate() -> MataResult<()> {
    use crate::format::field_types::FieldKind;
    use crate::format::links::LinkKind;
    let mut f = fixture()?;
    let (a, _) = f.add(&["a", "1"], &[])?;
    let (b, _) = f.add(&["b", "2"], &[])?;
    f.sync_at(4)?;
    let server = twin(&f)?;
    let mut other = twin(&f)?;
    let now = f.clock.now_epoch_ms();
    let back = f.col.get_notetype(f.notetype)?.must("nt")?.field_ids[1].must("id")?;

    // Device A sets Image and syncs; Device B receives it, then edits to Audio in the
    // exact same second. Without monotonic `mod`, Audio would lose the tie-break to Image.
    f.col
        .set_field_kind(f.notetype, back, &FieldKind::Image, &f.clock)?;
    exchange(&f.col, &server, now)?;
    exchange(&other, &server, now)?;
    other.set_field_kind(f.notetype, back, &FieldKind::Audio, &f.clock)?;
    exchange(&other, &server, now)?;
    assert_eq!(server.field_kinds(f.notetype)?[1].kind, FieldKind::Audio);
    assert_eq!(other.field_kinds(f.notetype)?[1].kind, FieldKind::Audio);

    // Clearing in the same second also outranks the live row.
    assert!(other.clear_field_kind(f.notetype, back, &f.clock)?);
    exchange(&other, &server, now)?;
    assert_eq!(server.field_kinds(f.notetype)?[1].kind, FieldKind::Html);
    assert_eq!(other.field_kinds(f.notetype)?[1].kind, FieldKind::Html);

    // Links: link, sync, unlink, sync, re-link all in the same second.
    f.col.link_notes(a, b, LinkKind::Sibling, &f.clock)?;
    exchange(&f.col, &server, now)?;
    exchange(&other, &server, now)?;
    assert!(other.unlink_notes(a, b, LinkKind::Sibling, &f.clock)?);
    exchange(&other, &server, now)?;
    assert!(server.note_links(a)?.is_empty());
    other.link_notes(a, b, LinkKind::Sibling, &f.clock)?;
    exchange(&other, &server, now)?;
    assert_eq!(server.note_links(a)?.len(), 1);
    assert_eq!(other.note_links(a)?.len(), 1);
    Ok(())
}

#[test]
fn step_counts_replicate_across_devices() -> MataResult<()> {
    use crate::{DeckQueueCounts, DeckStepCounts, StepCounts};
    let mut f = fixture()?;
    let (_, cards_a) = f.add(&["a", "1"], &[])?;
    let (_, cards_b) = f.add(&["b", "2"], &[])?;
    f.sync_at(4)?;
    let server = twin(&f)?;
    let mut other = twin(&f)?;
    let now = f.clock.now_epoch_ms();

    let s1 = StepCounts {
        revlog_id: now + 100,
        new_count: 10,
        learn_count: 1,
        review_count: 25,
    };
    let s2 = StepCounts {
        revlog_id: now + 200,
        new_count: 9,
        learn_count: 2,
        review_count: 24,
    };
    let _ = (cards_a, cards_b);
    f.col.record_step_counts(s1)?;
    let s2_decks = [
        DeckQueueCounts {
            deck_id: 1,
            new_count: 9,
            learn_count: 0,
            review_count: 20,
        },
        DeckQueueCounts {
            deck_id: 7,
            new_count: 0,
            learn_count: 2,
            review_count: 4,
        },
    ];
    other.record_step_counts_with_decks(s2, &s2_decks)?;

    exchange(&f.col, &server, now)?;
    exchange(&other, &server, now)?;
    exchange(&f.col, &server, now)?;

    let expected = vec![s1, s2];
    let expected_decks = vec![DeckStepCounts {
        revlog_id: s2.revlog_id,
        decks: s2_decks.to_vec(),
    }];
    for col in [&server, &f.col, &other] {
        assert_eq!(col.step_counts_in_range(now, now + 1_000)?, expected);
        assert_eq!(
            col.deck_step_counts_in_range(now, now + 1_000)?,
            expected_decks
        );
    }
    Ok(())
}

#[test]
fn server_restamps_winning_row_for_losing_sender_and_client_keeps_pending_lusn() -> MataResult<()> {
    use crate::format::field_types::FieldKind;
    use crate::format::replicate;
    let mut f = fixture()?;
    f.add(&["a", "1"], &[])?;
    f.sync_at(4)?;
    let server = twin(&f)?;
    let other = twin(&f)?;
    let now = f.clock.now_epoch_ms();
    let back = f.col.get_notetype(f.notetype)?.must("nt")?.field_ids[1].must("id")?;

    // Sync Image to server and to `other` so `other`'s watermark is past Image's lusn.
    f.col
        .set_field_kind(f.notetype, back, &FieldKind::Image, &f.clock)?;
    exchange(&f.col, &server, now)?;
    exchange(&other, &server, now)?;

    // Put a losing pending row on `other` with the same `mod` as server's Image.
    other.anki_connection().execute(
        "UPDATE mata.field_types SET kind = ?1, lusn = -1 WHERE field_id = ?2",
        (serde_json::to_string(&FieldKind::Audio)?, back),
    )?;
    // Exchanging must re-stamp the server's winning Image row and converge `other`.
    exchange(&other, &server, now)?;
    assert_eq!(server.field_kinds(f.notetype)?[1].kind, FieldKind::Image);
    assert_eq!(other.field_kinds(f.notetype)?[1].kind, FieldKind::Image);

    // Client-side `apply_rows` must NOT overwrite a winning unsent local row's `lusn = -1`.
    let server_row = replicate::rows_after(
        server.anki_connection(),
        replicate::Cursor::default(),
        usize::MAX / 2,
    )?
    .rows;
    f.tick();
    f.col
        .set_field_kind(f.notetype, back, &FieldKind::Audio, &f.clock)?;
    replicate::apply_rows(f.col.anki_connection(), &server_row, 99)?;
    let lusn: i64 = f.col.anki_connection().query_row(
        "SELECT lusn FROM mata.field_types WHERE field_id = ?1",
        [back],
        |r| r.get(0),
    )?;
    assert_eq!(lusn, -1, "client's winning local edit must remain pending");
    Ok(())
}

mod entropy {
    use super::*;
    use crate::format::entropy::{self, AnkiTable, Divergence, RowKey, RowRef};
    use crate::format::exchange::{self, Outbox};

    /// As after a real sync: rows stamped with the session's usn, both sides' `col.usn`
    /// one past it.
    fn synced_pair(f: &mut Fixture) -> MataResult<Collection> {
        f.sync_at(4)?;
        f.col
            .anki_connection()
            .execute("UPDATE col SET usn = 5", [])?;
        twin(f)
    }

    fn check(device: &Collection, server: &Collection, budget: usize) -> MataResult<Divergence> {
        let digest = entropy::digest(device.anki_connection())?;
        // Through JSON, as on the wire.
        let digest: entropy::Digest = serde_json::from_str(&serde_json::to_string(&digest)?)?;
        let divergence = entropy::diverging(server.anki_connection(), &digest, budget)?;
        Ok(serde_json::from_str(&serde_json::to_string(&divergence)?)?)
    }

    fn usn(col: &Collection, sql: &str, id: i64) -> MataResult<i64> {
        Ok(col.anki_connection().query_row(sql, [id], |r| r.get(0))?)
    }

    fn note_ref(id: i64) -> RowRef {
        RowRef {
            table: AnkiTable::Notes,
            key: RowKey::Id(id),
            grave: false,
        }
    }

    /// The whole check through the layer exchange, as the client runs it after a sync.
    fn exchange_checked(
        device: &Collection,
        server: &Collection,
        now_ms: i64,
    ) -> MataResult<(usize, usize)> {
        let mut outbox = Outbox::check(device.anki_connection())?;
        let mut repaired = 0;
        let mut rounds = 0;
        loop {
            rounds += 1;
            let (req, unsent) = exchange::request(
                device.anki_connection(),
                "test-server",
                usize::MAX / 2,
                &mut outbox,
            )?;
            let req: exchange::LayerRequest = serde_json::from_str(&serde_json::to_string(&req)?)?;
            let (resp, _) =
                exchange::serve(server.anki_connection(), &req, usize::MAX / 2, now_ms)?;
            let resp: exchange::LayerResponse =
                serde_json::from_str(&serde_json::to_string(&resp)?)?;
            let applied = exchange::apply(
                device.anki_connection(),
                "test-server",
                &req,
                unsent,
                &resp,
                now_ms,
                &mut outbox,
            )?;
            repaired += applied.rows_repaired;
            if !applied.more {
                return Ok((repaired, rounds));
            }
        }
    }

    #[test]
    fn agreeing_sides_cost_only_the_digest() -> MataResult<()> {
        let mut f = fixture()?;
        for i in 0..20 {
            f.add(&[&format!("n{i}"), "b"], &["t"])?;
        }
        let server = synced_pair(&mut f)?;
        assert_eq!(
            entropy::digest(f.col.anki_connection())?,
            entropy::digest(server.anki_connection())?
        );
        let divergence = check(&f.col, &server, usize::MAX / 2)?;
        assert!(divergence.complete);
        assert!(divergence.tables.is_empty(), "{divergence:?}");
        assert_eq!(
            exchange_checked(&f.col, &server, f.clock.now_epoch_ms())?,
            (0, 1)
        );
        Ok(())
    }

    #[test]
    fn usn_alone_does_not_diverge() -> MataResult<()> {
        let mut f = fixture()?;
        f.add(&["a", "b"], &[])?;
        let server = synced_pair(&mut f)?;
        server
            .anki_connection()
            .execute("UPDATE notes SET usn = 2", [])?;
        assert!(check(&f.col, &server, usize::MAX / 2)?.tables.is_empty());
        Ok(())
    }

    #[test]
    fn a_newer_server_copy_is_restamped_for_download() -> MataResult<()> {
        let mut f = fixture()?;
        let (note, _) = f.add(&["a", "b"], &[])?;
        let server = synced_pair(&mut f)?;
        server.anki_connection().execute(
            "UPDATE notes SET flds = 'x', mod = mod + 10, usn = 3 WHERE id = ?1",
            [note],
        )?;
        let divergence = check(&f.col, &server, usize::MAX / 2)?;
        let reconciled = entropy::reconcile(f.col.anki_connection(), &divergence, 0)?;
        assert_eq!(reconciled.marked_pending, 0);
        assert_eq!(reconciled.restamp, vec![note_ref(note)]);
        assert_eq!(
            entropy::restamp(server.anki_connection(), &reconciled.restamp, 0)?,
            1
        );
        // The usn the next session stamps with, which the device's next sync asks after.
        assert_eq!(
            usn(&server, "SELECT usn FROM notes WHERE id = ?1", note)?,
            5
        );
        // Re-stamping again changes nothing.
        assert_eq!(
            entropy::restamp(server.anki_connection(), &reconciled.restamp, 0)?,
            0
        );
        Ok(())
    }

    #[test]
    fn a_newer_device_copy_is_marked_for_upload() -> MataResult<()> {
        let mut f = fixture()?;
        let (note, _) = f.add(&["a", "b"], &[])?;
        let server = synced_pair(&mut f)?;
        f.col.anki_connection().execute(
            "UPDATE notes SET flds = 'x', mod = mod + 10 WHERE id = ?1",
            [note],
        )?;
        let mod_before: i64 =
            f.col
                .anki_connection()
                .query_row("SELECT mod FROM col", [], |r| r.get(0))?;
        let divergence = check(&f.col, &server, usize::MAX / 2)?;
        let reconciled = entropy::reconcile(f.col.anki_connection(), &divergence, 0)?;
        assert_eq!(
            (reconciled.marked_pending, reconciled.restamp.len()),
            (1, 0)
        );
        assert_eq!(
            usn(&f.col, "SELECT usn FROM notes WHERE id = ?1", note)?,
            -1
        );
        let mod_after: i64 = f
            .col
            .anki_connection()
            .query_row("SELECT mod FROM col", [], |r| r.get(0))?;
        assert!(
            mod_after > mod_before,
            "a pending row is a change the next sync must see"
        );
        // Now pending, the row is out of the digest and no longer repaired.
        let reconciled = entropy::reconcile(
            f.col.anki_connection(),
            &check(&f.col, &server, usize::MAX / 2)?,
            0,
        )?;
        assert_eq!(
            (reconciled.marked_pending, reconciled.restamp.len()),
            (0, 0)
        );
        Ok(())
    }

    #[test]
    fn a_tie_goes_to_the_server() -> MataResult<()> {
        let mut f = fixture()?;
        let (note, card) = f.add(&["a", "b"], &[])?;
        let server = synced_pair(&mut f)?;
        server
            .anki_connection()
            .execute("UPDATE notes SET flds = 'x' WHERE id = ?1", [note])?;
        f.col
            .anki_connection()
            .execute("UPDATE cards SET ivl = 9 WHERE id = ?1", [card])?;
        let reconciled = entropy::reconcile(
            f.col.anki_connection(),
            &check(&f.col, &server, usize::MAX / 2)?,
            0,
        )?;
        assert_eq!(reconciled.marked_pending, 0);
        assert_eq!(
            reconciled.restamp,
            vec![
                note_ref(note),
                RowRef {
                    table: AnkiTable::Cards,
                    key: RowKey::Id(card),
                    grave: false
                }
            ]
        );
        Ok(())
    }

    #[test]
    fn missing_rows_are_found_on_either_side() -> MataResult<()> {
        let mut f = fixture()?;
        let (kept_by_device, _) = f.add(&["a", "b"], &[])?;
        let (kept_by_server, _) = f.add(&["c", "d"], &[])?;
        let server = synced_pair(&mut f)?;
        server
            .anki_connection()
            .execute("DELETE FROM notes WHERE id = ?1", [kept_by_device])?;
        f.col
            .anki_connection()
            .execute("DELETE FROM notes WHERE id = ?1", [kept_by_server])?;
        let reconciled = entropy::reconcile(
            f.col.anki_connection(),
            &check(&f.col, &server, usize::MAX / 2)?,
            0,
        )?;
        assert_eq!(reconciled.marked_pending, 1);
        assert_eq!(
            usn(
                &f.col,
                "SELECT usn FROM notes WHERE id = ?1",
                kept_by_device
            )?,
            -1
        );
        assert_eq!(reconciled.restamp, vec![note_ref(kept_by_server)]);
        Ok(())
    }

    #[test]
    fn a_deletion_the_device_missed_is_restamped() -> MataResult<()> {
        let mut f = fixture()?;
        let (note, _) = f.add(&["a", "b"], &[])?;
        let mut server = synced_pair(&mut f)?;
        server.delete_notes(&[note], &f.clock)?;
        server
            .anki_connection()
            .execute("UPDATE graves SET usn = 3", [])?;
        server
            .anki_connection()
            .execute("UPDATE cards SET usn = 3 WHERE usn = -1", [])?;
        let reconciled = entropy::reconcile(
            f.col.anki_connection(),
            &check(&f.col, &server, usize::MAX / 2)?,
            0,
        )?;
        assert!(reconciled.restamp.contains(&RowRef {
            table: AnkiTable::Notes,
            key: RowKey::Id(note),
            grave: true
        }));
        assert!(
            reconciled.restamp.iter().all(|r| r.grave),
            "{:?}",
            reconciled.restamp
        );
        assert_eq!(reconciled.marked_pending, 0);
        let restamped = entropy::restamp(server.anki_connection(), &reconciled.restamp, 0)?;
        assert_eq!(restamped, reconciled.restamp.len());
        assert_eq!(
            usn(
                &server,
                "SELECT usn FROM graves WHERE oid = ?1 AND type = 1",
                note
            )?,
            5
        );
        Ok(())
    }

    #[test]
    fn rows_changed_since_the_sync_are_left_alone() -> MataResult<()> {
        let mut f = fixture()?;
        let (pending, _) = f.add(&["a", "b"], &[])?;
        let (stamped_later, _) = f.add(&["c", "d"], &[])?;
        let (unstamped, _) = f.add(&["e", "f"], &[])?;
        let server = synced_pair(&mut f)?;
        f.tick();
        f.col
            .update_note_fields(pending, &strings(&["a2", "b"]), &f.clock)?;
        let conn = server.anki_connection();
        // Another device's sync, after this one's.
        conn.execute(
            "UPDATE notes SET flds = 'x', mod = mod + 10, usn = 5 WHERE id = ?1",
            [stamped_later],
        )?;
        conn.execute(
            "UPDATE notes SET flds = 'y', mod = mod + 10, usn = -1 WHERE id = ?1",
            [unstamped],
        )?;
        let divergence = check(&f.col, &server, usize::MAX / 2)?;
        assert!(!divergence.tables.is_empty());
        let reconciled = entropy::reconcile(f.col.anki_connection(), &divergence, 0)?;
        assert_eq!(
            (reconciled.marked_pending, reconciled.restamp.len()),
            (0, 0)
        );
        Ok(())
    }

    #[test]
    fn the_layer_exchange_repairs_in_a_second_round() -> MataResult<()> {
        let mut f = fixture()?;
        let (note, _) = f.add(&["a", "b"], &[])?;
        let server = synced_pair(&mut f)?;
        server.anki_connection().execute(
            "UPDATE notes SET flds = 'x', mod = mod + 10, usn = 3 WHERE id = ?1",
            [note],
        )?;
        let mod_before: i64 =
            server
                .anki_connection()
                .query_row("SELECT mod FROM col", [], |r| r.get(0))?;
        let now = f.clock.now_epoch_ms();
        assert_eq!(exchange_checked(&f.col, &server, now)?, (1, 2));
        assert_eq!(
            usn(&server, "SELECT usn FROM notes WHERE id = ?1", note)?,
            5
        );
        let mod_after: i64 =
            server
                .anki_connection()
                .query_row("SELECT mod FROM col", [], |r| r.get(0))?;
        assert!(
            mod_after > mod_before,
            "the device's next sync must not be a no-change one"
        );
        Ok(())
    }

    #[test]
    fn small_budgets_list_what_fits_and_say_so() -> MataResult<()> {
        let mut f = fixture()?;
        let mut notes = Vec::new();
        for i in 0..30 {
            notes.push(f.add(&[&format!("n{i}"), "b"], &[])?.0);
        }
        let server = synced_pair(&mut f)?;
        for note in &notes {
            server
                .anki_connection()
                .execute("UPDATE notes SET flds = 'x' WHERE id = ?1", [note])?;
        }
        let full = check(&f.col, &server, usize::MAX / 2)?;
        assert!(full.complete);
        let first = full
            .tables
            .first()
            .must("a listing")?
            .listed
            .first()
            .must("a bucket")?;
        let one_bucket = serde_json::to_vec(&Divergence {
            tables: vec![entropy::TableListing {
                table: AnkiTable::Notes,
                buckets: 0,
                listed: vec![first.clone()],
            }],
            complete: false,
        })?
        .len()
            + 64;
        let part = check(&f.col, &server, one_bucket)?;
        assert!(!part.complete);
        assert!(serde_json::to_vec(&part)?.len() <= one_bucket);
        assert!(!part.tables.is_empty());
        assert!(
            check(&f.col, &server, 16).is_err(),
            "a bucket that fits no message is an error"
        );
        Ok(())
    }

    #[test]
    fn duplicated_tables_and_bucketless_digests_are_refused() -> MataResult<()> {
        let mut f = fixture()?;
        let server = synced_pair(&mut f)?;
        let mut digest = entropy::digest(f.col.anki_connection())?;
        let mut twice = digest.clone();
        twice.tables.push(twice.tables[0].clone());
        assert!(entropy::diverging(server.anki_connection(), &twice, usize::MAX / 2).is_err());
        digest.tables[0].buckets.clear();
        assert!(entropy::diverging(server.anki_connection(), &digest, usize::MAX / 2).is_err());
        Ok(())
    }
}

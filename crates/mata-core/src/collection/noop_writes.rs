//! Edits that leave a row as it was must not write it: every pending (`usn = -1`) row is
//! uploaded on the next sync, and `mata.note_revisions` would grow with copies of
//! unchanged content (forums 66688/53751, ankitects/anki#5414).

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::platform::{DeterministicClock, DeterministicRng};
    use crate::{NewNote, TemplateSpec};

    /// A usn a completed sync would have stamped; anything else than this after an
    /// edit means the row was written.
    const SYNCED_USN: i64 = 5;
    const SYNCED_TABLES: [&str; 7] = [
        "notes",
        "cards",
        "decks",
        "deck_config",
        "notetypes",
        "config",
        "tags",
    ];

    struct Fixture {
        col: Collection,
        clock: DeterministicClock,
        note_id: i64,
        card_id: i64,
    }

    fn synced_note() -> MataResult<Fixture> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut col = Collection::open_in_memory(&clock)?;
        let nt = col.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        let (note, cards) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["front".to_string(), "back".to_string()],
                tags: &["kept".to_string()],
                allow_duplicate: true,
            },
            &clock,
            &mut DeterministicRng::from_seed(7),
        )?;
        let mut fixture = Fixture {
            col,
            clock,
            note_id: note.id,
            card_id: cards[0].id,
        };
        mark_synced(&mut fixture)?;
        Ok(fixture)
    }

    fn mark_synced(f: &mut Fixture) -> MataResult<()> {
        for table in SYNCED_TABLES {
            f.col
                .anki_conn
                .execute(&format!("UPDATE {table} SET usn = ?1"), [SYNCED_USN])?;
        }
        f.col.anki_conn.execute("DELETE FROM graves", [])?;
        // Later edits must not be hidden by sharing the sync's second.
        f.clock.advance_ms(60_000);
        Ok(())
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Footprint {
        pending_rows: i64,
        col_mod: i64,
        note_mod: i64,
        card_mod: i64,
        revlog_rows: i64,
        graves: i64,
        note_revisions: i64,
    }

    fn footprint(f: &Fixture) -> MataResult<Footprint> {
        let conn = &f.col.anki_conn;
        let count = |sql: &str| -> MataResult<i64> { Ok(conn.query_row(sql, [], |r| r.get(0))?) };
        let mut pending_rows = 0;
        for table in SYNCED_TABLES {
            pending_rows += count(&format!(
                "SELECT COUNT(*) FROM {table} WHERE usn != {SYNCED_USN}"
            ))?;
        }
        Ok(Footprint {
            pending_rows,
            col_mod: count("SELECT mod FROM col")?,
            note_mod: conn.query_row("SELECT mod FROM notes WHERE id = ?1", [f.note_id], |r| {
                r.get(0)
            })?,
            card_mod: conn.query_row("SELECT mod FROM cards WHERE id = ?1", [f.card_id], |r| {
                r.get(0)
            })?,
            revlog_rows: count("SELECT COUNT(*) FROM revlog")?,
            graves: count("SELECT COUNT(*) FROM graves")?,
            note_revisions: count("SELECT COUNT(*) FROM mata.note_revisions")?,
        })
    }

    fn assert_untouched(f: &Fixture, before: &Footprint, action: &str) -> MataResult<()> {
        let after = footprint(f)?;
        assert_eq!(
            &after, before,
            "{action} wrote rows although nothing changed"
        );
        assert_eq!(after.pending_rows, 0, "{action}");
        assert_eq!(after.revlog_rows, 0, "{action}");
        Ok(())
    }

    #[test]
    fn identical_note_edits_are_not_written() -> MataResult<()> {
        let mut f = synced_note()?;
        let before = footprint(&f)?;
        let fields = ["front".to_string(), "back".to_string()];
        let note = f.col.update_note_fields(f.note_id, &fields, &f.clock)?;
        assert_eq!(note.usn, SYNCED_USN);
        assert_untouched(&f, &before, "update_note_fields")?;
        f.col
            .add_tags(&[f.note_id], &["KEPT".to_string()], &f.clock)?;
        assert_untouched(&f, &before, "add_tags")?;
        f.col
            .remove_tags(&[f.note_id], &["absent".to_string()], &f.clock)?;
        assert_untouched(&f, &before, "remove_tags")?;

        // Positive space: a real edit is written and recorded.
        let changed = ["front".to_string(), "changed".to_string()];
        let note = f.col.update_note_fields(f.note_id, &changed, &f.clock)?;
        assert_eq!(note.usn, -1);
        let after = footprint(&f)?;
        assert_eq!(after.pending_rows, 1);
        assert!(after.note_mod > before.note_mod);
        assert!(after.note_revisions > before.note_revisions);
        Ok(())
    }

    #[test]
    fn restoring_the_current_revision_is_not_written() -> MataResult<()> {
        let mut f = synced_note()?;
        let changed = ["front".to_string(), "changed".to_string()];
        f.col.update_note_fields(f.note_id, &changed, &f.clock)?;
        let original = f
            .col
            .note_history(f.note_id)?
            .into_iter()
            .find(|r| r.fields[1] == "back")
            .ok_or_else(|| MataError::NotFound("synced revision".to_string()))?;
        assert_eq!(
            f.col.restore_note_revision(original.id, &f.clock)?.fields[1],
            "back"
        );
        mark_synced(&mut f)?;

        let before = footprint(&f)?;
        let note = f.col.restore_note_revision(original.id, &f.clock)?;
        assert_eq!(note.usn, SYNCED_USN);
        assert_untouched(&f, &before, "restore_note_revision")
    }

    #[test]
    fn card_state_edits_to_the_current_state_are_not_written() -> MataResult<()> {
        let mut f = synced_note()?;
        let id = f.card_id;
        let before = footprint(&f)?;
        assert_eq!(f.col.set_card_flag(&[id], CardFlag::None, &f.clock)?, 0);
        assert_eq!(f.col.restore_cards(&[id], &f.clock)?, 0);
        assert_untouched(&f, &before, "flag/restore")?;

        assert_eq!(f.col.suspend_cards(&[id], &f.clock)?, 1);
        mark_synced(&mut f)?;
        let before = footprint(&f)?;
        assert_eq!(f.col.suspend_cards(&[id], &f.clock)?, 0);
        assert_eq!(f.col.bury_cards(&[id], &f.clock)?, 0);
        assert_untouched(&f, &before, "suspend/bury")
    }

    #[test]
    fn deck_edits_to_the_current_state_are_not_written() -> MataResult<()> {
        let mut f = synced_note()?;
        let before = footprint(&f)?;
        f.col.rename_deck(1, "Default", &f.clock)?;
        assert_eq!(f.col.reparent_decks(&[1], None, &f.clock)?, 0);
        f.col.set_deck_new_limit(1, None, &f.clock)?;
        assert_untouched(&f, &before, "deck edits")
    }
}

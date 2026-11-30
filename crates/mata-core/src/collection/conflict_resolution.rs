//! Taking back the side a sync merge dropped ([`crate::format::conflicts`]).
//!
//! The lost value is applied as a new local edit rather than by rewriting the merge, so
//! it is itself recorded in history and reaches every peer through the next sync, Anki
//! clients included.

use super::card_states::{QUEUE_SCHED_BURIED, QUEUE_SUSPENDED, QUEUE_USER_BURIED};
use super::decks::get_deck_row;
use super::{CardFlag, CardRecord, Collection};
use crate::error::{MataError, MataResult};
use crate::format::conflicts::{ConflictPart, LostValue, SyncConflict};
use crate::format::merge::{CardPart, NoteConflictPart, NoteContent};
use crate::platform::Clock;

/// Whether [`Collection::take_lost_value`] can apply this part. A lost schedule cannot:
/// the review log keeps every answer from both sides and the scheduler derives the next
/// due date from it, so the losing side's due date is not an edit to bring back.
pub fn conflict_restorable(part: &ConflictPart) -> bool {
    !matches!(part, ConflictPart::Card(CardPart::Schedule))
}

impl Collection {
    pub fn sync_conflict(&self, conflict_id: i64) -> MataResult<SyncConflict> {
        self.sync_conflicts()?
            .into_iter()
            .find(|c| c.id == conflict_id)
            .ok_or_else(|| MataError::NotFound(format!("sync conflict {conflict_id}")))
    }

    /// Applies the value a sync dropped as a new edit, then dismisses the conflict.
    pub fn take_lost_value(&mut self, conflict_id: i64, clock: &dyn Clock) -> MataResult<()> {
        let conflict = self.sync_conflict(conflict_id)?;
        match (&conflict.part, &conflict.lost) {
            (ConflictPart::Note(part), LostValue::Note(lost)) => {
                self.take_lost_note(conflict.entity_id, part, lost, clock)?
            }
            (ConflictPart::Card(part), LostValue::Card(lost)) => {
                self.take_lost_card(conflict.entity_id, *part, lost, clock)?
            }
            (part, _) => {
                return Err(MataError::SchemaViolation(format!(
                    "sync conflict {conflict_id} records {part:?} with a lost value of another kind"
                )));
            }
        }
        self.dismiss_sync_conflict(conflict_id)
    }

    fn take_lost_note(
        &mut self,
        note_id: i64,
        part: &NoteConflictPart,
        lost: &NoteContent,
        clock: &dyn Clock,
    ) -> MataResult<()> {
        let current = self
            .get_note(note_id)?
            .ok_or_else(|| MataError::NotFound(format!("note {note_id}")))?;
        // Fields pair up by position only while the notetype and its field count are the
        // ones the merge saw; after a schema change a position may name another field.
        if current.notetype_id != lost.notetype_id || current.fields.len() != lost.fields.len() {
            return Err(MataError::InvalidInput(format!(
                "note {note_id} changed notetype or fields since the sync; its lost value no longer fits"
            )));
        }
        let (fields, tags) = match part {
            NoteConflictPart::Field { ord } => {
                let value = lost.fields.get(*ord).ok_or_else(|| {
                    MataError::SchemaViolation(format!(
                        "note {note_id} conflict names field {ord} of {}",
                        lost.fields.len()
                    ))
                })?;
                let mut fields = current.fields.clone();
                fields[*ord] = value.clone();
                (fields, current.tags.clone())
            }
            NoteConflictPart::WholeNote => (lost.fields.clone(), lost.tags.clone()),
        };
        self.replace_note_content(current, &fields, &tags, clock)?;
        Ok(())
    }

    fn take_lost_card(
        &mut self,
        card_id: i64,
        part: CardPart,
        lost: &CardRecord,
        clock: &dyn Clock,
    ) -> MataResult<()> {
        let ids = [card_id];
        match part {
            CardPart::Flags => {
                self.set_card_flag(&ids, CardFlag::of(lost.flags), clock)?;
            }
            CardPart::Override => match lost.queue {
                QUEUE_SUSPENDED => {
                    self.restore_cards(&ids, clock)?;
                    self.suspend_cards(&ids, clock)?;
                }
                // Mata only buries by hand; a scheduler bury comes back as a user bury,
                // which hides the card the same way until the next day.
                QUEUE_USER_BURIED | QUEUE_SCHED_BURIED => {
                    self.restore_cards(&ids, clock)?;
                    self.bury_cards(&ids, clock)?;
                }
                queue if queue >= 0 => {
                    self.restore_cards(&ids, clock)?;
                }
                queue => {
                    return Err(MataError::SchemaViolation(format!(
                        "card {card_id} conflict lost unknown queue {queue}"
                    )));
                }
            },
            CardPart::Deck => {
                let home = if lost.odid != 0 {
                    lost.odid
                } else {
                    lost.deck_id
                };
                self.set_card_home_deck(card_id, home, clock)?;
            }
            CardPart::Schedule => {
                return Err(MataError::InvalidInput(format!(
                    "card {card_id}: a lost schedule cannot be taken back; the review log kept both sides' answers"
                )));
            }
        }
        Ok(())
    }

    /// Moves a card's home deck, as the merge decides it: `odid` while the card is lent
    /// to a filtered deck (it returns home there), `did` otherwise.
    fn set_card_home_deck(
        &mut self,
        card_id: i64,
        deck_id: i64,
        clock: &dyn Clock,
    ) -> MataResult<()> {
        let deck = get_deck_row(&self.anki_conn, deck_id)?
            .ok_or_else(|| MataError::NotFound(format!("deck {deck_id}")))?;
        if deck.filtered {
            return Err(MataError::InvalidInput(format!(
                "deck {deck_id} is filtered; a card's home deck must be a normal deck"
            )));
        }
        let card = self
            .get_card(card_id)?
            .ok_or_else(|| MataError::NotFound(format!("card {card_id}")))?;
        let (column, home) = if card.odid != 0 {
            ("odid", card.odid)
        } else {
            ("did", card.deck_id)
        };
        if home == deck_id {
            return Ok(());
        }
        self.anki_conn.execute(
            &format!("UPDATE cards SET {column} = ?2, mod = ?3, usn = -1 WHERE id = ?1"),
            (card_id, deck_id, clock.now_epoch_secs()),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::{ANKI_FIELD_SEPARATOR, NewNote, TemplateSpec};
    use crate::format::merge::Side;
    use crate::platform::{DeterministicClock, DeterministicRng};
    use crate::sync_support::{
        SyncCardRow, SyncChunkData, SyncNoteRow, apply_chunk_merging_pending, mark_synced,
    };

    struct Fixture {
        clock: DeterministicClock,
        col: Collection,
        note: i64,
        card: CardRecord,
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }

    /// One synced note with one card, then a local edit made after the sync.
    fn fixture() -> MataResult<Fixture> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(11);
        let mut col = Collection::open_in_memory(&clock)?;
        let notetype = col.create_notetype(
            "Two",
            &strings(&["Front", "Back"]),
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        let fields = strings(&["front", "back"]);
        let (note, cards) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: notetype.id,
                fields: &fields,
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        let card = cards
            .into_iter()
            .next()
            .ok_or_else(|| MataError::NotFound("card".to_string()))?;
        mark_synced(&mut col, 4, clock.now_epoch_ms())?;
        clock.advance_ms(1_000);
        Ok(Fixture {
            clock,
            col,
            note: note.id,
            card,
        })
    }

    impl Fixture {
        fn remote_note(&self, fields: &[&str], mod_secs: i64) -> MataResult<SyncNoteRow> {
            let note = self
                .col
                .get_note(self.note)?
                .ok_or_else(|| MataError::NotFound("note".to_string()))?;
            Ok(SyncNoteRow {
                id: self.note,
                guid: note.guid,
                mid: note.notetype_id,
                mod_secs,
                usn: 5,
                tags: String::new(),
                flds: fields.join(&ANKI_FIELD_SEPARATOR.to_string()),
                sfld: fields[0].to_string(),
                csum: 0,
                flags: 0,
                data: String::new(),
            })
        }

        fn remote_card(&self, did: i64, flags: i64, mod_secs: i64) -> SyncCardRow {
            let c = &self.card;
            SyncCardRow {
                id: c.id,
                nid: c.note_id,
                did,
                ord: c.ord,
                mod_secs,
                usn: 5,
                card_type: c.card_type,
                queue: c.queue,
                due: c.due,
                ivl: c.ivl,
                factor: c.factor,
                reps: c.reps,
                lapses: c.lapses,
                left: c.left,
                odue: c.odue,
                odid: c.odid,
                flags,
                data: c.data.clone(),
            }
        }

        fn only_conflict(&self) -> MataResult<SyncConflict> {
            let mut conflicts = self.col.sync_conflicts()?;
            assert_eq!(conflicts.len(), 1, "{conflicts:?}");
            conflicts
                .pop()
                .ok_or_else(|| MataError::NotFound("conflict".to_string()))
        }
    }

    #[test]
    fn lost_field_comes_back_as_an_edit() -> MataResult<()> {
        let mut f = fixture()?;
        f.col
            .update_note_fields(f.note, &strings(&["mine", "back"]), &f.clock)?;
        let remote = f.remote_note(&["theirs", "back"], f.clock.now_epoch_secs() + 60)?;
        apply_chunk_merging_pending(
            &mut f.col,
            &SyncChunkData {
                notes: vec![remote],
                ..SyncChunkData::default()
            },
        )?;
        let conflict = f.only_conflict()?;
        assert_eq!(conflict.kept, Side::Remote);
        assert!(conflict_restorable(&conflict.part));

        f.clock.advance_ms(120_000);
        f.col.take_lost_value(conflict.id, &f.clock)?;
        let note = f
            .col
            .get_note(f.note)?
            .ok_or_else(|| MataError::NotFound("note".to_string()))?;
        assert_eq!(note.fields, strings(&["mine", "back"]));
        assert_eq!(note.usn, -1, "taking it back must sync");
        assert!(
            f.col.sync_conflicts()?.is_empty(),
            "taking it back dismisses the conflict"
        );
        let history = f.col.note_history(f.note)?;
        assert_eq!(
            history.last().map(|r| r.fields.clone()),
            Some(strings(&["theirs", "back"]))
        );
        assert!(matches!(
            f.col.take_lost_value(conflict.id, &f.clock),
            Err(MataError::NotFound(_))
        ));
        f.col.sanity_check()?;
        Ok(())
    }

    #[test]
    fn lost_flag_and_deck_come_back() -> MataResult<()> {
        let mut f = fixture()?;
        let local_deck = f.col.create_deck("Local", &f.clock)?.id;
        let remote_deck = f.col.create_deck("Remote", &f.clock)?.id;
        f.col.set_card_flag(&[f.card.id], CardFlag::Red, &f.clock)?;
        f.col.set_card_home_deck(f.card.id, local_deck, &f.clock)?;
        let remote = f.remote_card(
            remote_deck,
            CardFlag::Blue.bits(),
            f.clock.now_epoch_secs() + 60,
        );
        apply_chunk_merging_pending(
            &mut f.col,
            &SyncChunkData {
                cards: vec![remote],
                ..SyncChunkData::default()
            },
        )?;
        let conflicts = f.col.sync_conflicts()?;
        assert_eq!(conflicts.len(), 2, "{conflicts:?}");
        for conflict in &conflicts {
            f.col.take_lost_value(conflict.id, &f.clock)?;
        }
        let card = f
            .col
            .get_card(f.card.id)?
            .ok_or_else(|| MataError::NotFound("card".to_string()))?;
        assert_eq!(CardFlag::of(card.flags), CardFlag::Red);
        assert_eq!(card.deck_id, local_deck);
        assert_eq!(card.usn, -1);
        assert!(f.col.sync_conflicts()?.is_empty());
        f.col.sanity_check()?;
        Ok(())
    }

    #[test]
    fn schedule_conflicts_are_not_restorable() {
        assert!(!conflict_restorable(&ConflictPart::Card(
            CardPart::Schedule
        )));
        assert!(conflict_restorable(&ConflictPart::Card(CardPart::Flags)));
        assert!(conflict_restorable(&ConflictPart::Note(
            NoteConflictPart::WholeNote
        )));
    }

    #[test]
    fn home_deck_refuses_missing_decks() -> MataResult<()> {
        let mut f = fixture()?;
        let missing = f.col.create_deck("Gone", &f.clock)?.id + 1;
        assert!(matches!(
            f.col.set_card_home_deck(f.card.id, missing, &f.clock),
            Err(MataError::NotFound(_))
        ));
        Ok(())
    }
}

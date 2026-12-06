//! Empty cards: cards whose template the note's fields no longer fill, as upstream's
//! Tools ▸ Empty Cards (rslib `notetype/emptycards.rs`, aqt `emptycards.py`).

use super::Collection;
use super::decks::remove_cards_and_orphaned_notes;
use crate::cardgen::{self, EmptyCardsNote};
use crate::error::MataResult;
use crate::platform::Clock;

/// What removing empty cards did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmptyCardsRemoval {
    pub removed_cards: usize,
    /// Notes left without cards, removed with them (none when notes are kept).
    pub removed_notes: usize,
}

impl Collection {
    pub fn empty_cards(&self) -> MataResult<Vec<EmptyCardsNote>> {
        cardgen::empty_cards(&self.anki_conn)
    }

    /// Removes every empty card. With `keep_notes`, a note whose cards are all empty
    /// keeps its first (lowest ordinal) one, as upstream's "Keep notes with no valid
    /// cards" (on by default); otherwise such notes go with their cards.
    pub fn remove_empty_cards(
        &mut self,
        keep_notes: bool,
        clock: &dyn Clock,
    ) -> MataResult<EmptyCardsRemoval> {
        let tx = self.anki_conn.unchecked_transaction()?;
        let mut card_ids = Vec::new();
        for note in cardgen::empty_cards(&tx)? {
            let skip = usize::from(keep_notes && note.will_delete_note());
            card_ids.extend(note.empty_cards.iter().skip(skip).map(|card| card.card_id));
        }
        if card_ids.is_empty() {
            return Ok(EmptyCardsRemoval::default());
        }
        let removed_notes = remove_cards_and_orphaned_notes(&tx, &card_ids)?;
        tx.execute(
            "UPDATE col SET mod = ?1 WHERE id = 1",
            [clock.now_epoch_ms()],
        )?;
        tx.commit()?;
        self.sidecar.delete_undo_checkpoints_for_cards(&card_ids)?;
        Ok(EmptyCardsRemoval {
            removed_cards: card_ids.len(),
            removed_notes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{DeterministicClock, DeterministicRng};
    use crate::{EmptyCard, NewNote};

    /// The upstream probe (`output/p4/probe_empty.py`, Anki 26.9.4): a reversed card
    /// whose switch was cleared, a note with every card emptied, and cloze notes that
    /// lost a cloze or all of them.
    #[test]
    fn empty_cards_match_upstream_probe() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(3);
        let mut col = Collection::open_in_memory(&clock)?;
        let stock = col.add_stock_notetypes(&clock)?;
        let stock_id = |name: &str| {
            stock
                .iter()
                .find(|n| n.name == name)
                .map(|n| n.id)
                .ok_or_else(|| crate::MataError::NotFound(name.to_string()))
        };
        let reversed = stock_id("Basic (optional reversed card)")?;
        let cloze = stock_id("Cloze")?;
        let s = |v: &[&str]| v.iter().map(|f| f.to_string()).collect::<Vec<_>>();
        let mut add = |col: &mut Collection,
                       notetype_id: i64,
                       fields: Vec<String>|
         -> MataResult<(i64, Vec<i64>)> {
            clock.advance_ms(1_000);
            let (note, cards) = col.add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: true,
                },
                &clock,
                &mut rng,
            )?;
            Ok((note.id, cards.iter().map(|c| c.id).collect()))
        };
        let (a, a_cards) = add(&mut col, reversed, s(&["a", "b", "y"]))?;
        let (b, b_cards) = add(&mut col, reversed, s(&["c", "d", "y"]))?;
        let _ = add(&mut col, reversed, s(&["e", "f", ""]))?;
        let (c, c_cards) = add(&mut col, cloze, s(&["{{c1::x}} {{c2::y}}", ""]))?;
        let (d, d_cards) = add(&mut col, cloze, s(&["{{c1::x}}", ""]))?;
        let clock = DeterministicClock::new(1_800_000_000_000);
        col.update_note_fields(a, &s(&["a", "b", ""]), &clock)?;
        col.update_note_fields(b, &s(&["", "d", ""]), &clock)?;
        col.update_note_fields(c, &s(&["{{c2::y}}", ""]), &clock)?;
        col.update_note_fields(d, &s(&["plain", ""]), &clock)?;

        let report = col.empty_cards()?;
        let summary: Vec<(i64, Vec<i64>, bool)> = report
            .iter()
            .map(|n| {
                (
                    n.note_id,
                    n.empty_cards.iter().map(|e| e.card_id).collect(),
                    n.will_delete_note(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (a, vec![a_cards[1]], false),
                (b, b_cards.clone(), true),
                (c, vec![c_cards[0]], false),
                (d, d_cards.clone(), true),
            ]
        );
        assert_eq!(
            report[0].empty_cards[0],
            EmptyCard {
                card_id: a_cards[1],
                ord: 1
            }
        );

        let removal = col.remove_empty_cards(true, &clock)?;
        assert_eq!(
            removal,
            EmptyCardsRemoval {
                removed_cards: 3,
                removed_notes: 0
            }
        );
        assert_eq!(
            col.list_cards_for_note(b)?
                .iter()
                .map(|c| c.id)
                .collect::<Vec<_>>(),
            vec![b_cards[0]]
        );
        assert_eq!(col.list_cards_for_note(d)?.len(), 1);
        let removal = col.remove_empty_cards(false, &clock)?;
        assert_eq!(
            removal,
            EmptyCardsRemoval {
                removed_cards: 2,
                removed_notes: 2
            }
        );
        assert!(col.get_note(b)?.is_none() && col.get_note(d)?.is_none());
        assert!(col.empty_cards()?.is_empty());
        assert_eq!(
            col.remove_empty_cards(false, &clock)?,
            EmptyCardsRemoval::default()
        );
        Ok(())
    }
}

//! Card states the user sets by hand — suspended, buried, flagged — written exactly as
//! upstream rslib writes them (`scheduler/bury_and_suspend.rs`, `card/mod.rs`,
//! `scheduler/mod.rs` `unbury_if_day_rolled_over`), so they sync as the rows Anki itself
//! would have written.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension};

use super::{Collection, set_config_json};
use crate::error::{MataError, MataResult};
use crate::platform::Clock;

pub(super) const QUEUE_USER_BURIED: i64 = -3;
pub(super) const QUEUE_SCHED_BURIED: i64 = -2;
pub(super) const QUEUE_SUSPENDED: i64 = -1;
const QUEUE_NEW: i64 = 0;
const QUEUE_LEARNING: i64 = 1;
const QUEUE_REVIEW: i64 = 2;
const QUEUE_DAY_LEARNING: i64 = 3;
/// Upstream's `is_unix_epoch_timestamp`: learning cards due above this are due at a
/// time of day, below it on a day number.
const DUE_EPOCH_SECS_MIN: i64 = 1_000_000_000;
/// The low three bits of `cards.flags` are the user flag; upstream keeps the rest.
const FLAG_BITS: i64 = 0b111;
/// Collection config key holding the last day buried cards came back (`ConfigKey::LastUnburiedDay`).
const LAST_UNBURIED_KEY: &str = "lastUnburied";
/// Upstream also unburies when the stored day is more than this far ahead of today: a
/// collection whose day count went backwards (creation time changed) would otherwise keep
/// its buried cards hidden until the old day came round again.
const LAST_UNBURIED_AHEAD_DAYS_MAX: u32 = 7;

/// Anki's user flag: the low three bits of `cards.flags`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

impl CardFlag {
    pub const ALL: [CardFlag; 8] = [
        CardFlag::None,
        CardFlag::Red,
        CardFlag::Orange,
        CardFlag::Green,
        CardFlag::Blue,
        CardFlag::Pink,
        CardFlag::Turquoise,
        CardFlag::Purple,
    ];

    pub fn bits(self) -> i64 {
        match self {
            CardFlag::None => 0,
            CardFlag::Red => 1,
            CardFlag::Orange => 2,
            CardFlag::Green => 3,
            CardFlag::Blue => 4,
            CardFlag::Pink => 5,
            CardFlag::Turquoise => 6,
            CardFlag::Purple => 7,
        }
    }

    /// The flag in a `cards.flags` value; every value has one, as only three bits count.
    pub fn of(flags: i64) -> CardFlag {
        CardFlag::ALL[(flags & FLAG_BITS) as usize]
    }
}

/// The queue a hidden card returns to: upstream `restore_queue_from_type`, which reads
/// the home deck's due (`original_or_current_due`) for a card lent to a filtered deck.
fn queue_from_type(card: &CardState) -> MataResult<i64> {
    let due = if card.odid > 0 { card.odue } else { card.due };
    Ok(match card.card_type {
        0 => QUEUE_NEW,
        1 | 3 if due > DUE_EPOCH_SECS_MIN => QUEUE_LEARNING,
        1 | 3 => QUEUE_DAY_LEARNING,
        2 => QUEUE_REVIEW,
        other => {
            return Err(MataError::InvalidInput(format!(
                "card type {other} has no queue to return to (expected 0..=3)"
            )));
        }
    })
}

fn is_hidden(queue: i64) -> bool {
    matches!(
        queue,
        QUEUE_USER_BURIED | QUEUE_SCHED_BURIED | QUEUE_SUSPENDED
    )
}

struct CardState {
    id: i64,
    queue: i64,
    card_type: i64,
    due: i64,
    odue: i64,
    odid: i64,
    flags: i64,
}

const CARD_STATE_COLUMNS: &str = "id, queue, type, due, odue, odid, flags";

fn card_state(r: &rusqlite::Row<'_>) -> rusqlite::Result<CardState> {
    Ok(CardState {
        id: r.get(0)?,
        queue: r.get(1)?,
        card_type: r.get(2)?,
        due: r.get(3)?,
        odue: r.get(4)?,
        odid: r.get(5)?,
        flags: r.get(6)?,
    })
}

/// The existing cards among `ids`, by id. Upstream looks cards up by search, so ids of
/// cards that no longer exist (deleted since the caller listed them) match nothing.
fn card_states(conn: &Connection, ids: &[i64]) -> MataResult<Vec<CardState>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {CARD_STATE_COLUMNS} FROM cards WHERE id = ?1"
    ))?;
    let mut out = Vec::new();
    for id in ids.iter().copied().collect::<BTreeSet<i64>>() {
        out.extend(stmt.query_row([id], card_state).optional()?);
    }
    Ok(out)
}

fn touch_collection(conn: &Connection, clock: &dyn Clock) -> MataResult<()> {
    conn.execute(
        "UPDATE col SET mod = ?1 WHERE id = 1",
        [clock.now_epoch_ms()],
    )?;
    Ok(())
}

impl Collection {
    /// Upstream `suspend_cards`; returns how many cards changed.
    pub fn suspend_cards(&mut self, card_ids: &[i64], clock: &dyn Clock) -> MataResult<usize> {
        self.hide_cards(card_ids, QUEUE_SUSPENDED, clock)
    }

    /// Upstream `bury_cards(manual=True)` on the v3 scheduler (a user bury, `queue = -3`).
    /// Suspended cards stay suspended: burying them would unsuspend them at the next day.
    pub fn bury_cards(&mut self, card_ids: &[i64], clock: &dyn Clock) -> MataResult<usize> {
        self.hide_cards(card_ids, QUEUE_USER_BURIED, clock)
    }

    fn hide_cards(&mut self, card_ids: &[i64], queue: i64, clock: &dyn Clock) -> MataResult<usize> {
        let tx = self.anki_conn.unchecked_transaction()?;
        let mut changed = 0;
        for card in card_states(&tx, card_ids)? {
            if card.queue == queue || card.queue == QUEUE_SUSPENDED {
                continue;
            }
            tx.execute(
                "UPDATE cards SET queue = ?2, mod = ?3, usn = -1 WHERE id = ?1",
                (card.id, queue, clock.now_epoch_secs()),
            )?;
            changed += 1;
        }
        if changed > 0 {
            touch_collection(&tx, clock)?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Upstream `restore_buried_and_suspended_cards` (both "unsuspend" and "unbury"):
    /// suspended and buried cards go back to the queue their type and due imply. Returns
    /// how many cards changed.
    pub fn restore_cards(&mut self, card_ids: &[i64], clock: &dyn Clock) -> MataResult<usize> {
        let tx = self.anki_conn.unchecked_transaction()?;
        let mut changed = 0;
        for card in card_states(&tx, card_ids)? {
            if !is_hidden(card.queue) {
                continue;
            }
            tx.execute(
                "UPDATE cards SET queue = ?2, mod = ?3, usn = -1 WHERE id = ?1",
                (card.id, queue_from_type(&card)?, clock.now_epoch_secs()),
            )?;
            changed += 1;
        }
        if changed > 0 {
            touch_collection(&tx, clock)?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Upstream `set_flag`: replaces the flag bits, keeping the others. Like upstream the
    /// card is marked for sync but its `mod` is kept, since a flag is not a study change.
    pub fn set_card_flag(
        &mut self,
        card_ids: &[i64],
        flag: CardFlag,
        clock: &dyn Clock,
    ) -> MataResult<usize> {
        let tx = self.anki_conn.unchecked_transaction()?;
        let mut changed = 0;
        for card in card_states(&tx, card_ids)? {
            let next = (card.flags & !FLAG_BITS) | flag.bits();
            if next == card.flags {
                continue;
            }
            // Upstream `set_user_flag_for_cards` goes through `set_modified`: a sync peer
            // whose copy changed too keeps whichever is newer, so an unbumped `mod` loses.
            tx.execute(
                "UPDATE cards SET flags = ?2, mod = ?3, usn = -1 WHERE id = ?1",
                (card.id, next, clock.now_epoch_secs()),
            )?;
            changed += 1;
        }
        if changed > 0 {
            touch_collection(&tx, clock)?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Upstream `unbury_if_day_rolled_over`: once per study day, buried cards come back.
    /// `today` is the collection's day number (`days_elapsed`). Like upstream the cards
    /// are not marked modified — every device unburies on its own day boundary — and only
    /// the day it happened is recorded (and synced). Returns how many cards came back.
    pub fn unbury_if_day_rolled_over(
        &mut self,
        today: u32,
        clock: &dyn Clock,
    ) -> MataResult<usize> {
        let last = self.last_unburied_day()?;
        if !(last < today || today.saturating_add(LAST_UNBURIED_AHEAD_DAYS_MAX) < last) {
            return Ok(0);
        }
        let tx = self.anki_conn.unchecked_transaction()?;
        let buried: Vec<CardState> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {CARD_STATE_COLUMNS} FROM cards WHERE queue IN (?1, ?2) ORDER BY id"
            ))?;
            let rows = stmt.query_map([QUEUE_USER_BURIED, QUEUE_SCHED_BURIED], card_state)?;
            rows.collect::<Result<_, _>>()?
        };
        for card in &buried {
            tx.execute(
                "UPDATE cards SET queue = ?2 WHERE id = ?1",
                (card.id, queue_from_type(card)?),
            )?;
        }
        set_config_json(&tx, LAST_UNBURIED_KEY, &today.to_string(), clock)?;
        tx.commit()?;
        Ok(buried.len())
    }

    fn last_unburied_day(&self) -> MataResult<u32> {
        let raw: Option<Vec<u8>> = self
            .anki_conn
            .query_row(
                "SELECT val FROM config WHERE KEY = ?1",
                [LAST_UNBURIED_KEY],
                |r| r.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Ok(0);
        };
        serde_json::from_slice::<u32>(&raw).map_err(|e| {
            MataError::InvalidInput(format!(
                "collection config {LAST_UNBURIED_KEY} is not a day number: {e}"
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{DeterministicClock, DeterministicRng};
    use crate::{NewNote, TemplateSpec};

    fn one_card() -> MataResult<(Collection, DeterministicClock, i64)> {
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
        let (_, cards) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["front".to_string(), "back".to_string()],
                tags: &[],
                allow_duplicate: true,
            },
            &clock,
            &mut DeterministicRng::from_seed(7),
        )?;
        Ok((col, clock, cards[0].id))
    }

    fn row(col: &Collection, id: i64) -> MataResult<(i64, i64, i64)> {
        Ok(col.anki_conn.query_row(
            "SELECT queue, flags, usn FROM cards WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?)
    }

    #[test]
    fn flag_keeps_the_bits_above_it() -> MataResult<()> {
        let (mut col, clock, id) = one_card()?;
        col.anki_conn.execute(
            "UPDATE cards SET flags = ?2, usn = 0 WHERE id = ?1",
            (id, 0b100_0101),
        )?;
        col.anki_conn
            .execute("UPDATE cards SET mod = 0 WHERE id = ?1", [id])?;
        assert_eq!(col.set_card_flag(&[id], CardFlag::Green, &clock)?, 1);
        assert_eq!(row(&col, id)?, (QUEUE_NEW, 0b100_0011, -1));
        let mod_secs: i64 =
            col.anki_conn
                .query_row("SELECT mod FROM cards WHERE id = ?1", [id], |r| r.get(0))?;
        assert_eq!(mod_secs, clock.now_epoch_secs());
        assert_eq!(col.set_card_flag(&[id], CardFlag::Green, &clock)?, 0);
        assert_eq!(CardFlag::of(0b100_0011), CardFlag::Green);
        Ok(())
    }

    #[test]
    fn restoring_a_lent_card_reads_its_home_due() -> MataResult<()> {
        let (mut col, clock, id) = one_card()?;
        // A learning card lent to a filtered deck: the filtered due is a day number, the
        // home due a timestamp, so the home due decides intraday learning.
        col.anki_conn.execute(
            "UPDATE cards SET type = 1, queue = -1, due = 5, odue = 1700000100, odid = 1 WHERE id = ?1",
            [id],
        )?;
        assert_eq!(col.restore_cards(&[id, id + 1], &clock)?, 1);
        assert_eq!(row(&col, id)?.0, QUEUE_LEARNING);
        Ok(())
    }

    #[test]
    fn buried_cards_return_once_per_day() -> MataResult<()> {
        let (mut col, clock, id) = one_card()?;
        assert_eq!(col.bury_cards(&[id], &clock)?, 1);
        assert_eq!(col.unbury_if_day_rolled_over(0, &clock)?, 0);
        assert_eq!(row(&col, id)?.0, QUEUE_USER_BURIED);
        assert_eq!(col.unbury_if_day_rolled_over(1, &clock)?, 1);
        assert_eq!(row(&col, id)?.0, QUEUE_NEW);
        assert_eq!(col.bury_cards(&[id], &clock)?, 1);
        assert_eq!(col.unbury_if_day_rolled_over(1, &clock)?, 0);
        // A day count that went backwards past the bound unburies, as upstream does.
        col.anki_conn.execute(
            "UPDATE config SET val = CAST('20' AS BLOB) WHERE KEY = 'lastUnburied'",
            [],
        )?;
        assert_eq!(col.unbury_if_day_rolled_over(12, &clock)?, 1);
        Ok(())
    }

    #[test]
    fn suspended_cards_stay_suspended_when_buried() -> MataResult<()> {
        let (mut col, clock, id) = one_card()?;
        assert_eq!(col.suspend_cards(&[id], &clock)?, 1);
        assert_eq!(col.bury_cards(&[id], &clock)?, 0);
        assert_eq!(row(&col, id)?.0, QUEUE_SUSPENDED);
        assert_eq!(col.restore_cards(&[id], &clock)?, 1);
        assert_eq!(row(&col, id)?.0, QUEUE_NEW);
        Ok(())
    }
}

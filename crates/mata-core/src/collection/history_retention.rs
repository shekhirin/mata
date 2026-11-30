//! How long replaced and deleted note versions are kept ([`crate::format::history`]).
//!
//! A device setting, kept in the sidecar: the history replicates append-only, so each
//! device may hold a shorter or longer tail of it without affecting the others, and a
//! phone short on space should not shorten what a desktop keeps.

use std::num::NonZeroU32;

use super::Collection;
use crate::error::{MataError, MataResult};
use crate::platform::Clock;

const RETENTION_KEY: &str = "history.retention_days";
const RETENTION_FOREVER: &str = "forever";
const SECS_PER_DAY: i64 = 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryRetention {
    /// The default: history is what restores an overwritten field or a deleted note, and
    /// sync bases are kept regardless, so pruning only ever trades recovery for space.
    Forever,
    /// Versions written more than this many days ago are forgotten.
    Days(NonZeroU32),
}

impl Collection {
    pub fn history_retention(&self) -> MataResult<HistoryRetention> {
        let Some(stored) = self.sidecar.get_meta(RETENTION_KEY)? else {
            return Ok(HistoryRetention::Forever);
        };
        if stored == RETENTION_FOREVER {
            return Ok(HistoryRetention::Forever);
        }
        stored
            .parse::<NonZeroU32>()
            .map(HistoryRetention::Days)
            .map_err(|e| {
                MataError::SchemaViolation(format!(
                    "sidecar {RETENTION_KEY} holds {stored:?}, not a day count: {e}"
                ))
            })
    }

    pub fn set_history_retention(&self, retention: HistoryRetention) -> MataResult<()> {
        let stored = match retention {
            HistoryRetention::Forever => RETENTION_FOREVER.to_string(),
            HistoryRetention::Days(days) => days.to_string(),
        };
        self.sidecar.put_meta(RETENTION_KEY, &stored)
    }

    /// Prunes what the retention setting no longer keeps; returns how many versions went.
    pub fn apply_history_retention(&self, clock: &dyn Clock) -> MataResult<usize> {
        match self.history_retention()? {
            HistoryRetention::Forever => Ok(0),
            HistoryRetention::Days(days) => {
                let span = i64::from(days.get()) * SECS_PER_DAY;
                let before = clock.now_epoch_secs().checked_sub(span).ok_or_else(|| {
                    MataError::InvalidInput(format!(
                        "keeping history for {days} days reaches before the epoch"
                    ))
                })?;
                self.prune_note_history(before)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::{NewNote, TemplateSpec};
    use crate::platform::{DeterministicClock, DeterministicRng};

    fn days(n: u32) -> MataResult<HistoryRetention> {
        NonZeroU32::new(n)
            .map(HistoryRetention::Days)
            .ok_or_else(|| MataError::InvalidInput("zero days".to_string()))
    }

    #[test]
    fn defaults_to_forever_and_round_trips() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let col = Collection::open_in_memory(&clock)?;
        assert_eq!(col.history_retention()?, HistoryRetention::Forever);
        col.set_history_retention(days(30)?)?;
        assert_eq!(col.history_retention()?, days(30)?);
        col.set_history_retention(HistoryRetention::Forever)?;
        assert_eq!(col.history_retention()?, HistoryRetention::Forever);
        Ok(())
    }

    #[test]
    fn corrupt_setting_is_an_error_not_forever() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let col = Collection::open_in_memory(&clock)?;
        col.sidecar.put_meta(RETENTION_KEY, "0")?;
        assert!(matches!(
            col.history_retention(),
            Err(MataError::SchemaViolation(_))
        ));
        Ok(())
    }

    #[test]
    fn prunes_only_versions_older_than_the_window() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(7);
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
        let fields = ["a".to_string(), "b".to_string()];
        let (note, _) = col.add_note(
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
        clock.advance_ms(10 * SECS_PER_DAY * 1000);
        col.update_note_fields(note.id, &["old".to_string(), "b".to_string()], &clock)?;
        clock.advance_ms(1000);
        col.update_note_fields(note.id, &["new".to_string(), "b".to_string()], &clock)?;
        assert_eq!(col.note_history(note.id)?.len(), 2);

        assert_eq!(
            col.apply_history_retention(&clock)?,
            0,
            "forever prunes nothing"
        );
        col.set_history_retention(days(5)?)?;
        assert_eq!(col.apply_history_retention(&clock)?, 1);
        let left = col.note_history(note.id)?;
        assert_eq!(left.len(), 1);
        assert_eq!(
            left[0].fields,
            ["old".to_string(), "b".to_string()],
            "the 10-day-old version went"
        );
        Ok(())
    }
}

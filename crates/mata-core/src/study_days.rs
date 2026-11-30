//! How far each study day's collection study got: the fewest cards any device saw left.
//!
//! Devices record what they see and exchange it through a Mata sync server. Every
//! replica keeps, per day, the observation that ranks first under
//! [`StudyDayRecord::rank`], and the earliest tracked day, so merging is commutative,
//! associative and idempotent: replicas converge whatever order, duplication or loss the
//! exchanges suffer, as long as every observation eventually reaches every replica.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::error::{MataError, MataResult};

/// A study day, named by the civil date it starts on, as days since 1970-01-01.
///
/// Civil dates rather than Anki's day numbers: those count from the collection's creation
/// and shift when the rollover hour changes, while a record must keep naming the same day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StudyDay(pub i32);

/// One device's sighting of a study day's queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudyDayRecord {
    pub day: StudyDay,
    /// Reviews and learning cards left in the collection study. New cards are optional,
    /// so they never count against a day.
    pub cards_left: u32,
    /// When that count was seen, in Unix milliseconds.
    pub observed_at_ms: i64,
}

impl StudyDayRecord {
    /// The lower rank wins a day: the fewest cards left, then the earliest sighting. With
    /// RWKV, cards keep coming due through the day, so the fewest left is how close the
    /// day came to finished; the timestamp only breaks ties, making the order total so
    /// every replica keeps the same bytes.
    pub fn rank(&self) -> (u32, i64) {
        (self.cards_left, self.observed_at_ms)
    }

    /// The record a replica holding both keeps.
    pub fn merged(self, other: Self) -> MataResult<Self> {
        if self.day != other.day {
            return Err(MataError::InvalidInput(format!(
                "cannot merge study day {} with study day {}",
                self.day.0, other.day.0
            )));
        }
        Ok(if other.rank() < self.rank() {
            other
        } else {
            self
        })
    }
}

/// Everything a replica knows: the first day any device tracked, and the days recorded
/// since. A day on or after `since` without a record is one no Mata device studied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudyDays {
    pub since: StudyDay,
    /// Ascending by day, at most one per day, none before `since`.
    pub records: Vec<StudyDayRecord>,
}

impl StudyDays {
    /// What one sighting tells a replica: tracking ran on that day, and this is its count.
    pub fn observed(record: StudyDayRecord) -> MataResult<Self> {
        let days = Self {
            since: record.day,
            records: vec![record],
        };
        days.validate()?;
        Ok(days)
    }

    pub fn validate(&self) -> MataResult<()> {
        let mut previous: Option<StudyDay> = None;
        for record in &self.records {
            if record.day < self.since {
                return Err(MataError::InvalidInput(format!(
                    "study day {} precedes tracking, which began on day {}",
                    record.day.0, self.since.0
                )));
            }
            if previous.is_some_and(|day| day >= record.day) {
                return Err(MataError::InvalidInput(format!(
                    "study day {} is out of order or repeated",
                    record.day.0
                )));
            }
            if record.observed_at_ms < 0 {
                return Err(MataError::InvalidInput(format!(
                    "study day {} was observed before 1970",
                    record.day.0
                )));
            }
            previous = Some(record.day);
        }
        Ok(())
    }
}

/// Whether a sync server keeps study days, as its last answer showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerSupport {
    Supported,
    /// AnkiWeb and upstream's sync server: devices have nowhere to share study days, so
    /// they record none.
    Unsupported,
}

/// The sync server this device's study days belong to. Devices record only while it is
/// `Supported`: a day recorded with no server to share it would show a count only this
/// device saw, as if it were every device's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudyDaysServer {
    /// The sync base URL that answered, after any redirect.
    pub endpoint: String,
    pub support: ServerSupport,
    /// Why the last exchange with a supporting server failed; `None` after one succeeds.
    pub last_error: Option<String>,
}

/// A review-log row as [`replay_cards_left`] reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoggedReview {
    /// The row id: when it was logged, in Unix milliseconds.
    pub id_ms: i64,
    pub card_id: i64,
    /// Anki's `revlog.type`: 0 learn, 1 review, 2 relearn, 3 filtered, 4 manual,
    /// 5 rescheduled.
    pub kind: i64,
    /// Anki's `revlog.ivl`: days when positive, seconds of a learning step when negative.
    pub interval: i64,
}

const DAY_SECS: i64 = 86_400;

/// Reviews and learning cards left at the end of each study day, rebuilt from the review
/// log for days no device recorded. `day_starts` bounds the days (one more start than
/// days, increasing); history before or after them steps in whole days, which only shifts
/// a due date across a DST change by the hour it gains or loses.
///
/// The log holds each answer's new interval, so replaying it gives every card's due day;
/// a card still due at a day's end was left. It cannot see what the log never held:
/// suspensions (cards suspended now are left out throughout, `card_eligible`), deck
/// limits, and moves older Anki versions made without logging them.
pub fn replay_cards_left(
    day_starts: &[i64],
    reviews: impl IntoIterator<Item = LoggedReview>,
    card_eligible: &BTreeSet<i64>,
) -> MataResult<Vec<u32>> {
    let Some((&first, &last)) = day_starts.first().zip(day_starts.last()) else {
        return Err(MataError::InvalidInput(
            "cards left need at least one day start".into(),
        ));
    };
    if let Some(pair) = day_starts.windows(2).find(|pair| pair[0] >= pair[1]) {
        return Err(MataError::InvalidInput(format!(
            "day starts must increase, but {} is followed by {}",
            pair[0], pair[1]
        )));
    }
    let days = (day_starts.len() - 1) as i64;
    let day_of = |ms: i64| -> i64 {
        let secs = ms.div_euclid(1000);
        if secs < first {
            (secs - first).div_euclid(DAY_SECS)
        } else if secs >= last {
            days + (secs - last).div_euclid(DAY_SECS)
        } else {
            day_starts.partition_point(|&start| start <= secs) as i64 - 1
        }
    };
    let mut owed = Owed::default();
    let mut cards: BTreeMap<i64, CardDue> = BTreeMap::new();
    let mut out = Vec::with_capacity(days as usize);
    for review in reviews {
        if !card_eligible.contains(&review.card_id) {
            continue;
        }
        let day = day_of(review.id_ms);
        while (out.len() as i64) < days.min(day) {
            out.push(owed.at_end_of(out.len() as i64));
        }
        owed.advance_to(day);
        let card = cards.entry(review.card_id).or_default();
        let due = match (review.kind, review.interval) {
            // Reset to new: new cards are optional, so it owes nothing.
            (4, 0) => None,
            // Rescheduled without an answer: the new interval counts from the last answer.
            (5, ivl) => Some(card.last_answer.unwrap_or(day) + ivl),
            (4, ivl) => Some(day + ivl),
            // An answer that kept the schedule (a filtered-deck preview).
            (_, 0) => card.due,
            (_, ivl) if ivl < 0 => Some(day_of(
                review.id_ms.saturating_add(ivl.saturating_mul(-1000)),
            )),
            (_, ivl) => Some(day + ivl),
        };
        if !matches!(review.kind, 4 | 5) {
            card.last_answer = Some(day);
        }
        owed.reschedule(card.due, due)?;
        card.due = due;
    }
    while (out.len() as i64) < days {
        out.push(owed.at_end_of(out.len() as i64));
    }
    Ok(out)
}

#[derive(Default)]
struct CardDue {
    due: Option<i64>,
    last_answer: Option<i64>,
}

/// Cards due by the cursor day, and how many fall due on each later day.
#[derive(Default)]
struct Owed {
    cursor: Option<i64>,
    count: u32,
    later: BTreeMap<i64, u32>,
}

impl Owed {
    fn advance_to(&mut self, day: i64) {
        if self.cursor.is_some_and(|cursor| cursor >= day) {
            return;
        }
        self.cursor = Some(day);
        let later = self.later.split_off(&(day + 1));
        self.count += std::mem::replace(&mut self.later, later)
            .values()
            .sum::<u32>();
    }

    fn at_end_of(&mut self, day: i64) -> u32 {
        self.advance_to(day);
        self.count
    }

    fn is_owed(&self, due: i64) -> bool {
        self.cursor.is_some_and(|cursor| due <= cursor)
    }

    fn reschedule(&mut self, from: Option<i64>, to: Option<i64>) -> MataResult<()> {
        let broken = || MataError::InvalidInput("cards-left replay lost track of a card".into());
        if let Some(from) = from {
            if self.is_owed(from) {
                self.count = self.count.checked_sub(1).ok_or_else(broken)?;
            } else {
                let slot = self.later.get_mut(&from).ok_or_else(broken)?;
                *slot -= 1;
                if *slot == 0 {
                    self.later.remove(&from);
                }
            }
        }
        if let Some(to) = to {
            if self.is_owed(to) {
                self.count += 1;
            } else {
                *self.later.entry(to).or_default() += 1;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SidecarStore;

    fn record(day: i32, cards_left: u32, observed_at_ms: i64) -> StudyDayRecord {
        StudyDayRecord {
            day: StudyDay(day),
            cards_left,
            observed_at_ms,
        }
    }

    #[test]
    fn fewer_cards_left_win_then_the_earlier_sighting() -> MataResult<()> {
        let (a, b, c) = (record(5, 3, 200), record(5, 1, 900), record(5, 1, 100));
        assert_eq!(a.merged(b)?, b);
        assert_eq!(b.merged(a)?, b);
        assert_eq!(b.merged(c)?, c);
        assert_eq!(c.merged(b)?, c);
        assert!(a.merged(record(6, 0, 0)).is_err());
        Ok(())
    }

    #[test]
    fn sidecar_keeps_the_winner_and_the_earliest_start() -> MataResult<()> {
        let store = SidecarStore::open_in_memory()?;
        assert_eq!(store.study_days()?, None);
        assert!(store.merge_study_days(&StudyDays::observed(record(10, 40, 1_000))?)?);
        assert!(store.merge_study_days(&StudyDays::observed(record(10, 5, 2_000))?)?);
        // A worse sighting, and the same one again, change nothing.
        assert!(!store.merge_study_days(&StudyDays::observed(record(10, 9, 500))?)?);
        assert!(!store.merge_study_days(&StudyDays::observed(record(10, 5, 2_000))?)?);
        let remote = StudyDays {
            since: StudyDay(7),
            records: vec![record(7, 0, 300), record(10, 5, 1_500)],
        };
        assert!(store.merge_study_days(&remote)?);
        assert_eq!(
            store.study_days()?,
            Some(StudyDays {
                since: StudyDay(7),
                records: vec![record(7, 0, 300), record(10, 5, 1_500)],
            })
        );
        Ok(())
    }

    #[test]
    fn days_belong_to_one_server() -> MataResult<()> {
        let store = SidecarStore::open_in_memory()?;
        let server = |endpoint: &str, support| StudyDaysServer {
            endpoint: endpoint.to_string(),
            support,
            last_error: None,
        };
        assert!(!store.records_study_days()?);
        store.set_study_days_server(&server("http://a/", ServerSupport::Supported))?;
        assert!(store.records_study_days()?);
        store.merge_study_days(&StudyDays::observed(record(10, 3, 1))?)?;
        // The same server again, or a failed exchange with it, keeps its days.
        store.set_study_days_server(&StudyDaysServer {
            last_error: Some("offline".to_string()),
            ..server("http://a/", ServerSupport::Supported)
        })?;
        assert!(store.study_days()?.is_some());
        // Another server's days are not these.
        store.set_study_days_server(&server("http://b/", ServerSupport::Supported))?;
        assert_eq!(store.study_days()?, None);
        store.merge_study_days(&StudyDays::observed(record(11, 0, 2))?)?;
        store.set_study_days_server(&server("http://b/", ServerSupport::Unsupported))?;
        assert_eq!(store.study_days()?, None);
        assert!(!store.records_study_days()?);
        store.set_study_days_server(&server("http://b/", ServerSupport::Supported))?;
        store.merge_study_days(&StudyDays::observed(record(12, 0, 3))?)?;
        store.forget_study_days()?;
        assert_eq!(
            (store.study_days()?, store.study_days_server()?),
            (None, None)
        );
        Ok(())
    }

    fn logged(day: i64, card_id: i64, kind: i64, interval: i64) -> LoggedReview {
        // Noon of the day, with days starting at 0, 86_400, ...
        LoggedReview {
            id_ms: (day * DAY_SECS + 43_200) * 1000,
            card_id,
            kind,
            interval,
        }
    }

    #[test]
    fn replay_counts_what_was_still_due_at_each_days_end() -> MataResult<()> {
        let starts: Vec<i64> = (10..=16).map(|d| d * DAY_SECS).collect();
        let eligible: BTreeSet<i64> = [1, 2, 3, 4].into();
        let log = [
            // Before the window: 1 and 2 come due on day 11, 3 on day 13.
            logged(5, 1, 1, 6),
            logged(5, 2, 1, 6),
            logged(6, 3, 0, 7),
            // 9 is suspended now, so it never counts.
            logged(6, 9, 1, 5),
            // Day 11: 1 done for 10 days; 2 left. Day 12: 2 still left, overdue.
            logged(11, 1, 1, 10),
            // Day 13: 2 answered Again into a 10-minute step never finished, so still left;
            // 3 done.
            logged(13, 2, 2, -600),
            logged(13, 3, 1, 4),
            // Day 14: 2 graduates to tomorrow; 4 is learned from new into a one-day step.
            logged(14, 2, 2, 1),
            logged(14, 4, 0, -86_400),
            // Day 15: FSRS reschedules 3 to 1 day after its last answer (day 13), so it is
            // overdue; 2 is reset to new; 4 is left.
            logged(15, 3, 5, 1),
            logged(15, 2, 4, 0),
        ];
        assert_eq!(
            replay_cards_left(&starts, log, &eligible)?,
            vec![0, 1, 1, 1, 0, 2]
        );
        Ok(())
    }

    #[test]
    fn replay_rejects_day_starts_that_do_not_increase() {
        let none = BTreeSet::new();
        assert!(replay_cards_left(&[], [], &none).is_err());
        assert!(replay_cards_left(&[5, 5], [], &none).is_err());
        assert_eq!(replay_cards_left(&[5], [], &none).ok(), Some(vec![]));
    }

    #[test]
    fn malformed_updates_are_rejected_whole() -> MataResult<()> {
        let store = SidecarStore::open_in_memory()?;
        for bad in [
            StudyDays {
                since: StudyDay(5),
                records: vec![record(4, 0, 0)],
            },
            StudyDays {
                since: StudyDay(1),
                records: vec![record(3, 0, 0), record(2, 0, 0)],
            },
            StudyDays {
                since: StudyDay(1),
                records: vec![record(3, 0, 0), record(3, 1, 0)],
            },
            StudyDays {
                since: StudyDay(1),
                records: vec![record(3, 0, -1)],
            },
        ] {
            assert!(store.merge_study_days(&bad).is_err());
        }
        assert_eq!(store.study_days()?, None);
        Ok(())
    }
}

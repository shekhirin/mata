//! How far each study day's collection study got: the fewest cards any device saw left.
//!
//! Devices record what they see and exchange it through a Mata sync server. Every
//! replica keeps, per day, the observation that ranks first under
//! [`StudyDayRecord::rank`], and the earliest tracked day, so merging is commutative,
//! associative and idempotent: replicas converge whatever order, duplication or loss the
//! exchanges suffer, as long as every observation eventually reaches every replica.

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
        Ok(if other.rank() < self.rank() { other } else { self })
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
        assert_eq!((store.study_days()?, store.study_days_server()?), (None, None));
        Ok(())
    }

    #[test]
    fn malformed_updates_are_rejected_whole() -> MataResult<()> {
        let store = SidecarStore::open_in_memory()?;
        for bad in [
            StudyDays { since: StudyDay(5), records: vec![record(4, 0, 0)] },
            StudyDays { since: StudyDay(1), records: vec![record(3, 0, 0), record(2, 0, 0)] },
            StudyDays { since: StudyDay(1), records: vec![record(3, 0, 0), record(3, 1, 0)] },
            StudyDays { since: StudyDay(1), records: vec![record(3, 0, -1)] },
        ] {
            assert!(store.merge_study_days(&bad).is_err());
        }
        assert_eq!(store.study_days()?, None);
        Ok(())
    }
}

//! Rough session length for a queue. A queued card is not one answer: a new card goes
//! through its learning steps and some reviews lapse into relearning, so the estimate is
//! the expected number of answers per queued card, from this collection's own history,
//! times its mean answer time for that kind of answer.
//!
//! It is a snapshot of the queue now. RWKV-Instant re-ranks as recall decays and after
//! every answer, so reviews join and leave while the session runs. Replaying a real
//! collection, decay over the estimated session length added 0.3% to the queue: not worth
//! a second ranking pass. Answers moved more (per 100 answers about 43 reviews joined and
//! 32 left unanswered), but predicting that means guessing answers not yet given, so the
//! estimate leaves it out and the session shows reviews as they join.

use mata_core::{Collection, MataError};

use crate::error::FfiResult;
use crate::scheduling::{QueueKind, QueuedCard};

/// How far back the estimate learns. Answer speed drifts (a learner gets faster), so
/// all-time means overstate today's; replaying a 4-year collection (240 study days),
/// windows from 60 to 180 days all put the median estimate within 3% of the day's actual
/// answer time, while all-time history overestimated by 23% and 7 days by 4% with a
/// wider spread. 90 days sits in the middle of that flat range.
pub const HISTORY_DAYS: i64 = 90;

/// Upstream revlog `type` values the estimate reads.
const REVLOG_LEARN: i64 = 0;
const REVLOG_REVIEW: i64 = 1;
const REVLOG_RELEARN: i64 = 2;
/// Upstream `ease` for Again.
const EASE_AGAIN: i64 = 1;
/// Upstream card `type` for relearning cards.
const CARD_TYPE_RELEARNING: i64 = 3;
/// Upstream stores `left` as `today_remaining * 1000 + remaining`.
const LEFT_REMAINING_MODULUS: i64 = 1000;

/// Which part of the revlog the estimate learns from, and where its study days start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryWindow {
    /// First revlog id (epoch ms) included.
    pub since_ms: i64,
    /// First revlog id excluded.
    pub before_ms: i64,
    /// Day boundary, so a new card's first-day answers group like Anki's study days.
    pub rollover_hour: u8,
    pub utc_offset_secs: i32,
}

impl HistoryWindow {
    /// The last [`HISTORY_DAYS`] up to now. No upper bound: revlog ids come from a
    /// monotonic generator and can run ahead of the clock by a few milliseconds.
    pub fn recent(now_ms: i64, rollover_hour: u8, utc_offset_secs: i32) -> Self {
        Self {
            since_ms: now_ms.saturating_sub(HISTORY_DAYS * MS_PER_DAY),
            before_ms: i64::MAX,
            rollover_hour,
            utc_offset_secs,
        }
    }
}

const MS_PER_DAY: i64 = 86_400_000;

/// What the history says about answering, from learning, review and relearning answers
/// (filtered-deck, manual and rescheduling entries carry no answer).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AnswerHistory {
    /// Mean answer time per kind; `None` without a timed answer of that kind.
    pub learn_ms: Option<f64>,
    pub review_ms: Option<f64>,
    pub relearn_ms: Option<f64>,
    /// Mean over all three kinds, standing in for a kind without timed answers.
    pub any_ms: Option<f64>,
    /// Learning answers per new card on the day it was first shown (later days' steps
    /// belong to those days' queues, as carried-over learning cards).
    pub answers_per_new: Option<f64>,
    /// Share of reviews answered Again.
    pub lapse_rate: Option<f64>,
    /// Relearning answers per lapse.
    pub answers_per_lapse: Option<f64>,
}

impl AnswerHistory {
    /// The revlog inside `window`.
    pub fn load(col: &Collection, window: HistoryWindow) -> FfiResult<Self> {
        // ?6 shifts epoch seconds so whole days start at the rollover.
        let sql = "WITH answers AS (
                SELECT id, cid, ease, time, type,
                    (id / 1000 + ?6) / 86400 AS day
                FROM revlog WHERE id >= ?5 AND id < ?7 AND type IN (?1, ?2, ?3)
            ),
            first_day AS (
                SELECT cid, MIN(day) AS day FROM answers WHERE type = ?1 GROUP BY cid
            )
            SELECT
                AVG(CASE WHEN type = ?1 AND time > 0 THEN time END),
                AVG(CASE WHEN type = ?2 AND time > 0 THEN time END),
                AVG(CASE WHEN type = ?3 AND time > 0 THEN time END),
                AVG(CASE WHEN time > 0 THEN time END),
                (SELECT COUNT(*) FROM answers a JOIN first_day f USING (cid)
                    WHERE a.type = ?1 AND a.day = f.day),
                (SELECT COUNT(*) FROM first_day),
                COUNT(CASE WHEN type = ?2 THEN 1 END),
                COUNT(CASE WHEN type = ?2 AND ease = ?4 THEN 1 END),
                COUNT(CASE WHEN type = ?3 THEN 1 END)
            FROM answers";
        let day_shift = i64::from(window.utc_offset_secs) - i64::from(window.rollover_hour) * 3600;
        let row = col
            .anki_connection()
            .query_row(
                sql,
                (
                    REVLOG_LEARN,
                    REVLOG_REVIEW,
                    REVLOG_RELEARN,
                    EASE_AGAIN,
                    window.since_ms,
                    day_shift,
                    window.before_ms,
                ),
                |r| {
                    Ok((
                        [r.get::<_, Option<f64>>(0)?, r.get(1)?, r.get(2)?, r.get(3)?],
                        [
                            r.get::<_, i64>(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                        ],
                    ))
                },
            )
            .map_err(MataError::from)?;
        let (
            [learn_ms, review_ms, relearn_ms, any_ms],
            [learns, learned, reviews, lapses, relearns],
        ) = row;
        let ratio = |num: i64, den: i64| (den > 0).then(|| num as f64 / den as f64);
        Ok(Self {
            learn_ms,
            review_ms,
            relearn_ms,
            any_ms,
            answers_per_new: ratio(learns, learned),
            lapse_rate: ratio(lapses, reviews),
            answers_per_lapse: ratio(relearns, lapses),
        })
    }
}

/// A queued card as the estimate sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pending {
    New,
    /// A (re)learning card with `steps_left` steps to go today.
    Learning {
        steps_left: u32,
        relearning: bool,
    },
    Review,
}

/// Expected milliseconds to answer everything `pending`; `None` before any timed answer.
pub fn expected_ms(history: &AnswerHistory, pending: &[Pending]) -> Option<f64> {
    let any = history.any_ms?;
    let learn = history.learn_ms.unwrap_or(any);
    let review = history.review_ms.unwrap_or(any);
    let relearn = history.relearn_ms.unwrap_or(any);
    // Without learning history a new card counts its one certain answer.
    let per_new = history.answers_per_new.unwrap_or(1.0);
    let per_review = review
        + history.lapse_rate.unwrap_or(0.0) * history.answers_per_lapse.unwrap_or(0.0) * relearn;
    Some(
        pending
            .iter()
            .map(|p| match *p {
                Pending::New => per_new * learn,
                Pending::Learning {
                    steps_left,
                    relearning,
                } => {
                    // Even a card on its last step takes one more answer.
                    f64::from(steps_left.max(1)) * if relearning { relearn } else { learn }
                }
                Pending::Review => per_review,
            })
            .sum(),
    )
}

/// The queue's cards as the estimate sees them.
pub(crate) fn pending(col: &Collection, queue: &[QueuedCard]) -> FfiResult<Vec<Pending>> {
    let mut stmt = col
        .anki_connection()
        .prepare("SELECT type, `left` FROM cards WHERE id = ?1")
        .map_err(MataError::from)?;
    let mut out = Vec::with_capacity(queue.len());
    for card in queue {
        out.push(match card.kind {
            QueueKind::New => Pending::New,
            QueueKind::Review => Pending::Review,
            QueueKind::Learning => {
                let (card_type, left): (i64, i64) = stmt
                    .query_row([card.card_id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(MataError::from)?;
                Pending::Learning {
                    // The modulus keeps it below 1000.
                    steps_left: left.rem_euclid(LEFT_REMAINING_MODULUS) as u32,
                    relearning: card_type == CARD_TYPE_RELEARNING,
                }
            }
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history() -> AnswerHistory {
        AnswerHistory {
            learn_ms: Some(10_000.0),
            review_ms: Some(5_000.0),
            relearn_ms: Some(8_000.0),
            any_ms: Some(6_000.0),
            answers_per_new: Some(3.0),
            lapse_rate: Some(0.1),
            answers_per_lapse: Some(2.0),
        }
    }

    #[test]
    fn counts_answers_not_cards() {
        let h = history();
        assert_eq!(expected_ms(&h, &[Pending::New]), Some(30_000.0));
        // 5 s plus a 10% chance of two 8 s relearning answers.
        assert_eq!(expected_ms(&h, &[Pending::Review]), Some(6_600.0));
        assert_eq!(
            expected_ms(
                &h,
                &[Pending::Learning {
                    steps_left: 2,
                    relearning: false
                }]
            ),
            Some(20_000.0)
        );
        assert_eq!(
            expected_ms(
                &h,
                &[Pending::Learning {
                    steps_left: 0,
                    relearning: true
                }]
            ),
            Some(8_000.0)
        );
    }

    #[test]
    fn history_reads_learning_lapses_and_times_before_the_cutoff() -> FfiResult<()> {
        let clock = mata_core::DeterministicClock::new(1_700_000_000_000);
        let col = Collection::open_in_memory(&clock)?;
        // (id, cid, ease, time, type): card 1 learns in three answers, card 2 in one;
        // three reviews, one lapsing into two relearning answers; a manual entry and an
        // untimed answer are ignored; the last row is after the cutoff.
        let rows = [
            (1, 1, 1, 12_000, REVLOG_LEARN),
            (2, 1, 3, 9_000, REVLOG_LEARN),
            (3, 1, 3, 9_000, REVLOG_LEARN),
            (4, 2, 3, 6_000, REVLOG_LEARN),
            (5, 1, 3, 4_000, REVLOG_REVIEW),
            (6, 2, 1, 7_000, REVLOG_REVIEW),
            (7, 2, 3, 0, REVLOG_REVIEW),
            (8, 2, 1, 10_000, REVLOG_RELEARN),
            (9, 2, 3, 6_000, REVLOG_RELEARN),
            (10, 1, 0, 0, 4),
            (11, 1, 1, 60_000, REVLOG_REVIEW),
        ];
        for (id, cid, ease, time, kind) in rows {
            col.anki_connection()
                .execute(
                    "INSERT INTO revlog (id, cid, usn, ease, ivl, lastIvl, factor, time, type)
                     VALUES (?1, ?2, 0, ?3, 0, 0, 0, ?4, ?5)",
                    (id, cid, ease, time, kind),
                )
                .map_err(MataError::from)?;
        }
        let window = |since_ms, before_ms| HistoryWindow {
            since_ms,
            before_ms,
            rollover_hour: 0,
            utc_offset_secs: 0,
        };
        let h = AnswerHistory::load(&col, window(0, 11))?;
        assert_eq!(h.learn_ms, Some(9_000.0));
        assert_eq!(h.review_ms, Some(5_500.0));
        assert_eq!(h.relearn_ms, Some(8_000.0));
        assert_eq!(h.answers_per_new, Some(2.0));
        assert_eq!(h.lapse_rate, Some(1.0 / 3.0));
        assert_eq!(h.answers_per_lapse, Some(2.0));
        assert_eq!(
            AnswerHistory::load(&col, window(0, 12))?.lapse_rate,
            Some(0.5)
        );
        assert_eq!(AnswerHistory::load(&col, window(5, 12))?.learn_ms, None);
        Ok(())
    }

    #[test]
    fn missing_kinds_fall_back_to_the_overall_mean() {
        let h = AnswerHistory {
            learn_ms: None,
            relearn_ms: None,
            answers_per_new: None,
            lapse_rate: None,
            answers_per_lapse: None,
            ..history()
        };
        assert_eq!(
            expected_ms(&h, &[Pending::New, Pending::Review]),
            Some(11_000.0)
        );
        let empty = AnswerHistory { any_ms: None, ..h };
        assert_eq!(expected_ms(&empty, &[Pending::Review]), None);
    }
}

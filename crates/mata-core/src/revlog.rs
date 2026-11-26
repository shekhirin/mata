//! What a review answer records in `revlog`, with upstream Anki's meaning.
//!
//! Official clients read `revlog.ivl`/`lastIvl` as whole days when positive and as
//! seconds when negative (intraday learning steps), and `revlog.type` as the kind of
//! the state the card was answered in. Mata rows sync to them unchanged, so the
//! encoding must match exactly.

use serde::{Deserialize, Serialize};

/// The kind of state a card was answered in (`revlog.type`).
///
/// Only answer kinds exist here: `Manual` (4) and `Rescheduled` (5) rows come from
/// set-due-date/reschedule operations with `ease = 0`, never from answering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewKind {
    /// A new or learning card.
    Learning,
    /// A review card answered on or after its due day.
    Review,
    /// A lapsed card in its relearning steps.
    Relearning,
    /// A review card answered early from a filtered deck.
    Filtered,
}

impl ReviewKind {
    pub const fn revlog_type(self) -> i64 {
        match self {
            ReviewKind::Learning => 0,
            ReviewKind::Review => 1,
            ReviewKind::Relearning => 2,
            ReviewKind::Filtered => 3,
        }
    }

    pub const fn from_revlog_type(value: i64) -> Option<Self> {
        match value {
            0 => Some(ReviewKind::Learning),
            1 => Some(ReviewKind::Review),
            2 => Some(ReviewKind::Relearning),
            3 => Some(ReviewKind::Filtered),
            _ => None,
        }
    }
}

/// A scheduling interval as `revlog` stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RevlogInterval {
    /// Review intervals and day-crossing learning steps.
    Days(u32),
    /// Intraday learning/relearning steps; a new card's interval is `Seconds(0)`.
    Seconds(u32),
}

impl RevlogInterval {
    /// Upstream converts a step reaching past the next day boundary into days so the
    /// row agrees with the day-learning queue the card lands in.
    pub fn maybe_as_days(self, secs_until_rollover: u32) -> Self {
        match self {
            RevlogInterval::Seconds(secs) if secs >= secs_until_rollover => {
                RevlogInterval::Days((secs - secs_until_rollover) / 86_400 + 1)
            }
            other => other,
        }
    }

    /// The signed `revlog.ivl`/`lastIvl` value; upstream stores an i32 and saturates.
    pub fn revlog_value(self) -> i64 {
        match self {
            RevlogInterval::Days(days) => i64::from(i32::try_from(days).unwrap_or(i32::MAX)),
            RevlogInterval::Seconds(secs) => -i64::from(i32::try_from(secs).unwrap_or(i32::MAX)),
        }
    }

    /// Reads a stored `revlog.ivl`/`lastIvl`.
    pub fn from_revlog_value(value: i64) -> Option<Self> {
        if value >= 0 {
            u32::try_from(value).ok().map(RevlogInterval::Days)
        } else {
            value
                .checked_neg()
                .and_then(|secs| u32::try_from(secs).ok())
                .map(RevlogInterval::Seconds)
        }
    }
}

/// Delay of the (re)learning step a card with `left` is on, as upstream's
/// `LearningSteps::current_delay_secs`: the low three digits of `left` count the steps
/// still ahead, steps are minutes truncated to whole seconds, and an empty step list
/// has no delay.
pub fn current_step_delay_secs(steps_minutes: &[f32], left: i64) -> u32 {
    let total = steps_minutes.len();
    let remaining = usize::try_from(left.rem_euclid(1_000)).unwrap_or(0);
    let index = total.saturating_sub(remaining).min(total.saturating_sub(1));
    steps_minutes
        .get(index)
        .map_or(0, |minutes| (*minutes * 60.0) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revlog_values_match_upstream_sign_convention() {
        assert_eq!(RevlogInterval::Days(7).revlog_value(), 7);
        assert_eq!(RevlogInterval::Seconds(600).revlog_value(), -600);
        assert_eq!(RevlogInterval::Seconds(0).revlog_value(), 0);
        assert_eq!(
            RevlogInterval::Days(u32::MAX).revlog_value(),
            i64::from(i32::MAX)
        );
        assert_eq!(
            RevlogInterval::Seconds(u32::MAX).revlog_value(),
            -i64::from(i32::MAX)
        );
        for v in [-86_400, -600, -1, 0, 1, 30, 36_500] {
            let parsed = RevlogInterval::from_revlog_value(v).map(RevlogInterval::revlog_value);
            assert_eq!(parsed, Some(v));
        }
    }

    #[test]
    fn steps_past_the_rollover_become_days() {
        // 10-minute step with an hour left today stays in seconds.
        assert_eq!(
            RevlogInterval::Seconds(600).maybe_as_days(3_600),
            RevlogInterval::Seconds(600)
        );
        // A 1-day step crossing the boundary is one day.
        assert_eq!(
            RevlogInterval::Seconds(86_400).maybe_as_days(3_600),
            RevlogInterval::Days(1)
        );
        // Reaching exactly the boundary counts as the next day, as upstream (`>=`).
        assert_eq!(
            RevlogInterval::Seconds(3_600).maybe_as_days(3_600),
            RevlogInterval::Days(1)
        );
        assert_eq!(
            RevlogInterval::Seconds(3 * 86_400).maybe_as_days(3_600),
            RevlogInterval::Days(3)
        );
        assert_eq!(
            RevlogInterval::Days(4).maybe_as_days(0),
            RevlogInterval::Days(4)
        );
    }

    #[test]
    fn current_step_matches_upstream_indexing() {
        let steps = [1.0, 10.0, 60.0];
        // `left` counts steps still ahead; 1000s digits (today's count) are ignored.
        assert_eq!(current_step_delay_secs(&steps, 3), 60);
        assert_eq!(current_step_delay_secs(&steps, 2), 600);
        assert_eq!(current_step_delay_secs(&steps, 1), 3_600);
        assert_eq!(current_step_delay_secs(&steps, 2_002), 600);
        // Out-of-range counts clamp like upstream's `get_index`.
        assert_eq!(current_step_delay_secs(&steps, 0), 3_600);
        assert_eq!(current_step_delay_secs(&steps, 9), 60);
        assert_eq!(current_step_delay_secs(&[], 1), 0);
        // Fractional minutes truncate to whole seconds.
        assert_eq!(current_step_delay_secs(&[0.5, 1.25], 1), 75);
    }

    #[test]
    fn only_answer_kinds_round_trip() {
        for kind in [
            ReviewKind::Learning,
            ReviewKind::Review,
            ReviewKind::Relearning,
            ReviewKind::Filtered,
        ] {
            assert_eq!(ReviewKind::from_revlog_type(kind.revlog_type()), Some(kind));
        }
        assert_eq!(ReviewKind::from_revlog_type(4), None);
        assert_eq!(ReviewKind::from_revlog_type(5), None);
        assert_eq!(ReviewKind::from_revlog_type(-1), None);
    }
}

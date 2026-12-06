//! Replay checks: a device's study counts right after an answer, held against what the
//! sync server gets by replaying the same answer through the same scheduler.
//!
//! The counts a device shows depend on inputs the server cannot see (its time zone, the
//! decks it paused) and on inputs both sides can see but may hold differently (the review
//! history, every card's state). A checkpoint carries the first and digests of the second,
//! so the server only compares counts when it replayed from the very inputs the device
//! counted from. A count that still differs is a scheduler that does not replay: a bug.

use serde::{Deserialize, Serialize};

use crate::error::{MataError, MataResult};

/// What a device recorded right after one answer, in the collection-wide study.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayCheckpoint {
    /// The answer's `revlog.id`, which the server finds it by.
    pub revlog_id: i64,
    pub new_count: u32,
    pub learn_count: u32,
    pub review_count: u32,
    /// Review cards whose predicted recall was within the backends' tolerance of their
    /// deck's desired retention: the cards another compute backend may place on the other
    /// side of it.
    pub borderline: u32,
    /// The device's time zone, seconds east of UTC.
    pub utc_offset_secs: i32,
    /// Decks left out of the collection study (device-local), ascending.
    pub paused_decks: Vec<i64>,
    /// How many answers the RWKV engine had replayed, and the chained digest of their
    /// inputs (`mata_scheduler::HistoryCursor`), in hex.
    pub history_count: u64,
    pub history_hash: String,
    /// Digest of everything else the queue reads (`mata_ffi` defines it), in hex.
    pub inputs_hash: String,
    pub model_hash: String,
    /// The compute backend that scored reviews (`cpu`, `metal`, ...).
    pub backend: String,
}

impl ReplayCheckpoint {
    pub fn validate(&self) -> MataResult<()> {
        if self.revlog_id <= 0 {
            return Err(MataError::InvalidInput(format!(
                "replay checkpoint names revlog id {}",
                self.revlog_id
            )));
        }
        if self.paused_decks.windows(2).any(|w| w[0] >= w[1]) {
            return Err(MataError::InvalidInput(format!(
                "replay checkpoint {} lists paused decks out of order",
                self.revlog_id
            )));
        }
        Ok(())
    }
}

/// Why a checkpoint could not be compared. None of these is a scheduler bug: each says
/// the server did not count from the device's inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NotComparable {
    /// The two sides replayed different review histories (another device's answers not
    /// yet merged, an undo, a different time zone at some answer).
    History,
    /// Cards, decks, presets or settings differed: an edit the replay never saw.
    Inputs,
    /// Different RWKV weights.
    Model,
    /// The replay could not answer as the device did (the card was gone or suspended, the
    /// answer got another id), or an earlier answer in the batch went that way.
    Unreplayable,
    /// The server holds no answer with the checkpoint's id.
    MissingAnswer,
    /// The server had already replayed past the answer before the checkpoint arrived.
    Late,
}

impl NotComparable {
    pub fn label(self) -> &'static str {
        match self {
            Self::History => "history",
            Self::Inputs => "inputs",
            Self::Model => "model",
            Self::Unreplayable => "unreplayable",
            Self::MissingAnswer => "missing_answer",
            Self::Late => "late",
        }
    }
}

/// How a checkpoint compared with the replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayVerdict {
    /// Same counts.
    Match,
    /// Different counts, but no more different than the borderline cards allow.
    WithinTolerance,
    /// Different counts from the same inputs: a scheduler bug on one side.
    Mismatch,
    NotComparable(NotComparable),
}

impl ReplayVerdict {
    pub fn result(self) -> &'static str {
        match self {
            Self::Match => "match",
            Self::WithinTolerance => "within_tolerance",
            Self::Mismatch => "mismatch",
            Self::NotComparable(_) => "not_comparable",
        }
    }

    /// Why it is not comparable, or `""`.
    pub fn reason(self) -> &'static str {
        match self {
            Self::NotComparable(why) => why.label(),
            _ => "",
        }
    }
}

/// Compares a device's checkpoint with the replay's of the same answer.
///
/// Backends score the same state within a tolerance of each other (Metal against the CPU
/// reference), so a review card that close to its target may land on either side of it,
/// and one card crossing moves at most one review and, by burying or freeing a sibling,
/// one new card. Learning cards never depend on scores.
pub fn judge(device: &ReplayCheckpoint, replay: &ReplayCheckpoint) -> ReplayVerdict {
    if device.history_count != replay.history_count || device.history_hash != replay.history_hash {
        return ReplayVerdict::NotComparable(NotComparable::History);
    }
    if device.inputs_hash != replay.inputs_hash {
        return ReplayVerdict::NotComparable(NotComparable::Inputs);
    }
    if device.model_hash != replay.model_hash {
        return ReplayVerdict::NotComparable(NotComparable::Model);
    }
    let counts = |c: &ReplayCheckpoint| (c.new_count, c.learn_count, c.review_count);
    if counts(device) == counts(replay) {
        return ReplayVerdict::Match;
    }
    let band = device.borderline.max(replay.borderline);
    if device.learn_count == replay.learn_count
        && device.review_count.abs_diff(replay.review_count) <= band
        && device.new_count.abs_diff(replay.new_count) <= band
    {
        ReplayVerdict::WithinTolerance
    } else {
        ReplayVerdict::Mismatch
    }
}

/// Lowercase hex of a digest, as checkpoints carry them.
pub fn digest_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // Writing to a String cannot fail.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkpoint() -> ReplayCheckpoint {
        ReplayCheckpoint {
            revlog_id: 1_790_000_000_000,
            new_count: 5,
            learn_count: 2,
            review_count: 40,
            borderline: 0,
            utc_offset_secs: 3600,
            paused_decks: vec![3, 7],
            history_count: 120,
            history_hash: "aa".to_string(),
            inputs_hash: "bb".to_string(),
            model_hash: "cc".to_string(),
            backend: "metal".to_string(),
        }
    }

    #[test]
    fn same_counts_from_same_inputs_match() {
        let device = checkpoint();
        let replay = ReplayCheckpoint {
            backend: "cpu".to_string(),
            ..checkpoint()
        };
        assert_eq!(judge(&device, &replay), ReplayVerdict::Match);
    }

    #[test]
    fn differing_inputs_are_not_compared() {
        let device = checkpoint();
        let cases = [
            (
                ReplayCheckpoint {
                    history_count: 121,
                    ..checkpoint()
                },
                NotComparable::History,
            ),
            (
                ReplayCheckpoint {
                    history_hash: "ab".to_string(),
                    review_count: 0,
                    ..checkpoint()
                },
                NotComparable::History,
            ),
            (
                ReplayCheckpoint {
                    inputs_hash: "bc".to_string(),
                    ..checkpoint()
                },
                NotComparable::Inputs,
            ),
            (
                ReplayCheckpoint {
                    model_hash: "cd".to_string(),
                    ..checkpoint()
                },
                NotComparable::Model,
            ),
        ];
        for (replay, why) in cases {
            assert_eq!(judge(&device, &replay), ReplayVerdict::NotComparable(why));
        }
    }

    #[test]
    fn borderline_cards_bound_the_tolerated_difference() {
        let device = ReplayCheckpoint {
            borderline: 2,
            ..checkpoint()
        };
        let within = ReplayCheckpoint {
            review_count: 42,
            new_count: 4,
            ..checkpoint()
        };
        assert_eq!(judge(&device, &within), ReplayVerdict::WithinTolerance);
        let beyond = ReplayCheckpoint {
            review_count: 43,
            ..checkpoint()
        };
        assert_eq!(judge(&device, &beyond), ReplayVerdict::Mismatch);
        let learning = ReplayCheckpoint {
            learn_count: 3,
            ..checkpoint()
        };
        assert_eq!(judge(&device, &learning), ReplayVerdict::Mismatch);
        assert_eq!(
            judge(&checkpoint(), &within),
            ReplayVerdict::Mismatch,
            "no borderline cards, no tolerance"
        );
    }

    #[test]
    fn unordered_paused_decks_are_refused() {
        let bad = ReplayCheckpoint {
            paused_decks: vec![7, 3],
            ..checkpoint()
        };
        assert!(bad.validate().is_err());
        assert!(checkpoint().validate().is_ok());
    }
}

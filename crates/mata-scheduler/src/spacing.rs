//! RWKV-Instant's same-day repeat spacing, ported from the anki-rwkv fork
//! (`rwkv_repeat_spacing_eligibility`, deck options "Same-Day Repeats"). Recall alone would
//! offer a card straight back whenever the model still predicts it below the target, as it
//! does for a card with little history; the fork makes a just-answered card wait for both
//! other answers and wall time first.

use std::collections::BTreeMap;

use mata_core::{MataError, MataResult};

/// Key of the fork's RWKV fields inside a deck config's `other` JSON.
const RWKV_FIELDS_KEY: &str = "jschoreels.rwkv";
/// The fork's defaults (`DEFAULT_RWKV_REVIEW_MIN_{INTERVENING_REVIEWS,ELAPSED_SECS}`), which
/// it stores by omitting the field.
const DEFAULT_MIN_INTERVENING_REVIEWS: u32 = 5;
const DEFAULT_MIN_ELAPSED_SECS: u32 = 30;
/// The fork's accepted ranges (`ensure_u32_valid` in `deckconfig/mod.rs`).
const MAX_MIN_INTERVENING_REVIEWS: u32 = 10_000;
const MAX_MIN_ELAPSED_SECS: u32 = 86_400;

/// One preset's minimums between two answers to the same card. Zero removes that minimum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepeatSpacing {
    pub min_intervening_reviews: u32,
    pub min_elapsed_secs: u32,
}

impl Default for RepeatSpacing {
    fn default() -> Self {
        Self {
            min_intervening_reviews: DEFAULT_MIN_INTERVENING_REVIEWS,
            min_elapsed_secs: DEFAULT_MIN_ELAPSED_SECS,
        }
    }
}

impl RepeatSpacing {
    /// Reads a preset's spacing from its deck config `other` bytes, where the fork keeps it
    /// (and syncs it through AnkiWeb). Absent fields take the fork's defaults; values the
    /// fork would never store are an error rather than being reset.
    pub fn from_deck_config_other(other: &[u8]) -> MataResult<Self> {
        let mut spacing = Self::default();
        if other.is_empty() {
            return Ok(spacing);
        }
        let value: serde_json::Value = serde_json::from_slice(other)
            .map_err(|e| MataError::InvalidInput(format!("deck config other is not JSON: {e}")))?;
        let Some(fields) = value.get(RWKV_FIELDS_KEY) else {
            return Ok(spacing);
        };
        let read = |name: &str, max: u32| -> MataResult<Option<u32>> {
            match fields.get(name) {
                None | Some(serde_json::Value::Null) => Ok(None),
                Some(v) => v
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| n <= max)
                    .map(Some)
                    .ok_or_else(|| {
                        MataError::InvalidInput(format!(
                            "{RWKV_FIELDS_KEY}.{name} {v} is not within 0..={max}"
                        ))
                    }),
            }
        };
        if let Some(n) = read(
            "rwkv_review_min_intervening_reviews",
            MAX_MIN_INTERVENING_REVIEWS,
        )? {
            spacing.min_intervening_reviews = n;
        }
        if let Some(n) = read("rwkv_review_min_elapsed_secs", MAX_MIN_ELAPSED_SECS)? {
            spacing.min_elapsed_secs = n;
        }
        Ok(spacing)
    }

    /// Whether a card may be offered again. `elapsed_secs` is the time since its last answer
    /// and `intervening_reviews` the answers to other cards since then; `None` means the
    /// last answer is outside the window looked at (see [`intervening_reviews`]), which
    /// satisfies that minimum, as in the fork.
    pub fn allows(self, elapsed_secs: Option<i64>, intervening_reviews: Option<u32>) -> bool {
        let reviews_ok = self.min_intervening_reviews == 0
            || intervening_reviews.is_none_or(|n| n >= self.min_intervening_reviews);
        let time_ok = elapsed_secs.is_none_or(|secs| secs >= i64::from(self.min_elapsed_secs));
        reviews_ok && time_ok
    }

    /// The same preset without the intervening-answers minimum. The fork falls back to it for
    /// learning cards when nothing else could be shown, so a lone learning card is not
    /// stuck waiting for answers that cannot happen.
    pub fn without_intervening_reviews(self) -> Self {
        Self {
            min_intervening_reviews: 0,
            ..self
        }
    }
}

/// Today's due learning cards as repeat spacing splits them: those a queue offers now and
/// those it holds back until other answers or time allow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpacedLearning<T> {
    pub offered: Vec<T>,
    pub held: Vec<T>,
}

impl<T> SpacedLearning<T> {
    /// Splits `cards`, keeping their order on both sides.
    pub fn split(cards: impl IntoIterator<Item = T>, mut allows: impl FnMut(&T) -> bool) -> Self {
        let (offered, held) = cards.into_iter().partition(|c| allows(c));
        Self { offered, held }
    }

    /// Learning cards left today. Held cards count: they are already due and only wait,
    /// so this session studies them. Counting offered cards alone made the learning count
    /// rise after an answer to an unrelated card, the one that released a held card.
    pub fn count(&self) -> usize {
        self.offered.len() + self.held.len()
    }

    /// Moves the held cards `allows` now permits (the fork's relaxed learning guard) out,
    /// in order.
    pub fn release(&mut self, mut allows: impl FnMut(&T) -> bool) -> Vec<T> {
        let (released, held) = std::mem::take(&mut self.held)
            .into_iter()
            .partition(|c| allows(c));
        self.held = held;
        released
    }

    /// Releases held cards when the queue has nothing else to show. The fork's relaxed
    /// guard (`relaxed`, see [`RepeatSpacing::without_intervening_reviews`]) goes first; if
    /// it frees nothing, every held card is released: the remaining minimum is wall time
    /// alone, and ending the session over it would drop learning cards due today.
    pub fn release_idle(&mut self, relaxed: impl FnMut(&T) -> bool) -> Vec<T> {
        let released = self.release(relaxed);
        if released.is_empty() {
            std::mem::take(&mut self.held)
        } else {
            released
        }
    }
}

/// Answers to other cards since each card's last answer, from the most recent answers in
/// the studied decks, newest first (`revlog` order, as the fork's
/// `recent_rwkv_intervening_reviews`). Only the first `window` answers are counted, so
/// a card answered longer ago than that is absent.
pub fn intervening_reviews(recent_card_ids: &[i64], window: u32) -> BTreeMap<i64, u32> {
    let mut out = BTreeMap::new();
    for (index, &card_id) in recent_card_ids.iter().take(window as usize).enumerate() {
        out.entry(card_id).or_insert(index as u32);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_minimums_are_required_at_the_boundary() {
        // The fork's own boundary table (`repeat_spacing_requires_both_minimums_at_the_boundary`).
        let spacing = RepeatSpacing {
            min_intervening_reviews: 3,
            min_elapsed_secs: 90,
        };
        for (secs, reviews, eligible) in [
            (Some(89), Some(3), false),
            (Some(90), Some(2), false),
            (Some(90), Some(3), true),
            (None, Some(3), true),
            (Some(90), None, true),
        ] {
            assert_eq!(
                spacing.allows(secs, reviews),
                eligible,
                "{secs:?} {reviews:?}"
            );
        }
        assert!(
            RepeatSpacing {
                min_intervening_reviews: 0,
                min_elapsed_secs: 0
            }
            .allows(Some(0), Some(0))
        );
    }

    #[test]
    fn counts_answers_since_each_cards_last_answer() {
        let counts = intervening_reviews(&[7, 8, 7, 9, 10, 11], 5);
        assert_eq!(counts, BTreeMap::from([(7, 0), (8, 1), (9, 3), (10, 4)]));
    }

    #[test]
    fn reads_the_forks_preset_fields() -> MataResult<()> {
        assert_eq!(
            RepeatSpacing::from_deck_config_other(b"")?,
            RepeatSpacing::default()
        );
        assert_eq!(
            RepeatSpacing::from_deck_config_other(b"{}")?,
            RepeatSpacing::default()
        );
        let other = br#"{"jschoreels.rwkv":{"rwkv_review_min_intervening_reviews":3,"rwkv_review_min_elapsed_secs":90}}"#;
        assert_eq!(
            RepeatSpacing::from_deck_config_other(other)?,
            RepeatSpacing {
                min_intervening_reviews: 3,
                min_elapsed_secs: 90
            }
        );
        let bad = br#"{"jschoreels.rwkv":{"rwkv_review_min_elapsed_secs":86401}}"#;
        assert!(RepeatSpacing::from_deck_config_other(bad).is_err());
        Ok(())
    }
}

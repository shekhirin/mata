//! The 92 model inputs per review, built from the review stream exactly as `anki-rwkv`
//! trained them: elapsed-time encodings, the answer one-hot, collection-wide pacing counters,
//! random id encodings drawn from PyTorch's MT19937 sequence, and day-of-cycle encodings.

use std::collections::BTreeMap;

use crate::bundle::CARD_FEATURES;
use crate::id_rng_table::{TORCH_ID_RNG_INITIAL_INDEX, TORCH_ID_RNG_INITIAL_STATE};

pub(crate) const SECONDS_PER_DAY: i64 = 86_400;
const ID_SPLIT: u64 = 4;
const DAY_OFFSET_ENCODE_PERIODS: [f32; 7] = [3.0, 7.0, 30.0, 100.0, 365.0, 3650.0, 36500.0];

// Normalisation statistics of the training data, part of the model contract.
const ELAPSED_DAYS_MEAN: f32 = 1.51;
const ELAPSED_DAYS_STD: f32 = 1.62;
const ELAPSED_DAYS_CUMULATIVE_MEAN: f32 = 2.14;
const ELAPSED_DAYS_CUMULATIVE_STD: f32 = 2.25;
const ELAPSED_SECONDS_MEAN: f32 = 9.96;
const ELAPSED_SECONDS_STD: f32 = 5.21;
const ELAPSED_SECONDS_CUMULATIVE_MEAN: f32 = 10.86;
const ELAPSED_SECONDS_CUMULATIVE_STD: f32 = 5.8;
const DURATION_MEAN: f32 = 8.9;
const DURATION_STD: f32 = 1.07;
const DIFF_NEW_CARDS_MEAN: f32 = 2.945;
const DIFF_NEW_CARDS_STD: f32 = 2.011;
const DIFF_REVIEWS_MEAN: f32 = 4.64;
const DIFF_REVIEWS_STD: f32 = 2.59;
const CUM_NEW_CARDS_TODAY_MEAN: f32 = 2.55;
const CUM_NEW_CARDS_TODAY_STD: f32 = 1.41;
const CUM_REVIEWS_TODAY_MEAN: f32 = 4.59;
const CUM_REVIEWS_TODAY_STD: f32 = 1.30;

/// RWKV review-state code carried in `card_type`: 0 marks a learning start (a new card's
/// first answer); otherwise `revlog.type + 1`.
pub const CARD_TYPE_LEARNING_START: i64 = 0;

/// One event in the model's input stream: an answered review or a query (prediction only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewInput {
    pub card_id: i64,
    pub note_id: i64,
    pub deck_id: i64,
    pub preset_id: i64,
    pub is_query: bool,
    /// Answer button 1..=4 (`None` for queries).
    pub ease: Option<u8>,
    pub duration_millis: Option<i64>,
    pub card_type: Option<i64>,
    /// Days since collection creation in Anki's day numbering.
    pub day_offset: i64,
    pub elapsed_days: Option<i64>,
    pub elapsed_seconds: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum IdKind {
    Card = 0,
    Note = 1,
    Deck = 2,
    Preset = 3,
}

impl IdKind {
    fn dim(self) -> usize {
        match self {
            IdKind::Card | IdKind::Note => 12,
            IdKind::Deck | IdKind::Preset => 8,
        }
    }
}

fn id_keys(input: &ReviewInput) -> [(IdKind, i64); 4] {
    [
        (IdKind::Card, input.card_id),
        (IdKind::Note, input.note_id),
        (IdKind::Deck, input.deck_id),
        (IdKind::Preset, input.preset_id),
    ]
}

/// MT19937 continuing PyTorch's generator state, drawing `{-1.5, -0.5, 0.5, 1.5}` encodings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TorchIdRng {
    pub(crate) state: [u32; 624],
    pub(crate) index: usize,
}

impl Default for TorchIdRng {
    fn default() -> Self {
        Self {
            state: TORCH_ID_RNG_INITIAL_STATE,
            index: TORCH_ID_RNG_INITIAL_INDEX,
        }
    }
}

impl TorchIdRng {
    fn encoding(&mut self, dim: usize) -> Vec<f32> {
        (0..dim)
            .map(|_| (u64::from(self.next_u32()) % ID_SPLIT) as f32 - (ID_SPLIT - 1) as f32 / 2.0)
            .collect()
    }

    fn next_u32(&mut self) -> u32 {
        if self.index >= self.state.len() {
            self.twist();
        }
        let mut value = self.state[self.index];
        self.index += 1;
        value ^= value >> 11;
        value ^= (value << 7) & 0x9d2c_5680;
        value ^= (value << 15) & 0xefc6_0000;
        value ^ (value >> 18)
    }

    fn twist(&mut self) {
        let n = self.state.len();
        for index in 0..n {
            let twist =
                (self.state[index] & 0x8000_0000) | (self.state[(index + 1) % n] & 0x7fff_ffff);
            let mut value = self.state[(index + 397) % n] ^ (twist >> 1);
            if twist & 1 != 0 {
                value ^= 0x9908_b0df;
            }
            self.state[index] = value;
        }
        self.index = 0;
    }
}

/// Per-card feature bookkeeping.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CardFeatures {
    /// `card_set.len()` right after this card's latest review.
    pub(crate) last_new_cards: i64,
    /// Collection review index of this card's latest review.
    pub(crate) last_index: i64,
    pub(crate) first_day_offset: i64,
    pub(crate) elapsed_days_cumulative: i64,
    pub(crate) elapsed_seconds_cumulative: i64,
}

/// Collection-wide feature state carried across the review stream.
#[derive(Debug, Clone, PartialEq)]
pub struct FeatureState {
    pub(crate) first_day_offset: Option<i64>,
    pub(crate) previous_day_offset: Option<i64>,
    pub(crate) today: i64,
    pub(crate) today_reviews: i64,
    pub(crate) today_new_cards: i64,
    pub(crate) review_index: i64,
    /// Number of distinct cards reviewed so far.
    pub(crate) cards_seen: i64,
    pub(crate) cards: BTreeMap<i64, CardFeatures>,
    pub(crate) id_encodings: BTreeMap<(IdKind, i64), Vec<f32>>,
    pub(crate) id_rng: TorchIdRng,
}

impl Default for FeatureState {
    fn default() -> Self {
        Self {
            first_day_offset: None,
            previous_day_offset: None,
            today: -1,
            today_reviews: 0,
            today_new_cards: 0,
            review_index: 0,
            cards_seen: 0,
            cards: BTreeMap::new(),
            id_encodings: BTreeMap::new(),
            id_rng: TorchIdRng::default(),
        }
    }
}

fn creation_elapsed_is_query_only(input: &ReviewInput) -> bool {
    !input.is_query && input.ease.is_some() && input.card_type == Some(CARD_TYPE_LEARNING_START)
}

fn elapsed_seconds(input: &ReviewInput) -> i64 {
    if creation_elapsed_is_query_only(input) {
        return -1;
    }
    input
        .elapsed_seconds
        .or_else(|| input.elapsed_days.map(|d| d * SECONDS_PER_DAY))
        .unwrap_or(-1)
}

fn elapsed_days(input: &ReviewInput, elapsed_seconds: i64) -> i64 {
    if creation_elapsed_is_query_only(input) {
        return -1;
    }
    input.elapsed_days.unwrap_or(if elapsed_seconds >= 0 {
        elapsed_seconds / SECONDS_PER_DAY
    } else {
        -1
    })
}

/// `-1` marks a missing elapsed value. Anything below it (malformed history summed into a
/// cumulative total) encodes the same way rather than taking `ln` of a negative number.
fn log_elapsed(x: i64) -> f32 {
    if x <= -1 {
        0.0
    } else {
        (1.0 + 1e-5 + x as f32).ln()
    }
}

fn log3(x: i64) -> f32 {
    (3.0 + x as f32).ln()
}

fn cyclic(value: i64, period: i64) -> (f32, f32) {
    let angle = (value.rem_euclid(period) as f32) * 2.0 * std::f32::consts::PI / period as f32;
    (angle.sin(), angle.cos())
}

impl FeatureState {
    /// The 92 inputs for `input`, without changing the state. Unseen ids preview the
    /// encodings an answer would allocate, in the same order, without consuming the RNG.
    pub fn features_for(&self, input: &ReviewInput) -> Vec<f32> {
        let card = self.cards.get(&input.card_id);
        let elapsed_seconds = elapsed_seconds(input);
        let elapsed_days = elapsed_days(input, elapsed_seconds);
        let elapsed_days_cumulative = card.map_or(0, |c| c.elapsed_days_cumulative) + elapsed_days;
        let elapsed_seconds_cumulative =
            card.map_or(0, |c| c.elapsed_seconds_cumulative) + elapsed_seconds;
        let day_offset = self
            .first_day_offset
            .map_or(0, |first| input.day_offset - first);
        let day_offset_first = card.map_or(day_offset, |c| c.first_day_offset);
        let previous_day_offset = self.previous_day_offset.unwrap_or(0);
        let diff_new_cards = card.map_or(0, |c| self.cards_seen - c.last_new_cards);
        let diff_reviews = card.map_or(0, |c| (self.review_index - c.last_index - 1).max(0));

        let (mut today_new_cards, mut today_reviews) = (self.today_new_cards, self.today_reviews);
        if day_offset != self.today {
            today_new_cards = 0;
            today_reviews = -1;
        }
        today_reviews += 1;
        if card.is_none() {
            today_new_cards += 1;
        }

        let mut f = Vec::with_capacity(CARD_FEATURES);
        let (sec_sin, sec_cos) = cyclic(elapsed_seconds, SECONDS_PER_DAY);
        let (cum_sin, cum_cos) = cyclic(elapsed_seconds_cumulative, SECONDS_PER_DAY);
        f.extend([
            (log_elapsed(elapsed_days) - ELAPSED_DAYS_MEAN) / ELAPSED_DAYS_STD,
            (log_elapsed(elapsed_days_cumulative) - ELAPSED_DAYS_CUMULATIVE_MEAN)
                / ELAPSED_DAYS_CUMULATIVE_STD,
            (log_elapsed(elapsed_seconds) - ELAPSED_SECONDS_MEAN) / ELAPSED_SECONDS_STD,
            sec_sin,
            sec_cos,
            (log_elapsed(elapsed_seconds_cumulative) - ELAPSED_SECONDS_CUMULATIVE_MEAN)
                / ELAPSED_SECONDS_CUMULATIVE_STD,
            cum_sin,
            cum_cos,
            // A negative revlog `time` (a past clock jump) counts as 0 ms, as Anki's
            // database check and `anki-rwkv` do: `ln(10 + ms)` is NaN below -10 ms.
            input.duration_millis.map_or(0.0, |ms| {
                ((10.0 + ms.max(0) as f32).ln() - DURATION_MEAN) / DURATION_STD
            }),
        ]);
        let rating = input.ease.unwrap_or(0);
        for ease in 1..=4 {
            f.push(if !input.is_query && rating == ease {
                1.0
            } else {
                0.0
            });
        }
        f.extend([
            // note/deck/preset "missing" flags: every Mata card has all three ids.
            0.0,
            0.0,
            0.0,
            (std::f32::consts::E + (day_offset - previous_day_offset).max(0) as f32)
                .ln()
                .ln(),
            ((day_offset.rem_euclid(7) as f32) - 3.0) / 3.0,
            (log3(diff_new_cards) - DIFF_NEW_CARDS_MEAN) / DIFF_NEW_CARDS_STD,
            (log3(diff_reviews) - DIFF_REVIEWS_MEAN) / DIFF_REVIEWS_STD,
            (log3(today_new_cards) - CUM_NEW_CARDS_TODAY_MEAN) / CUM_NEW_CARDS_TODAY_STD,
            (log3(today_reviews) - CUM_REVIEWS_TODAY_MEAN) / CUM_REVIEWS_TODAY_STD,
            if input.is_query {
                0.0
            } else {
                input.card_type.unwrap_or(0) as f32 - 2.0
            },
            if input.is_query { 1.0 } else { 0.0 },
        ]);

        let mut preview_rng: Option<TorchIdRng> = None;
        for key in id_keys(input) {
            match self.id_encodings.get(&key) {
                Some(encoding) => f.extend_from_slice(encoding),
                None => f.extend(
                    preview_rng
                        .get_or_insert_with(|| self.id_rng.clone())
                        .encoding(key.0.dim()),
                ),
            }
        }
        for period in DAY_OFFSET_ENCODE_PERIODS {
            let phase = 2.0 * std::f32::consts::PI / period;
            let day = day_offset.rem_euclid(period as i64) as f32;
            let first = day_offset_first.rem_euclid(period as i64) as f32;
            f.extend([
                (phase * day).sin(),
                (phase * day).cos(),
                (phase * first).sin(),
                (phase * first).cos(),
            ]);
        }
        assert_eq!(f.len(), CARD_FEATURES, "feature layout drifted");
        f
    }

    /// Advances the state past an answered review (queries never call this).
    pub fn store_review(&mut self, input: &ReviewInput) {
        for key in id_keys(input) {
            if !self.id_encodings.contains_key(&key) {
                let encoding = self.id_rng.encoding(key.0.dim());
                self.id_encodings.insert(key, encoding);
            }
        }
        let elapsed_seconds = elapsed_seconds(input);
        let elapsed_days = elapsed_days(input, elapsed_seconds);
        let day_offset = self
            .first_day_offset
            .map_or(0, |first| input.day_offset - first);
        if self.first_day_offset.is_none() {
            self.first_day_offset = Some(input.day_offset);
        }
        if day_offset != self.today {
            self.today = day_offset;
            self.today_new_cards = 0;
            self.today_reviews = -1;
        }
        self.today_reviews += 1;
        if !self.cards.contains_key(&input.card_id) {
            self.today_new_cards += 1;
            self.cards_seen += 1;
            self.cards.insert(
                input.card_id,
                CardFeatures {
                    first_day_offset: day_offset,
                    ..CardFeatures::default()
                },
            );
        }
        let cards_seen = self.cards_seen;
        let review_index = self.review_index;
        let card = self
            .cards
            .get_mut(&input.card_id)
            .unwrap_or_else(|| unreachable!("card inserted above"));
        card.elapsed_days_cumulative += elapsed_days;
        card.elapsed_seconds_cumulative += elapsed_seconds;
        card.last_index = review_index;
        card.last_new_cards = cards_seen;
        self.previous_day_offset = Some(day_offset);
        self.review_index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(card_id: i64, ease: u8, day: i64, elapsed_days: Option<i64>) -> ReviewInput {
        ReviewInput {
            card_id,
            note_id: card_id + 1000,
            deck_id: 1,
            preset_id: 1,
            is_query: false,
            ease: Some(ease),
            duration_millis: Some(4000),
            card_type: Some(if elapsed_days.is_none() { 0 } else { 2 }),
            day_offset: day,
            elapsed_days,
            elapsed_seconds: elapsed_days.map(|d| d * SECONDS_PER_DAY),
        }
    }

    #[test]
    fn feature_layout_and_query_preview_do_not_consume_rng() {
        let mut state = FeatureState::default();
        let first = answer(1, 3, 10, None);
        let preview = state.features_for(&first);
        assert_eq!(preview.len(), CARD_FEATURES);
        let rng_before = state.id_rng.clone();
        let _ = state.features_for(&first);
        assert_eq!(
            state.id_rng, rng_before,
            "features_for must not consume ids"
        );
        state.store_review(&first);
        // The encodings the answer stored are exactly the previewed ones.
        assert_eq!(state.features_for(&first)[24..64], preview[24..64]);
        assert_eq!(state.cards_seen, 1);
        assert_eq!(state.review_index, 1);
    }

    #[test]
    fn id_encodings_take_values_in_split_levels() {
        let mut rng = TorchIdRng::default();
        let values = rng.encoding(1000);
        assert!(values.iter().all(|v| [-1.5, -0.5, 0.5, 1.5].contains(v)));
        // 1000 draws cross the 624-word boundary, exercising the twist.
        assert!(rng.index < 624);
    }

    #[test]
    fn negative_day_delta_from_clock_skew_stays_finite() {
        let mut state = FeatureState::default();
        state.store_review(&answer(1, 3, 10, None));
        state.store_review(&answer(1, 3, 20, Some(10)));
        // Querying a card when local clock is days behind the latest synced review.
        let skewed_query = ReviewInput {
            card_id: 2,
            note_id: 1002,
            deck_id: 1,
            preset_id: 1,
            is_query: true,
            ease: None,
            duration_millis: None,
            card_type: None,
            day_offset: 12,
            elapsed_days: None,
            elapsed_seconds: None,
        };
        let features = state.features_for(&skewed_query);
        assert_eq!(features.len(), CARD_FEATURES);
        assert!(
            features.iter().all(|v| v.is_finite()),
            "skewed query produced non-finite feature: {features:?}"
        );
    }

    #[test]
    fn negative_review_duration_encodes_as_zero() {
        let mut state = FeatureState::default();
        state.store_review(&answer(1, 3, 10, None));
        let zero = ReviewInput {
            duration_millis: Some(0),
            ..answer(1, 3, 12, Some(2))
        };
        for duration in [-3_658, -11, -10, -9, -1] {
            let negative = ReviewInput {
                duration_millis: Some(duration),
                ..zero.clone()
            };
            let features = state.features_for(&negative);
            assert!(
                features.iter().all(|v| v.is_finite()),
                "duration {duration}: {features:?}"
            );
            assert_eq!(features, state.features_for(&zero), "duration {duration}");
        }
    }

    #[test]
    fn elapsed_below_missing_marker_encodes_as_missing() {
        assert_eq!(log_elapsed(-2), log_elapsed(-1));
        assert_eq!(log_elapsed(i64::MIN), 0.0);
    }
}

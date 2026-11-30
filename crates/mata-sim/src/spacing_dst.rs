//! RWKV-Instant repeat spacing (`mata_scheduler::RepeatSpacing`, `intervening_reviews`) over
//! random answer streams.
//!
//! Invariant: a card is eligible exactly when, by a direct count over the whole stream, at
//! least `min_intervening_reviews` other answers followed its last one (or that answer is
//! outside the counted window) and at least `min_elapsed_secs` passed since it.

use std::collections::BTreeMap;

use mata_core::{DeterministicRng, Rng};
use mata_scheduler::{RepeatSpacing, intervening_reviews};

type Rule = fn(RepeatSpacing, Option<i64>, Option<u32>) -> bool;

fn check(seed: u64, rule: Rule) -> Result<(), String> {
    let mut rng = DeterministicRng::from_seed(seed ^ 0x5BAC_1000_0000_0001);
    for round in 0..64 {
        let spacing = RepeatSpacing {
            min_intervening_reviews: rng.next_range_u64(8) as u32,
            min_elapsed_secs: rng.next_range_u64(120) as u32,
        };
        let cards = 1 + rng.next_range_u64(6) as i64;
        let mut now = 0i64;
        // Oldest first: (card, answered at).
        let mut answers = Vec::new();
        for _ in 0..rng.next_range_u64(40) {
            now += rng.next_range_u64(40) as i64;
            answers.push((rng.next_range_u64(cards as u64) as i64, now));
        }
        now += rng.next_range_u64(60) as i64;
        let newest_first: Vec<i64> = answers.iter().rev().map(|&(c, _)| c).collect();
        let window = spacing.min_intervening_reviews;
        let counted = intervening_reviews(&newest_first, window);
        let last: BTreeMap<i64, i64> = answers.iter().map(|&(c, at)| (c, at)).collect();
        for card in 0..cards {
            let expected = match answers.iter().rposition(|&(c, _)| c == card) {
                None => true,
                Some(pos) => {
                    let others = (answers.len() - 1 - pos) as u32;
                    let reviews_ok = window == 0 || others >= window;
                    reviews_ok && now - answers[pos].1 >= i64::from(spacing.min_elapsed_secs)
                }
            };
            let got = rule(
                spacing,
                last.get(&card).map(|&at| now - at),
                counted.get(&card).copied(),
            );
            if got != expected {
                return Err(format!(
                    "seed {seed} round {round}: card {card} with {spacing:?} eligible={got}, \
                     direct count says {expected} (answers {answers:?}, now {now})"
                ));
            }
        }
    }
    Ok(())
}

pub fn run_repeat_spacing(seed: u64) -> Result<(), String> {
    check(seed, RepeatSpacing::allows)
}

/// An off-by-one that lets a card back after one answer too few must be caught.
pub fn canary_repeat_spacing_off_by_one_detected() -> Result<(), String> {
    fn lenient(spacing: RepeatSpacing, elapsed: Option<i64>, reviews: Option<u32>) -> bool {
        spacing.allows(elapsed, reviews.map(|n| n + 1))
    }
    for seed in 0..8 {
        if check(seed, lenient).is_err() {
            return Ok(());
        }
    }
    Err("canary_repeat_spacing_off_by_one_detected: an off-by-one spacing rule passed".into())
}

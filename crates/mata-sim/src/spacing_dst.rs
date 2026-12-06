//! RWKV-Instant repeat spacing (`mata_scheduler::RepeatSpacing`, `intervening_reviews`) over
//! random answer streams.
//!
//! Invariant: a card is eligible exactly when, by a direct count over the whole stream, at
//! least `min_intervening_reviews` other answers followed its last one (or that answer is
//! outside the counted window) and at least `min_elapsed_secs` passed since it.
//!
//! Invariant (`learning_count`): over a random session of learning and review answers, the
//! learning count (`SpacedLearning::count`) is the number of learning cards due, however
//! spacing splits them between offered and held. So an answer to a review card never moves
//! it, the answer that releases a held card included.

use std::collections::{BTreeMap, BTreeSet};

use mata_core::{DeterministicRng, Rng};
use mata_scheduler::{RepeatSpacing, SpacedLearning, intervening_reviews};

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

type LearningCount = fn(&SpacedLearning<i64>) -> usize;

fn check_learning_count(seed: u64, count: LearningCount) -> Result<(), String> {
    let mut rng = DeterministicRng::from_seed(seed ^ 0x5BAC_1000_0000_0002);
    for round in 0..64 {
        let spacing = RepeatSpacing {
            min_intervening_reviews: 1 + rng.next_range_u64(6) as u32,
            min_elapsed_secs: rng.next_range_u64(60) as u32,
        };
        let cards = 2 + rng.next_range_u64(10) as i64;
        let mut learning: BTreeSet<i64> = BTreeSet::new();
        let mut now = 0i64;
        let mut answers: Vec<(i64, i64)> = Vec::new();
        let mut before: Option<usize> = None;
        for step in 0..rng.next_range_u64(60) {
            let newest_first: Vec<i64> = answers.iter().rev().map(|&(c, _)| c).collect();
            let counted = intervening_reviews(&newest_first, spacing.min_intervening_reviews);
            let last: BTreeMap<i64, i64> = answers.iter().copied().collect();
            let allows =
                |c: &i64| spacing.allows(last.get(c).map(|&at| now - at), counted.get(c).copied());
            let split = SpacedLearning::split(learning.iter().copied(), allows);
            if split.offered.iter().chain(&split.held).count() != learning.len() {
                return Err(format!("seed {seed} round {round}: split lost a card"));
            }
            let got = count(&split);
            if got != learning.len() {
                return Err(format!(
                    "seed {seed} round {round} step {step}: learning count {got}, {} due                      ({} held by {spacing:?})",
                    learning.len(),
                    split.held.len()
                ));
            }
            // An answer to a review card leaves the learning set as it was, so the count
            // must not move.
            if let Some(prev) = before
                && prev != got
            {
                return Err(format!(
                    "seed {seed} round {round} step {step}: a review answer moved the                      learning count {prev} -> {got}"
                ));
            }
            now += rng.next_range_u64(30) as i64;
            let card = rng.next_range_u64(cards as u64) as i64;
            answers.push((card, now));
            before = match rng.next_range_u64(3) {
                // Again on a review, or a further step: the card is (still) learning.
                0 => {
                    let was = learning.contains(&card);
                    learning.insert(card);
                    was.then_some(got)
                }
                // Graduates, or a learning step goes past today.
                1 => {
                    let was = learning.remove(&card);
                    (!was).then_some(got)
                }
                // Good on a review card that is not learning.
                _ => (!learning.contains(&card)).then_some(got),
            };
        }
    }
    Ok(())
}

pub fn run_learning_count(seed: u64) -> Result<(), String> {
    check_learning_count(seed, SpacedLearning::count)
}

/// Counting only the learning cards offered now, the bug this invariant pins, must be
/// caught.
pub fn canary_learning_count_skips_held_detected() -> Result<(), String> {
    fn offered_only(split: &SpacedLearning<i64>) -> usize {
        split.offered.len()
    }
    for seed in 0..8 {
        if check_learning_count(seed, offered_only).is_err() {
            return Ok(());
        }
    }
    Err("canary_learning_count_skips_held_detected: an offered-only count passed".into())
}

type ReleaseIdle = fn(&mut SpacedLearning<i64>, &dyn Fn(&i64) -> bool) -> Vec<i64>;

fn check_idle_release(seed: u64, release_idle: ReleaseIdle) -> Result<(), String> {
    let mut rng = DeterministicRng::from_seed(seed ^ 0x5BAC_1000_0000_0003);
    for round in 0..64 {
        let spacing = RepeatSpacing {
            min_intervening_reviews: rng.next_range_u64(6) as u32,
            min_elapsed_secs: rng.next_range_u64(90) as u32,
        };
        let learning_cards = 1 + rng.next_range_u64(4) as i64;
        let mut learning: BTreeSet<i64> = (0..learning_cards).collect();
        // Review cards (ids past the learning ones) left to show; once they run out only
        // learning cards can keep the session going.
        let mut reviews: Vec<i64> = (0..rng.next_range_u64(6) as i64)
            .map(|i| learning_cards + i)
            .collect();
        let mut now = 0i64;
        let mut answers: Vec<(i64, i64)> = Vec::new();
        for step in 0..80 {
            if learning.is_empty() && reviews.is_empty() {
                break;
            }
            let newest_first: Vec<i64> = answers.iter().rev().map(|&(c, _)| c).collect();
            let counted = intervening_reviews(&newest_first, spacing.min_intervening_reviews);
            let last: BTreeMap<i64, i64> = answers.iter().copied().collect();
            let allows = |c: &i64, spacing: RepeatSpacing| {
                spacing.allows(last.get(c).map(|&at| now - at), counted.get(c).copied())
            };
            let mut split = SpacedLearning::split(learning.iter().copied(), |c| allows(c, spacing));
            let mut queue: Vec<i64> = split.offered.iter().chain(&reviews).copied().collect();
            if queue.is_empty() {
                let relaxed = spacing.without_intervening_reviews();
                let relaxable: Vec<i64> = split
                    .held
                    .iter()
                    .copied()
                    .filter(|c| allows(c, relaxed))
                    .collect();
                let held_before = split.held.clone();
                let released = release_idle(&mut split, &|c| allows(c, relaxed));
                // Due learning cards must never end the session.
                if released.is_empty() {
                    return Err(format!(
                        "seed {seed} round {round} step {step}: nothing else to show but \
                         {held_before:?} stay held by {spacing:?}, ending the session"
                    ));
                }
                // The relaxed guard still decides when it lets anything through.
                let expected = if relaxable.is_empty() {
                    held_before.clone()
                } else {
                    relaxable
                };
                if released != expected {
                    return Err(format!(
                        "seed {seed} round {round} step {step}: released {released:?} of \
                         {held_before:?}, expected {expected:?} under {spacing:?}"
                    ));
                }
                if split.held.len() + released.len() != held_before.len() {
                    return Err(format!(
                        "seed {seed} round {round} step {step}: release lost a held card"
                    ));
                }
                queue = released;
            }
            let card = queue[rng.next_range_u64(queue.len() as u64) as usize];
            // Short gaps keep cards inside `min_elapsed_secs` often.
            now += rng.next_range_u64(15) as i64;
            answers.push((card, now));
            reviews.retain(|&c| c != card);
            if learning.contains(&card) && rng.next_range_u64(3) == 0 {
                learning.remove(&card);
            }
        }
    }
    Ok(())
}

pub fn run_idle_release(seed: u64) -> Result<(), String> {
    check_idle_release(seed, |split, relaxed| split.release_idle(relaxed))
}

/// The bug this pins: only the relaxed guard on an otherwise empty queue, which ended the
/// session while a lone learning card waited out `min_elapsed_secs`.
pub fn canary_idle_release_relaxed_only_detected() -> Result<(), String> {
    for seed in 0..8 {
        if check_idle_release(seed, |split, relaxed| split.release(relaxed)).is_err() {
            return Ok(());
        }
    }
    Err("canary_idle_release_relaxed_only_detected: a relaxed-only release passed".into())
}

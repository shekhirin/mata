//! Daily limits (`mata_scheduler::DailyAllowance`) over random deck trees and gathering
//! orders.
//!
//! Invariant: every `take_review`/`take_new` answers exactly what a direct count over the
//! cards queued so far says, for every deck on the card's chain:
//! - a review fits while `review_studied + reviews queued < review_limit`;
//! - a new card fits while `new_studied + new queued < new_limit` and
//!   `review_studied + new_studied + reviews queued + new queued < review_limit`: new cards
//!   studied earlier today count against the review limit (upstream v3's default) for
//!   further new cards, but never block due reviews.

use std::collections::BTreeMap;

use mata_core::{DeterministicRng, Rng};
use mata_scheduler::{DailyAllowance, DeckDay};

type Build = fn(Vec<(i64, DeckDay)>) -> DailyAllowance;

/// Deck ids are 1..=decks; each deck's parent is a lower id (or none), so chains are
/// leaf-first like `DeckTree::chains`.
fn random_chains(rng: &mut DeterministicRng, decks: i64) -> BTreeMap<i64, Vec<i64>> {
    let mut chains: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for deck in 1..=decks {
        let mut chain = vec![deck];
        if deck > 1 && rng.next_range_u64(3) != 0 {
            let parent = 1 + rng.next_range_u64((deck - 1) as u64) as i64;
            chain.extend(chains[&parent].iter().copied());
        }
        chains.insert(deck, chain);
    }
    chains
}

fn random_limit(rng: &mut DeterministicRng) -> i64 {
    // Filtered decks are unbounded; the rest straddle what gets studied and queued.
    if rng.next_range_u64(8) == 0 {
        i64::MAX
    } else {
        rng.next_range_u64(12) as i64
    }
}

fn check(seed: u64, build: Build) -> Result<(), String> {
    let mut rng = DeterministicRng::from_seed(seed ^ 0x11A1_7000_0000_0001);
    for round in 0..64 {
        let decks = 1 + rng.next_range_u64(5) as i64;
        let chains = random_chains(&mut rng, decks);
        let mut days = BTreeMap::new();
        for &deck in chains.keys() {
            days.insert(
                deck,
                DeckDay {
                    new_limit: random_limit(&mut rng),
                    review_limit: random_limit(&mut rng),
                    new_studied: rng.next_range_u64(6) as i64,
                    review_studied: rng.next_range_u64(6) as i64,
                },
            );
        }
        // Studied counts cover the subtree, as `daily_allowance` sums them.
        let mut subtree = days.clone();
        for (deck, chain) in &chains {
            for parent in &chain[1..] {
                let child = days[deck];
                if let Some(p) = subtree.get_mut(parent) {
                    p.new_studied += child.new_studied;
                    p.review_studied += child.review_studied;
                }
            }
        }
        let mut allowance = build(subtree.iter().map(|(&d, &day)| (d, day)).collect());
        let mut new_queued: BTreeMap<i64, i64> = BTreeMap::new();
        let mut reviews_queued: BTreeMap<i64, i64> = BTreeMap::new();
        // Upstream gathers learning and reviews before new cards; a random mix also covers
        // the interleaving a later queue rebuild sees.
        for step in 0..rng.next_range_u64(40) {
            // Deck 0 is not in the tree and has no allowance.
            let deck = rng.next_range_u64(decks as u64 + 1) as i64;
            let chain = chains.get(&deck).cloned().unwrap_or_else(|| vec![deck]);
            let is_new = rng.next_range_u64(2) == 0;
            let n = |m: &BTreeMap<i64, i64>, d: i64| m.get(&d).copied().unwrap_or(0);
            let expected = chain.iter().all(|&d| {
                let Some(day) = subtree.get(&d) else {
                    return false;
                };
                let reviews_used = day.review_studied as i128 + n(&reviews_queued, d) as i128;
                if is_new {
                    let new_used = day.new_studied as i128 + n(&new_queued, d) as i128;
                    new_used < day.new_limit as i128
                        && reviews_used + new_used < day.review_limit as i128
                } else {
                    reviews_used < day.review_limit as i128
                }
            });
            let got = if is_new {
                allowance.take_new(&chain)
            } else {
                allowance.take_review(&chain)
            };
            if got != expected {
                return Err(format!(
                    "seed {seed} round {round} step {step}: take_{} on chain {chain:?} \
                     returned {got}, direct count says {expected} (decks {subtree:?}, \
                     queued new {new_queued:?}, reviews {reviews_queued:?})",
                    if is_new { "new" } else { "review" }
                ));
            }
            if got {
                let queued = if is_new {
                    &mut new_queued
                } else {
                    &mut reviews_queued
                };
                for &d in &chain {
                    *queued.entry(d).or_default() += 1;
                }
            }
        }
    }
    Ok(())
}

pub fn run_daily_limits(seed: u64) -> Result<(), String> {
    check(seed, DailyAllowance::new)
}

/// The bug this pins: new cards studied today left out of the review limit that further
/// new cards share, so a deck kept introducing new cards past it.
pub fn canary_daily_limits_new_studied_ignored_detected() -> Result<(), String> {
    fn forgets_new_studied(decks: Vec<(i64, DeckDay)>) -> DailyAllowance {
        DailyAllowance::new(decks.into_iter().map(|(d, day)| {
            (
                d,
                DeckDay {
                    new_limit: day.new_limit.saturating_sub(day.new_studied),
                    new_studied: 0,
                    ..day
                },
            )
        }))
    }
    for seed in 0..8 {
        if check(seed, forgets_new_studied).is_err() {
            return Ok(());
        }
    }
    Err(
        "canary_daily_limits_new_studied_ignored_detected: limits that ignore new cards \
         studied today passed"
            .into(),
    )
}

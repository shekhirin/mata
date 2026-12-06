//! Daily limits while a queue is gathered. A card consumes the allowance of its deck and
//! every parent. New cards also count against the review limit (upstream v3's default,
//! `new_cards_ignore_review_limit` off): they need, and use, a share of what reviews leave,
//! including new cards already studied today. Unlike upstream, new cards studied today do
//! not shrink the allowance for due reviews themselves.

use std::collections::BTreeMap;

/// One deck's limits for today and what its whole subtree studied today. A filtered deck,
/// bounded by its search instead, carries `i64::MAX` limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeckDay {
    pub new_limit: i64,
    pub review_limit: i64,
    pub new_studied: i64,
    pub review_studied: i64,
}

/// What is left of today's limits per deck.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyAllowance {
    new: BTreeMap<i64, i64>,
    review: BTreeMap<i64, i64>,
    /// The review allowance left for new cards: `review_limit - review_studied -
    /// new_studied`, also spent by queued reviews.
    review_for_new: BTreeMap<i64, i64>,
}

impl DailyAllowance {
    pub fn new(decks: impl IntoIterator<Item = (i64, DeckDay)>) -> Self {
        let mut new = BTreeMap::new();
        let mut review = BTreeMap::new();
        let mut review_for_new = BTreeMap::new();
        for (deck, day) in decks {
            let review_left = day.review_limit.saturating_sub(day.review_studied);
            new.insert(deck, day.new_limit.saturating_sub(day.new_studied).max(0));
            review.insert(deck, review_left.max(0));
            review_for_new.insert(deck, review_left.saturating_sub(day.new_studied).max(0));
        }
        Self {
            new,
            review,
            review_for_new,
        }
    }

    /// Takes one review (or interday learning card) along `chain`, the card's deck and its
    /// parents. A deck absent from the allowance has none.
    pub fn take_review(&mut self, chain: &[i64]) -> bool {
        if !Self::fits(&self.review, chain) {
            return false;
        }
        Self::take(&mut self.review, chain);
        for d in chain {
            if let Some(left) = self.review_for_new.get_mut(d) {
                *left = (*left - 1).max(0);
            }
        }
        true
    }

    /// Takes one new card along `chain`: it needs both the new allowance and the review
    /// allowance left for new cards, and uses both.
    pub fn take_new(&mut self, chain: &[i64]) -> bool {
        if !Self::fits(&self.new, chain) || !Self::fits(&self.review_for_new, chain) {
            return false;
        }
        Self::take(&mut self.new, chain);
        Self::take(&mut self.review_for_new, chain);
        true
    }

    fn fits(map: &BTreeMap<i64, i64>, chain: &[i64]) -> bool {
        chain
            .iter()
            .all(|d| map.get(d).is_some_and(|&left| left > 0))
    }

    fn take(map: &mut BTreeMap<i64, i64>, chain: &[i64]) {
        for d in chain {
            if let Some(left) = map.get_mut(d) {
                *left -= 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(new_limit: i64, review_limit: i64, new_studied: i64, review_studied: i64) -> DeckDay {
        DeckDay {
            new_limit,
            review_limit,
            new_studied,
            review_studied,
        }
    }

    #[test]
    fn new_cards_studied_today_block_new_cards_but_not_reviews() {
        // 5 reviews allowed, 2 reviewed and 3 new studied today: no new card fits,
        // but the 3 remaining reviews do.
        let mut allowance = DailyAllowance::new([(1, day(20, 5, 3, 2))]);
        assert!(!allowance.take_new(&[1]));
        for _ in 0..3 {
            assert!(allowance.take_review(&[1]));
        }
        assert!(!allowance.take_review(&[1]));
    }

    #[test]
    fn queued_reviews_and_new_cards_share_the_review_limit() {
        let mut allowance = DailyAllowance::new([(1, day(20, 3, 0, 0))]);
        assert!(allowance.take_review(&[1]));
        assert!(allowance.take_new(&[1]));
        assert!(allowance.take_new(&[1]));
        assert!(!allowance.take_new(&[1]));
        assert!(allowance.take_review(&[1]));
    }

    #[test]
    fn a_parent_caps_new_cards_of_every_child() {
        let mut allowance = DailyAllowance::new([
            (1, day(9999, 3, 0, 2)),
            (2, day(10, 10, 0, 0)),
            (3, day(10, 10, 0, 0)),
        ]);
        assert!(allowance.take_new(&[2, 1]));
        assert!(!allowance.take_new(&[3, 1]));
        assert!(!allowance.take_review(&[4]));
    }

    #[test]
    fn unlimited_decks_never_overflow() {
        let mut allowance = DailyAllowance::new([(1, day(i64::MAX, i64::MAX, 3, 4))]);
        assert!(allowance.take_new(&[1]));
        assert!(allowance.take_review(&[1]));
    }
}

//! Per-step queue counts ([`crate::format::step_counts`]) on a collection.

use super::Collection;
use crate::error::MataResult;
use crate::format::step_counts::{self, DeckQueueCounts, DeckStepCounts, StepCounts};

impl Collection {
    /// Records the collection-wide queue counts observed immediately after `counts.revlog_id`.
    pub fn record_step_counts(&mut self, counts: StepCounts) -> MataResult<()> {
        step_counts::record(&self.anki_conn, counts)
    }

    /// Records the collection-wide queue counts after `counts.revlog_id` together with
    /// their split by home deck (see [`step_counts::record_with_decks`]).
    pub fn record_step_counts_with_decks(
        &mut self,
        counts: StepCounts,
        decks: &[DeckQueueCounts],
    ) -> MataResult<()> {
        step_counts::record_with_decks(&self.anki_conn, counts, decks)
    }

    /// Recorded per-deck queue counts for reviews with `revlog_id` in `[from_ms, to_ms)`,
    /// ascending.
    pub fn deck_step_counts_in_range(
        &self,
        from_ms: i64,
        to_ms: i64,
    ) -> MataResult<Vec<DeckStepCounts>> {
        step_counts::decks_in_range(&self.anki_conn, from_ms, to_ms)
    }

    /// Recorded queue counts for `revlog_id`, if any.
    pub fn step_count_for(&self, revlog_id: i64) -> MataResult<Option<StepCounts>> {
        step_counts::for_revlog(&self.anki_conn, revlog_id)
    }

    /// Recorded queue counts for reviews with `revlog_id` in `[from_ms, to_ms)`, ascending.
    pub fn step_counts_in_range(&self, from_ms: i64, to_ms: i64) -> MataResult<Vec<StepCounts>> {
        step_counts::in_range(&self.anki_conn, from_ms, to_ms)
    }
}

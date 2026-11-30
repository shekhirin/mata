//! What each imported note's package last carried (see [`crate::format::upstream`]).

use super::Collection;
use crate::error::MataResult;
use crate::format::upstream::{self, NoteUpstream};
use crate::platform::Clock;

impl Collection {
    /// The package version `note_id` was last imported at: the base its next re-import
    /// merges against.
    pub fn note_upstream(&self, note_id: i64) -> MataResult<Option<NoteUpstream>> {
        upstream::note_upstream(&self.anki_conn, note_id)
    }

    /// Stops merging `note_ids` with their package: the next import replaces them whole,
    /// as Anki does. Returns how many notes had a package version.
    pub fn forget_note_upstream(
        &mut self,
        note_ids: &[i64],
        clock: &dyn Clock,
    ) -> MataResult<usize> {
        let tx = self.anki_conn.unchecked_transaction()?;
        let forgotten = upstream::forget_note_upstream(&tx, note_ids, clock)?;
        tx.commit()?;
        Ok(forgotten)
    }
}

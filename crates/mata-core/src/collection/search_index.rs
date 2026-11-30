//! Folded full-text search and duplicate detection over the Mata layer's
//! [`crate::format::search`] index.

use super::Collection;
use crate::error::{MataError, MataResult};
use crate::format::search;

impl Collection {
    /// Note ids whose fields contain every term of `query`, compared folded (see
    /// [`search::fold_for_search`]), best match first, at most `limit` of them.
    pub fn search_text(&self, query: &str, limit: usize) -> MataResult<Vec<i64>> {
        search::search_text(&self.anki_conn, query, limit)
    }

    /// Groups of notes of `notetype_id` whose fields `field_ids` (`FieldConfig.id`, see
    /// [`crate::format::identity`]) are equal once folded.
    pub fn find_duplicates(
        &self,
        notetype_id: i64,
        field_ids: &[i64],
    ) -> MataResult<Vec<Vec<i64>>> {
        let notetype = self
            .get_notetype(notetype_id)?
            .ok_or_else(|| MataError::NotFound(format!("notetype {notetype_id}")))?;
        let ords = search::field_ords(notetype_id, &notetype.field_ids, field_ids)?;
        search::find_duplicates(
            &self.anki_conn,
            notetype_id,
            notetype.field_ids.len(),
            &ords,
        )
    }
}

//! Note links ([`crate::format::links`]) on a collection.

use rusqlite::OptionalExtension;

use super::Collection;
use crate::error::{MataError, MataResult};
use crate::format::links::{
    LinkKind, NoteLink, StudyLinks, decode_link, link_from_row, link_id, study_links,
};
use crate::platform::Clock;

impl Collection {
    fn note_guid(&self, note_id: i64) -> MataResult<String> {
        self.anki_conn
            .query_row("SELECT guid FROM notes WHERE id = ?1", [note_id], |r| {
                r.get(0)
            })
            .optional()?
            .ok_or_else(|| MataError::NotFound(format!("note {note_id}")))
    }

    /// Resolves both ends, ordered as the link's id orders them.
    fn link_ends(
        &self,
        src_note_id: i64,
        dst_note_id: i64,
        kind: LinkKind,
    ) -> MataResult<(String, [(i64, String); 2])> {
        if src_note_id == dst_note_id {
            return Err(MataError::InvalidInput(format!(
                "note {src_note_id} cannot link to itself"
            )));
        }
        let mut ends = [
            (src_note_id, self.note_guid(src_note_id)?),
            (dst_note_id, self.note_guid(dst_note_id)?),
        ];
        if kind.is_symmetric() && ends[1].1 < ends[0].1 {
            ends.swap(0, 1);
        }
        Ok((link_id(kind, &ends[0].1, &ends[1].1), ends))
    }

    /// Links two notes; linking an already linked pair changes nothing.
    pub fn link_notes(
        &mut self,
        src_note_id: i64,
        dst_note_id: i64,
        kind: LinkKind,
        clock: &dyn Clock,
    ) -> MataResult<NoteLink> {
        let (id, [(src, src_guid), (dst, dst_guid)]) =
            self.link_ends(src_note_id, dst_note_id, kind)?;
        // Advance `mod` past any tombstoned row so re-linking in the same second (or
        // under backward clock skew) strictly outranks the tombstone it replaces.
        self.anki_conn.execute(
            "INSERT INTO mata.note_links
                 (id, src_guid, dst_guid, src_note_id, dst_note_id, kind, mod, deleted, lusn)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, -1)
             ON CONFLICT (id) DO UPDATE SET
                 src_note_id = excluded.src_note_id, dst_note_id = excluded.dst_note_id,
                 mod = MAX(note_links.mod + 1, excluded.mod), deleted = 0, lusn = -1
             WHERE deleted = 1",
            (
                &id,
                &src_guid,
                &dst_guid,
                src,
                dst,
                kind.as_str(),
                clock.now_epoch_secs(),
            ),
        )?;
        let link = self.anki_conn.query_row(
            "SELECT id, src_note_id, dst_note_id, kind, mod FROM mata.note_links WHERE id = ?1",
            [&id],
            link_from_row,
        )?;
        decode_link(link)
    }

    /// Removes a link; `false` if the notes were not linked so.
    pub fn unlink_notes(
        &mut self,
        src_note_id: i64,
        dst_note_id: i64,
        kind: LinkKind,
        clock: &dyn Clock,
    ) -> MataResult<bool> {
        let (id, _) = self.link_ends(src_note_id, dst_note_id, kind)?;
        Ok(self.anki_conn.execute(
            "UPDATE mata.note_links SET deleted = 1, mod = MAX(mod + 1, ?2), lusn = -1 WHERE id = ?1 AND deleted = 0",
            (&id, clock.now_epoch_secs()),
        )? == 1)
    }

    /// Links from or to `note_id` whose other note exists, by id.
    pub fn note_links(&self, note_id: i64) -> MataResult<Vec<NoteLink>> {
        let mut stmt = self.anki_conn.prepare(
            "SELECT l.id, l.src_note_id, l.dst_note_id, l.kind, l.mod FROM mata.note_links AS l
             JOIN main.notes AS s ON s.id = l.src_note_id
             JOIN main.notes AS d ON d.id = l.dst_note_id
             WHERE l.deleted = 0 AND (l.src_note_id = ?1 OR l.dst_note_id = ?1)
             ORDER BY l.id",
        )?;
        let rows = stmt.query_map([note_id], link_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(decode_link(row?)?);
        }
        Ok(out)
    }

    /// See [`StudyLinks`].
    pub fn study_links(&self) -> MataResult<StudyLinks> {
        study_links(&self.anki_conn)
    }
}

//! Structured field types ([`crate::format::field_types`]) on a collection.

use rusqlite::OptionalExtension;

use super::Collection;
use crate::error::{MataError, MataResult};
use crate::format::field_types::{FieldKind, FieldType, kinds_of_notetype, validate_kind};
use crate::platform::Clock;

impl Collection {
    /// Every field of `notetype_id` in order, with its type.
    pub fn field_kinds(&self, notetype_id: i64) -> MataResult<Vec<FieldType>> {
        let notetype = self
            .get_notetype(notetype_id)?
            .ok_or_else(|| MataError::NotFound(format!("notetype {notetype_id}")))?;
        let kinds = kinds_of_notetype(&self.anki_conn, notetype_id)?;
        let mut out = Vec::with_capacity(notetype.fields.len());
        for (ord, (name, field_id)) in notetype.fields.iter().zip(&notetype.field_ids).enumerate() {
            let field_id = field_id.ok_or_else(|| {
                MataError::SchemaViolation(format!(
                    "field {name} of notetype {notetype_id} has no id"
                ))
            })?;
            out.push(FieldType {
                field_id,
                ord,
                name: name.clone(),
                kind: kinds.get(&field_id).cloned().unwrap_or(FieldKind::Html),
            });
        }
        Ok(out)
    }

    pub fn set_field_kind(
        &mut self,
        notetype_id: i64,
        field_id: i64,
        kind: &FieldKind,
        clock: &dyn Clock,
    ) -> MataResult<()> {
        validate_kind(kind)?;
        self.check_field_of(notetype_id, field_id)?;
        // Advance `mod` past any existing row so a local edit in the same second (or
        // under backward clock skew) strictly outranks the synced row it replaces.
        self.anki_conn.execute(
            "INSERT INTO mata.field_types (field_id, notetype_id, kind, mod, deleted, lusn)
             VALUES (?1, ?2, ?3, ?4, 0, -1)
             ON CONFLICT (field_id) DO UPDATE SET
                 notetype_id = excluded.notetype_id, kind = excluded.kind,
                 mod = MAX(field_types.mod + 1, excluded.mod),
                 deleted = 0, lusn = -1",
            (
                field_id,
                notetype_id,
                serde_json::to_string(kind)?,
                clock.now_epoch_secs(),
            ),
        )?;
        Ok(())
    }

    /// Makes the field plain HTML again. The row stays as a tombstone (see the table).
    pub fn clear_field_kind(
        &mut self,
        notetype_id: i64,
        field_id: i64,
        clock: &dyn Clock,
    ) -> MataResult<bool> {
        self.check_field_of(notetype_id, field_id)?;
        Ok(self.anki_conn.execute(
            "UPDATE mata.field_types SET deleted = 1, mod = MAX(mod + 1, ?2), lusn = -1
             WHERE field_id = ?1 AND deleted = 0",
            (field_id, clock.now_epoch_secs()),
        )? == 1)
    }

    /// Field ids are only unique per notetype in Anki's format (a copied notetype may keep
    /// them), so a type belongs to one notetype and another may not take it over.
    fn check_field_of(&self, notetype_id: i64, field_id: i64) -> MataResult<()> {
        let notetype = self
            .get_notetype(notetype_id)?
            .ok_or_else(|| MataError::NotFound(format!("notetype {notetype_id}")))?;
        if !notetype.field_ids.contains(&Some(field_id)) {
            return Err(MataError::NotFound(format!(
                "field {field_id} of notetype {notetype_id}"
            )));
        }
        let owner: Option<i64> = self
            .anki_conn
            .query_row(
                "SELECT t.notetype_id FROM mata.field_types AS t
                 WHERE t.field_id = ?1 AND t.notetype_id != ?2
                   AND EXISTS (SELECT 1 FROM main.notetypes WHERE id = t.notetype_id)",
                (field_id, notetype_id),
                |r| r.get(0),
            )
            .optional()?;
        if let Some(owner) = owner {
            return Err(MataError::InvalidInput(format!(
                "field id {field_id} is shared with notetype {owner}, which typed it first"
            )));
        }
        Ok(())
    }
}

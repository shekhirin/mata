//! Notetype field edits. Adding, removing and moving fields are schema changes; see
//! [`crate::format::schema`] for how Mata peers replay them instead of full-syncing.

use super::Collection;
use crate::collection::NotetypeRecord;
use crate::error::{MataError, MataResult};
use crate::format::schema::{self, SchemaOp, SchemaOpRecord};
use crate::platform::{Clock, Rng};

impl Collection {
    fn make_schema_op(
        &mut self,
        op: SchemaOp,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> MataResult<NotetypeRecord> {
        let notetype_id = op.notetype_id();
        let id = format!("{:016x}{:016x}", rng.next_u64(), rng.next_u64());
        schema::make(self.anki_connection(), id, op, clock.now_epoch_ms())?;
        self.clear_undo_checkpoints()?;
        self.get_notetype(notetype_id)?
            .ok_or_else(|| MataError::NotFound(format!("notetype {notetype_id}")))
    }

    /// Adds an empty field at `ord`. A schema change: Anki peers full-sync after it.
    pub fn add_field(
        &mut self,
        notetype_id: i64,
        name: &str,
        ord: u32,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> MataResult<NotetypeRecord> {
        // Field ids only need to be unique within the notetype; a random one cannot
        // collide with an id another device picks for a concurrent add, which a derived
        // one (from notetype and position) would.
        let field_id = (rng.next_u64() >> 1) as i64;
        self.make_schema_op(
            SchemaOp::AddField {
                notetype_id,
                field_id,
                name: name.to_string(),
                ord,
            },
            clock,
            rng,
        )
    }

    /// Removes a field and its content from every note. Refused while a template uses it.
    pub fn remove_field(
        &mut self,
        notetype_id: i64,
        field_id: i64,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> MataResult<NotetypeRecord> {
        self.make_schema_op(
            SchemaOp::RemoveField {
                notetype_id,
                field_id,
            },
            clock,
            rng,
        )
    }

    pub fn move_field(
        &mut self,
        notetype_id: i64,
        field_id: i64,
        ord: u32,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> MataResult<NotetypeRecord> {
        self.make_schema_op(
            SchemaOp::MoveField {
                notetype_id,
                field_id,
                ord,
            },
            clock,
            rng,
        )
    }

    pub fn rename_field(
        &mut self,
        notetype_id: i64,
        field_id: i64,
        name: &str,
        clock: &dyn Clock,
    ) -> MataResult<NotetypeRecord> {
        schema::rename_field(
            self.anki_connection(),
            notetype_id,
            field_id,
            name,
            clock.now_epoch_secs(),
        )?;
        self.get_notetype(notetype_id)?
            .ok_or_else(|| MataError::NotFound(format!("notetype {notetype_id}")))
    }

    /// Schema changes made here that no Mata server has accepted yet.
    pub fn pending_schema_ops(&self) -> MataResult<Vec<SchemaOpRecord>> {
        schema::pending(self.anki_connection())
    }
}

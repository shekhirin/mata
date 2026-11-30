//! The Mata layer exchange between a device and a Mata sync server: what the device
//! sends, what the server does with it, and what the device does with the answer. The
//! transport (`/mata/v1/layer` in `mata-sync`) only moves these values.
//!
//! One exchange does two things, in this order:
//! 1. Schema: the device's unaccepted [`SchemaOpRecord`]s are replayed on the server if
//!    they start at the server's stamp, and the ops leading from the device's stamp to
//!    the server's are returned for the device to replay. Afterwards both stamps match
//!    and an ordinary Anki sync can follow, where Anki would demand a full one.
//! 2. Rows: synced Mata layer tables are replicated ([`super::replicate`]). Ops go first
//!    because rows (note revisions) may already be in the new field layout.

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::MataResult;
use crate::format::replicate::{self, Cursor, LayerRows};
use crate::format::schema::{self, NotetypeUsn, SchemaOpRecord};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerRequest {
    /// The device's `col.scm`.
    pub client_scm: i64,
    /// Where the rows the device last received from this server ended.
    pub after: Cursor,
    pub ops: Vec<SchemaOpRecord>,
    pub rows: LayerRows,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerResponse {
    /// The sequence number everything this exchange stored is at.
    pub lusn: i64,
    /// Where the returned rows end: the device's next `after`.
    pub end: Cursor,
    /// More rows are waiting past `end`: exchange again.
    pub more: bool,
    pub server_scm: i64,
    /// Whether the server replayed every op the device sent.
    pub ops_accepted: bool,
    /// Ops leading from the device's stamp to the server's, oldest first; `None` if no
    /// recorded chain connects them (only a full sync can).
    pub ops: Option<Vec<SchemaOpRecord>>,
    pub rows: LayerRows,
}

fn next_lusn(conn: &Connection) -> MataResult<i64> {
    let mut max: i64 = conn.query_row("SELECT COALESCE(MAX(lusn), 0) FROM mata.schema_ops", [], |r| r.get(0))?;
    for table in replicate::synced_tables() {
        let m: i64 = conn.query_row(
            &format!("SELECT COALESCE(MAX(lusn), 0) FROM mata.{}", table.table),
            [],
            |r| r.get(0),
        )?;
        max = max.max(m);
    }
    Ok(max + 1)
}

/// What the server answers. `changed` is whether `collection.anki2` changed (an op
/// was replayed), in which case an in-flight Anki sync session is stale.
/// What a message spends besides row cells: the encoded envelope, each table's key and
/// brackets, and a separator per row (counted in [`replicate`]'s row lengths).
fn rows_budget(message_max: usize, envelope: &impl Serialize) -> MataResult<usize> {
    let tables: usize = replicate::synced_tables().map(|t| t.table.len() + "\"\":[],".len()).sum();
    let fixed = serde_json::to_vec(envelope)?.len() + tables;
    message_max.checked_sub(fixed).filter(|b| *b > 0).ok_or_else(|| {
        crate::error::MataError::BoundExceeded { name: "layer_message_bytes", limit: message_max }
    })
}

/// `message_max` is the largest answer the transport carries; rows are paged to fit.
pub fn serve(conn: &Connection, req: &LayerRequest, message_max: usize, now_ms: i64) -> MataResult<(LayerResponse, bool)> {
    let tx = conn.unchecked_transaction()?;
    let lusn = next_lusn(&tx)?;
    // Rows the server recorded itself (Anki clients' syncs replacing notes) get a
    // number like any other, so devices receive them.
    replicate::mark_pending(&tx, lusn)?;
    schema::mark_accepted(&tx, lusn)?;

    let mut changed = false;
    let mut ops_accepted = true;
    for op in &req.ops {
        if schema::knows(&tx, &op.id)? {
            continue;
        }
        if schema::current_scm(&tx)? != op.before_scm {
            // Both sides changed the schema since they last agreed: as in Anki, only a
            // full sync can reconcile them.
            ops_accepted = false;
            break;
        }
        schema::replay_in_transaction(&tx, op, NotetypeUsn::Server, lusn, now_ms)?;
        changed = true;
    }
    replicate::apply_rows(&tx, &req.rows, lusn)?;

    let server_scm = schema::current_scm(&tx)?;
    let ops = if req.client_scm == server_scm {
        Some(Vec::new())
    } else {
        schema::chain_from(&tx, req.client_scm)?
    };
    let mut resp = LayerResponse {
        lusn,
        end: Cursor { lusn: i64::MAX, table: usize::MAX, rowid: i64::MAX },
        more: false,
        server_scm,
        ops_accepted,
        ops,
        rows: LayerRows::default(),
    };
    let budget = rows_budget(message_max, &resp)?;
    let page = replicate::rows_after(&tx, req.after, budget)?;
    tx.commit()?;
    resp.end = page.end;
    resp.more = page.more;
    resp.rows = page.rows;
    Ok((resp, changed))
}

/// The device's side, before sending: its ops and as many of its rows as fit in
/// `message_max` encoded bytes. Returns whether rows were left for another exchange.
pub fn request(conn: &Connection, server: &str, message_max: usize) -> MataResult<(LayerRequest, bool)> {
    let mut req = LayerRequest {
        client_scm: schema::current_scm(conn)?,
        after: watermark(conn, server)?,
        ops: schema::pending(conn)?,
        rows: LayerRows::default(),
    };
    let page = replicate::pending_rows(conn, rows_budget(message_max, &req)?)?;
    req.rows = page.rows;
    Ok((req, page.more))
}

/// What an exchange did on the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Applied {
    pub ops_replayed: usize,
    pub rows_changed: usize,
    /// Rows are left on either side: exchange again.
    pub more: bool,
    /// Both sides have the same schema: an ordinary Anki sync can follow. When false,
    /// the caller must full-sync even if the stamps happen to be equal.
    pub schema_in_sync: bool,
}

/// The device's side, with the server's answer to [`request`].
/// `unsent` is what [`request`] said about rows it left out.
pub fn apply(
    conn: &Connection,
    server: &str,
    sent: &LayerRequest,
    unsent: bool,
    resp: &LayerResponse,
    now_ms: i64,
) -> MataResult<Applied> {
    let tx = conn.unchecked_transaction()?;
    if resp.ops_accepted && !sent.ops.is_empty() {
        schema::mark_accepted(&tx, resp.lusn)?;
    }
    let mut ops_replayed = 0;
    for op in resp.ops.iter().flatten() {
        if schema::knows(&tx, &op.id)? {
            continue;
        }
        if schema::current_scm(&tx)? != op.before_scm {
            break;
        }
        schema::replay_in_transaction(&tx, op, NotetypeUsn::Keep, resp.lusn, now_ms)?;
        ops_replayed += 1;
    }
    replicate::mark_sent(&tx, &sent.rows, resp.lusn)?;
    let rows_changed = replicate::apply_rows(&tx, &resp.rows, resp.lusn)?;
    set_watermark(&tx, server, resp.end)?;
    // Equal stamps are not enough: two devices changing the schema in the same
    // millisecond reach the same stamp with different notetypes. An op the server
    // refused still pending here is that case.
    let schema_in_sync =
        schema::current_scm(&tx)? == resp.server_scm && schema::pending(&tx)?.is_empty();
    tx.commit()?;
    Ok(Applied { ops_replayed, rows_changed, more: unsent || resp.more, schema_in_sync })
}

/// Per server, because a device may move between servers and each numbers its own.
fn watermark(conn: &Connection, server: &str) -> MataResult<Cursor> {
    Ok(conn
        .query_row(
            "SELECT lusn, table_index, row FROM mata.layer_servers WHERE server = ?1",
            [server],
            |r| Ok(Cursor { lusn: r.get(0)?, table: r.get::<_, i64>(1)? as usize, rowid: r.get(2)? }),
        )
        .optional()?
        .unwrap_or_default())
}

fn set_watermark(conn: &Connection, server: &str, at: Cursor) -> MataResult<()> {
    conn.execute(
        "INSERT OR REPLACE INTO mata.layer_servers (server, lusn, table_index, row) VALUES (?1, ?2, ?3, ?4)",
        (server, at.lusn, at.table as i64, at.rowid),
    )?;
    Ok(())
}

/// After a full sync the collection was replaced on one side: ops made before it no
/// longer describe anything the server could replay.
pub fn forget_pending_ops(conn: &Connection) -> MataResult<()> {
    schema::mark_accepted(conn, 0)
}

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
//! 3. Anti-entropy, only in the exchange after a successful Anki sync
//!    ([`super::entropy`]): the device's digest of its Anki rows, the server's listing
//!    of what differs, and in the next round the rows the server must re-stamp.
//!    Digests and re-stamps go before rows: rows wait a round at no cost, while the
//!    check is only sound right after the sync.

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::{MataError, MataResult};
use crate::format::entropy::{self, Digest, Divergence, RowRef};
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
    /// Some of the device's anti-entropy digest, for the server to list what differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<Digest>,
    /// Rows the device found the server's copy of winning, to re-stamp for its next sync.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restamp: Vec<RowRef>,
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
    /// The server's side of the digest's buckets that differ from its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub divergence: Option<Divergence>,
    /// How many of the request's re-stamps took.
    #[serde(default)]
    pub restamped: usize,
}

fn next_lusn(conn: &Connection) -> MataResult<i64> {
    let mut max: i64 = conn.query_row(
        "SELECT COALESCE(MAX(lusn), 0) FROM mata.schema_ops",
        [],
        |r| r.get(0),
    )?;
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

/// What a message has left for rows: `message_max` less the encoded envelope, each
/// table's key and brackets, and a separator per row (counted in [`replicate`]'s row
/// lengths). `None` when nothing is left.
fn rows_room(message_max: usize, envelope: &impl Serialize) -> MataResult<Option<usize>> {
    let tables: usize = replicate::synced_tables()
        .map(|t| t.table.len() + "\"\":[],".len())
        .sum();
    let fixed = serde_json::to_vec(envelope)?.len() + tables;
    Ok(message_max.checked_sub(fixed).filter(|b| *b > 0))
}

fn rows_budget(message_max: usize, envelope: &impl Serialize) -> MataResult<usize> {
    rows_room(message_max, envelope)?.ok_or(MataError::BoundExceeded {
        name: "layer_message_bytes",
        limit: message_max,
    })
}

/// What the server answers. `changed` is whether `collection.anki2` changed (an op
/// was replayed or a row re-stamped), in which case an in-flight Anki sync session is
/// stale. `message_max` is the largest answer the transport carries; rows are paged to fit.
pub fn serve(
    conn: &Connection,
    req: &LayerRequest,
    message_max: usize,
    now_ms: i64,
) -> MataResult<(LayerResponse, bool)> {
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
    replicate::apply_rows_with(
        &tx,
        &req.rows,
        lusn,
        replicate::ConflictAction::RestampWinner,
    )?;
    let restamped = entropy::restamp(&tx, &req.restamp, now_ms)?;
    changed |= restamped > 0;

    let server_scm = schema::current_scm(&tx)?;
    let ops = if req.client_scm == server_scm {
        Some(Vec::new())
    } else {
        schema::chain_from(&tx, req.client_scm)?
    };
    let mut resp = LayerResponse {
        lusn,
        end: Cursor {
            lusn: i64::MAX,
            table: usize::MAX,
            rowid: i64::MAX,
        },
        more: false,
        server_scm,
        ops_accepted,
        ops,
        rows: LayerRows::default(),
        divergence: None,
        restamped,
    };
    if let Some(digest) = &req.digest {
        let room = rows_budget(message_max, &resp)?;
        resp.divergence = Some(entropy::diverging(&tx, digest, room)?);
    }
    match rows_room(message_max, &resp)? {
        Some(budget) => {
            let page = replicate::rows_after(&tx, req.after, budget)?;
            resp.end = page.end;
            resp.more = page.more;
            resp.rows = page.rows;
        }
        // The listing took the whole message: rows follow in the next exchange.
        None => {
            resp.end = req.after;
            resp.more = true;
        }
    }
    tx.commit()?;
    Ok((resp, changed))
}

/// The anti-entropy a device has yet to send in an exchange: what is left of its
/// digest, then the re-stamps its reconciling asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outbox {
    digest: Option<Digest>,
    restamp: Vec<RowRef>,
}

impl Outbox {
    /// Nothing to check: an exchange before the Anki sync, or against a server whose
    /// rows may legitimately differ.
    pub fn none() -> Self {
        Self::default()
    }

    /// The check after a successful Anki sync: both sides should now agree.
    pub fn check(conn: &Connection) -> MataResult<Self> {
        Ok(Self {
            digest: Some(entropy::digest(conn)?),
            restamp: Vec::new(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.digest.is_none() && self.restamp.is_empty()
    }
}

/// Takes from the front of `items` what fits in `room`, each with its separator.
fn take_fitting<T: Serialize>(items: &mut Vec<T>, room: Option<usize>) -> MataResult<Vec<T>> {
    let mut room = room.unwrap_or(0);
    let mut taken = 0;
    for item in items.iter() {
        let len = serde_json::to_vec(item)?.len() + ",".len();
        if len > room {
            break;
        }
        room -= len;
        taken += 1;
    }
    Ok(items.drain(..taken).collect())
}

/// The device's side, before sending: its ops, what of `outbox` fits, and as many of
/// its rows as fit in `message_max` encoded bytes after them. Returns whether anything
/// was left for another exchange.
pub fn request(
    conn: &Connection,
    server: &str,
    message_max: usize,
    outbox: &mut Outbox,
) -> MataResult<(LayerRequest, bool)> {
    let mut req = LayerRequest {
        client_scm: schema::current_scm(conn)?,
        after: watermark(conn, server)?,
        ops: schema::pending(conn)?,
        rows: LayerRows::default(),
        digest: None,
        restamp: Vec::new(),
    };
    rows_budget(message_max, &req)?;
    if let Some(mut rest) = outbox.digest.take() {
        let mut digest = Digest {
            since: rest.since,
            tables: Vec::new(),
        };
        req.digest = Some(digest.clone());
        digest.tables = take_fitting(&mut rest.tables, rows_room(message_max, &req)?)?;
        if digest.tables.is_empty() {
            if req.ops.is_empty() {
                // Nothing else in the message: no later one has more room.
                return Err(MataError::BoundExceeded {
                    name: "layer_digest_table_bytes",
                    limit: message_max,
                });
            }
            // The ops leave the outbox once the server takes them, so the next has room.
            req.digest = None;
        } else {
            req.digest = Some(digest);
        }
        if !rest.tables.is_empty() {
            outbox.digest = Some(rest);
        }
    }
    let restamp = take_fitting(&mut outbox.restamp, rows_room(message_max, &req)?)?;
    if restamp.is_empty()
        && req.digest.is_none()
        && req.ops.is_empty()
        && !outbox.restamp.is_empty()
    {
        return Err(MataError::BoundExceeded {
            name: "layer_restamp_bytes",
            limit: message_max,
        });
    }
    req.restamp = restamp;
    let unsent = match rows_room(message_max, &req)? {
        Some(budget) => {
            let page = replicate::pending_rows(conn, budget)?;
            req.rows = page.rows;
            page.more
        }
        None => true,
    };
    Ok((req, unsent || !outbox.is_empty()))
}

/// What an exchange did on the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Applied {
    pub ops_replayed: usize,
    pub rows_changed: usize,
    /// Anki rows found to differ from the server's: marked pending here, or re-stamped
    /// there. Either way the next Anki sync carries them, so the caller syncs again.
    pub rows_repaired: usize,
    /// Rows are left on either side: exchange again.
    pub more: bool,
    /// Both sides have the same schema: an ordinary Anki sync can follow. When false,
    /// the caller must full-sync even if the stamps happen to be equal.
    pub schema_in_sync: bool,
}

/// The device's side, with the server's answer to [`request`].
/// `unsent` is what [`request`] said about what it left out; re-stamps the answer's
/// divergence calls for go into `outbox` for the next exchange.
pub fn apply(
    conn: &Connection,
    server: &str,
    sent: &LayerRequest,
    unsent: bool,
    resp: &LayerResponse,
    now_ms: i64,
    outbox: &mut Outbox,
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
    let marked_pending = match (&sent.digest, &resp.divergence) {
        (Some(_), Some(divergence)) => {
            let reconciled = entropy::reconcile(&tx, divergence, now_ms)?;
            outbox.restamp.extend(reconciled.restamp);
            reconciled.marked_pending
        }
        (None, Some(_)) => {
            return Err(MataError::InvalidInput(
                "a divergence answering no digest".to_string(),
            ));
        }
        (_, None) => 0,
    };
    tx.commit()?;
    Ok(Applied {
        ops_replayed,
        rows_changed,
        rows_repaired: marked_pending + resp.restamped,
        more: unsent || resp.more || !outbox.is_empty(),
        schema_in_sync,
    })
}

/// Per server, because a device may move between servers and each numbers its own.
fn watermark(conn: &Connection, server: &str) -> MataResult<Cursor> {
    Ok(conn
        .query_row(
            "SELECT lusn, table_index, row FROM mata.layer_servers WHERE server = ?1",
            [server],
            |r| {
                Ok(Cursor {
                    lusn: r.get(0)?,
                    table: r.get::<_, i64>(1)? as usize,
                    rowid: r.get(2)?,
                })
            },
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

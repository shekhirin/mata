//! Row replication of the Mata layer between Mata devices and `mata-server`.
//!
//! Anki Sync v11 carries `collection.anki2`; this carries the synced tables of the Mata
//! layer beside it. Every synced table has a `lusn` column: `-1` while a row has not
//! reached the server, the server's layer sequence number once it has. A device sends
//! its `-1` rows and receives every row the server stored after the last sequence
//! number it saw, so each row crosses the wire once per device.
//!
//! Rows are matched across devices by the table's natural key, never by the local
//! rowid, and merged by the table's [`MergePolicy`]. Both policies are commutative and
//! idempotent, so the order rows arrive in never changes the result.

use std::collections::BTreeMap;

use rusqlite::Connection;
use rusqlite::types::Value as SqlValue;
use serde::{Deserialize, Serialize};

use crate::error::{MataError, MataResult};

#[derive(Debug, Clone, Copy)]
pub enum MergePolicy {
    /// Rows never change once written (history): an incoming row is inserted unless one
    /// with its key exists.
    AppendOnly,
    /// The row with the larger `mod` wins; equal `mod`s are decided by comparing the
    /// encoded rows, so every device picks the same winner.
    LastWriterWins,
}

/// A Mata layer table that syncs. `columns` must include every `key` column and, for
/// [`MergePolicy::LastWriterWins`], `mod`; it excludes the local rowid and `lusn`.
#[derive(Debug)]
pub struct SyncedTable {
    pub table: &'static str,
    pub key: &'static [&'static str],
    pub columns: &'static [&'static str],
    pub policy: MergePolicy,
}

/// One cell, as JSON can carry it without loss.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Cell {
    Null,
    Integer(i64),
    Text(String),
    /// Blobs travel hex-encoded under this tag so they are never confused with text.
    Blob {
        blob: String,
    },
}

impl Cell {
    fn from_sql(value: SqlValue) -> MataResult<Self> {
        Ok(match value {
            SqlValue::Null => Cell::Null,
            SqlValue::Integer(i) => Cell::Integer(i),
            SqlValue::Text(t) => Cell::Text(t),
            SqlValue::Blob(b) => Cell::Blob {
                blob: hex_encode(&b),
            },
            SqlValue::Real(_) => {
                return Err(MataError::SchemaViolation(
                    "synced Mata layer tables hold no REAL columns".to_string(),
                ));
            }
        })
    }

    fn to_sql(&self) -> MataResult<SqlValue> {
        Ok(match self {
            Cell::Null => SqlValue::Null,
            Cell::Integer(i) => SqlValue::Integer(*i),
            Cell::Text(t) => SqlValue::Text(t.clone()),
            Cell::Blob { blob } => SqlValue::Blob(hex_decode(blob)?),
        })
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(text: &str) -> MataResult<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return Err(MataError::InvalidInput("odd-length hex blob".to_string()));
    }
    (0..text.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&text[i..i + 2], 16)
                .map_err(|_| MataError::InvalidInput(format!("bad hex blob byte at {i}")))
        })
        .collect()
}

/// Rows of each synced table, keyed by table name; each row lists the table's
/// `columns` in order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerRows {
    pub tables: BTreeMap<String, Vec<Vec<Cell>>>,
}

impl LayerRows {
    pub fn is_empty(&self) -> bool {
        self.tables.values().all(Vec::is_empty)
    }

    pub fn len(&self) -> usize {
        self.tables.values().map(Vec::len).sum()
    }
}

/// Every synced table, across all components.
pub fn synced_tables() -> impl Iterator<Item = &'static SyncedTable> {
    super::COMPONENTS.iter().flat_map(|c| c.synced.iter())
}

/// A row's share of a message: its JSON and the separator before the next row.
fn encoded_len(row: &[Cell]) -> MataResult<usize> {
    Ok(serde_json::to_vec(row)?.len() + 1)
}

fn read_cells(row: &rusqlite::Row<'_>, offset: usize, count: usize) -> MataResult<Vec<Cell>> {
    let mut cells = Vec::with_capacity(count);
    for i in 0..count {
        cells.push(Cell::from_sql(row.get::<_, SqlValue>(offset + i)?)?);
    }
    Ok(cells)
}

/// Where a page of [`rows_after`] stopped: rows are served in `(lusn, table, rowid)`
/// order, and the next page starts after this one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Cursor {
    pub lusn: i64,
    pub table: usize,
    pub rowid: i64,
}

/// A page of rows and whether more were left out to keep within the byte budget.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Page {
    pub rows: LayerRows,
    pub more: bool,
    pub end: Cursor,
}

fn push(rows: &mut LayerRows, table: &SyncedTable, cells: Vec<Cell>) {
    rows.tables
        .entry(table.table.to_string())
        .or_default()
        .push(cells);
}

/// Rows this device has not sent yet, at most `budget` encoded bytes of them. A single
/// row larger than the budget is still sent alone: refusing it would stall the layer
/// for good, and the transport's own limit is what finally bounds it.
pub fn pending_rows(conn: &Connection, budget: usize) -> MataResult<Page> {
    let mut page = Page::default();
    let mut used = 0;
    for table in synced_tables() {
        let columns = table.columns.join(", ");
        let mut stmt = conn.prepare(&format!(
            "SELECT {columns} FROM mata.{} WHERE lusn = -1 ORDER BY rowid",
            table.table
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let cells = read_cells(row, 0, table.columns.len())?;
            let len = encoded_len(&cells)?;
            if used > 0 && used + len > budget {
                page.more = true;
                return Ok(page);
            }
            used += len;
            push(&mut page.rows, table, cells);
        }
    }
    Ok(page)
}

/// Rows stored after `after` (server side), at most `budget` encoded bytes of them.
pub fn rows_after(conn: &Connection, after: Cursor, budget: usize) -> MataResult<Page> {
    let tables: Vec<&SyncedTable> = synced_tables().collect();
    // Merge the tables' rows in cursor order: lusn first, so a page boundary never
    // skips a row stored concurrently at a later number.
    let mut candidates: Vec<(Cursor, Vec<Cell>)> = Vec::new();
    // A table cut short may have rows before another table's later candidates; nothing
    // past the earliest cut can be served this page.
    let mut cutoff: Option<Cursor> = None;
    for (index, table) in tables.iter().enumerate() {
        let columns = table.columns.join(", ");
        let mut stmt = conn.prepare(&format!(
            "SELECT lusn, rowid, {columns} FROM mata.{}
             WHERE lusn > ?1 OR (lusn = ?1 AND (?2 < ?3 OR (?2 = ?3 AND rowid > ?4)))
             ORDER BY lusn, rowid",
            table.table
        ))?;
        let mut rows = stmt.query((after.lusn, after.table as i64, index as i64, after.rowid))?;
        let mut used = 0;
        while let Some(row) = rows.next()? {
            let cursor = Cursor {
                lusn: row.get(0)?,
                table: index,
                rowid: row.get(1)?,
            };
            let cells = read_cells(row, 2, table.columns.len())?;
            used += encoded_len(&cells)?;
            candidates.push((cursor, cells));
            // Each table contributes at most a budget's worth; the merge below cuts
            // the union down to one budget.
            if used > budget {
                cutoff = Some(cutoff.map_or(cursor, |c| c.min(cursor)));
                break;
            }
        }
    }
    candidates.sort_by_key(|(cursor, _)| *cursor);
    let mut page = Page {
        end: after,
        ..Page::default()
    };
    let mut used = 0;
    for (cursor, cells) in candidates {
        if cutoff.is_some_and(|c| cursor > c) {
            page.more = true;
            break;
        }
        let len = encoded_len(&cells)?;
        if used > 0 && used + len > budget {
            page.more = true;
            break;
        }
        used += len;
        push(&mut page.rows, tables[cursor.table], cells);
        page.end = cursor;
    }
    Ok(page)
}

/// Marks every pending row as stored at `lusn` (the server numbering what it recorded
/// itself).
pub fn mark_pending(conn: &Connection, lusn: i64) -> MataResult<usize> {
    let mut changed = 0;
    for table in synced_tables() {
        changed += conn.execute(
            &format!("UPDATE mata.{} SET lusn = ?1 WHERE lusn = -1", table.table),
            [lusn],
        )?;
    }
    Ok(changed)
}

/// Marks the rows a device sent as stored at `lusn`, by key: a row edited again
/// since it was read was not what the server got, and stays pending only if it
/// changed (its cells differ from what was sent).
pub fn mark_sent(conn: &Connection, rows: &LayerRows, lusn: i64) -> MataResult<()> {
    for (name, table_rows) in &rows.tables {
        let table = synced_tables()
            .find(|t| t.table == name)
            .ok_or_else(|| MataError::InvalidInput(format!("unknown Mata layer table {name}")))?;
        let cond = table
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{c} IS ?{}", i + 2))
            .collect::<Vec<_>>()
            .join(" AND ");
        let sql = format!(
            "UPDATE mata.{} SET lusn = ?1 WHERE lusn = -1 AND {cond}",
            table.table
        );
        for row in table_rows {
            let mut values = vec![SqlValue::Integer(lusn)];
            for cell in row {
                values.push(cell.to_sql()?);
            }
            conn.execute(&sql, rusqlite::params_from_iter(values.iter()))?;
        }
    }
    Ok(())
}

/// How [`apply_rows_with`] handles an incoming row that loses to a different local row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictAction {
    /// Leave the winning local row's `lusn` untouched (device side: a winning local edit
    /// must keep `lusn = -1` until it reaches the server).
    KeepLocalLusn,
    /// Re-stamp the winning row at the exchange's `lusn` (server side: ensures
    /// [`rows_after`] sends the winner back to the sender before it marks its losing row
    /// sent).
    RestampWinner,
}

/// Merges incoming rows, storing the ones that change this side at `lusn`. Returns how
/// many rows changed. Unknown tables are refused rather than dropped: a peer on a newer
/// layer must not lose data by syncing through an older one.
pub fn apply_rows(conn: &Connection, rows: &LayerRows, lusn: i64) -> MataResult<usize> {
    apply_rows_with(conn, rows, lusn, ConflictAction::KeepLocalLusn)
}

/// Like [`apply_rows`], with explicit handling when an incoming row loses to a different
/// local row.
pub fn apply_rows_with(
    conn: &Connection,
    rows: &LayerRows,
    lusn: i64,
    on_loss: ConflictAction,
) -> MataResult<usize> {
    let mut changed = 0;
    for (name, table_rows) in &rows.tables {
        let table = synced_tables()
            .find(|t| t.table == name)
            .ok_or_else(|| MataError::InvalidInput(format!("unknown Mata layer table {name}")))?;
        for row in table_rows {
            changed += usize::from(apply_row(conn, table, row, lusn, on_loss)?);
        }
    }
    Ok(changed)
}

fn column_index(table: &SyncedTable, column: &str) -> MataResult<usize> {
    table
        .columns
        .iter()
        .position(|c| *c == column)
        .ok_or_else(|| {
            MataError::SchemaViolation(format!(
                "synced table {} lacks column {column}",
                table.table
            ))
        })
}

fn apply_row(
    conn: &Connection,
    table: &SyncedTable,
    row: &[Cell],
    lusn: i64,
    on_loss: ConflictAction,
) -> MataResult<bool> {
    if row.len() != table.columns.len() {
        return Err(MataError::InvalidInput(format!(
            "{} row has {} cells, expected {}",
            table.table,
            row.len(),
            table.columns.len()
        )));
    }
    let key_where = table
        .key
        .iter()
        .enumerate()
        .map(|(i, k)| format!("{k} = ?{}", i + 1))
        .collect::<Vec<_>>()
        .join(" AND ");
    let key_values = table
        .key
        .iter()
        .map(|k| column_index(table, k).and_then(|i| row[i].to_sql()))
        .collect::<MataResult<Vec<_>>>()?;
    let columns = table.columns.join(", ");
    let existing = {
        let mut stmt = conn.prepare(&format!(
            "SELECT {columns} FROM mata.{} WHERE {key_where}",
            table.table
        ))?;
        let mut found = stmt.query(rusqlite::params_from_iter(key_values.iter()))?;
        match found.next()? {
            Some(r) => {
                let mut cells = Vec::with_capacity(table.columns.len());
                for i in 0..table.columns.len() {
                    cells.push(Cell::from_sql(r.get::<_, SqlValue>(i)?)?);
                }
                Some(cells)
            }
            None => None,
        }
    };
    let replace = match (&existing, table.policy) {
        (None, _) => true,
        (Some(_), MergePolicy::AppendOnly) => false,
        (Some(current), MergePolicy::LastWriterWins) => {
            let m = column_index(table, "mod")?;
            (&row[m], row) > (&current[m], current.as_slice())
        }
    };
    if !replace {
        // When the server keeps a different row over a sender's losing row, re-stamp the
        // winner so `rows_after(req.after)` sends it back even if the sender's watermark
        // is already past the winner's old `lusn`. Identical rows are left alone so
        // retries do not re-broadcast them.
        if on_loss == ConflictAction::RestampWinner && existing.as_deref() != Some(row) {
            let lusn_param = key_values.len() + 1;
            let mut values = key_values;
            values.push(SqlValue::Integer(lusn));
            conn.execute(
                &format!(
                    "UPDATE mata.{} SET lusn = ?{lusn_param} WHERE {key_where}",
                    table.table
                ),
                rusqlite::params_from_iter(values.iter()),
            )?;
        }
        return Ok(false);
    }
    if existing.is_some() {
        conn.execute(
            &format!("DELETE FROM mata.{} WHERE {key_where}", table.table),
            rusqlite::params_from_iter(key_values.iter()),
        )?;
    }
    let placeholders = (1..=table.columns.len() + 1)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut values = row
        .iter()
        .map(Cell::to_sql)
        .collect::<MataResult<Vec<_>>>()?;
    values.push(SqlValue::Integer(lusn));
    conn.execute(
        &format!(
            "INSERT INTO mata.{} ({columns}, lusn) VALUES ({placeholders})",
            table.table
        ),
        rusqlite::params_from_iter(values.iter()),
    )?;
    Ok(true)
}

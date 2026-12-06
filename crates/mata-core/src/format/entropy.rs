//! Anti-entropy for the Anki rows Sync v11 carries, between a device and a Mata server.
//!
//! Anki Sync v11 cannot notice a lost or repeated `/sync/chunk`: every chunk request
//! has the same body, so when a proxy or transport delivers one twice the server
//! answers the next chunk and the client skips one, neither side knowing. When the
//! skipped rows were new to the client, sanityCheck2's counts differ, nothing commits,
//! and the client's next session brings them. When they were edits of rows it already
//! had, the session finishes, sanityCheck2 passes (it counts rows, not their content),
//! and the skipped rows never come again, because the client's usn has moved past them.
//! Upstream has the same flaw; any other silent divergence ends the same way.
//!
//! So right after a successful Anki sync, when both sides should agree, the layer
//! exchange ([`super::exchange`]) compares them:
//! 1. The device sends a [`Digest`]: per table, one hash per bucket of its synced rows
//!    (`usn != -1`), each row contributing its key, `mod` and content (never its usn,
//!    which legitimately differs only while a row is pending).
//! 2. The server hashes its settled rows the same way and lists, per differing bucket,
//!    its rows, its deletions (graves) and the keys it changed since the device's sync.
//! 3. The device decides per row, as Anki would: the newer `mod` wins and the server
//!    wins a tie. Its own winners it marks pending, so its next sync uploads them; the
//!    server's it asks the server to re-stamp ([`RowRef`]), so that sync downloads them.
//!
//! Rows changed since the sync are never repaired: those pending on the device, and
//! those the server stamped at or after the device's usn (or not yet at all), are left
//! out of both sides' hashes and skipped, so the next ordinary sync settles them.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;
use rusqlite::types::ValueRef;
use serde::{Deserialize, Serialize};
use unicase::UniCase;

use crate::error::{MataError, MataResult};

/// Anki's usn of a row not yet synced.
const PENDING: i64 = -1;

/// Truncated BLAKE3 length: at 128 bits an accidental collision between two versions
/// of a row (a birthday bound of 2^64) is never the reason a repair is missed.
const HASH_BYTES: usize = 16;

/// The bytes of a key's hash that pick its bucket: one `u64`.
const BUCKET_PREFIX_BYTES: usize = 8;

/// The Anki tables Sync v11 carries row by row. `config` is left out: Anki sends it
/// whole with every sync's changes, so no row of it can be skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnkiTable {
    Notes,
    Cards,
    Revlog,
    Decks,
    DeckConfig,
    Notetypes,
    Tags,
}

pub const ANKI_TABLES: [AnkiTable; 7] = [
    AnkiTable::Notes,
    AnkiTable::Cards,
    AnkiTable::Revlog,
    AnkiTable::Decks,
    AnkiTable::DeckConfig,
    AnkiTable::Notetypes,
    AnkiTable::Tags,
];

impl AnkiTable {
    fn name(self) -> &'static str {
        match self {
            AnkiTable::Notes => "notes",
            AnkiTable::Cards => "cards",
            AnkiTable::Revlog => "revlog",
            AnkiTable::Decks => "decks",
            AnkiTable::DeckConfig => "deck_config",
            AnkiTable::Notetypes => "notetypes",
            AnkiTable::Tags => "tags",
        }
    }

    fn key_column(self) -> &'static str {
        match self {
            AnkiTable::Tags => "tag",
            _ => "id",
        }
    }

    /// `key, mod, usn` and then what decides the row's content. Derived columns
    /// (`sfld`, `csum`) are left out: they follow `flds`. Revlog rows and tags are
    /// compared by existence only: Anki inserts revlog rows it already has as no-ops
    /// and syncs tags by name alone, so a content repair there would never take.
    fn select(self) -> &'static str {
        match self {
            AnkiTable::Notes => "SELECT id, mod, usn, guid, mid, tags, flds, flags, data FROM notes",
            AnkiTable::Cards => {
                "SELECT id, mod, usn, nid, did, ord, type, queue, due, ivl, factor, reps, lapses, left,
                        odue, odid, flags, data FROM cards"
            }
            AnkiTable::Revlog => "SELECT id, 0, usn FROM revlog",
            AnkiTable::Decks => "SELECT id, mtime_secs, usn, name, common, kind FROM decks",
            AnkiTable::DeckConfig => "SELECT id, mtime_secs, usn, name, config FROM deck_config",
            AnkiTable::Notetypes => "SELECT id, mtime_secs, usn, name, config FROM notetypes",
            AnkiTable::Tags => "SELECT tag, 0, usn FROM tags",
        }
    }

    /// Anki's grave `type` for the table's deletions: 0 = card, 1 = note, 2 = deck.
    fn grave_kind(self) -> Option<i64> {
        match self {
            AnkiTable::Cards => Some(0),
            AnkiTable::Notes => Some(1),
            AnkiTable::Decks => Some(2),
            _ => None,
        }
    }

    fn check_key(self, key: &RowKey) -> MataResult<()> {
        match (self, key) {
            (AnkiTable::Tags, RowKey::Name(_)) => Ok(()),
            (AnkiTable::Tags, RowKey::Id(_)) | (_, RowKey::Name(_)) => Err(
                MataError::InvalidInput(format!("{key:?} is not a key of {}", self.name())),
            ),
            (_, RowKey::Id(_)) => Ok(()),
        }
    }
}

/// A row's key: its id, or for tags the case-folded name (Anki's tag names are
/// case-insensitive, so `Foo` and `foo` are one tag).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RowKey {
    Id(i64),
    Name(String),
}

impl RowKey {
    fn feed(&self, hasher: &mut blake3::Hasher) {
        match self {
            RowKey::Id(id) => feed(hasher, ValueRef::Integer(*id)),
            RowKey::Name(name) => feed(hasher, ValueRef::Text(name.as_bytes())),
        }
    }

    /// `buckets` is at least 1 wherever a count arrives ([`check_buckets`]).
    fn bucket(&self, buckets: usize) -> usize {
        let mut hasher = blake3::Hasher::new();
        self.feed(&mut hasher);
        let mut prefix = [0u8; BUCKET_PREFIX_BYTES];
        prefix.copy_from_slice(&hasher.finalize().as_bytes()[..BUCKET_PREFIX_BYTES]);
        // The remainder is below `buckets`, a `usize`.
        (u64::from_le_bytes(prefix) % buckets as u64) as usize
    }

    fn sql(&self) -> rusqlite::types::Value {
        match self {
            RowKey::Id(id) => rusqlite::types::Value::Integer(*id),
            RowKey::Name(name) => rusqlite::types::Value::Text(name.clone()),
        }
    }
}

/// What the device sends: per table, one hash per bucket of its synced rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Digest {
    /// The device's `col.usn`: the server's rows stamped at or after it changed since
    /// the device's last sync.
    pub since: i64,
    pub tables: Vec<TableDigest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableDigest {
    pub table: AnkiTable,
    /// Hex hashes; their number is the table's bucket count on both sides.
    pub buckets: Vec<String>,
}

/// What a row is, as far as deciding between two copies goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowState {
    pub key: RowKey,
    #[serde(rename = "mod")]
    pub modified: i64,
    pub hash: String,
}

/// The server's answer to a [`Digest`]: its side of every bucket that differs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Divergence {
    pub tables: Vec<TableListing>,
    /// False when differing buckets were left out to keep within the message budget;
    /// the next check after a sync lists them.
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableListing {
    pub table: AnkiTable,
    /// The bucket count the listing was made with.
    pub buckets: usize,
    pub listed: Vec<BucketListing>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketListing {
    pub bucket: usize,
    /// The server's settled rows.
    pub rows: Vec<RowState>,
    /// Keys the server settled a deletion of.
    pub graves: Vec<RowKey>,
    /// Keys whose rows or deletions the server changed since the device's sync.
    pub recent: Vec<RowKey>,
}

/// A row (or with `grave`, a deletion) the device asks the server to re-stamp with its
/// current usn, so the device's next Anki sync downloads it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RowRef {
    pub table: AnkiTable,
    pub key: RowKey,
    #[serde(default)]
    pub grave: bool,
}

/// What the device made of a [`Divergence`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// Rows the device marked pending: its next sync uploads them.
    pub marked_pending: usize,
    /// Rows the server must re-stamp for the device's next sync to download them.
    pub restamp: Vec<RowRef>,
}

struct Row {
    key: RowKey,
    modified: i64,
    usn: i64,
    hash: [u8; HASH_BYTES],
}

/// A self-delimiting encoding of SQLite values, so two different rows never feed
/// the hasher the same bytes. The leading byte tags the storage class.
fn feed(hasher: &mut blake3::Hasher, value: ValueRef<'_>) {
    match value {
        ValueRef::Null => {
            hasher.update(&[0]);
        }
        ValueRef::Integer(i) => {
            hasher.update(&[1]);
            hasher.update(&i.to_le_bytes());
        }
        ValueRef::Real(f) => {
            hasher.update(&[2]);
            hasher.update(&f.to_bits().to_le_bytes());
        }
        ValueRef::Text(bytes) => {
            hasher.update(&[3]);
            hasher.update(&(bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        }
        ValueRef::Blob(bytes) => {
            hasher.update(&[4]);
            hasher.update(&(bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        }
    }
}

fn truncated(hasher: &blake3::Hasher) -> [u8; HASH_BYTES] {
    let mut out = [0u8; HASH_BYTES];
    out.copy_from_slice(&hasher.finalize().as_bytes()[..HASH_BYTES]);
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A notetype's fields and templates belong to it on the wire (Anki sends them
/// together), so they are part of its content; a pending template makes the
/// notetype pending, and the latest template stamp is the notetype's.
#[derive(Default)]
struct NotetypeParts {
    hasher: blake3::Hasher,
    pending: bool,
    usn: i64,
}

fn notetype_parts(conn: &Connection) -> MataResult<BTreeMap<i64, NotetypeParts>> {
    let mut parts: BTreeMap<i64, NotetypeParts> = BTreeMap::new();
    let mut stmt = conn.prepare("SELECT ntid, ord, name, config FROM fields ORDER BY ntid, ord")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let part = parts.entry(row.get(0)?).or_default();
        for i in 1..4 {
            feed(&mut part.hasher, row.get_ref(i)?);
        }
    }
    let mut stmt = conn.prepare(
        "SELECT ntid, ord, name, mtime_secs, config, usn FROM templates ORDER BY ntid, ord",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let part = parts.entry(row.get(0)?).or_default();
        // Templates come after every field, so no template reads as a field.
        for i in 1..5 {
            feed(&mut part.hasher, row.get_ref(i)?);
        }
        let usn: i64 = row.get(5)?;
        part.pending |= usn == PENDING;
        part.usn = part.usn.max(usn);
    }
    Ok(parts)
}

fn load(conn: &Connection, table: AnkiTable) -> MataResult<Vec<Row>> {
    let parts = if table == AnkiTable::Notetypes {
        notetype_parts(conn)?
    } else {
        BTreeMap::new()
    };
    let mut stmt = conn.prepare(table.select())?;
    let columns = stmt.column_count();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let mut hasher = blake3::Hasher::new();
        let key = if table == AnkiTable::Tags {
            let name: String = row.get(0)?;
            RowKey::Name(UniCase::new(name).to_folded_case())
        } else {
            RowKey::Id(row.get(0)?)
        };
        key.feed(&mut hasher);
        for i in 3..columns {
            feed(&mut hasher, row.get_ref(i)?);
        }
        let mut usn: i64 = row.get(2)?;
        if let RowKey::Id(id) = key
            && let Some(part) = parts.get(&id)
        {
            hasher.update(&truncated(&part.hasher));
            usn = if part.pending || usn == PENDING {
                PENDING
            } else {
                usn.max(part.usn)
            };
        }
        out.push(Row {
            key,
            modified: row.get(1)?,
            usn,
            hash: truncated(&hasher),
        });
    }
    Ok(out)
}

/// Graves of the table's kind, as `(key, usn)`.
fn load_graves(conn: &Connection, table: AnkiTable) -> MataResult<Vec<(RowKey, i64)>> {
    let Some(kind) = table.grave_kind() else {
        return Ok(Vec::new());
    };
    let mut stmt = conn.prepare("SELECT oid, usn FROM graves WHERE type = ?1")?;
    let rows = stmt.query_map([kind], |r| Ok((RowKey::Id(r.get(0)?), r.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Buckets grow with the table: `ceil(sqrt(rows))` of them, about as many rows each,
/// so the digest and one differing bucket's listing both cost about `sqrt(rows)`
/// entries, the least the pair can cost together.
fn bucket_count(rows: usize) -> usize {
    let root = rows.isqrt();
    if root * root < rows {
        root + 1
    } else {
        root.max(1)
    }
}

fn check_buckets(buckets: usize, table: AnkiTable) -> MataResult<()> {
    if buckets == 0 {
        return Err(MataError::InvalidInput(format!(
            "no buckets for {}",
            table.name()
        )));
    }
    Ok(())
}

fn bucket_hashes<'a>(rows: impl Iterator<Item = &'a Row>, buckets: usize) -> Vec<String> {
    let mut grouped: Vec<Vec<&Row>> = (0..buckets).map(|_| Vec::new()).collect();
    for row in rows {
        grouped[row.key.bucket(buckets)].push(row);
    }
    grouped
        .into_iter()
        .map(|mut rows| {
            rows.sort_by(|a, b| a.key.cmp(&b.key));
            let mut hasher = blake3::Hasher::new();
            for row in rows {
                row.key.feed(&mut hasher);
                hasher.update(&row.modified.to_le_bytes());
                hasher.update(&row.hash);
            }
            hex(&truncated(&hasher))
        })
        .collect()
}

/// The device's side: digests of its synced rows.
pub fn digest(conn: &Connection) -> MataResult<Digest> {
    let since: i64 = conn.query_row("SELECT usn FROM col WHERE id = 1", [], |r| r.get(0))?;
    let mut tables = Vec::with_capacity(ANKI_TABLES.len());
    for table in ANKI_TABLES {
        let rows = load(conn, table)?;
        let buckets = bucket_count(rows.len());
        tables.push(TableDigest {
            table,
            buckets: bucket_hashes(rows.iter().filter(|r| r.usn != PENDING), buckets),
        });
    }
    Ok(Digest { since, tables })
}

/// The server's side: its listing of every bucket that differs from `digest`, as many
/// as fit in `budget` encoded bytes.
pub fn diverging(conn: &Connection, digest: &Digest, budget: usize) -> MataResult<Divergence> {
    let settled = |usn: i64| usn != PENDING && usn < digest.since;
    let mut seen = BTreeSet::new();
    let mut out = Divergence {
        tables: Vec::new(),
        complete: true,
    };
    let mut used = serde_json::to_vec(&out)?.len();
    for theirs in &digest.tables {
        let table = theirs.table;
        if !seen.insert(table) {
            return Err(MataError::InvalidInput(format!(
                "{} digested twice",
                table.name()
            )));
        }
        let buckets = theirs.buckets.len();
        check_buckets(buckets, table)?;
        let rows = load(conn, table)?;
        let ours = bucket_hashes(rows.iter().filter(|r| settled(r.usn)), buckets);
        let mut differing: BTreeMap<usize, BucketListing> = (0..buckets)
            .filter(|&b| ours[b] != theirs.buckets[b])
            .map(|bucket| {
                (
                    bucket,
                    BucketListing {
                        bucket,
                        rows: Vec::new(),
                        graves: Vec::new(),
                        recent: Vec::new(),
                    },
                )
            })
            .collect();
        if differing.is_empty() {
            continue;
        }
        for row in &rows {
            if let Some(entry) = differing.get_mut(&row.key.bucket(buckets)) {
                if settled(row.usn) {
                    entry.rows.push(RowState {
                        key: row.key.clone(),
                        modified: row.modified,
                        hash: hex(&row.hash),
                    });
                } else {
                    entry.recent.push(row.key.clone());
                }
            }
        }
        for (key, usn) in load_graves(conn, table)? {
            if let Some(entry) = differing.get_mut(&key.bucket(buckets)) {
                if settled(usn) {
                    entry.graves.push(key);
                } else {
                    entry.recent.push(key);
                }
            }
        }
        let mut listing = TableListing {
            table,
            buckets,
            listed: Vec::new(),
        };
        // The table's envelope is paid once, with its first bucket.
        let mut cost = serde_json::to_vec(&listing)?.len() + ",".len();
        for entry in differing.into_values() {
            let len = serde_json::to_vec(&entry)?.len() + ",".len();
            if used + cost + len > budget {
                if out.tables.is_empty() && listing.listed.is_empty() {
                    // Not even one bucket fits: no number of exchanges could list it.
                    return Err(MataError::BoundExceeded {
                        name: "entropy_bucket_bytes",
                        limit: budget,
                    });
                }
                out.complete = false;
                break;
            }
            cost += len;
            listing.listed.push(entry);
        }
        if !listing.listed.is_empty() {
            used += cost;
            out.tables.push(listing);
        }
        if !out.complete {
            break;
        }
    }
    Ok(out)
}

/// The device's side, with the server's [`Divergence`]: marks pending the rows it
/// holds the winning copy of (moving `col.mod` past `now_ms`, as any change does), and
/// returns those the server must re-stamp.
pub fn reconcile(
    conn: &Connection,
    divergence: &Divergence,
    now_ms: i64,
) -> MataResult<Reconciled> {
    let mut out = Reconciled::default();
    for listing in &divergence.tables {
        let table = listing.table;
        check_buckets(listing.buckets, table)?;
        let listed: BTreeMap<usize, &BucketListing> =
            listing.listed.iter().map(|b| (b.bucket, b)).collect();
        let mut local: BTreeMap<RowKey, Row> = BTreeMap::new();
        for row in load(conn, table)? {
            if listed.contains_key(&row.key.bucket(listing.buckets)) {
                local.insert(row.key.clone(), row);
            }
        }
        // A deletion not yet synced: the row is gone here and the next sync sends that.
        let deleting: BTreeSet<RowKey> = load_graves(conn, table)?
            .into_iter()
            .filter(|(_, usn)| *usn == PENDING)
            .map(|(k, _)| k)
            .collect();
        let mut rows: BTreeMap<&RowKey, &RowState> = BTreeMap::new();
        let mut graves: BTreeSet<&RowKey> = BTreeSet::new();
        let mut recent: BTreeSet<&RowKey> = BTreeSet::new();
        for theirs in listed.values() {
            rows.extend(theirs.rows.iter().map(|r| (&r.key, r)));
            graves.extend(theirs.graves.iter());
            recent.extend(theirs.recent.iter());
        }
        let keys: BTreeSet<&RowKey> = local
            .keys()
            .chain(rows.keys().copied())
            .chain(graves.iter().copied())
            .collect();
        for key in keys {
            table.check_key(key)?;
            if recent.contains(key) || deleting.contains(key) {
                continue;
            }
            let restamp = |grave| RowRef {
                table,
                key: key.clone(),
                grave,
            };
            match (local.get(key), rows.get(key)) {
                (Some(mine), _) if mine.usn == PENDING => {}
                (Some(mine), Some(server)) => {
                    if mine.modified == server.modified && hex(&mine.hash) == server.hash {
                        continue;
                    }
                    // As Anki: the newer `mod` wins, and the server a tie.
                    if mine.modified > server.modified {
                        out.marked_pending += mark_pending(conn, table, key)?;
                    } else {
                        out.restamp.push(restamp(false));
                    }
                }
                (Some(_), None) if graves.contains(key) => out.restamp.push(restamp(true)),
                (Some(_), None) => out.marked_pending += mark_pending(conn, table, key)?,
                (None, Some(_)) => out.restamp.push(restamp(false)),
                (None, None) => {}
            }
        }
    }
    if out.marked_pending > 0 {
        conn.execute(
            "UPDATE col SET mod = MAX(mod + 1, ?1) WHERE id = 1",
            [now_ms],
        )?;
    }
    Ok(out)
}

fn mark_pending(conn: &Connection, table: AnkiTable, key: &RowKey) -> MataResult<usize> {
    Ok(conn.execute(
        &format!(
            "UPDATE {} SET usn = ?1 WHERE {} = ?2 AND usn != ?1",
            table.name(),
            table.key_column()
        ),
        (PENDING, key.sql()),
    )?)
}

/// The server's side of [`Reconciled::restamp`]: stamps each row or deletion with the
/// usn its next sync session commits at, and moves `col.mod` past `now_ms`, so the
/// device's next sync is not a no-change one and downloads them. Rows not yet stamped
/// are left alone: that session stamps them anyway. Returns how many were re-stamped.
pub fn restamp(conn: &Connection, refs: &[RowRef], now_ms: i64) -> MataResult<usize> {
    let usn: i64 = conn.query_row("SELECT usn FROM col WHERE id = 1", [], |r| r.get(0))?;
    let mut changed = 0;
    for r in refs {
        r.table.check_key(&r.key)?;
        changed += if r.grave {
            let kind = r.table.grave_kind().ok_or_else(|| {
                MataError::InvalidInput(format!("{} has no deletions to re-stamp", r.table.name()))
            })?;
            conn.execute(
                "UPDATE graves SET usn = ?1 WHERE oid = ?2 AND type = ?3 AND usn NOT IN (?1, ?4)",
                (usn, r.key.sql(), kind, PENDING),
            )?
        } else {
            conn.execute(
                &format!(
                    "UPDATE {} SET usn = ?1 WHERE {} = ?2 AND usn NOT IN (?1, ?3)",
                    r.table.name(),
                    r.table.key_column()
                ),
                (usn, r.key.sql(), PENDING),
            )?
        };
    }
    if changed > 0 {
        conn.execute(
            "UPDATE col SET mod = MAX(mod + 1, ?1) WHERE id = 1",
            [now_ms],
        )?;
    }
    Ok(changed)
}

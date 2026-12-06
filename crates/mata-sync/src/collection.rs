//! Server half of the collection sync state machine (`/sync/*`).
//!
//! A session operates on an in-memory working copy of the user's collection.
//! `finish` atomically replaces the committed collection with the working copy;
//! `abort`, a failed sanity check, a crash, or a concurrent local write simply
//! drop it. Nothing from an unfinished session ever reaches the committed DB.

use std::collections::BTreeSet;

use mata_core::{
    ChunkCursor, Clock, Collection, CollectionChanges, GraveBatch, LocalPending,
    SYNC_CHUNK_BYTES_MAX, SYNC_DB_BYTES_MAX, SyncChunkData, apply_changes_from_peer,
    apply_chunk_from_peer, apply_graves, clear_config_usns, clone_in_memory, compute_sanity_counts,
    derive_note_keys, export_sqlite_bytes, export_sqlite_file, extract_changes_since_usn,
    extract_chunk, extract_graves_since_usn, mark_synced_as_server, record_graves,
    replace_all_config, replace_from_sqlite_bytes, replace_from_sqlite_file,
};
use rusqlite::OptionalExtension;

use crate::ANKI_SYNC_PROTOCOL_VERSION;
use crate::error::{SyncError, SyncResult};
use crate::wire::{
    Chunk, Graves, MetaRequest, SanityCheckResponse, SanityCheckStatus, StartRequest, SyncMeta,
    UnchunkedChanges, WireSanityCounts, changes_from_wire, changes_to_wire, chunk_to_rows,
    config_map, rows_to_chunk,
};

/// Largest clock difference a client tolerates between itself and the server;
/// beyond it upstream clients refuse to sync (`ClockIncorrect`).
pub const CLOCK_SKEW_SECS_MAX: i64 = 300;

/// Valid `col.crt` range (in seconds) accepted by upstream's scheduler timing
/// check at `/sync/start` (`chrono` date bounds with a 1-year timezone margin).
const CRT_SECS_MIN: i64 = -8_334_601_228_800;
const CRT_SECS_MAX: i64 = 8_210_266_876_799;

/// Anki stores note fields joined by the ASCII unit separator.
const FIELD_SEPARATOR: char = '\x1f';

/// Collection markers stored in the `col` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollectionMarkers {
    pub usn: i64,
    pub modified_ms: i64,
    pub schema_ms: i64,
    pub has_cards: bool,
}

pub fn read_markers(col: &Collection) -> SyncResult<CollectionMarkers> {
    let conn = col.anki_connection();
    let (usn, modified_ms, schema_ms) =
        conn.query_row("SELECT usn, mod, scm FROM col WHERE id = 1", [], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
    let has_cards = conn
        .query_row("SELECT 1 FROM cards LIMIT 1", [], |r| r.get::<_, i64>(0))
        .optional()?
        .is_some();
    Ok(CollectionMarkers {
        usn,
        modified_ms,
        schema_ms,
        has_cards,
    })
}

/// Total rows changed through this connection; used to detect local writes
/// that would make an in-flight session's working copy stale.
pub fn change_counter(col: &Collection) -> u64 {
    col.anki_connection().total_changes()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SanityState {
    Unchecked,
    Passed,
}

struct ActiveSession {
    key: String,
    working: Collection,
    /// Rows a client must still receive have `usn >= client_usn` (upstream's
    /// `is_pending_sync` on the server); core extractors take `usn > min_usn`, so
    /// this is the client's usn minus one.
    since_usn: i64,
    /// Decides which side's config and creation stamp win (`lnewer`).
    client_is_newer: bool,
    /// Usn every row touched in this session receives at `finish`: the server's
    /// usn at `start`. Upstream's server stamps that too and only then increments
    /// `col.usn`, and it is what the client stamped its own pushed rows with, so
    /// both ends agree on every row's usn.
    pending_usn: i64,
    /// An empty server collection is normally replaced by a full upload; an
    /// incremental session against it is only committed after `sanityCheck2`
    /// proves both sides agree.
    started_empty: bool,
    cursor: ChunkCursor,
    sanity: SanityState,
    /// Notes and cards whose newer server copy beat the client's (upstream's merge
    /// rule) although the client pushed an older one: it never received ours, e.g.
    /// because a `chunk` reply was lost or a request duplicated. Upstream leaves
    /// them at their old usn, so that client never gets them and the two copies
    /// stay apart for good; they are re-stamped at `finish` so its next sync does.
    resend: StaleRows,
}

#[derive(Default)]
struct StaleRows {
    notes: BTreeSet<i64>,
    cards: BTreeSet<i64>,
}

enum SessionSlot {
    Idle,
    Active(Box<ActiveSession>),
}

/// Per-user server sync state. Owned by the user's collection worker.
pub struct CollectionSyncServer {
    slot: SessionSlot,
    /// Key of the most recently opened session, kept after it finishes or is
    /// lost (abort, restart). A delayed duplicate of its `start` must not open
    /// a fresh session under that key: its client may still be mid-session and
    /// would carry on as if the server held what it already pushed. Any older
    /// key's client has already been answered 409 by the newer session, so
    /// remembering the latest key is enough.
    last_opened_key: Option<String>,
}

impl Default for CollectionSyncServer {
    fn default() -> Self {
        Self::new()
    }
}

impl CollectionSyncServer {
    pub fn new() -> Self {
        Self {
            slot: SessionSlot::Idle,
            last_opened_key: None,
        }
    }

    pub fn has_active_session(&self) -> bool {
        matches!(self.slot, SessionSlot::Active(_))
    }

    /// Drops any in-flight session. Idempotent, like upstream `abort`.
    pub fn abort(&mut self) {
        self.slot = SessionSlot::Idle;
    }

    fn session(&mut self, key: &str) -> SyncResult<&mut ActiveSession> {
        if key.is_empty() {
            return Err(SyncError::BadRequest("missing session key".to_string()));
        }
        match &mut self.slot {
            SessionSlot::Idle => Err(SyncError::Conflict("no active sync".to_string())),
            SessionSlot::Active(session) if session.key == key => Ok(session),
            SessionSlot::Active(_) => Err(SyncError::Conflict(
                "active sync with different key".to_string(),
            )),
        }
    }

    /// Runs a session operation; any failure aborts the session, mirroring
    /// upstream which forces the client into a database check and full sync.
    fn with_session<T>(
        &mut self,
        key: &str,
        op: impl FnOnce(&mut ActiveSession) -> SyncResult<T>,
    ) -> SyncResult<T> {
        let session = self.session(key)?;
        let result = op(session);
        if result.is_err() {
            self.abort();
        }
        result
    }

    /// `/sync/meta`. Upstream clients send only `{v, cv}`; clock skew is judged
    /// client-side from `ts`.
    pub fn meta(
        &mut self,
        col: &Collection,
        req: &MetaRequest,
        media_usn: i64,
        clock: &dyn Clock,
    ) -> SyncResult<SyncMeta> {
        if u32::from(req.sync_version) != ANKI_SYNC_PROTOCOL_VERSION {
            return Err(SyncError::NotImplemented(format!(
                "unsupported sync version {}; this server speaks v{ANKI_SYNC_PROTOCOL_VERSION}",
                req.sync_version
            )));
        }
        let markers = read_markers(col)?;
        Ok(SyncMeta {
            modified_ms: markers.modified_ms,
            schema_ms: markers.schema_ms,
            usn: markers.usn,
            current_time_secs: clock.now_epoch_secs(),
            server_message: String::new(),
            should_continue: true,
            host_number: 0,
            empty: !markers.has_cards,
            media_usn,
        })
    }

    /// `/sync/start`: opens a session under the client's session key and returns
    /// the server's deletions since the client last synced.
    pub fn start(
        &mut self,
        col: &Collection,
        req: StartRequest,
        session_key: &str,
        clock: &dyn Clock,
    ) -> SyncResult<Graves> {
        if session_key.is_empty() {
            return Err(SyncError::BadRequest("missing session key".to_string()));
        }
        // Re-starting under a live, finished or lost key would silently discard
        // what the client already pushed (or replay a committed session), and
        // `finish` would then commit without it. Each attempt needs a new key;
        // the active session, if any, is always the last one opened.
        if self.last_opened_key.as_deref() == Some(session_key) {
            return Err(SyncError::Conflict(
                "session key already used; start a new sync with a fresh key".to_string(),
            ));
        }
        if req.client_usn < 0 {
            return Err(SyncError::BadRequest(format!(
                "client usn {} is negative",
                req.client_usn
            )));
        }
        let crt = creation_stamp(col)?;
        if !(CRT_SECS_MIN..=CRT_SECS_MAX).contains(&crt) {
            return Err(SyncError::BadRequest(format!(
                "invalid collection creation timestamp {crt}"
            )));
        }
        self.abort();
        let markers = read_markers(col)?;
        let pending_usn = markers.usn;
        // `client_usn >= 0` was checked above, so this cannot underflow.
        let since_usn = i64::from(req.client_usn) - 1;

        let mut working =
            tracing::info_span!("sync.copy_collection").in_scope(|| clone_in_memory(col, clock))?;
        // Rows written locally since the last sync (e.g. via AnkiConnect) get the
        // usn they will carry after `finish`, so peers receive final usns.
        mark_synced_as_server(&mut working, pending_usn, markers.modified_ms)?;
        let graves = extract_graves_since_usn(&working, since_usn)?;
        if let Some(legacy) = req.deprecated_client_graves {
            let legacy: GraveBatch = legacy.into();
            apply_graves(&mut working, &legacy).map_err(SyncError::from_peer_data)?;
            record_graves(&mut working, &legacy).map_err(SyncError::from_peer_data)?;
        }

        self.slot = SessionSlot::Active(Box::new(ActiveSession {
            key: session_key.to_string(),
            working,
            since_usn,
            client_is_newer: req.local_is_newer,
            pending_usn,
            started_empty: !markers.has_cards,
            cursor: ChunkCursor::default(),
            sanity: SanityState::Unchecked,
            resend: StaleRows::default(),
        }));
        self.last_opened_key = Some(session_key.to_string());
        Ok(graves.into())
    }

    pub fn apply_graves(&mut self, key: &str, graves: Graves) -> SyncResult<()> {
        let graves: GraveBatch = graves.into();
        self.with_session(key, |s| {
            apply_graves(&mut s.working, &graves).map_err(SyncError::from_peer_data)?;
            record_graves(&mut s.working, &graves).map_err(SyncError::from_peer_data)?;
            s.sanity = SanityState::Unchecked;
            Ok(())
        })
    }

    /// Applies the client's unchunked changes and returns ours, extracted first
    /// so the client never gets its own objects echoed back. Our whole config
    /// and creation stamp go along only when our collection is the newer one.
    pub fn apply_changes(
        &mut self,
        key: &str,
        changes: UnchunkedChanges,
        clock: &dyn Clock,
    ) -> SyncResult<UnchunkedChanges> {
        // Decode schema-11 JSON before entering the session so malformed peer
        // payloads fail with 400 without aborting an active sync (as upstream's
        // typed JSON deserialization does).
        let mut incoming = changes_from_wire(&changes, -1, clock.now_epoch_secs())?;
        mark_changes_pending(&mut incoming);
        self.with_session(key, |s| {
            validate_changes(&s.working, &incoming)?;
            let mut ours = extract_changes_since_usn(&s.working, s.since_usn)?;
            // Rows still pending here came from this session's client (a retried
            // applyChanges sees its own first attempt); upstream already stamped
            // them with the session's usn, so the client takes them as synced.
            stamp_pending(&mut ours, s.pending_usn);
            let (config, creation_stamp) = if s.client_is_newer {
                (None, None)
            } else {
                (
                    Some(config_map(
                        &extract_changes_since_usn(&s.working, -1)?.config,
                    )?),
                    Some(creation_stamp(&s.working)?),
                )
            };
            let reply = changes_to_wire(&ours, None, config, creation_stamp)?;
            if !s.client_is_newer {
                clear_config_usns(&mut s.working)?;
            }
            let incoming_config = std::mem::take(&mut incoming.config);
            apply_changes_from_peer(
                &mut s.working,
                &incoming,
                LocalPending::AfterUsn(s.since_usn),
            )
            .map_err(SyncError::from_peer_data)?;
            if changes.config.is_some() {
                replace_all_config(&mut s.working, &incoming_config)
                    .map_err(SyncError::from_peer_data)?;
            }
            if let Some(crt) = changes.creation_stamp {
                set_creation_stamp(&s.working, crt)?;
            }
            s.sanity = SanityState::Unchecked;
            Ok(reply)
        })
    }

    pub fn chunk(&mut self, key: &str) -> SyncResult<Chunk> {
        self.with_session(key, |s| {
            let reserve = chunk_envelope_bytes()?;
            let before = s.cursor.clone();
            let mut rows = extract_chunk(
                &s.working,
                s.since_usn,
                &mut s.cursor,
                SYNC_CHUNK_BYTES_MAX - reserve,
            )?;
            limit_chunk_rows(&mut rows, &before, &mut s.cursor, CHUNK_ROWS_MAX);
            rows_to_chunk(&rows, None)
        })
    }

    pub fn apply_chunk(&mut self, key: &str, chunk: Chunk) -> SyncResult<()> {
        let mut rows = chunk_to_rows(chunk);
        self.with_session(key, |s| {
            // Upstream `server_apply_chunk`: every server row stamped after the
            // client's last sync (by another device, or locally and stamped at
            // start) or already written in this session (`usn = -1`) competes
            // by `mod`; anything older the client has already seen, so its copy
            // wins. Drop losing rows before normalizing so skipped rows are not
            // rejected for bad references (matching upstream's order).
            let pending = LocalPending::AfterUsn(s.since_usn);
            let conn = s.working.anki_connection();
            let mut superseded_notes = BTreeSet::new();
            for note in &rows.notes {
                if let Some((usn, mod_secs)) = row_usn_mod(conn, "notes", note.id)? {
                    if usn > s.since_usn && mod_secs > note.mod_secs {
                        s.resend.notes.insert(note.id);
                    }
                    if (usn == -1 || usn > s.since_usn) && mod_secs >= note.mod_secs {
                        superseded_notes.insert(note.id);
                    }
                }
            }
            rows.notes.retain(|n| !superseded_notes.contains(&n.id));
            let mut superseded_cards = BTreeSet::new();
            for card in &rows.cards {
                if let Some((usn, mod_secs)) = row_usn_mod(conn, "cards", card.id)? {
                    if usn > s.since_usn && mod_secs > card.mod_secs {
                        s.resend.cards.insert(card.id);
                    }
                    if (usn == -1 || usn > s.since_usn) && mod_secs >= card.mod_secs {
                        superseded_cards.insert(card.id);
                    }
                }
            }
            rows.cards.retain(|c| !superseded_cards.contains(&c.id));
            normalize_peer_chunk(&s.working, &mut rows)?;
            mark_chunk_pending(&mut rows);
            skip_unchanged_rows(&s.working, &mut rows)?;
            apply_chunk_from_peer(&mut s.working, &rows, pending)
                .map_err(SyncError::from_peer_data)?;
            s.sanity = SanityState::Unchecked;
            Ok(())
        })
    }

    /// Compares structural counts; due counts and graves are ignored, as
    /// upstream does. A mismatch aborts the session so it can never finish.
    pub fn sanity_check(
        &mut self,
        key: &str,
        client: WireSanityCounts,
        clock: &dyn Clock,
    ) -> SyncResult<SanityCheckResponse> {
        let session = self.session(key)?;
        let client = client.comparable();
        let server = WireSanityCounts::try_from(&compute_sanity_counts(&session.working, clock)?)?
            .comparable();
        let ok = client == server;
        if ok {
            session.sanity = SanityState::Passed;
        } else {
            self.abort();
        }
        Ok(SanityCheckResponse {
            status: if ok {
                SanityCheckStatus::Ok
            } else {
                SanityCheckStatus::Bad
            },
            client: Some(client),
            server: Some(server),
        })
    }

    /// `/sync/finish`: commits the session and answers with the new `mod`
    /// stamp in milliseconds, which the client adopts.
    pub fn finish(
        &mut self,
        col: &mut Collection,
        key: &str,
        clock: &dyn Clock,
    ) -> SyncResult<i64> {
        let session = self.session(key)?;
        if session.started_empty && session.sanity != SanityState::Passed {
            return Err(SyncError::Conflict(
                "sanityCheck2 must pass before finishing a sync into an empty collection"
                    .to_string(),
            ));
        }
        let SessionSlot::Active(mut session) = std::mem::replace(&mut self.slot, SessionSlot::Idle)
        else {
            return Err(SyncError::Conflict("no active sync".to_string()));
        };
        // Clients detect remote changes by comparing `mod`, so it must strictly
        // increase even when two syncs finish within the same millisecond.
        let previous_mod = read_markers(col)?.modified_ms;
        let now_ms = clock.now_epoch_ms().max(previous_mod.saturating_add(1));
        mark_synced_as_server(&mut session.working, session.pending_usn, now_ms)?;
        let next_usn = session
            .pending_usn
            .checked_add(1)
            .ok_or_else(|| SyncError::Internal("server usn overflow".to_string()))?;
        let conn = session.working.anki_connection();
        conn.execute("UPDATE col SET usn = ?1 WHERE id = 1", [next_usn])?;
        // Stamped as if written after this session, so every client whose last
        // sync predates the next one, including this session's, receives them.
        for (table, ids) in [
            ("notes", &session.resend.notes),
            ("cards", &session.resend.cards),
        ] {
            for id in ids {
                conn.execute(
                    &format!("UPDATE {table} SET usn = ?1 WHERE id = ?2"),
                    (next_usn, id),
                )?;
            }
        }
        tracing::info_span!("sync.commit").in_scope(|| {
            let bytes = export_sqlite_bytes(&session.working)?;
            replace_from_sqlite_bytes(col, &bytes).map_err(SyncError::from_peer_data)
        })?;
        Ok(now_ms)
    }

    /// Full upload: validated wholesale replacement of the collection. Upstream
    /// answers a corrupt upload with HTTP 200 and an explanation instead of `OK`.
    ///
    /// The file is kept as sent, as upstream's `handle_received_upload` does:
    /// the uploader already cleared its pending usns and moved its usn on
    /// (`before_upload`), so a further bump here would put every later stamp
    /// one ahead of what AnkiWeb hands the same clients.
    pub fn upload(
        &mut self,
        col: &mut Collection,
        sqlite_bytes: &[u8],
    ) -> SyncResult<UploadOutcome> {
        self.abort();
        if sqlite_bytes.len() >= SYNC_DB_BYTES_MAX {
            return Ok(UploadOutcome::Rejected(
                UPLOAD_TOO_LARGE_MESSAGE.to_string(),
            ));
        }
        if replace_from_sqlite_bytes(col, sqlite_bytes).is_err() {
            return Ok(UploadOutcome::Rejected(CORRUPT_UPLOAD_MESSAGE.to_string()));
        }
        Ok(UploadOutcome::Accepted)
    }

    /// [`Self::upload`] of a body already spooled to `path`, `len` bytes long, which is
    /// validated and copied in place instead of being loaded. `limit` is the caller's
    /// upload bound, which the spooled body was read against.
    pub fn upload_file(
        &mut self,
        col: &mut Collection,
        path: &std::path::Path,
        len: u64,
        limit: usize,
    ) -> SyncResult<UploadOutcome> {
        self.abort();
        let limit = u64::try_from(limit).map_err(|e| SyncError::Internal(e.to_string()))?;
        if len >= limit {
            return Ok(UploadOutcome::Rejected(
                UPLOAD_TOO_LARGE_MESSAGE.to_string(),
            ));
        }
        if replace_from_sqlite_file(col, path).is_err() {
            return Ok(UploadOutcome::Rejected(CORRUPT_UPLOAD_MESSAGE.to_string()));
        }
        Ok(UploadOutcome::Accepted)
    }

    /// [`Self::download`] into a new file at `path` instead of memory; returns its length.
    pub fn download_file(
        &mut self,
        col: &mut Collection,
        clock: &dyn Clock,
        path: &std::path::Path,
    ) -> SyncResult<u64> {
        self.begin_download(col, clock)?;
        export_sqlite_file(col, path)?;
        let conn = mata_core::schema::open_anki_file(path)?;
        conn.execute("DELETE FROM graves", [])?;
        drop(conn);
        Ok(std::fs::metadata(path)
            .map_err(|e| SyncError::Internal(format!("stat download: {e}")))?
            .len())
    }

    /// Full download of the committed collection.
    ///
    /// Graves are omitted: a full download replaces the receiver entirely, so
    /// deletion markers carry no information for it.
    ///
    /// Upstream `server_download` bumps the server usn first, in a transaction
    /// that also stamps `mod` with the server's clock, and both stay: `meta`
    /// answers them and the next session stamps its rows with that usn. A server
    /// that skipped it would stamp every later change one lower than AnkiWeb.
    pub fn download(&mut self, col: &mut Collection, clock: &dyn Clock) -> SyncResult<Vec<u8>> {
        self.begin_download(col, clock)?;
        let bytes = export_sqlite_bytes(col)?;
        strip_graves(&bytes)
    }

    fn begin_download(&mut self, col: &mut Collection, clock: &dyn Clock) -> SyncResult<()> {
        self.abort();
        let markers = read_markers(col)?;
        let next_usn = markers
            .usn
            .checked_add(1)
            .ok_or_else(|| SyncError::Internal("server usn overflow".to_string()))?;
        let now_ms = clock
            .now_epoch_ms()
            .max(markers.modified_ms.saturating_add(1));
        col.anki_connection().execute(
            "UPDATE col SET usn = ?1, mod = ?2 WHERE id = 1",
            (next_usn, now_ms),
        )?;
        Ok(())
    }
}

/// What `/sync/upload` answers; both travel with HTTP 200.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadOutcome {
    Accepted,
    Rejected(String),
}

/// Upstream's exact wording, which clients show to the user.
pub const CORRUPT_UPLOAD_MESSAGE: &str =
    "Your upload was corrupt. Please use Check Database, or restore from backup.";
pub const UPLOAD_TOO_LARGE_MESSAGE: &str = "collection exceeds size limit";

fn creation_stamp(col: &Collection) -> SyncResult<i64> {
    Ok(col
        .anki_connection()
        .query_row("SELECT crt FROM col WHERE id = 1", [], |r| r.get(0))?)
}

pub fn set_creation_stamp(col: &Collection, crt: i64) -> SyncResult<()> {
    col.anki_connection()
        .execute("UPDATE col SET crt = ?1 WHERE id = 1", [crt])?;
    Ok(())
}

/// Upstream serves at most 250 objects per chunk (`CHUNK_SIZE`), on top of
/// Mata's byte bound.
pub const CHUNK_ROWS_MAX: usize = 250;

/// Truncates `chunk` to `max_rows` (notes, then cards, then revlog — the
/// order `extract_chunk` fills them) and rewinds `cursor` so the dropped rows
/// are served next time. `before` is the cursor prior to extraction.
pub(crate) fn limit_chunk_rows(
    chunk: &mut SyncChunkData,
    before: &ChunkCursor,
    cursor: &mut ChunkCursor,
    max_rows: usize,
) {
    if chunk.notes.len() + chunk.cards.len() + chunk.revlog.len() <= max_rows {
        return;
    }
    let mut budget = max_rows;
    let mut rewound = before.clone();

    let all_notes = chunk.notes.len();
    chunk.notes.truncate(budget);
    budget -= chunk.notes.len();
    rewound.last_note_id = chunk.notes.last().map_or(before.last_note_id, |n| n.id);
    rewound.notes_done = before.notes_done || (chunk.notes.len() == all_notes && cursor.notes_done);

    let all_cards = chunk.cards.len();
    chunk.cards.truncate(budget);
    budget -= chunk.cards.len();
    rewound.last_card_id = chunk.cards.last().map_or(before.last_card_id, |c| c.id);
    rewound.cards_done = before.cards_done
        || (rewound.notes_done && chunk.cards.len() == all_cards && cursor.cards_done);

    let all_revlog = chunk.revlog.len();
    chunk.revlog.truncate(budget);
    rewound.last_revlog_id = chunk.revlog.last().map_or(before.last_revlog_id, |r| r.id);
    rewound.revlog_done = before.revlog_done
        || (rewound.cards_done && chunk.revlog.len() == all_revlog && cursor.revlog_done);

    *cursor = rewound;
    chunk.done = cursor.notes_done && cursor.cards_done && cursor.revlog_done;
}

fn chunk_envelope_bytes() -> SyncResult<usize> {
    let empty = Chunk {
        done: true,
        ..Chunk::default()
    };
    Ok(serde_json::to_vec(&empty)
        .map_err(|e| SyncError::Internal(e.to_string()))?
        .len())
}

fn strip_graves(sqlite_bytes: &[u8]) -> SyncResult<Vec<u8>> {
    let mut conn = mata_core::open_anki_in_memory()?;
    conn.deserialize_read_exact(
        rusqlite::MAIN_DB,
        std::io::Cursor::new(sqlite_bytes),
        sqlite_bytes.len(),
        false,
    )?;
    conn.execute("DELETE FROM graves", [])?;
    Ok(conn.serialize(rusqlite::MAIN_DB)?.to_vec())
}

fn require_non_empty(what: &str, value: &str) -> SyncResult<()> {
    if value.trim().is_empty() {
        return Err(SyncError::BadRequest(format!("{what} cannot be empty")));
    }
    Ok(())
}

fn validate_changes(working: &Collection, changes: &CollectionChanges) -> SyncResult<()> {
    let incoming_ntids: BTreeSet<i64> = changes.notetypes.iter().map(|nt| nt.id).collect();
    for nt in &changes.notetypes {
        require_non_empty("notetype name", &nt.name)?;
    }
    for deck in &changes.decks {
        require_non_empty("deck name", &deck.name)?;
    }
    for dc in &changes.deck_config {
        require_non_empty("deck config name", &dc.name)?;
    }
    for cfg in &changes.config {
        require_non_empty("config key", &cfg.key)?;
    }
    for tag in &changes.tags {
        require_non_empty("tag", &tag.tag)?;
    }
    let conn = working.anki_connection();
    let notetype_known = |ntid: i64| -> SyncResult<bool> {
        if incoming_ntids.contains(&ntid) {
            return Ok(true);
        }
        Ok(conn
            .query_row("SELECT 1 FROM notetypes WHERE id = ?1", [ntid], |r| {
                r.get::<_, i64>(0)
            })
            .optional()?
            .is_some())
    };
    for field in &changes.fields {
        if !notetype_known(field.ntid)? {
            return Err(SyncError::BadRequest(format!(
                "field references unknown notetype {}",
                field.ntid
            )));
        }
    }
    for tpl in &changes.templates {
        if !notetype_known(tpl.ntid)? {
            return Err(SyncError::BadRequest(format!(
                "template references unknown notetype {}",
                tpl.ntid
            )));
        }
    }
    Ok(())
}

fn row_usn_mod(
    conn: &rusqlite::Connection,
    table: &str,
    id: i64,
) -> SyncResult<Option<(i64, i64)>> {
    Ok(conn
        .query_row(
            &format!("SELECT usn, mod FROM {table} WHERE id = ?1"),
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

fn stamp_pending(changes: &mut CollectionChanges, usn: i64) {
    let stamp = |r: &mut i64| {
        if *r == -1 {
            *r = usn;
        }
    };
    changes.notetypes.iter_mut().for_each(|r| stamp(&mut r.usn));
    changes.templates.iter_mut().for_each(|r| stamp(&mut r.usn));
    changes.decks.iter_mut().for_each(|r| stamp(&mut r.usn));
    changes
        .deck_config
        .iter_mut()
        .for_each(|r| stamp(&mut r.usn));
    changes.config.iter_mut().for_each(|r| stamp(&mut r.usn));
    changes.tags.iter_mut().for_each(|r| stamp(&mut r.usn));
}

fn mark_changes_pending(changes: &mut CollectionChanges) {
    changes.notetypes.iter_mut().for_each(|r| r.usn = -1);
    changes.templates.iter_mut().for_each(|r| r.usn = -1);
    changes.decks.iter_mut().for_each(|r| r.usn = -1);
    changes.deck_config.iter_mut().for_each(|r| r.usn = -1);
    changes.config.iter_mut().for_each(|r| r.usn = -1);
    changes.tags.iter_mut().for_each(|r| r.usn = -1);
}

/// Validates a peer's chunk against `col` and derives each note's sort field
/// and checksum from its fields: upstream sends them empty, and they are
/// derived data that must never be trusted from a peer anyway.
pub fn normalize_peer_chunk(col: &Collection, chunk: &mut SyncChunkData) -> SyncResult<()> {
    let conn = col.anki_connection();
    let exists = |sql: &str, id: i64| -> SyncResult<bool> {
        Ok(conn
            .query_row(sql, [id], |r| r.get::<_, i64>(0))
            .optional()?
            .is_some())
    };

    let mut chunk_note_ids = BTreeSet::new();
    for note in &mut chunk.notes {
        if note.id <= 0 {
            return Err(SyncError::BadRequest(format!(
                "invalid note id {}",
                note.id
            )));
        }
        require_non_empty("note guid", &note.guid)?;
        let field_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM fields WHERE ntid = ?1",
            [note.mid],
            |r| r.get(0),
        )?;
        if field_count == 0 && !exists("SELECT 1 FROM notetypes WHERE id = ?1", note.mid)? {
            return Err(SyncError::BadRequest(format!(
                "note {} references unknown notetype {}",
                note.id, note.mid
            )));
        }
        let fields: Vec<&str> = note.flds.split(FIELD_SEPARATOR).collect();
        if usize::try_from(field_count).ok() != Some(fields.len()) {
            return Err(SyncError::BadRequest(format!(
                "note {} has {} fields but notetype {} declares {field_count}",
                note.id,
                fields.len(),
                note.mid
            )));
        }
        let keys = derive_note_keys(conn, note.mid, &fields)?;
        note.sfld = keys.sort_field;
        note.csum = keys.checksum;
        chunk_note_ids.insert(note.id);
    }

    for card in &chunk.cards {
        if card.id <= 0 {
            return Err(SyncError::BadRequest(format!(
                "invalid card id {}",
                card.id
            )));
        }
        if !chunk_note_ids.contains(&card.nid)
            && !exists("SELECT 1 FROM notes WHERE id = ?1", card.nid)?
        {
            return Err(SyncError::BadRequest(format!(
                "card {} references unknown note {}",
                card.id, card.nid
            )));
        }
        if !exists("SELECT 1 FROM decks WHERE id = ?1", card.did)? {
            return Err(SyncError::BadRequest(format!(
                "card {} references unknown deck {}",
                card.id, card.did
            )));
        }
    }
    for rev in &chunk.revlog {
        if rev.id <= 0 {
            return Err(SyncError::BadRequest(format!(
                "invalid revlog id {}",
                rev.id
            )));
        }
    }
    Ok(())
}

fn mark_chunk_pending(chunk: &mut SyncChunkData) {
    chunk.notes.iter_mut().for_each(|n| n.usn = -1);
    chunk.cards.iter_mut().for_each(|c| c.usn = -1);
    chunk.revlog.iter_mut().for_each(|r| r.usn = -1);
}

/// A peer re-sending rows we already hold verbatim (e.g. a client that did
/// not mark rows synced after a full upload) changes nothing; re-stamping them
/// would push stale copies over other devices' pending edits. Upstream never
/// syncs note `flags`/`data`, so they are not compared.
fn skip_unchanged_rows(col: &Collection, chunk: &mut SyncChunkData) -> SyncResult<()> {
    let conn = col.anki_connection();
    let mut unchanged_notes = BTreeSet::new();
    for note in &chunk.notes {
        let same: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM notes WHERE id = ?1 AND guid = ?2 AND mid = ?3 AND mod = ?4
                 AND tags = ?5 AND flds = ?6",
                rusqlite::params![
                    note.id,
                    note.guid,
                    note.mid,
                    note.mod_secs,
                    note.tags,
                    note.flds
                ],
                |r| r.get(0),
            )
            .optional()?;
        if same.is_some() {
            unchanged_notes.insert(note.id);
        }
    }
    chunk.notes.retain(|n| !unchanged_notes.contains(&n.id));
    let mut unchanged_cards = BTreeSet::new();
    for card in &chunk.cards {
        let same: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM cards WHERE id = ?1 AND nid = ?2 AND did = ?3 AND ord = ?4
                 AND mod = ?5 AND type = ?6 AND queue = ?7 AND due = ?8 AND ivl = ?9
                 AND factor = ?10 AND reps = ?11 AND lapses = ?12 AND left = ?13
                 AND odue = ?14 AND odid = ?15 AND flags = ?16 AND data = ?17",
                rusqlite::params![
                    card.id,
                    card.nid,
                    card.did,
                    card.ord,
                    card.mod_secs,
                    card.card_type,
                    card.queue,
                    card.due,
                    card.ivl,
                    card.factor,
                    card.reps,
                    card.lapses,
                    card.left,
                    card.odue,
                    card.odid,
                    card.flags,
                    card.data
                ],
                |r| r.get(0),
            )
            .optional()?;
        if same.is_some() {
            unchanged_cards.insert(card.id);
        }
    }
    chunk.cards.retain(|c| !unchanged_cards.contains(&c.id));

    Ok(())
}

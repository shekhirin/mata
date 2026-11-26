//! Server half of the collection sync state machine (`/sync/*`).
//!
//! A session operates on an in-memory working copy of the user's collection.
//! `finish` atomically replaces the committed collection with the working copy;
//! `abort`, a failed sanity check, a crash, or a concurrent local write simply
//! drop it. Nothing from an unfinished session ever reaches the committed DB.

use std::collections::BTreeSet;

use mata_core::{
    ChunkCursor, Clock, Collection, CollectionChanges, GraveBatch, Rng, SYNC_CHUNK_BYTES_MAX,
    SanityCheckCounts, SyncChunkData, apply_changes, apply_chunk_from_peer, apply_graves,
    compute_field_checksum, compute_sanity_counts, export_sqlite_bytes, extract_changes_since_usn,
    extract_chunk, extract_graves_since_usn, mark_synced_as_server, record_graves,
    replace_from_sqlite_bytes, strip_html_for_checksum,
};
use rusqlite::OptionalExtension;

use crate::ANKI_SYNC_PROTOCOL_VERSION;
use crate::error::{SyncError, SyncResult};
use crate::protocol::{
    ChunkResponse, FinishResponse, MetaRequest, MetaResponse, SanityResponse, SanityStatus,
    StartRequest, StartResponse,
};

/// Largest clock difference tolerated between client and server.
///
/// Upstream clients refuse to sync beyond 300 s of skew (`ClockIncorrect`); the
/// server reports the same verdict through `cont: false`.
pub const CLOCK_SKEW_SECS_MAX: i64 = 300;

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
    client_usn: i64,
    /// Usn every row touched in this session receives at `finish`.
    pending_usn: i64,
    /// An empty server collection is normally replaced by a full upload; an
    /// incremental session against it is only committed after `sanityCheck2`
    /// proves both sides agree.
    started_empty: bool,
    cursor: ChunkCursor,
    chunks_served: u64,
    sanity: SanityState,
}

enum SessionSlot {
    Idle,
    Active(Box<ActiveSession>),
}

/// Per-user server sync state. Owned by the user's collection worker.
pub struct CollectionSyncServer {
    slot: SessionSlot,
    /// Key of the last committed session; a delayed duplicate of its `start`
    /// must not open a fresh session under the same key.
    last_finished_key: Option<String>,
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
            last_finished_key: None,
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

    pub fn meta(
        &mut self,
        col: &Collection,
        req: &MetaRequest,
        session_key: &str,
        media_usn: i64,
        clock: &dyn Clock,
    ) -> SyncResult<MetaResponse> {
        if req.usn.is_some_and(|usn| usn < 0) {
            return Err(SyncError::BadRequest("client usn must be >= 0".to_string()));
        }
        if req.modified_ms.is_some_and(|m| m < 0) {
            return Err(SyncError::BadRequest("client mod must be >= 0".to_string()));
        }
        // A meta call opens a new sync attempt: any other attempt is stale.
        if let SessionSlot::Active(session) = &self.slot
            && session.key != session_key
        {
            self.abort();
        }

        let markers = read_markers(col)?;
        let now_secs = clock.now_epoch_secs();
        let mut server_message = String::new();
        let mut should_continue = true;
        if let Some(v) = req.version
            && v != i64::from(ANKI_SYNC_PROTOCOL_VERSION)
        {
            server_message = format!(
                "unsupported sync protocol {v}; this server speaks v{ANKI_SYNC_PROTOCOL_VERSION}"
            );
            should_continue = false;
        } else if let Some(ts) = req.current_time_secs
            && ts.abs_diff(now_secs) > CLOCK_SKEW_SECS_MAX.unsigned_abs()
        {
            server_message = format!(
                "client clock differs from server by {}s (max {CLOCK_SKEW_SECS_MAX}s)",
                ts.abs_diff(now_secs)
            );
            should_continue = false;
        }

        let counts = match &self.slot {
            SessionSlot::Active(session) => compute_sanity_counts(&session.working, clock)?,
            SessionSlot::Idle => compute_sanity_counts(col, clock)?,
        };
        Ok(MetaResponse {
            modified_ms: markers.modified_ms,
            schema_ms: markers.schema_ms,
            usn: markers.usn,
            current_time_secs: now_secs,
            server_message,
            should_continue,
            host_number: 0,
            empty: !markers.has_cards,
            media_usn,
            version: ANKI_SYNC_PROTOCOL_VERSION,
            full_sync: req.schema_ms.is_some_and(|scm| scm != markers.schema_ms),
            counts,
        })
    }

    pub fn start(
        &mut self,
        col: &Collection,
        req: StartRequest,
        session_key: &str,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> SyncResult<StartResponse> {
        // Re-starting under a live or just-finished key would silently discard
        // what the client already pushed (or replay a committed session), and
        // `finish` would then commit without it. Each attempt needs a new key.
        let reused = !session_key.is_empty()
            && (matches!(&self.slot, SessionSlot::Active(s) if s.key == session_key)
                || self.last_finished_key.as_deref() == Some(session_key));
        if reused {
            return Err(SyncError::Conflict(
                "session key already used; start a new sync with a fresh key".to_string(),
            ));
        }
        self.abort();
        let markers = read_markers(col)?;
        let pending_usn = markers
            .usn
            .checked_add(1)
            .ok_or_else(|| SyncError::Internal("server usn overflow".to_string()))?;

        let mut working = Collection::open_in_memory(clock)?;
        replace_from_sqlite_bytes(&mut working, &export_sqlite_bytes(col)?)?;
        // Rows written locally since the last sync (e.g. via AnkiConnect) get the
        // usn they will carry after `finish`, so peers receive final usns.
        mark_synced_as_server(&mut working, pending_usn, markers.modified_ms)?;
        let graves = extract_graves_since_usn(&working, req.client_usn)?;

        let key = if session_key.is_empty() {
            random_hex_key(rng)
        } else {
            session_key.to_string()
        };
        self.slot = SessionSlot::Active(Box::new(ActiveSession {
            key: key.clone(),
            working,
            client_usn: req.client_usn,
            pending_usn,
            started_empty: !markers.has_cards,
            cursor: ChunkCursor::default(),
            chunks_served: 0,
            sanity: SanityState::Unchecked,
        }));
        Ok(StartResponse {
            session_key: key,
            usn: markers.usn,
            graves,
        })
    }

    pub fn apply_graves(&mut self, key: &str, graves: &GraveBatch) -> SyncResult<()> {
        self.with_session(key, |s| {
            apply_graves(&mut s.working, graves).map_err(SyncError::from_peer_data)?;
            record_graves(&mut s.working, graves).map_err(SyncError::from_peer_data)?;
            s.sanity = SanityState::Unchecked;
            Ok(())
        })
    }

    /// Applies the client's unchunked changes and returns ours, extracted first
    /// so the client never gets its own rows echoed back.
    pub fn apply_changes(
        &mut self,
        key: &str,
        mut changes: CollectionChanges,
    ) -> SyncResult<CollectionChanges> {
        self.with_session(key, |s| {
            validate_changes(&s.working, &changes)?;
            let server_changes = extract_changes_since_usn(&s.working, s.client_usn)?;
            mark_changes_pending(&mut changes);
            apply_changes(&mut s.working, &changes).map_err(SyncError::from_peer_data)?;
            s.sanity = SanityState::Unchecked;
            Ok(server_changes)
        })
    }

    pub fn chunk(&mut self, key: &str) -> SyncResult<ChunkResponse> {
        self.with_session(key, |s| {
            let reserve = chunk_envelope_bytes()?;
            let before = s.cursor.clone();
            let mut chunk = extract_chunk(
                &s.working,
                s.client_usn,
                &mut s.cursor,
                SYNC_CHUNK_BYTES_MAX - reserve,
            )?;
            limit_chunk_rows(&mut chunk, &before, &mut s.cursor, CHUNK_ROWS_MAX);
            s.chunks_served = s.chunks_served.saturating_add(1);
            Ok(ChunkResponse {
                chunk,
                next_cursor: s.chunks_served,
            })
        })
    }

    pub fn apply_chunk(&mut self, key: &str, mut chunk: SyncChunkData) -> SyncResult<()> {
        self.with_session(key, |s| {
            validate_and_normalize_chunk(&s.working, &mut chunk)?;
            // Server rows written locally since the last sync (stamped with the
            // session's pending usn at start) compete with the client's by
            // `mod`; anything older the client has already seen, so it wins.
            apply_chunk_from_peer(&mut s.working, &chunk, &[s.pending_usn])
                .map_err(SyncError::from_peer_data)?;
            s.sanity = SanityState::Unchecked;
            Ok(())
        })
    }

    /// Compares structural counts (upstream ignores due counts and graves).
    /// A mismatch aborts the session so it can never be finished.
    pub fn sanity_check(
        &mut self,
        key: &str,
        client: SanityCheckCounts,
        clock: &dyn Clock,
    ) -> SyncResult<SanityResponse> {
        let session = self.session(key)?;
        let server = compute_sanity_counts(&session.working, clock)?;
        let ok = client.matches_remote(&server);
        if ok {
            session.sanity = SanityState::Passed;
        } else {
            self.abort();
        }
        Ok(SanityResponse {
            status: if ok {
                SanityStatus::Ok
            } else {
                SanityStatus::Bad
            },
            ok,
            client,
            server,
        })
    }

    pub fn finish(
        &mut self,
        col: &mut Collection,
        key: &str,
        clock: &dyn Clock,
    ) -> SyncResult<FinishResponse> {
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
        let bytes = export_sqlite_bytes(&session.working)?;
        replace_from_sqlite_bytes(col, &bytes).map_err(SyncError::from_peer_data)?;
        self.last_finished_key = Some(session.key.clone());
        Ok(FinishResponse {
            usn: session.pending_usn,
            modified_ms: now_ms,
        })
    }

    /// Full upload: validated wholesale replacement of the collection.
    ///
    /// Rows the uploader still had pending are now on the server: they are
    /// stamped with a fresh usn once, so clients that never synced still pull
    /// them while devices downloading afterwards are not sent them again.
    pub fn upload(&mut self, col: &mut Collection, sqlite_bytes: &[u8]) -> SyncResult<()> {
        self.abort();
        replace_from_sqlite_bytes(col, sqlite_bytes).map_err(SyncError::from_peer_data)?;
        let markers = read_markers(col)?;
        let usn = markers
            .usn
            .checked_add(1)
            .ok_or_else(|| SyncError::Internal("server usn overflow".to_string()))?;
        mark_synced_as_server(col, usn, markers.modified_ms)?;
        Ok(())
    }

    /// Full download of the committed collection.
    ///
    /// Graves are omitted: a full download replaces the receiver entirely, so
    /// deletion markers carry no information for it.
    pub fn download(&mut self, col: &Collection) -> SyncResult<Vec<u8>> {
        self.abort();
        let bytes = export_sqlite_bytes(col)?;
        strip_graves(&bytes)
    }
}

/// Upstream serves at most 250 objects per chunk (`CHUNK_SIZE`), on top of
/// Mata's byte bound.
pub const CHUNK_ROWS_MAX: usize = 250;

/// Truncates `chunk` to `max_rows` (notes, then cards, then revlog — the
/// order `extract_chunk` fills them) and rewinds `cursor` so the dropped rows
/// are served next time. `before` is the cursor prior to extraction.
fn limit_chunk_rows(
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

fn random_hex_key(rng: &mut dyn Rng) -> String {
    format!("{:016x}{:016x}", rng.next_u64(), rng.next_u64())
}

fn chunk_envelope_bytes() -> SyncResult<usize> {
    let empty = ChunkResponse {
        chunk: SyncChunkData::default(),
        next_cursor: u64::MAX,
    };
    Ok(serde_json::to_vec(&empty)
        .map_err(|e| SyncError::Internal(e.to_string()))?
        .len())
}

fn strip_graves(sqlite_bytes: &[u8]) -> SyncResult<Vec<u8>> {
    let mut conn = rusqlite::Connection::open_in_memory()?;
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

/// Rows from a peer become pending on the server so `finish` assigns them the
/// session's usn and other devices pick them up.
fn mark_changes_pending(changes: &mut CollectionChanges) {
    changes.notetypes.iter_mut().for_each(|r| r.usn = -1);
    changes.templates.iter_mut().for_each(|r| r.usn = -1);
    changes.decks.iter_mut().for_each(|r| r.usn = -1);
    changes.deck_config.iter_mut().for_each(|r| r.usn = -1);
    changes.config.iter_mut().for_each(|r| r.usn = -1);
    changes.tags.iter_mut().for_each(|r| r.usn = -1);
}

fn validate_and_normalize_chunk(working: &Collection, chunk: &mut SyncChunkData) -> SyncResult<()> {
    let conn = working.anki_connection();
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
        // Sort field and checksum are derived data; recompute rather than trust.
        note.sfld = strip_html_for_checksum(fields[0]);
        note.csum = compute_field_checksum(fields[0]);
        note.usn = -1;
        chunk_note_ids.insert(note.id);
    }

    for card in &mut chunk.cards {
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
        card.usn = -1;
    }

    // A peer re-sending rows we already hold verbatim (e.g. a client that did
    // not mark rows synced after a full upload) changes nothing; re-stamping
    // them would push stale copies over other devices' pending edits.
    let mut unchanged_notes = BTreeSet::new();
    for note in &chunk.notes {
        let same: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM notes WHERE id = ?1 AND guid = ?2 AND mid = ?3 AND mod = ?4
                 AND tags = ?5 AND flds = ?6 AND flags = ?7 AND data = ?8",
                rusqlite::params![
                    note.id,
                    note.guid,
                    note.mid,
                    note.mod_secs,
                    note.tags,
                    note.flds,
                    note.flags,
                    note.data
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

    for rev in &mut chunk.revlog {
        if rev.id <= 0 {
            return Err(SyncError::BadRequest(format!(
                "invalid revlog id {}",
                rev.id
            )));
        }
        rev.usn = -1;
    }
    Ok(())
}

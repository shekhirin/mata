//! Transport-agnostic Sync v11 client: login, incremental collection sync,
//! full upload/download, and media sync.

use std::collections::{BTreeMap, BTreeSet};

use mata_core::format::exchange::{self, LayerResponse, Outbox};
use mata_core::{
    ChunkCursor, Clock, Collection, CollectionSnapshot, DiskFile, LocalPending, MataError,
    MediaApplied, MediaStamp, MediaStore, ReplayCheckpoint, Rng, SYNC_CHUNK_BYTES_MAX,
    SYNC_DB_BYTES_MAX, StudyDays, apply_changes_from_peer, apply_chunk_merging_pending,
    apply_graves, clear_config_usns, compute_sanity_counts, export_sqlite_bytes,
    extract_changes_since_usn, extract_chunk, extract_graves_since_usn, mark_synced,
    media_sha1_from_hex, media_sha1_hex, prepare_full_upload, replace_all_config,
    replace_from_sqlite_bytes,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::ANKI_SYNC_PROTOCOL_VERSION;
use crate::collection::{
    CHUNK_ROWS_MAX, CLOCK_SKEW_SECS_MAX, CollectionMarkers, limit_chunk_rows, normalize_peer_chunk,
    read_markers, set_creation_stamp,
};
use crate::error::SyncError;
use crate::framing::{SyncEndpoint, SyncHeader, SyncRequest, SyncResponse, encode_body};
use crate::media::{
    MEDIA_FILES_PER_ZIP_MAX, MEDIA_ZIP_TARGET_BYTES, UploadedChange, sha1_hex,
    unzip_downloaded_files, zip_files_for_upload,
};
use crate::protocol::{
    HostKeyRequest, HostKeyResponse, MEDIA_SANITY_OK, MediaBeginResponse, MediaChangesResponse,
    MediaDownloadRequest, MediaResult, MediaSanityResponse, MediaUploadData,
};
use crate::wire::{
    ApplyChangesRequest, ApplyChunkRequest, ApplyGravesRequest, Chunk, Graves, MetaRequest,
    ReplayCheckpointsStored, SanityCheckRequest, SanityCheckResponse, SanityCheckStatus,
    StartRequest, SyncMeta, UnchunkedChanges, WireSanityCounts, changes_from_wire, changes_to_wire,
    chunk_to_rows, config_map, rows_to_chunk,
};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TransportError {
    /// The request may or may not have reached the server.
    #[error("connection lost: {0}")]
    Disconnected(String),
    /// The transport cannot (or will not) move to the redirect target.
    #[error("cannot follow redirect: {0}")]
    Redirect(String),
}

/// Carries one framed request to a sync server and returns its response.
pub trait SyncTransport {
    fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError>;

    /// Sends every later request to `endpoint` (a sync base URL). Upstream does this when
    /// `meta` answers 308 Permanent Redirect: AnkiWeb moves an account to another sync host
    /// that way. Transports without a base URL (in-memory, simulator) cannot follow.
    fn redirect(&mut self, endpoint: &str) -> Result<(), TransportError> {
        Err(TransportError::Redirect(format!(
            "this transport has no base URL to move to {endpoint}"
        )))
    }
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("server answered {status}: {message}")]
    Http { status: u16, message: String },
    /// A 308 Permanent Redirect. Only `meta` follows one (as upstream); elsewhere it is an
    /// error, because a moved account must re-run the sync from `meta` on the new host.
    #[error("server moved this account to {location}")]
    Redirected { location: String },
    #[error("server refused to sync: {0}")]
    Refused(String),
    #[error("schemas diverged; a full sync is required")]
    FullSyncRequired {
        server_empty: bool,
        local_empty: bool,
    },
    #[error("sanity check failed; a full sync is required")]
    SanityCheckFailed(Box<SanityCheckResponse>),
    #[error("media sanity check failed")]
    MediaSanityFailed,
    /// A media reply that breaks the protocol, e.g. files that were not asked for.
    #[error("unexpected media reply from server: {0}")]
    MediaReply(String),
    #[error(transparent)]
    Protocol(#[from] SyncError),
    #[error(transparent)]
    Core(#[from] MataError),
}

pub type ClientResult<T> = Result<T, ClientError>;

/// What [`SyncClient::sync_study_days`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StudyDaysOutcome {
    /// The server is not a Mata server (AnkiWeb, upstream's sync server), so devices have
    /// nowhere to share study days and should not record them.
    Unsupported,
    /// Both sides now hold the merge of what each held; `changed` says whether ours did.
    Exchanged { changed: bool },
}

/// What [`SyncClient::send_replay_checkpoints`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayCheckpointsOutcome {
    /// Not a Mata server: nobody will replay them.
    Unsupported,
    /// The server holds every checkpoint sent.
    Stored,
}

/// What [`SyncClient::sync_layer`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerOutcome {
    /// Not a Mata server: the collection syncs in Anki's format only.
    Unsupported,
    Exchanged {
        ops_replayed: usize,
        rows_changed: usize,
        /// Anki rows the check after a sync found differing (`mata_core::format::entropy`):
        /// the next Anki sync carries them, so the caller syncs once more when nonzero.
        rows_repaired: usize,
        /// Both sides have the same schema; when false a full sync is still needed.
        schema_in_sync: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOutcome {
    NoChanges,
    Normal { usn: i64 },
}

/// What the client believes the server's media folder looks like.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientMediaState {
    pub last_usn: i64,
    /// `fname -> sha1` of files known to match the server.
    pub synced: BTreeMap<String, String>,
    /// The local folder as last hashed: a file whose stamp still matches is not read
    /// again. Without it every sync read and hashed the whole folder (gigabytes for
    /// audio-heavy decks) just to find that nothing changed.
    pub scanned: BTreeMap<String, ScannedMedia>,
}

/// What a one-way media mirror (`SyncClient::mirror_media`) knows of the server's folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirrorMediaState {
    pub last_usn: i64,
    /// `fname -> sha1` of every file the server holds, from its change list and our uploads.
    pub remote: BTreeMap<String, String>,
    /// The local folder as last hashed, as in [`ClientMediaState::scanned`].
    pub scanned: BTreeMap<String, ScannedMedia>,
}

impl ClientMediaState {
    /// Takes the folder's hashes from a media index scan ([`mata_core::format::media::scan`]),
    /// so a folder the index has just hashed is not read again, and a same-name edit the
    /// index found is uploaded.
    pub fn adopt_scan(&mut self, on_disk: &BTreeMap<String, DiskFile>) {
        self.scanned = on_disk
            .iter()
            .map(|(fname, file)| {
                (
                    fname.clone(),
                    ScannedMedia {
                        stamp: file.stamp,
                        sha1: media_sha1_hex(&file.sha1),
                    },
                )
            })
            .collect();
    }
}

impl MirrorMediaState {
    fn forget_remote(&mut self) {
        self.last_usn = 0;
        self.remote.clear();
    }
}

/// A local media file's SHA-1 as of the stamp it had when hashed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedMedia {
    pub stamp: MediaStamp,
    pub sha1: String,
}

/// The local file's SHA-1 (`None` if absent), rehashing only when its stamp moved.
pub(crate) fn local_sha1(
    media: &dyn MediaStore,
    scanned: &mut BTreeMap<String, ScannedMedia>,
    fname: &str,
    stamp: Option<MediaStamp>,
) -> ClientResult<Option<String>> {
    let Some(stamp) = stamp else {
        scanned.remove(fname);
        return Ok(None);
    };
    if let Some(known) = scanned.get(fname)
        && known.stamp == stamp
    {
        return Ok(Some(known.sha1.clone()));
    }
    let Some(bytes) = media.get_media(fname)? else {
        scanned.remove(fname);
        return Ok(None);
    };
    let sha1 = sha1_hex(&bytes);
    // Written during the read? Then the stamp moves again and the next scan rehashes.
    scanned.insert(
        fname.to_string(),
        ScannedMedia {
            stamp,
            sha1: sha1.clone(),
        },
    );
    Ok(Some(sha1))
}

/// How the client identifies itself, in upstream's two formats (rslib `version.rs`).
///
/// AnkiWeb validates both: the `anki-sync` header's `c` field carries the short
/// `version,buildhash,platform` form, while `meta`'s `cv` and media `begin`'s `v` carry
/// the long `name,version (buildhash),platform` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientVersion {
    header: String,
    long: String,
}

impl ClientVersion {
    pub fn upstream(name: &str, version: &str, buildhash: &str, platform: &str) -> Self {
        Self {
            header: format!("{version},{buildhash},{platform}"),
            long: format!("{name},{version} ({buildhash}),{platform}"),
        }
    }

    /// One string in both places, for simulators and tests talking to Mata's own server.
    pub fn opaque(version: &str) -> Self {
        Self {
            header: version.to_string(),
            long: version.to_string(),
        }
    }

    pub fn header(&self) -> &str {
        &self.header
    }

    pub fn long(&self) -> &str {
        &self.long
    }
}

impl From<&str> for ClientVersion {
    fn from(version: &str) -> Self {
        Self::opaque(version)
    }
}

impl From<&ClientVersion> for ClientVersion {
    fn from(version: &ClientVersion) -> Self {
        version.clone()
    }
}

pub struct SyncClient {
    host_key: String,
    client_version: ClientVersion,
}

fn has_pending_changes(col: &Collection) -> ClientResult<bool> {
    let conn = col.anki_connection();
    for table in [
        "notes",
        "cards",
        "revlog",
        "decks",
        "deck_config",
        "notetypes",
        "templates",
        "config",
        "tags",
        "graves",
    ] {
        let pending: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE usn = -1"),
                [],
                |r| r.get(0),
            )
            .map_err(MataError::from)?;
        if pending > 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Media sync progress in changes: server changes applied plus local files uploaded.
/// `total` is the server's announced backlog plus pending uploads, so it is exact unless
/// the server gains changes mid-sync (then `total` grows, never below `done`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MediaProgress {
    pub done: u64,
    pub total: u64,
}

impl MediaProgress {
    pub(crate) fn advance(&mut self, by: u64) {
        self.done += by;
        self.total = self.total.max(self.done);
    }
}

/// HTTP 308 Permanent Redirect (RFC 9110 §15.4.9): the only redirect the protocol uses.
const PERMANENT_REDIRECT: u16 = 308;

/// Sessions one sync opens when sanityCheck2 fails. A repeated `/sync/chunk` (a proxy or
/// transport retrying it) makes the client skip a chunk unnoticed; when that chunk held
/// rows new to the client the counts differ. Nothing was committed and the client's usn
/// has not moved, so a second session downloads those rows again. A second failure is a
/// real divergence, or another repeat, and goes to the caller.
const SANITY_SESSIONS_MAX: u32 = 2;

/// Upstream sends deletions in batches of at most 250 ids (`CHUNK_SIZE`).
const GRAVES_PER_CHUNK_MAX: usize = 250;

fn take_grave_chunk(graves: &mut Graves) -> Option<Graves> {
    let mut budget = GRAVES_PER_CHUNK_MAX;
    let mut out = Graves::default();
    for (from, to) in [
        (&mut graves.cards, &mut out.cards),
        (&mut graves.notes, &mut out.notes),
        (&mut graves.decks, &mut out.decks),
    ] {
        let take = budget.min(from.len());
        to.extend(from.drain(..take));
        budget -= take;
    }
    (budget < GRAVES_PER_CHUNK_MAX).then_some(out)
}

fn creation_stamp(col: &Collection) -> ClientResult<i64> {
    Ok(col
        .anki_connection()
        .query_row("SELECT crt FROM col WHERE id = 1", [], |r| r.get(0))
        .map_err(MataError::from)?)
}

/// Selects only rows still pending locally (`usn = -1`): every core extractor
/// matches `usn = -1 OR usn > min_usn`, and no row exceeds `i64::MAX`.
const PENDING_ONLY: i64 = i64::MAX;

impl SyncClient {
    pub fn from_host_key(host_key: &str, client_version: impl Into<ClientVersion>) -> Self {
        Self {
            host_key: host_key.to_string(),
            client_version: client_version.into(),
        }
    }

    pub fn host_key(&self) -> &str {
        &self.host_key
    }

    pub fn login(
        transport: &mut dyn SyncTransport,
        username: &str,
        password: &str,
        client_version: impl Into<ClientVersion>,
    ) -> ClientResult<Self> {
        let client_version = client_version.into();
        let anonymous = Self::from_host_key("", &client_version);
        let resp: HostKeyResponse = anonymous.call_json(
            transport,
            SyncEndpoint::HostKey,
            "",
            &HostKeyRequest {
                username: username.to_string(),
                password: password.to_string(),
            },
        )?;
        Ok(Self::from_host_key(&resp.key, client_version))
    }

    fn call(
        &self,
        transport: &mut dyn SyncTransport,
        endpoint: SyncEndpoint,
        session_key: &str,
        payload: &[u8],
    ) -> ClientResult<Vec<u8>> {
        let response = transport.send(SyncRequest {
            endpoint,
            header: Some(SyncHeader::new(
                &self.host_key,
                self.client_version.header(),
                session_key,
            )),
            body: encode_body(payload)?,
        })?;
        if response.status == PERMANENT_REDIRECT {
            return Err(match response.location {
                Some(location) => ClientError::Redirected { location },
                None => ClientError::Http {
                    status: response.status,
                    message: "redirect without a Location header".to_string(),
                },
            });
        }
        if response.status != 200 {
            return Err(ClientError::Http {
                status: response.status,
                message: String::from_utf8_lossy(&response.body).into_owned(),
            });
        }
        let limit = match endpoint {
            SyncEndpoint::Download | SyncEndpoint::MediaDownloadFiles => SYNC_DB_BYTES_MAX,
            _ => SYNC_CHUNK_BYTES_MAX,
        };
        Ok(response.payload(limit)?)
    }

    pub(crate) fn call_json<T: DeserializeOwned>(
        &self,
        transport: &mut dyn SyncTransport,
        endpoint: SyncEndpoint,
        session_key: &str,
        payload: &impl Serialize,
    ) -> ClientResult<T> {
        let body = serde_json::to_vec(payload).map_err(MataError::from)?;
        let raw = self.call(transport, endpoint, session_key, &body)?;
        Ok(serde_json::from_slice(&raw).map_err(MataError::from)?)
    }

    /// Fetches the server's `meta`, following one 308 redirect to the account's sync host
    /// the way upstream's `meta_with_redirect` does: the transport moves to the new base
    /// for the rest of the sync (and reports it so the app can persist it).
    pub fn meta(&self, transport: &mut dyn SyncTransport) -> ClientResult<SyncMeta> {
        let version = u8::try_from(ANKI_SYNC_PROTOCOL_VERSION)
            .map_err(|_| SyncError::Internal("sync version exceeds u8".to_string()))?;
        let request = MetaRequest {
            sync_version: version,
            client_version: self.client_version.long().to_string(),
        };
        match self.call_json(transport, SyncEndpoint::Meta, "", &request) {
            Err(ClientError::Redirected { location }) => {
                transport.redirect(&location)?;
                self.call_json(transport, SyncEndpoint::Meta, "", &request)
            }
            other => other,
        }
    }

    /// Incremental sync, following upstream's client: compare `meta`, then
    /// start → deletions → unchunked changes → chunks both ways → sanity check
    /// → finish. Returns [`ClientError::FullSyncRequired`] when the schemas
    /// diverged; the caller then picks upload or download. On any failure the
    /// collection is restored to its state before the sync, as upstream rolls
    /// back its transaction.
    pub fn sync(
        &self,
        transport: &mut dyn SyncTransport,
        col: &mut Collection,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> ClientResult<SyncOutcome> {
        let mut attempt = 1;
        loop {
            match self.sync_once(transport, col, clock, rng) {
                Err(ClientError::SanityCheckFailed(_)) if attempt < SANITY_SESSIONS_MAX => {
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    /// One incremental session from `meta` on; [`Self::sync`] repeats it after a failed
    /// sanity check, re-reading `meta` because another client may have synced meanwhile.
    fn sync_once(
        &self,
        transport: &mut dyn SyncTransport,
        col: &mut Collection,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> ClientResult<SyncOutcome> {
        let local = read_markers(col)?;
        let remote = self.meta(transport)?;
        if remote.current_time_secs.abs_diff(clock.now_epoch_secs())
            > CLOCK_SKEW_SECS_MAX.unsigned_abs()
        {
            return Err(ClientError::Refused(format!(
                "local clock differs from the server's by more than {CLOCK_SKEW_SECS_MAX}s"
            )));
        }
        if !remote.should_continue {
            return Err(ClientError::Refused(remote.server_message));
        }
        // A server whose usn went backwards (e.g. restored from a backup) would
        // reuse usns this client already treats as synced and silently skip
        // rows; only a full sync is safe.
        if remote.schema_ms != local.schema_ms || remote.usn < local.usn {
            return Err(ClientError::FullSyncRequired {
                server_empty: remote.empty,
                local_empty: !local.has_cards,
            });
        }
        if remote.modified_ms == local.modified_ms && !has_pending_changes(col)? {
            return Ok(SyncOutcome::NoChanges);
        }

        let snapshot = CollectionSnapshot::take(col)?;
        let skey = format!("{:016x}{:016x}", rng.next_u64(), rng.next_u64());
        match self.sync_session(transport, col, clock, &skey, &local, &remote) {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                // Neither side committed anything: the server drops the session
                // on a failed sanity check or abort, and we restore our copy.
                // Upstream's client also forces the next sync to be a full one
                // after a sanity failure; Mata leaves that to the caller, because
                // a retry is safe and a full sync discards one side's changes.
                snapshot.restore(col)?;
                let _ = self.call(transport, SyncEndpoint::Abort, &skey, b"{}");
                Err(err)
            }
        }
    }

    fn sync_session(
        &self,
        transport: &mut dyn SyncTransport,
        col: &mut Collection,
        clock: &dyn Clock,
        skey: &str,
        local: &CollectionMarkers,
        remote: &SyncMeta,
    ) -> ClientResult<SyncOutcome> {
        let server_usn = remote.usn;
        let local_is_newer = local.modified_ms > remote.modified_ms;

        let remote_graves: Graves = self.call_json(
            transport,
            SyncEndpoint::Start,
            skey,
            &StartRequest {
                client_usn: i32::try_from(local.usn).map_err(|_| {
                    SyncError::Internal(format!("local usn {} out of i32", local.usn))
                })?,
                local_is_newer,
                deprecated_client_graves: None,
            },
        )?;
        let mut local_graves: Graves = extract_graves_since_usn(col, PENDING_ONLY)?.into();
        while let Some(chunk) = take_grave_chunk(&mut local_graves) {
            let _: serde_json::Value = self.call_json(
                transport,
                SyncEndpoint::ApplyGraves,
                skey,
                &ApplyGravesRequest { chunk },
            )?;
        }
        apply_graves(col, &remote_graves.into())?;

        let local_changes = extract_changes_since_usn(col, PENDING_ONLY)?;
        let (config, creation) = if local_is_newer {
            let all = extract_changes_since_usn(col, -1)?;
            (Some(config_map(&all.config)?), Some(creation_stamp(col)?))
        } else {
            (None, None)
        };
        let outgoing = changes_to_wire(&local_changes, Some(server_usn), config, creation)?;
        let incoming: UnchunkedChanges = self.call_json(
            transport,
            SyncEndpoint::ApplyChanges,
            skey,
            &ApplyChangesRequest { changes: outgoing },
        )?;
        if local_is_newer {
            clear_config_usns(col)?;
        }
        let mut incoming_rows = changes_from_wire(&incoming, server_usn, clock.now_epoch_secs())?;
        let incoming_config = std::mem::take(&mut incoming_rows.config);
        apply_changes_from_peer(col, &incoming_rows, LocalPending::Unsynced)?;
        if incoming.config.is_some() {
            replace_all_config(col, &incoming_config)?;
        }
        if let Some(crt) = incoming.creation_stamp {
            set_creation_stamp(col, crt)?;
        }

        loop {
            let chunk: Chunk =
                self.call_json(transport, SyncEndpoint::Chunk, skey, &serde_json::json!({}))?;
            let done = chunk.done;
            let mut rows = chunk_to_rows(chunk);
            normalize_peer_chunk(col, &mut rows)?;
            // Rows pending locally (usn -1) are merged with the server's three-way.
            apply_chunk_merging_pending(col, &rows)?;
            if done {
                break;
            }
        }

        let envelope = serde_json::to_vec(&ApplyChunkRequest {
            chunk: Chunk {
                done: true,
                ..Chunk::default()
            },
        })
        .map_err(MataError::from)?
        .len();
        let mut cursor = ChunkCursor::default();
        loop {
            let before = cursor.clone();
            let mut rows = extract_chunk(
                col,
                PENDING_ONLY,
                &mut cursor,
                SYNC_CHUNK_BYTES_MAX - envelope,
            )?;
            limit_chunk_rows(&mut rows, &before, &mut cursor, CHUNK_ROWS_MAX);
            let done = rows.done;
            let _: serde_json::Value = self.call_json(
                transport,
                SyncEndpoint::ApplyChunk,
                skey,
                &ApplyChunkRequest {
                    chunk: rows_to_chunk(&rows, Some(server_usn))?,
                },
            )?;
            if done {
                break;
            }
        }

        // Everything pending has been sent: it now carries the server's usn,
        // which is also what makes the counts comparable.
        mark_synced(col, server_usn, local.modified_ms)?;
        let counts = WireSanityCounts::try_from(&compute_sanity_counts(col, clock)?)?;
        let sanity: SanityCheckResponse = self.call_json(
            transport,
            SyncEndpoint::SanityCheck2,
            skey,
            &SanityCheckRequest { client: counts },
        )?;
        if sanity.status != SanityCheckStatus::Ok {
            return Err(ClientError::SanityCheckFailed(Box::new(sanity)));
        }
        let finished_ms: i64 = self.call_json(
            transport,
            SyncEndpoint::Finish,
            skey,
            &serde_json::json!({}),
        )?;
        let next_usn = server_usn
            .checked_add(1)
            .ok_or_else(|| SyncError::Internal("server usn overflow".to_string()))?;
        mark_synced(col, next_usn, finished_ms)?;
        Ok(SyncOutcome::Normal { usn: next_usn })
    }

    /// Sends every study day this device holds to a Mata sync server and merges back what
    /// the server holds, which then includes ours. The whole set travels each time: it
    /// grows by one small record a day, and resending makes a lost reply harmless.
    pub fn sync_study_days(
        &self,
        transport: &mut dyn SyncTransport,
        col: &Collection,
    ) -> ClientResult<StudyDaysOutcome> {
        let ours = col.sidecar().study_days()?;
        let theirs: Option<StudyDays> =
            match self.call_json(transport, SyncEndpoint::StudyDays, "", &ours) {
                // Anki servers route only /sync and /msync, and Mata's never answers this
                // endpoint 404, so 404 means no Mata server is there.
                Err(ClientError::Http { status: 404, .. }) => {
                    return Ok(StudyDaysOutcome::Unsupported);
                }
                other => other?,
            };
        let changed = match theirs {
            Some(theirs) => col.sidecar().merge_study_days(&theirs)?,
            None => false,
        };
        Ok(StudyDaysOutcome::Exchanged { changed })
    }

    /// Hands replay checkpoints (`mata_core::replay_check`) to a Mata server, in requests
    /// that each fit a sync chunk. The server keeps them by answer, so resending after a
    /// lost reply stores nothing twice.
    pub fn send_replay_checkpoints(
        &self,
        transport: &mut dyn SyncTransport,
        checkpoints: &[ReplayCheckpoint],
    ) -> ClientResult<ReplayCheckpointsOutcome> {
        let mut pages: Vec<Vec<u8>> = Vec::new();
        let mut page: Vec<u8> = Vec::new();
        for checkpoint in checkpoints {
            let item = serde_json::to_vec(checkpoint).map_err(MataError::from)?;
            // `[`, the items, their commas and `]`.
            if item.len() + 2 > SYNC_CHUNK_BYTES_MAX {
                return Err(SyncError::PayloadTooLarge {
                    limit: SYNC_CHUNK_BYTES_MAX,
                }
                .into());
            }
            if !page.is_empty() && page.len() + 1 + item.len() + 1 > SYNC_CHUNK_BYTES_MAX {
                page.push(b']');
                pages.push(std::mem::take(&mut page));
            }
            page.push(if page.is_empty() { b'[' } else { b',' });
            page.extend_from_slice(&item);
        }
        if !page.is_empty() {
            page.push(b']');
            pages.push(page);
        }
        for body in pages {
            match self.call_json_raw::<ReplayCheckpointsStored>(
                transport,
                SyncEndpoint::ReplayCheckpoints,
                &body,
            ) {
                // As for study days: Mata's server never answers this endpoint 404.
                Err(ClientError::Http { status: 404, .. }) => {
                    return Ok(ReplayCheckpointsOutcome::Unsupported);
                }
                other => {
                    other?;
                }
            }
        }
        Ok(ReplayCheckpointsOutcome::Stored)
    }

    /// Runs the Mata layer exchange (`mata_core::format::exchange`) with a Mata server
    /// until neither side has rows left for the other. `server` names the server for
    /// this device's record of what it already received (its endpoint URL).
    ///
    /// Run it before [`Self::sync`], so schema changes made on either side are replayed
    /// and the Anki sync is an ordinary one, and after it, with
    /// [`Self::sync_layer_after_sync`], so history recorded while merging reaches the
    /// server.
    pub fn sync_layer(
        &self,
        transport: &mut dyn SyncTransport,
        col: &Collection,
        server: &str,
        clock: &dyn Clock,
    ) -> ClientResult<LayerOutcome> {
        self.exchange_layer(transport, col, server, clock, Outbox::none())
    }

    /// [`Self::sync_layer`] right after a successful [`Self::sync`], checking that both
    /// sides' Anki rows agree and repairing those that do not: Anki Sync v11 cannot tell
    /// a repeated `/sync/chunk` from the next one, so a transport that duplicates one
    /// makes the client skip rows without either side noticing. When the outcome's
    /// `rows_repaired` is nonzero, sync once more to carry them.
    pub fn sync_layer_after_sync(
        &self,
        transport: &mut dyn SyncTransport,
        col: &Collection,
        server: &str,
        clock: &dyn Clock,
    ) -> ClientResult<LayerOutcome> {
        let outbox = Outbox::check(col.anki_connection())?;
        self.exchange_layer(transport, col, server, clock, outbox)
    }

    fn exchange_layer(
        &self,
        transport: &mut dyn SyncTransport,
        col: &Collection,
        server: &str,
        clock: &dyn Clock,
        mut outbox: Outbox,
    ) -> ClientResult<LayerOutcome> {
        let mut total = LayerOutcome::Exchanged {
            ops_replayed: 0,
            rows_changed: 0,
            rows_repaired: 0,
            schema_in_sync: false,
        };
        loop {
            let conn = col.anki_connection();
            let (req, unsent) = exchange::request(conn, server, SYNC_CHUNK_BYTES_MAX, &mut outbox)?;
            let resp: LayerResponse = match self.call_json(transport, SyncEndpoint::Layer, "", &req)
            {
                // As for study days: only a non-Mata server answers this 404.
                Err(ClientError::Http { status: 404, .. }) => return Ok(LayerOutcome::Unsupported),
                other => other?,
            };
            let applied = exchange::apply(
                conn,
                server,
                &req,
                unsent,
                &resp,
                clock.now_epoch_ms(),
                &mut outbox,
            )?;
            if let LayerOutcome::Exchanged {
                ops_replayed,
                rows_changed,
                rows_repaired,
                schema_in_sync,
            } = &mut total
            {
                *ops_replayed += applied.ops_replayed;
                *rows_changed += applied.rows_changed;
                *rows_repaired += applied.rows_repaired;
                *schema_in_sync = applied.schema_in_sync;
            }
            if !applied.more {
                return Ok(total);
            }
        }
    }

    /// Replaces the server collection with ours.
    pub fn full_upload(
        &self,
        transport: &mut dyn SyncTransport,
        col: &mut Collection,
        clock: &dyn Clock,
    ) -> ClientResult<()> {
        prepare_full_upload(col, clock.now_epoch_ms())?;
        let bytes = export_sqlite_bytes(col)?;
        let reply = self.call(transport, SyncEndpoint::Upload, "", &bytes)?;
        if reply != b"OK" {
            return Err(ClientError::Http {
                status: 200,
                message: String::from_utf8_lossy(&reply).into_owned(),
            });
        }
        // The server's collection is ours now, schema changes included.
        exchange::forget_pending_ops(col.anki_connection())?;
        Ok(())
    }

    /// Replaces our collection with the server's.
    pub fn full_download(
        &self,
        transport: &mut dyn SyncTransport,
        col: &mut Collection,
    ) -> ClientResult<()> {
        let bytes = self.call(transport, SyncEndpoint::Download, "", b"{}")?;
        replace_from_sqlite_bytes(col, &bytes)?;
        // Schema changes made here were discarded with the rest of our collection.
        exchange::forget_pending_ops(col.anki_connection())?;
        Ok(())
    }

    /// Two-way media sync: pull server changes (server wins conflicts, as
    /// upstream), push local additions/deletions, then verify file counts.
    pub fn sync_media(
        &self,
        transport: &mut dyn SyncTransport,
        media: &mut dyn MediaStore,
        state: &mut ClientMediaState,
    ) -> ClientResult<()> {
        self.sync_media_with_progress(transport, media, state, &mut |_| {})
    }

    /// [`Self::sync_media`], reporting progress after each server change applied and
    /// each upload batch sent.
    ///
    /// When the server's file count disagrees with ours, `state` is forgotten and the
    /// pass reruns from scratch, as upstream's `force_resync`: every server change is
    /// re-fetched and every local file rehashed, so whatever drifted is repaired. Only a
    /// mismatch after that rerun is an error (with `state` left forgotten).
    pub fn sync_media_with_progress(
        &self,
        transport: &mut dyn SyncTransport,
        media: &mut dyn MediaStore,
        state: &mut ClientMediaState,
        progress: &mut dyn FnMut(MediaProgress),
    ) -> ClientResult<()> {
        self.sync_media_logged(transport, media, state, progress, &mut Vec::new())
    }

    /// [`Self::sync_media_with_progress`], appending every change it makes to the local
    /// folder to `applied` for the media index (`Collection::apply_media_sync`). Changes
    /// are appended as they land, so a failed sync still reports what it did.
    pub fn sync_media_logged(
        &self,
        transport: &mut dyn SyncTransport,
        media: &mut dyn MediaStore,
        state: &mut ClientMediaState,
        progress: &mut dyn FnMut(MediaProgress),
        applied: &mut Vec<MediaApplied>,
    ) -> ClientResult<()> {
        match self.media_pass(transport, media, state, progress, applied) {
            Err(ClientError::MediaSanityFailed) => {
                // Forget what is known of the server, not the local hashes, which still
                // describe the folder.
                let forget = |state: &mut ClientMediaState| {
                    let scanned = std::mem::take(&mut state.scanned);
                    *state = ClientMediaState {
                        scanned,
                        ..ClientMediaState::default()
                    };
                };
                forget(state);
                let rerun = self.media_pass(transport, media, state, progress, applied);
                if matches!(rerun, Err(ClientError::MediaSanityFailed)) {
                    forget(state);
                }
                rerun
            }
            other => other,
        }
    }

    /// One-way media sync for backups: makes the server hold every local file as it is
    /// now, reading the local folder only. Nothing is downloaded and nothing is deleted
    /// on the server, so files removed locally (or by a bug that empties the folder)
    /// stay in the backup.
    ///
    /// A file written while it is being read is uploaded as read, with the hash of the
    /// bytes sent; its stamp then no longer matches, so the next mirror sends it again.
    ///
    /// When the server's file count disagrees with `state.remote`, the view of the
    /// server is rebuilt from its full change list and the pass reruns once.
    pub fn mirror_media(
        &self,
        transport: &mut dyn SyncTransport,
        media: &dyn MediaStore,
        state: &mut MirrorMediaState,
        progress: &mut dyn FnMut(MediaProgress),
    ) -> ClientResult<()> {
        match self.mirror_pass(transport, media, state, progress) {
            Err(ClientError::MediaSanityFailed) => {
                state.forget_remote();
                let rerun = self.mirror_pass(transport, media, state, progress);
                if matches!(rerun, Err(ClientError::MediaSanityFailed)) {
                    state.forget_remote();
                }
                rerun
            }
            other => other,
        }
    }

    fn mirror_pass(
        &self,
        transport: &mut dyn SyncTransport,
        media: &dyn MediaStore,
        state: &mut MirrorMediaState,
        progress: &mut dyn FnMut(MediaProgress),
    ) -> ClientResult<()> {
        let begin: MediaBeginResponse = self.call_json(
            transport,
            SyncEndpoint::MediaBegin,
            "",
            &serde_json::json!({ "v": self.client_version.long() }),
        )?;
        let server_usn = begin.data.usn;
        while state.last_usn < server_usn {
            let resp: MediaChangesResponse = self.call_json(
                transport,
                SyncEndpoint::MediaChanges,
                "",
                &serde_json::json!({ "lastUsn": state.last_usn }),
            )?;
            if resp.data.is_empty() {
                break;
            }
            let mut batch_usn = state.last_usn;
            for change in &resp.data {
                if change.sha1().is_empty() {
                    state.remote.remove(change.fname());
                } else {
                    state
                        .remote
                        .insert(change.fname().to_string(), change.sha1().to_string());
                }
                batch_usn = batch_usn.max(change.usn());
            }
            state.last_usn = batch_usn;
        }

        let mut uploads = Vec::new();
        let listing = media.list_media_stamped()?;
        let present: BTreeSet<&str> = listing.iter().map(|(fname, _)| fname.as_str()).collect();
        for (fname, stamp) in &listing {
            let sha1 = local_sha1(media, &mut state.scanned, fname, Some(*stamp))?;
            if sha1.is_none() || sha1.as_ref() == state.remote.get(fname) {
                continue;
            }
            // Upstream servers refuse empty files (and its clients never send them); one
            // would fail every mirror without backing anything up.
            if let Some(data) = media.get_media(fname)?
                && !data.is_empty()
            {
                uploads.push(UploadedChange::AddOrReplace {
                    fname: fname.clone(),
                    data,
                });
            }
        }
        state
            .scanned
            .retain(|fname, _| present.contains(fname.as_str()));
        let mut tally = MediaProgress {
            done: 0,
            total: u64::try_from(uploads.len()).unwrap_or(0),
        };
        progress(tally);
        let mut pending = uploads.as_slice();
        while !pending.is_empty() {
            let batch = &pending[..upload_batch_len(pending)];
            let zip = zip_files_for_upload(batch)?;
            let reply: MediaResult<MediaUploadData> =
                self.call_json_raw(transport, SyncEndpoint::MediaUploadChanges, &zip)?;
            let processed = usize::try_from(reply.data.0)
                .ok()
                .filter(|&n| n > 0 && n <= batch.len())
                .ok_or_else(|| {
                    ClientError::MediaReply(format!(
                        "server processed {} of {} uploaded changes",
                        reply.data.0,
                        batch.len()
                    ))
                })?;
            for change in &batch[..processed] {
                if let UploadedChange::AddOrReplace { fname, data } = change {
                    state.remote.insert(fname.clone(), sha1_hex(data));
                }
            }
            pending = &pending[processed..];
            tally.advance(u64::try_from(processed).unwrap_or(0));
            progress(tally);
        }

        // The server counts what it holds, which is what `remote` claims it holds.
        let sanity: MediaSanityResponse = self.call_json(
            transport,
            SyncEndpoint::MediaSanity,
            "",
            &serde_json::json!({ "local": state.remote.len() }),
        )?;
        if sanity.data != MEDIA_SANITY_OK {
            return Err(ClientError::MediaSanityFailed);
        }
        Ok(())
    }

    fn media_pass(
        &self,
        transport: &mut dyn SyncTransport,
        media: &mut dyn MediaStore,
        state: &mut ClientMediaState,
        progress: &mut dyn FnMut(MediaProgress),
        applied: &mut Vec<MediaApplied>,
    ) -> ClientResult<()> {
        let begin: MediaBeginResponse = self.call_json(
            transport,
            SyncEndpoint::MediaBegin,
            "",
            &serde_json::json!({ "v": self.client_version.long() }),
        )?;

        let mut server_usn = begin.data.usn;
        // The server's media usn advances by one per change, so the gap to it counts the
        // changes still to apply; uploads are added once the folder has been scanned.
        let mut tally = MediaProgress {
            done: 0,
            total: u64::try_from(server_usn.saturating_sub(state.last_usn)).unwrap_or(0),
        };
        progress(tally);
        while state.last_usn < server_usn {
            let resp: MediaChangesResponse = self.call_json(
                transport,
                SyncEndpoint::MediaChanges,
                "",
                &serde_json::json!({ "lastUsn": state.last_usn }),
            )?;
            if resp.data.is_empty() {
                break;
            }
            let mut to_download = Vec::new();
            let mut batch_usn = state.last_usn;
            for change in &resp.data {
                let stamp = media.media_stamp(change.fname())?;
                let local = local_sha1(media, &mut state.scanned, change.fname(), stamp)?;
                let known = state.synced.get(change.fname()).cloned();
                let locally_modified = local != known;
                if change.sha1().is_empty() {
                    if !locally_modified && local.is_some() {
                        media.delete_media(change.fname())?;
                        state.scanned.remove(change.fname());
                        applied.push(MediaApplied::Removed {
                            name: change.fname().to_string(),
                        });
                    }
                    if !locally_modified {
                        state.synced.remove(change.fname());
                    }
                } else if local.as_deref() == Some(change.sha1()) {
                    state
                        .synced
                        .insert(change.fname().to_string(), change.sha1().to_string());
                } else if known.as_deref() == Some(change.sha1()) {
                    // The server holds what this device last synced (often its own upload
                    // echoing back): only the local side moved, and the upload below
                    // carries it. Downloading would silently revert a same-name edit.
                } else if copy_local_duplicate(
                    media,
                    state,
                    change.fname(),
                    change.sha1(),
                    applied,
                )? {
                    state
                        .synced
                        .insert(change.fname().to_string(), change.sha1().to_string());
                } else {
                    to_download.push(change.fname().to_string());
                }
                batch_usn = batch_usn.max(change.usn());
                server_usn = server_usn.max(change.usn());
            }
            // Changes needing no download are done once seen; downloads count as they land.
            tally.advance(u64::try_from(resp.data.len() - to_download.len()).unwrap_or(0));
            progress(tally);
            let mut pending = to_download.as_slice();
            while !pending.is_empty() {
                let request = &pending[..pending.len().min(MEDIA_FILES_PER_ZIP_MAX)];
                let zip = self.call(
                    transport,
                    SyncEndpoint::MediaDownloadFiles,
                    "",
                    &serde_json::to_vec(&MediaDownloadRequest {
                        files: request.to_vec(),
                    })
                    .map_err(MataError::from)?,
                )?;
                let files = unzip_downloaded_files(&zip)?;
                // The server stops at its zip byte target, answering with the leading
                // files only; the rest are asked for again.
                let answered = &request[..files.len().min(request.len())];
                let expected: BTreeSet<&str> = answered.iter().map(String::as_str).collect();
                let got: BTreeSet<&str> = files.iter().map(|(fname, _)| fname.as_str()).collect();
                if files.is_empty() || files.len() > request.len() || got != expected {
                    return Err(ClientError::MediaReply(format!(
                        "asked for {} files, got {} that are not the leading ones",
                        request.len(),
                        files.len()
                    )));
                }
                for (fname, data) in files {
                    media.put_media(&fname, &data)?;
                    let sha1 = sha1_hex(&data);
                    let stamp = record_written(media, state, &fname, &sha1, &data, applied)?;
                    if stamp.is_none() {
                        state.scanned.remove(&fname);
                    }
                    state.synced.insert(fname, sha1);
                }
                tally.advance(u64::try_from(answered.len()).unwrap_or(0));
                progress(tally);
                pending = &pending[answered.len()..];
            }
            // Only now is every change up to `batch_usn` reflected locally; an
            // interrupted download must be fetched again next time.
            state.last_usn = batch_usn;
        }

        let mut uploads = Vec::new();
        let listing = media.list_media_stamped()?;
        let present: BTreeSet<&str> = listing.iter().map(|(fname, _)| fname.as_str()).collect();
        for (fname, stamp) in &listing {
            let sha1 = local_sha1(media, &mut state.scanned, fname, Some(*stamp))?;
            if sha1.is_none() || sha1.as_ref() == state.synced.get(fname) {
                continue;
            }
            if let Some(data) = media.get_media(fname)? {
                uploads.push(UploadedChange::AddOrReplace {
                    fname: fname.clone(),
                    data,
                });
            }
        }
        state
            .scanned
            .retain(|fname, _| present.contains(fname.as_str()));
        for fname in state.synced.keys() {
            if !present.contains(fname.as_str()) {
                uploads.push(UploadedChange::Delete {
                    fname: fname.clone(),
                });
            }
        }
        tally.total = tally.done + u64::try_from(uploads.len()).unwrap_or(0);
        progress(tally);
        let mut pending = uploads.as_slice();
        while !pending.is_empty() {
            let batch = &pending[..upload_batch_len(pending)];
            let zip = zip_files_for_upload(batch)?;
            let reply: MediaResult<MediaUploadData> =
                self.call_json_raw(transport, SyncEndpoint::MediaUploadChanges, &zip)?;
            // Only the first `processed` changes reached the server; the rest are resent.
            let processed = usize::try_from(reply.data.0)
                .ok()
                .filter(|&n| n > 0 && n <= batch.len())
                .ok_or_else(|| {
                    ClientError::MediaReply(format!(
                        "server processed {} of {} uploaded changes",
                        reply.data.0,
                        batch.len()
                    ))
                })?;
            let batch = &batch[..processed];
            pending = &pending[processed..];
            for change in batch {
                match change {
                    UploadedChange::AddOrReplace { fname, data } => {
                        state.synced.insert(fname.clone(), sha1_hex(data));
                    }
                    UploadedChange::Delete { fname } => {
                        state.synced.remove(fname);
                    }
                }
            }
            tally.advance(u64::try_from(batch.len()).unwrap_or(0));
            progress(tally);
        }

        let local_count = media.list_media()?.len();
        let sanity: MediaSanityResponse = self.call_json(
            transport,
            SyncEndpoint::MediaSanity,
            "",
            &serde_json::json!({ "local": local_count }),
        )?;
        if sanity.data != MEDIA_SANITY_OK {
            return Err(ClientError::MediaSanityFailed);
        }
        Ok(())
    }

    pub(crate) fn call_json_raw<T: DeserializeOwned>(
        &self,
        transport: &mut dyn SyncTransport,
        endpoint: SyncEndpoint,
        payload: &[u8],
    ) -> ClientResult<T> {
        let raw = self.call(transport, endpoint, "", payload)?;
        Ok(serde_json::from_slice(&raw).map_err(MataError::from)?)
    }
}

/// Records a file media sync just wrote with `data` hashing to `sha1`, returning its
/// stamp (`None` if it was deleted again before it could be read).
fn record_written(
    media: &dyn MediaStore,
    state: &mut ClientMediaState,
    fname: &str,
    sha1: &str,
    data: &[u8],
    applied: &mut Vec<MediaApplied>,
) -> ClientResult<Option<MediaStamp>> {
    let stamp = media.media_stamp(fname)?;
    if let Some(stamp) = stamp {
        state.scanned.insert(
            fname.to_string(),
            ScannedMedia {
                stamp,
                sha1: sha1.to_string(),
            },
        );
    }
    let digest = media_sha1_from_hex(sha1)
        .ok_or_else(|| ClientError::MediaReply(format!("{sha1:?} is not a SHA-1")))?;
    applied.push(MediaApplied::Written {
        name: fname.to_string(),
        sha1: digest,
        size_bytes: u64::try_from(data.len()).map_err(|_| {
            ClientError::MediaReply(format!("{fname:?} is larger than this platform addresses"))
        })?,
        stamp,
    });
    Ok(stamp)
}

/// Writes `fname` from a local file already holding content `sha1` instead of downloading
/// it again: the same image or sound added to many notes under different names is
/// common, and media sync would otherwise fetch every copy. False if no local file
/// still holds that content.
fn copy_local_duplicate(
    media: &mut dyn MediaStore,
    state: &mut ClientMediaState,
    fname: &str,
    sha1: &str,
    applied: &mut Vec<MediaApplied>,
) -> ClientResult<bool> {
    let sources: Vec<String> = state
        .scanned
        .iter()
        .filter(|(source, scanned)| scanned.sha1 == sha1 && source.as_str() != fname)
        .map(|(source, _)| source.clone())
        .collect();
    for source in sources {
        // The scan may be stale: only bytes that still hash to `sha1` are copied.
        let Some(data) = media.get_media(&source)? else {
            continue;
        };
        if sha1_hex(&data) != sha1 {
            continue;
        }
        media.put_media(fname, &data)?;
        if record_written(media, state, fname, sha1, &data, applied)?.is_none() {
            state.scanned.remove(fname);
        }
        return Ok(true);
    }
    Ok(false)
}

/// How many leading changes go in one upload zip: upstream's file cap, and its byte
/// target, which the change crossing it still joins. Always at least one.
pub(crate) fn upload_batch_len(changes: &[UploadedChange]) -> usize {
    let mut bytes = 0;
    let mut len = 0;
    for change in changes.iter().take(MEDIA_FILES_PER_ZIP_MAX) {
        if bytes > MEDIA_ZIP_TARGET_BYTES {
            break;
        }
        if let UploadedChange::AddOrReplace { data, .. } = change {
            bytes += data.len();
        }
        len += 1;
    }
    len
}

#[cfg(test)]
mod redirect_tests {
    use mata_core::{DeterministicClock, DeterministicRng};

    use super::*;
    use crate::memory::InMemorySyncServer;

    const ENTRY: &str = "https://sync.ankiweb.net/";
    const HOME: &str = "https://sync7.ankiweb.net/";

    /// AnkiWeb's behaviour: until the client talks to the account's sync host, `meta`
    /// answers 308 with that host as `Location`.
    struct AnkiWebLike<'a> {
        server: &'a mut InMemorySyncServer,
        base: String,
        location: Option<String>,
        can_redirect: bool,
        moves: Vec<String>,
    }

    impl<'a> AnkiWebLike<'a> {
        fn new(server: &'a mut InMemorySyncServer) -> Self {
            Self {
                server,
                base: ENTRY.to_string(),
                location: Some(HOME.to_string()),
                can_redirect: true,
                moves: Vec::new(),
            }
        }
    }

    impl SyncTransport for AnkiWebLike<'_> {
        fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
            if request.endpoint == SyncEndpoint::Meta && self.base != HOME {
                return Ok(SyncResponse {
                    status: PERMANENT_REDIRECT,
                    body: Vec::new(),
                    original_size: None,
                    location: self.location.clone(),
                });
            }
            self.server.send(request)
        }

        fn redirect(&mut self, endpoint: &str) -> Result<(), TransportError> {
            if !self.can_redirect {
                return Err(TransportError::Redirect(endpoint.to_string()));
            }
            self.moves.push(endpoint.to_string());
            self.base = endpoint.to_string();
            Ok(())
        }
    }

    fn setup() -> ClientResult<(
        InMemorySyncServer,
        Collection,
        DeterministicClock,
        SyncClient,
    )> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = InMemorySyncServer::new(clock.clone(), 3, 1);
        server.add_user("alice", "pw")?;
        let client = SyncClient::login(&mut server, "alice", "pw", "test")?;
        let col = Collection::open_in_memory(&clock)?;
        client.full_upload(
            &mut server,
            &mut Collection::open_in_memory(&clock)?,
            &clock,
        )?;
        Ok((server, col, clock, client))
    }

    #[test]
    fn meta_follows_one_permanent_redirect_and_sync_continues_there() -> ClientResult<()> {
        let (mut server, mut col, clock, client) = setup()?;
        client.full_download(&mut server, &mut col)?;
        let mut transport = AnkiWebLike::new(&mut server);
        let outcome = client.sync(
            &mut transport,
            &mut col,
            &clock,
            &mut DeterministicRng::from_seed(1),
        )?;
        assert_eq!(outcome, SyncOutcome::NoChanges);
        assert_eq!(transport.moves, vec![HOME.to_string()]);
        assert_eq!(transport.base, HOME);
        Ok(())
    }

    #[test]
    fn redirect_without_location_is_an_http_error() -> ClientResult<()> {
        let (mut server, _col, _clock, client) = setup()?;
        let mut transport = AnkiWebLike::new(&mut server);
        transport.location = None;
        let err = client.meta(&mut transport).err();
        assert!(
            matches!(err, Some(ClientError::Http { status: 308, .. })),
            "{err:?}"
        );
        assert!(transport.moves.is_empty());
        Ok(())
    }

    #[test]
    fn transport_that_cannot_move_reports_a_redirect_error() -> ClientResult<()> {
        let (mut server, _col, _clock, client) = setup()?;
        let mut transport = AnkiWebLike::new(&mut server);
        transport.can_redirect = false;
        let err = client.meta(&mut transport).err();
        assert!(
            matches!(
                err,
                Some(ClientError::Transport(TransportError::Redirect(_)))
            ),
            "{err:?}"
        );
        Ok(())
    }

    #[test]
    fn a_second_redirect_is_not_followed() -> ClientResult<()> {
        let (mut server, _col, _clock, client) = setup()?;
        let mut transport = AnkiWebLike::new(&mut server);
        // The "home" keeps redirecting to an unrelated host: follow once, then give up
        // rather than loop, as upstream does.
        transport.location = Some("https://elsewhere.example/".to_string());
        let err = client.meta(&mut transport).err();
        assert!(
            matches!(&err, Some(ClientError::Redirected { location }) if location == "https://elsewhere.example/"),
            "{err:?}"
        );
        assert_eq!(transport.moves.len(), 1);
        Ok(())
    }
}

#[cfg(test)]
mod client_version_tests {
    use mata_core::{DeterministicClock, InMemoryMediaStore};

    use super::*;
    use serde_json::Value;

    use crate::framing::decode_body;

    /// Test bodies are tiny JSON; the bound only guards the decoder.
    const TEST_BODY_BYTES_MAX: usize = 1 << 20;
    use crate::memory::InMemorySyncServer;

    #[test]
    fn upstream_formats_match_what_ankiweb_accepts_from_upstream_clients() {
        // Amgi (stock rslib 26.09.4+fsrs7, BUILDHASH unset) syncs with AnkiWeb sending
        // exactly these two strings.
        let amgi = ClientVersion::upstream("anki", "26.09.4+fsrs7", "dev", "ios");
        assert_eq!(amgi.header(), "26.09.4+fsrs7,dev,ios");
        assert_eq!(amgi.long(), "anki,26.09.4+fsrs7 (dev),ios");
    }

    /// Records which client-version string each request carried, where.
    struct Recording<'a> {
        server: &'a mut InMemorySyncServer,
        seen: Vec<(SyncEndpoint, String, Value)>,
    }

    impl SyncTransport for Recording<'_> {
        fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
            let header = request
                .header
                .as_ref()
                .map(|h| h.client_version.clone())
                .unwrap_or_default();
            let body = decode_body(&request.body, TEST_BODY_BYTES_MAX)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or(Value::Null);
            self.seen.push((request.endpoint, header, body));
            self.server.send(request)
        }
    }

    #[test]
    fn header_carries_the_short_form_and_meta_and_media_the_long_form() -> ClientResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = InMemorySyncServer::new(clock.clone(), 3, 1);
        server.add_user("alice", "pw")?;
        let version = ClientVersion::upstream("anki", "26.08.1", "mata-0.1.0", "ios");
        let mut rec = Recording {
            server: &mut server,
            seen: Vec::new(),
        };
        let client = SyncClient::login(&mut rec, "alice", "pw", &version)?;
        client.meta(&mut rec)?;
        client.sync_media(
            &mut rec,
            &mut InMemoryMediaStore::new(),
            &mut ClientMediaState::default(),
        )?;

        assert!(
            rec.seen
                .iter()
                .all(|(_, header, _)| header == "26.08.1,mata-0.1.0,ios")
        );
        let body_of = |endpoint| {
            rec.seen
                .iter()
                .find(|(e, _, _)| *e == endpoint)
                .map(|(_, _, b)| b.clone())
        };
        assert_eq!(
            body_of(SyncEndpoint::Meta)
                .and_then(|b| b["cv"].as_str().map(str::to_string))
                .as_deref(),
            Some("anki,26.08.1 (mata-0.1.0),ios")
        );
        assert_eq!(
            body_of(SyncEndpoint::MediaBegin)
                .and_then(|b| b["v"].as_str().map(str::to_string))
                .as_deref(),
            Some("anki,26.08.1 (mata-0.1.0),ios")
        );
        Ok(())
    }
}

#[cfg(test)]
mod media_progress_tests {
    use mata_core::{DeterministicClock, InMemoryMediaStore, MediaStore};

    use super::*;
    use crate::memory::InMemorySyncServer;

    /// 30 files: more than one 25-file zip batch each way.
    const FILES: usize = 30;

    fn record(
        client: &SyncClient,
        server: &mut InMemorySyncServer,
        media: &mut InMemoryMediaStore,
    ) -> ClientResult<Vec<MediaProgress>> {
        let mut seen = Vec::new();
        client.sync_media_with_progress(
            server,
            media,
            &mut ClientMediaState::default(),
            &mut |p| seen.push(p),
        )?;
        Ok(seen)
    }

    fn assert_steady(seen: &[MediaProgress], expected_total: u64) {
        assert!(
            seen.windows(2).all(|w| w[1].done >= w[0].done),
            "done never goes back: {seen:?}"
        );
        assert!(
            seen.iter().all(|p| p.done <= p.total),
            "done never exceeds total: {seen:?}"
        );
        let last = seen.last().copied().unwrap_or_default();
        assert_eq!(
            (last.done, last.total),
            (expected_total, expected_total),
            "{seen:?}"
        );
    }

    #[test]
    fn upload_and_download_report_counts_that_reach_the_total() -> ClientResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = InMemorySyncServer::new(clock.clone(), 3, 1);
        server.add_user("alice", "pw")?;
        let client = SyncClient::login(&mut server, "alice", "pw", "test")?;

        let mut a = InMemoryMediaStore::new();
        for i in 0..FILES {
            a.put_media(&format!("f{i}.mp3"), format!("audio {i}").as_bytes())?;
        }
        let up = record(&client, &mut server, &mut a)?;
        assert_steady(&up, FILES as u64);
        assert!(up.len() >= 3, "upload reported per batch: {up:?}");

        let mut b = InMemoryMediaStore::new();
        let down = record(&client, &mut server, &mut b)?;
        assert_steady(&down, FILES as u64);
        // The announced backlog is known before the first download lands.
        assert_eq!(
            down.first().map(|p| (p.done, p.total)),
            Some((0, FILES as u64))
        );
        assert_eq!(b.list_media()?.len(), FILES);
        Ok(())
    }
}

#[cfg(test)]
mod media_index_tests {
    use mata_core::{DeterministicClock, InMemoryMediaStore, MediaSha1, media_sha1};

    use super::*;
    use crate::memory::InMemorySyncServer;

    /// Counts the files each device asks the server to send.
    struct CountsDownloads<'a> {
        server: &'a mut InMemorySyncServer,
        requested: Vec<String>,
    }

    impl SyncTransport for CountsDownloads<'_> {
        fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
            if request.endpoint == SyncEndpoint::MediaDownloadFiles {
                let raw = crate::framing::decode_body(&request.body, usize::MAX)
                    .map_err(|e| TransportError::Disconnected(e.to_string()))?;
                let asked: MediaDownloadRequest = serde_json::from_slice(&raw)
                    .map_err(|e| TransportError::Disconnected(e.to_string()))?;
                self.requested.extend(asked.files);
            }
            self.server.send(request)
        }
    }

    fn setup() -> Result<(InMemorySyncServer, SyncClient, SyncClient), ClientError> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = InMemorySyncServer::new(clock, 9, 1);
        server.add_user("alice", "pw")?;
        let a = SyncClient::login(&mut server, "alice", "pw", "test-a")?;
        let b = SyncClient::login(&mut server, "alice", "pw", "test-b")?;
        Ok((server, a, b))
    }

    /// What one applied change says: the name, its new hash (none if removed), and
    /// whether the file was stamped.
    fn summary(applied: &[MediaApplied]) -> Vec<(&str, Option<MediaSha1>, bool)> {
        applied
            .iter()
            .map(|change| match change {
                MediaApplied::Written {
                    name, sha1, stamp, ..
                } => (name.as_str(), Some(*sha1), stamp.is_some()),
                MediaApplied::Removed { name } => (name.as_str(), None, false),
            })
            .collect()
    }

    #[test]
    fn identical_content_under_a_new_name_is_copied_not_downloaded() -> Result<(), ClientError> {
        let (mut server, ca, cb) = setup()?;
        let (mut ma, mut mb) = (InMemoryMediaStore::new(), InMemoryMediaStore::new());
        let (mut sa, mut sb) = (ClientMediaState::default(), ClientMediaState::default());
        ma.put_media("dog.png", b"woof")?;
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        cb.sync_media(&mut server, &mut mb, &mut sb)?;

        ma.put_media("dog copy.png", b"woof")?;
        ma.put_media("cat.png", b"meow")?;
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        let mut applied = Vec::new();
        let mut link = CountsDownloads {
            server: &mut server,
            requested: Vec::new(),
        };
        cb.sync_media_logged(&mut link, &mut mb, &mut sb, &mut |_| {}, &mut applied)?;
        assert_eq!(link.requested, ["cat.png"]);
        assert_eq!(mb.get_media("dog copy.png")?, Some(b"woof".to_vec()));
        assert_eq!(mb.list_media()?, ["cat.png", "dog copy.png", "dog.png"]);
        assert_eq!(
            summary(&applied),
            [
                ("dog copy.png", Some(media_sha1(b"woof")), true),
                ("cat.png", Some(media_sha1(b"meow")), true)
            ]
        );

        // A second sync finds nothing to do: the copy's hash was recorded.
        let mut link = CountsDownloads {
            server: &mut server,
            requested: Vec::new(),
        };
        let mut again = Vec::new();
        cb.sync_media_logged(&mut link, &mut mb, &mut sb, &mut |_| {}, &mut again)?;
        assert!(link.requested.is_empty() && again.is_empty(), "{again:?}");
        Ok(())
    }

    #[test]
    fn a_stale_copy_source_is_not_trusted() -> Result<(), ClientError> {
        let (mut server, ca, cb) = setup()?;
        let (mut ma, mut mb) = (InMemoryMediaStore::new(), InMemoryMediaStore::new());
        let (mut sa, mut sb) = (ClientMediaState::default(), ClientMediaState::default());
        ma.put_media("dog.png", b"woof")?;
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        cb.sync_media(&mut server, &mut mb, &mut sb)?;
        ma.put_media("dog copy.png", b"woof")?;
        ca.sync_media(&mut server, &mut ma, &mut sa)?;

        // Edited behind the scan's back: the recorded hash no longer describes it.
        mb.put_media("dog.png", b"WOOF")?;
        let stamp = mb
            .media_stamp("dog.png")?
            .ok_or(ClientError::MediaSanityFailed)?;
        sb.scanned.insert(
            "dog.png".into(),
            ScannedMedia {
                stamp,
                sha1: sha1_hex(b"woof"),
            },
        );
        let mut link = CountsDownloads {
            server: &mut server,
            requested: Vec::new(),
        };
        cb.sync_media_logged(&mut link, &mut mb, &mut sb, &mut |_| {}, &mut Vec::new())?;
        assert_eq!(link.requested, ["dog copy.png"]);
        assert_eq!(mb.get_media("dog copy.png")?, Some(b"woof".to_vec()));
        Ok(())
    }

    /// The media index finds a same-name edit; adopting its scan makes media sync upload it,
    /// and the other device's index records the download as matching the shared entry.
    #[test]
    fn a_same_name_edit_found_by_the_index_is_uploaded() -> Result<(), ClientError> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let (mut server, ca, cb) = setup()?;
        let (mut col_a, mut col_b) = (
            Collection::open_in_memory(&clock)?,
            Collection::open_in_memory(&clock)?,
        );
        let (mut ma, mut mb) = (InMemoryMediaStore::new(), InMemoryMediaStore::new());
        let (mut sa, mut sb) = (ClientMediaState::default(), ClientMediaState::default());
        col_a
            .store_media(&mut ma, "a.mp3", b"take 1", &clock)
            .map_err(|e| ClientError::MediaReply(e.to_string()))?;
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        let mut applied = Vec::new();
        cb.sync_media_logged(&mut server, &mut mb, &mut sb, &mut |_| {}, &mut applied)?;
        col_b.apply_media_sync(&applied, &clock)?;

        // Edited in place by another app.
        ma.put_media("a.mp3", b"take 2")?;
        let report = col_a.reconcile_media_index(&ma, &clock)?;
        assert_eq!(report.changed, ["a.mp3"]);
        sa.adopt_scan(&col_a.media_disk_state()?);
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        assert_eq!(
            ma.get_media("a.mp3")?,
            Some(b"take 2".to_vec()),
            "its own upload echoing back is no news"
        );

        let mut applied = Vec::new();
        cb.sync_media_logged(&mut server, &mut mb, &mut sb, &mut |_| {}, &mut applied)?;
        assert_eq!(mb.get_media("a.mp3")?, Some(b"take 2".to_vec()));
        col_b.apply_media_sync(&applied, &clock)?;
        assert_eq!(
            col_b.media_entry("a.mp3")?.map(|e| e.sha1),
            Some(media_sha1(b"take 2"))
        );
        let report = col_b.reconcile_media_index(&mb, &clock)?;
        assert!(report.is_empty() && report.stale.is_empty(), "{report:?}");
        Ok(())
    }

    /// Issue #69: Anki's client stops removing a batch of server deletions at the first
    /// file it already deleted itself, leaving the rest on disk. Every deletion in the
    /// batch must land, and the one this device made too must not be sent back.
    #[test]
    fn a_deletion_batch_past_a_file_already_gone_removes_every_file() -> Result<(), ClientError> {
        let (mut server, ca, cb) = setup()?;
        let (mut ma, mut mb) = (InMemoryMediaStore::new(), InMemoryMediaStore::new());
        let (mut sa, mut sb) = (ClientMediaState::default(), ClientMediaState::default());
        ma.put_media("fuzz_0.mp3", b"ID3 audio")?;
        ma.put_media("fuzz_1.png", b"PNG image")?;
        ma.put_media("kept.txt", b"kept")?;
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        cb.sync_media(&mut server, &mut mb, &mut sb)?;

        mb.delete_media("fuzz_0.mp3")?;
        ma.delete_media("fuzz_0.mp3")?;
        ma.delete_media("fuzz_1.png")?;
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        let mut applied = Vec::new();
        cb.sync_media_logged(&mut server, &mut mb, &mut sb, &mut |_| {}, &mut applied)?;
        assert_eq!(mb.list_media()?, ["kept.txt"]);
        assert_eq!(summary(&applied), [("fuzz_1.png", None, false)]);
        assert!(
            !sb.synced.contains_key("fuzz_0.mp3"),
            "its own deletion is settled"
        );
        assert!(!sb.synced.contains_key("fuzz_1.png"));

        // Nothing is left to send either way: both devices hold the server's folder.
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        cb.sync_media(&mut server, &mut mb, &mut sb)?;
        assert_eq!(ma.list_media()?, ["kept.txt"]);
        assert_eq!(mb.list_media()?, ["kept.txt"]);
        Ok(())
    }
}

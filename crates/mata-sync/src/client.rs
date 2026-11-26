//! Transport-agnostic Sync v11 client: login, incremental collection sync,
//! full upload/download, and media sync.

use std::collections::BTreeMap;

use mata_core::{
    ChunkCursor, Clock, Collection, CollectionChanges, MataError, MediaStore, Rng,
    SYNC_CHUNK_BYTES_MAX, SYNC_DB_BYTES_MAX, SyncChunkData, apply_changes, apply_chunk_from_peer,
    apply_graves, compute_sanity_counts, export_sqlite_bytes, extract_changes_since_usn,
    extract_chunk, extract_graves_since_usn, mark_synced, replace_from_sqlite_bytes,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::ANKI_SYNC_PROTOCOL_VERSION;
use crate::collection::{CollectionMarkers, read_markers};
use crate::error::SyncError;
use crate::framing::{SyncEndpoint, SyncHeader, SyncRequest, SyncResponse, encode_body};
use crate::media::{
    MEDIA_FILES_PER_ZIP_MAX, UploadedChange, sha1_hex, unzip_downloaded_files, zip_files_for_upload,
};
use crate::protocol::{
    ChunkResponse, FinishResponse, HostKeyRequest, HostKeyResponse, MediaBeginResponse,
    MediaChangesResponse, MediaDownloadRequest, MediaSanityResponse, MetaRequest, MetaResponse,
    SanityResponse, StartResponse,
};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TransportError {
    /// The request may or may not have reached the server.
    #[error("connection lost: {0}")]
    Disconnected(String),
}

/// Carries one framed request to a sync server and returns its response.
pub trait SyncTransport {
    fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError>;
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("server answered {status}: {message}")]
    Http { status: u16, message: String },
    #[error("server refused to sync: {0}")]
    Refused(String),
    #[error("schemas diverged; a full sync is required")]
    FullSyncRequired {
        server_empty: bool,
        local_empty: bool,
    },
    #[error("sanity check failed; a full sync is required")]
    SanityCheckFailed(Box<SanityResponse>),
    #[error("media sanity check failed")]
    MediaSanityFailed,
    #[error(transparent)]
    Protocol(#[from] SyncError),
    #[error(transparent)]
    Core(#[from] MataError),
}

pub type ClientResult<T> = Result<T, ClientError>;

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
}

pub struct SyncClient {
    host_key: String,
    client_version: String,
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

/// Selects only rows still pending locally (`usn = -1`): every core extractor
/// matches `usn = -1 OR usn > min_usn`, and no row exceeds `i64::MAX`.
const PENDING_ONLY: i64 = i64::MAX;

impl SyncClient {
    pub fn from_host_key(host_key: &str, client_version: &str) -> Self {
        Self {
            host_key: host_key.to_string(),
            client_version: client_version.to_string(),
        }
    }

    pub fn host_key(&self) -> &str {
        &self.host_key
    }

    pub fn login(
        transport: &mut dyn SyncTransport,
        username: &str,
        password: &str,
        client_version: &str,
    ) -> ClientResult<Self> {
        let anonymous = Self::from_host_key("", client_version);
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
                &self.client_version,
                session_key,
            )),
            body: encode_body(payload)?,
        })?;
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

    fn call_json<T: DeserializeOwned>(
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

    pub fn meta(
        &self,
        transport: &mut dyn SyncTransport,
        local: &CollectionMarkers,
        clock: &dyn Clock,
    ) -> ClientResult<MetaResponse> {
        self.call_json(
            transport,
            SyncEndpoint::Meta,
            "",
            &MetaRequest {
                version: Some(i64::from(ANKI_SYNC_PROTOCOL_VERSION)),
                client_version: Some(self.client_version.clone()),
                modified_ms: Some(local.modified_ms),
                schema_ms: Some(local.schema_ms),
                usn: Some(local.usn),
                current_time_secs: Some(clock.now_epoch_secs()),
            },
        )
    }

    /// Incremental sync. Returns [`ClientError::FullSyncRequired`] when the
    /// schemas diverged; the caller then picks upload or download.
    pub fn sync(
        &self,
        transport: &mut dyn SyncTransport,
        col: &mut Collection,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> ClientResult<SyncOutcome> {
        let local = read_markers(col)?;
        let remote = self.meta(transport, &local, clock)?;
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

        let skey = format!("{:016x}{:016x}", rng.next_u64(), rng.next_u64());
        let start: StartResponse = self.call_json(
            transport,
            SyncEndpoint::Start,
            &skey,
            &serde_json::json!({ "minUsn": local.usn }),
        )?;
        apply_graves(col, &start.graves)?;

        let local_graves = extract_graves_since_usn(col, PENDING_ONLY)?;
        if !local_graves.cards.is_empty()
            || !local_graves.notes.is_empty()
            || !local_graves.decks.is_empty()
        {
            let _: serde_json::Value =
                self.call_json(transport, SyncEndpoint::ApplyGraves, &skey, &local_graves)?;
        }

        let local_changes = extract_changes_since_usn(col, PENDING_ONLY)?;
        let remote_changes: CollectionChanges =
            self.call_json(transport, SyncEndpoint::ApplyChanges, &skey, &local_changes)?;
        apply_changes(col, &remote_changes)?;

        loop {
            let chunk: ChunkResponse = self.call_json(
                transport,
                SyncEndpoint::Chunk,
                &skey,
                &serde_json::json!({}),
            )?;
            // Rows still pending locally (usn -1) keep priority only if newer.
            apply_chunk_from_peer(col, &chunk.chunk, &[-1])?;
            if chunk.chunk.done {
                break;
            }
        }

        let envelope = serde_json::to_vec(&SyncChunkData::default())
            .map_err(MataError::from)?
            .len();
        let mut cursor = ChunkCursor::default();
        loop {
            let chunk = extract_chunk(
                col,
                PENDING_ONLY,
                &mut cursor,
                SYNC_CHUNK_BYTES_MAX - envelope,
            )?;
            let done = chunk.done;
            let _: serde_json::Value =
                self.call_json(transport, SyncEndpoint::ApplyChunk, &skey, &chunk)?;
            if done {
                break;
            }
        }

        let counts = compute_sanity_counts(col, clock)?;
        let sanity: SanityResponse =
            self.call_json(transport, SyncEndpoint::SanityCheck2, &skey, &counts)?;
        if !sanity.ok {
            return Err(ClientError::SanityCheckFailed(Box::new(sanity)));
        }

        let finish: FinishResponse = self.call_json(
            transport,
            SyncEndpoint::Finish,
            &skey,
            &serde_json::json!({}),
        )?;
        mark_synced(col, finish.usn, finish.modified_ms)?;
        Ok(SyncOutcome::Normal { usn: finish.usn })
    }

    /// Replaces the server collection with ours.
    pub fn full_upload(
        &self,
        transport: &mut dyn SyncTransport,
        col: &mut Collection,
    ) -> ClientResult<()> {
        let local = read_markers(col)?;
        // After the upload the server holds exactly these rows, so nothing is
        // pending any more.
        mark_synced(col, local.usn, local.modified_ms)?;
        let bytes = export_sqlite_bytes(col)?;
        let reply = self.call(transport, SyncEndpoint::Upload, "", &bytes)?;
        if reply != b"OK" {
            return Err(ClientError::Http {
                status: 200,
                message: String::from_utf8_lossy(&reply).into_owned(),
            });
        }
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
        let begin: MediaBeginResponse = self.call_json(
            transport,
            SyncEndpoint::MediaBegin,
            "",
            &serde_json::json!({ "v": self.client_version }),
        )?;

        let mut server_usn = begin.usn;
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
                let local = media.get_media(change.fname())?.map(|b| sha1_hex(&b));
                let known = state.synced.get(change.fname()).cloned();
                let locally_modified = local != known;
                if change.sha1().is_empty() {
                    if !locally_modified && local.is_some() {
                        media.delete_media(change.fname())?;
                    }
                    if !locally_modified {
                        state.synced.remove(change.fname());
                    }
                } else if local.as_deref() == Some(change.sha1()) {
                    state
                        .synced
                        .insert(change.fname().to_string(), change.sha1().to_string());
                } else {
                    to_download.push(change.fname().to_string());
                }
                batch_usn = batch_usn.max(change.usn());
                server_usn = server_usn.max(change.usn());
            }
            for batch in to_download.chunks(MEDIA_FILES_PER_ZIP_MAX) {
                let zip = self.call(
                    transport,
                    SyncEndpoint::MediaDownloadFiles,
                    "",
                    &serde_json::to_vec(&MediaDownloadRequest {
                        files: batch.to_vec(),
                    })
                    .map_err(MataError::from)?,
                )?;
                for (fname, data) in unzip_downloaded_files(&zip)? {
                    media.put_media(&fname, &data)?;
                    state.synced.insert(fname, sha1_hex(&data));
                }
            }
            // Only now is every change up to `batch_usn` reflected locally; an
            // interrupted download must be fetched again next time.
            state.last_usn = batch_usn;
        }

        let mut uploads = Vec::new();
        for fname in media.list_media()? {
            let Some(bytes) = media.get_media(&fname)? else {
                continue;
            };
            if state.synced.get(&fname) != Some(&sha1_hex(&bytes)) {
                uploads.push(UploadedChange::AddOrReplace { fname, data: bytes });
            }
        }
        for fname in state.synced.keys() {
            if media.get_media(fname)?.is_none() {
                uploads.push(UploadedChange::Delete {
                    fname: fname.clone(),
                });
            }
        }
        for batch in uploads.chunks(MEDIA_FILES_PER_ZIP_MAX) {
            let zip = zip_files_for_upload(batch)?;
            let _: serde_json::Value =
                self.call_json_raw(transport, SyncEndpoint::MediaUploadChanges, &zip)?;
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
        }

        let local_count = media.list_media()?.len();
        let sanity: MediaSanityResponse = self.call_json(
            transport,
            SyncEndpoint::MediaSanity,
            "",
            &serde_json::json!({ "local": local_count }),
        )?;
        if !sanity.ok {
            return Err(ClientError::MediaSanityFailed);
        }
        Ok(())
    }

    fn call_json_raw<T: DeserializeOwned>(
        &self,
        transport: &mut dyn SyncTransport,
        endpoint: SyncEndpoint,
        payload: &[u8],
    ) -> ClientResult<T> {
        let raw = self.call(transport, endpoint, "", payload)?;
        Ok(serde_json::from_slice(&raw).map_err(MataError::from)?)
    }
}

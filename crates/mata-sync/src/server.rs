//! Sans-IO request handler for one user's `/sync/*` and `/msync/*` traffic.
//!
//! The HTTP server (and the simulator's in-memory transport) authenticate the
//! host key, then hand the framed request to the user's [`UserSyncState`] on
//! the worker that owns that user's collection and media folder.

use mata_core::format::exchange::{self, LayerRequest};
use mata_core::{Clock, Collection, MediaStore, Rng, SYNC_CHUNK_BYTES_MAX, StudyDay, StudyDays, mark_modified};
use serde_json::Value;

use crate::collection::{CollectionSyncServer, UploadOutcome, change_counter};
use crate::error::{SyncError, SyncResult};
use crate::framing::{SyncEndpoint, SyncHeader, SyncResponse, decode_body};
use crate::media::{
    MEDIA_FILES_PER_ZIP_MAX, MEDIA_ZIP_TARGET_BYTES, MediaIndex, unzip_uploaded_changes, validate_sync_media_filename,
    zip_files_for_download,
};
use crate::protocol::{
    MEDIA_SANITY_FAILED, MEDIA_SANITY_OK, MediaBeginData, MediaBeginRequest, MediaBeginResponse,
    MediaChangesResponse, MediaDownloadRequest, MediaResult, MediaSanityResponse, MediaUploadData,
    integer_field, parse_json, parse_object,
};
use crate::wire::{
    ApplyChangesRequest, ApplyChunkRequest, ApplyGravesRequest, EmptyInput, MetaRequest,
    SanityCheckRequest, StartRequest,
};

/// Everything a user's sync request may touch, borrowed from the owning worker.
pub struct UserContext<'a> {
    pub col: &'a mut Collection,
    pub media: &'a mut dyn MediaStore,
    pub clock: &'a dyn Clock,
    pub rng: &'a mut dyn Rng,
}

/// Per-user sync state: the collection session machine and the media index.
pub struct UserSyncState {
    pub collection: CollectionSyncServer,
    pub media_index: MediaIndex,
}

impl UserSyncState {
    pub fn new(media_index: MediaIndex) -> Self {
        Self {
            collection: CollectionSyncServer::new(),
            media_index,
        }
    }

    /// Runs a write that bypasses sync (e.g. an AnkiConnect request). If it
    /// changed the collection, an in-flight session's working copy is stale and
    /// is dropped, like upstream aborting a sync on any collection access.
    ///
    /// The collection's modification stamp is also advanced: devices skip a
    /// sync when stamps match, and not every local write bumps it.
    pub fn run_local_op<T>(
        &mut self,
        col: &mut Collection,
        clock: &dyn Clock,
        op: impl FnOnce(&mut Collection) -> T,
    ) -> SyncResult<T> {
        let before = change_counter(col);
        let out = op(col);
        if change_counter(col) != before {
            self.collection.abort();
            mark_modified(col, clock.now_epoch_ms())?;
        }
        Ok(out)
    }

    /// Handles an authenticated request. `header.host_key` must already have
    /// been verified to belong to this user.
    pub fn handle(
        &mut self,
        ctx: UserContext<'_>,
        endpoint: SyncEndpoint,
        header: &SyncHeader,
        raw_body: &[u8],
    ) -> SyncResponse {
        SyncResponse::from_result(self.handle_inner(ctx, endpoint, header, raw_body))
    }

    fn handle_inner(
        &mut self,
        ctx: UserContext<'_>,
        endpoint: SyncEndpoint,
        header: &SyncHeader,
        raw_body: &[u8],
    ) -> SyncResult<SyncResponse> {
        let body = decode_body(raw_body, endpoint.body_bytes_max())?;
        let skey = header.session_key.as_str();
        let col = ctx.col;
        let null = Value::Null;
        Ok(match endpoint {
            SyncEndpoint::HostKey => {
                return Err(SyncError::BadRequest(
                    "hostKey is answered by the account layer".to_string(),
                ));
            }
            SyncEndpoint::Meta => {
                let req: MetaRequest = parse_json(&body)?;
                let media_usn = self.media_index.last_usn()?;
                SyncResponse::ok_json(&self.collection.meta(col, &req, media_usn, ctx.clock)?)
            }
            SyncEndpoint::Start => {
                let req: StartRequest = parse_json(&body)?;
                SyncResponse::ok_json(&self.collection.start(col, req, skey, ctx.clock)?)
            }
            SyncEndpoint::ApplyGraves => {
                let req: ApplyGravesRequest = parse_json(&body)?;
                self.collection.apply_graves(skey, req.chunk)?;
                SyncResponse::ok_json(&null)
            }
            SyncEndpoint::ApplyChanges => {
                let req: ApplyChangesRequest = parse_json(&body)?;
                let theirs = self.collection.apply_changes(skey, req.changes, ctx.clock)?;
                SyncResponse::ok_json(&theirs)
            }
            SyncEndpoint::Chunk => {
                // The server tracks the cursor; the body carries nothing.
                let _: EmptyInput = parse_json(&body)?;
                SyncResponse::ok_json(&self.collection.chunk(skey)?)
            }
            SyncEndpoint::ApplyChunk => {
                let req: ApplyChunkRequest = parse_json(&body)?;
                self.collection.apply_chunk(skey, req.chunk)?;
                SyncResponse::ok_json(&null)
            }
            SyncEndpoint::SanityCheck2 => {
                let req: SanityCheckRequest = parse_json(&body)?;
                SyncResponse::ok_json(&self.collection.sanity_check(skey, req.client, ctx.clock)?)
            }
            SyncEndpoint::Finish => {
                let _: EmptyInput = parse_json(&body)?;
                SyncResponse::ok_json(&self.collection.finish(col, skey, ctx.clock)?)
            }
            SyncEndpoint::Abort => {
                let _: EmptyInput = parse_json(&body)?;
                self.collection.abort();
                SyncResponse::ok_json(&null)
            }
            SyncEndpoint::Upload => match self.collection.upload(col, &body)? {
                // The legacy protocol expects this exact bare string.
                UploadOutcome::Accepted => SyncResponse::ok(b"OK"),
                UploadOutcome::Rejected(message) => SyncResponse::ok(message.as_bytes()),
            },
            SyncEndpoint::Download => {
                let _: EmptyInput = parse_json(&body)?;
                SyncResponse::ok(&self.collection.download(col, ctx.clock)?)
            }
            SyncEndpoint::MediaBegin => {
                let req: MediaBeginRequest = parse_json(&body)?;
                if req.client_version.is_empty() {
                    return Err(SyncError::BadRequest("missing client version".to_string()));
                }
                self.media_index.reconcile(ctx.media)?;
                let usn = self.media_index.last_usn()?;
                SyncResponse::ok_json(&MediaBeginResponse {
                    data: MediaBeginData {
                        usn,
                        host_key: header.host_key.clone(),
                    },
                    err: String::new(),
                })
            }
            SyncEndpoint::MediaChanges => {
                let req = parse_object(&body)?;
                // Required, as upstream's `MediaChangesRequest.last_usn`: a client
                // that omits it has no position to resume from.
                let last_usn = integer_field(&req, &["lastUsn", "last_usn"])?
                    .ok_or_else(|| SyncError::BadRequest("missing lastUsn".to_string()))?;
                self.media_index.reconcile(ctx.media)?;
                let changes = self.media_index.changes_since(last_usn)?;
                SyncResponse::ok_json(&MediaChangesResponse {
                    data: changes,
                    err: String::new(),
                })
            }
            SyncEndpoint::MediaUploadChanges => {
                let changes = unzip_uploaded_changes(&body)?;
                self.media_index.reconcile(ctx.media)?;
                let (processed, usn) = self.media_index.apply_upload(ctx.media, &changes)?;
                SyncResponse::ok_json(&MediaResult {
                    data: MediaUploadData(processed, usn),
                    err: String::new(),
                })
            }
            SyncEndpoint::MediaDownloadFiles => {
                let req: MediaDownloadRequest = parse_json(&body)?;
                if req.files.len() > MEDIA_FILES_PER_ZIP_MAX {
                    return Err(SyncError::BadRequest(format!(
                        "at most {MEDIA_FILES_PER_ZIP_MAX} files per download"
                    )));
                }
                let mut files = Vec::with_capacity(req.files.len());
                let mut bytes = 0;
                for fname in req.files {
                    validate_sync_media_filename(&fname)?;
                    let data = ctx
                        .media
                        .get_media(&fname)?
                        .ok_or_else(|| SyncError::NotFound(format!("media file {fname}")))?;
                    bytes += data.len();
                    files.push((fname, data));
                    // As upstream: the file that crosses the target is still included.
                    if bytes > MEDIA_ZIP_TARGET_BYTES {
                        break;
                    }
                }
                SyncResponse::ok(&zip_files_for_download(&files)?)
            }
            SyncEndpoint::StudyDays => {
                let theirs: Option<StudyDays> = parse_json(&body)?;
                if let Some(theirs) = theirs {
                    reject_future_days(&theirs, ctx.clock)?;
                    col.sidecar().merge_study_days(&theirs)?;
                }
                SyncResponse::ok_json(&col.sidecar().study_days()?)
            }
            SyncEndpoint::Layer => {
                let req: LayerRequest = parse_json(&body)?;
                let (resp, changed) =
                    exchange::serve(col.anki_connection(), &req, SYNC_CHUNK_BYTES_MAX, ctx.clock.now_epoch_ms())?;
                if changed {
                    // A replayed schema change rewrote notes under any session in flight.
                    self.collection.abort();
                }
                SyncResponse::ok_json(&resp)
            }
            SyncEndpoint::BackupStatus | SyncEndpoint::BackupResolve => {
                // Backups belong to the server process, not to the per-user sync state;
                // a server that does not run them is, to devices, one without them.
                return Err(SyncError::NotFound(format!("/{}", endpoint.path())));
            }
            SyncEndpoint::MediaSanity => {
                let req = parse_object(&body)?;
                let local = integer_field(&req, &["local", "count", "local_count"])?
                    .ok_or_else(|| SyncError::BadRequest("missing local file count".to_string()))?;
                self.media_index.reconcile(ctx.media)?;
                let ok = u64::try_from(local).ok() == Some(self.media_index.nonempty_count()?);
                SyncResponse::ok_json(&MediaSanityResponse {
                    data: if ok {
                        MEDIA_SANITY_OK
                    } else {
                        MEDIA_SANITY_FAILED
                    }
                    .to_string(),
                    err: String::new(),
                })
            }
        })
    }
}

const DAY_MS: i64 = 86_400_000;

/// A study day is named by its local civil date, and no time zone is more than a day
/// ahead of UTC (UTC+14 is the furthest), so a day after UTC's tomorrow cannot have
/// started anywhere: the device's clock or data is wrong, and storing it would win that
/// day for good under the merge.
fn reject_future_days(days: &StudyDays, clock: &dyn Clock) -> SyncResult<()> {
    let utc_today = clock.now_epoch_ms().div_euclid(DAY_MS);
    let tomorrow = i32::try_from(utc_today + 1)
        .map(StudyDay)
        .map_err(|_| SyncError::Internal("server clock is past the last study day".to_string()))?;
    let latest = days.records.last().map_or(days.since, |record| record.day);
    if days.since > tomorrow || latest > tomorrow {
        return Err(SyncError::BadRequest(format!(
            "study day {} has not started anywhere yet (latest possible is {})",
            latest.max(days.since).0,
            tomorrow.0
        )));
    }
    Ok(())
}

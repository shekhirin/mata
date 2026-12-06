//! Sans-IO request handler for one user's `/sync/*` and `/msync/*` traffic.
//!
//! The HTTP server (and the simulator's in-memory transport) authenticate the
//! host key, then hand the framed request to the user's [`UserSyncState`] on
//! the worker that owns that user's collection and media folder.

use mata_core::format::exchange::{self, LayerRequest};
use mata_core::{
    Clock, Collection, MediaStore, ReplayCheckpoint, Rng, SYNC_CHUNK_BYTES_MAX, StudyDay,
    StudyDays, mark_modified,
};
use serde_json::Value;

use crate::collection::{CollectionSyncServer, UploadOutcome, change_counter};
use crate::error::{SyncError, SyncResult};
use crate::framing::{SyncEndpoint, SyncHeader, SyncResponse, decode_body};
use crate::media::{
    MEDIA_FILES_PER_ZIP_MAX, MEDIA_ZIP_TARGET_BYTES, MediaIndex, unzip_uploaded_changes,
    validate_sync_media_filename, zip_files_for_download,
};
use crate::protocol::{
    MEDIA_SANITY_FAILED, MEDIA_SANITY_OK, MediaBeginData, MediaBeginRequest, MediaBeginResponse,
    MediaChangesResponse, MediaDownloadRequest, MediaResult, MediaSanityResponse, MediaUploadData,
    integer_field, parse_json, parse_object,
};
use crate::wire::{
    ApplyChangesRequest, ApplyChunkRequest, ApplyGravesRequest, EmptyInput, MetaRequest,
    ReplayCheckpointsStored, SanityCheckRequest, StartRequest,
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

    /// `/sync/upload` of a body the worker spooled to `path` (see
    /// [`crate::framing::spool_body`]) against its upload bound `limit`: what
    /// [`Self::handle`] answers for the same body, without holding it in memory.
    pub fn handle_spooled_upload(
        &mut self,
        col: &mut Collection,
        spooled: SyncResult<u64>,
        path: &std::path::Path,
        limit: usize,
    ) -> SyncResponse {
        let outcome = spooled.and_then(|len| self.collection.upload_file(col, path, len, limit));
        SyncResponse::from_result(outcome.map(|outcome| upload_response(&outcome)))
    }

    /// `/sync/download` into a new file at `path`, returning its length: what
    /// [`Self::handle`] answers before compression, for the caller to stream.
    pub fn handle_file_download(
        &mut self,
        col: &mut Collection,
        clock: &dyn Clock,
        raw_body: &[u8],
        path: &std::path::Path,
    ) -> SyncResult<u64> {
        let body = decode_body(raw_body, SyncEndpoint::Download.body_bytes_max())?;
        let _: EmptyInput = parse_json(&body)?;
        self.collection.download_file(col, clock, path)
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
                let theirs = self
                    .collection
                    .apply_changes(skey, req.changes, ctx.clock)?;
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
            SyncEndpoint::Upload => upload_response(&self.collection.upload(col, &body)?),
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
                // Upstream's media USNs are `i32` on the wire; one past that range
                // names no position it could have handed out, and it answers 400.
                let last_usn = i32::try_from(last_usn).map(i64::from).map_err(|_| {
                    SyncError::BadRequest(format!("lastUsn {last_usn} is not an i32"))
                })?;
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
                    // Upstream answers a file it has no entry for with 409, which its
                    // client reads as "media changed under me, resync". A name that
                    // fails validation can have no entry either.
                    let missing =
                        || SyncError::Conflict(format!("missing/empty file entry: {fname}"));
                    validate_sync_media_filename(&fname).map_err(|_| missing())?;
                    let data = ctx.media.get_media(&fname)?.ok_or_else(missing)?;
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
                let (resp, changed) = exchange::serve(
                    col.anki_connection(),
                    &req,
                    SYNC_CHUNK_BYTES_MAX,
                    ctx.clock.now_epoch_ms(),
                )?;
                if changed {
                    // A replayed schema change rewrote notes under any session in flight.
                    self.collection.abort();
                }
                SyncResponse::ok_json(&resp)
            }
            SyncEndpoint::ReplayCheckpoints => {
                let checkpoints: Vec<ReplayCheckpoint> = parse_json(&body)?;
                for checkpoint in &checkpoints {
                    checkpoint
                        .validate()
                        .map_err(|err| SyncError::BadRequest(err.to_string()))?;
                }
                col.sidecar().put_replay_checkpoints(&checkpoints)?;
                SyncResponse::ok_json(&ReplayCheckpointsStored {
                    stored: checkpoints.len(),
                })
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
                // Upstream reads the count as `u32` and answers 400 outside it,
                // rather than reporting a mismatch for a count no client can hold.
                let local = u32::try_from(local).map_err(|_| {
                    SyncError::BadRequest(format!("local file count {local} is not a u32"))
                })?;
                self.media_index.reconcile(ctx.media)?;
                let ok = u64::from(local) == self.media_index.nonempty_count()?;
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
fn upload_response(outcome: &UploadOutcome) -> SyncResponse {
    match outcome {
        // The legacy protocol expects this exact bare string.
        UploadOutcome::Accepted => SyncResponse::ok(b"OK"),
        UploadOutcome::Rejected(message) => SyncResponse::ok(message.as_bytes()),
    }
}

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

#[cfg(test)]
mod tests {
    use mata_core::{
        DeterministicClock, DeterministicRng, GraveBatch, InMemoryMediaStore, NewNote,
        TemplateSpec, compute_sanity_counts, export_sqlite_bytes, record_graves,
        replace_from_sqlite_bytes,
    };

    use super::*;
    use crate::framing::{encode_body, spool_body};
    use crate::{SYNC_DB_BYTES_MAX, collection::read_markers};

    fn scratch(name: &str) -> SyncResult<std::path::PathBuf> {
        let dir = std::env::temp_dir().join(format!("mata-sync-{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| SyncError::Internal(e.to_string()))?;
        }
        std::fs::create_dir_all(&dir).map_err(|e| SyncError::Internal(e.to_string()))?;
        Ok(dir)
    }

    fn uploaded(clock: &DeterministicClock) -> SyncResult<Collection> {
        let mut rng = DeterministicRng::from_seed(3);
        let mut col = Collection::open_in_memory(clock)?;
        let nt = col.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            clock,
        )?;
        for word in ["one", "two"] {
            let fields = vec![word.to_string(), "back".to_string()];
            col.add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id: nt.id,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: false,
                },
                clock,
                &mut rng,
            )?;
        }
        // A grave, which a full download must leave out.
        record_graves(
            &mut col,
            &GraveBatch {
                cards: vec![],
                notes: vec![1],
                decks: vec![],
            },
        )?;
        Ok(col)
    }

    fn graves(col: &Collection) -> SyncResult<i64> {
        Ok(col
            .anki_connection()
            .query_row("SELECT COUNT(*) FROM graves", [], |r| r.get(0))?)
    }

    #[test]
    fn media_requests_out_of_upstream_range_answer_as_upstream_does() -> SyncResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut col = Collection::open_in_memory(&clock)?;
        let mut state = UserSyncState::new(MediaIndex::open_in_memory()?);
        let mut rng = DeterministicRng::from_seed(5);
        let mut media = InMemoryMediaStore::new();
        let header = SyncHeader::parse(r#"{"v":11,"k":"key","c":"test","s":"s"}"#)?;
        let cases = [
            (SyncEndpoint::MediaChanges, r#"{"lastUsn":-5}"#, 200),
            (SyncEndpoint::MediaChanges, r#"{"lastUsn":2147483648}"#, 400),
            (
                SyncEndpoint::MediaChanges,
                r#"{"lastUsn":9223372036854775807}"#,
                400,
            ),
            (SyncEndpoint::MediaSanity, r#"{"local":4294967295}"#, 200),
            (SyncEndpoint::MediaSanity, r#"{"local":4294967296}"#, 400),
            (SyncEndpoint::MediaSanity, r#"{"local":-1}"#, 400),
            (SyncEndpoint::MediaDownloadFiles, r#"{"files":[]}"#, 200),
            (
                SyncEndpoint::MediaDownloadFiles,
                r#"{"files":["nope.png"]}"#,
                409,
            ),
            (SyncEndpoint::MediaDownloadFiles, r#"{"files":[""]}"#, 409),
        ];
        for (endpoint, body, status) in cases {
            let ctx = UserContext {
                col: &mut col,
                media: &mut media,
                clock: &clock,
                rng: &mut rng,
            };
            let resp = state.handle(ctx, endpoint, &header, &encode_body(body.as_bytes())?);
            assert_eq!(resp.status, status, "{endpoint:?} {body}");
        }
        Ok(())
    }

    #[test]
    fn spooled_upload_and_file_download_answer_as_the_in_memory_paths_do() -> SyncResult<()> {
        let dir = scratch("spooled-full-sync")?;
        let clock = DeterministicClock::new(1_700_000_000_000);
        let source = uploaded(&clock)?;
        let framed = encode_body(&export_sqlite_bytes(&source)?)?;
        let (mut by_bytes, mut by_file) = (
            Collection::open_in_memory(&clock)?,
            Collection::open_in_memory(&clock)?,
        );
        let (mut bytes_state, mut file_state) = (
            UserSyncState::new(MediaIndex::open_in_memory()?),
            UserSyncState::new(MediaIndex::open_in_memory()?),
        );
        let mut rng = DeterministicRng::from_seed(1);
        let mut media = InMemoryMediaStore::new();
        let header = SyncHeader::parse(r#"{"v":11,"k":"key","c":"test","s":"s"}"#)?;

        let ctx = UserContext {
            col: &mut by_bytes,
            media: &mut media,
            clock: &clock,
            rng: &mut rng,
        };
        let expected = bytes_state.handle(ctx, SyncEndpoint::Upload, &header, &framed);
        let spool = dir.join("upload");
        let mut file =
            std::fs::File::create(&spool).map_err(|e| SyncError::Internal(e.to_string()))?;
        let spooled = spool_body(&framed[..], &mut file, SYNC_DB_BYTES_MAX);
        drop(file);
        let got =
            file_state.handle_spooled_upload(&mut by_file, spooled, &spool, SYNC_DB_BYTES_MAX);
        assert_eq!(got, expected);
        assert_eq!(expected.payload(SYNC_DB_BYTES_MAX)?, b"OK");

        // The bound is the caller's: at it, the upload is refused as upstream refuses it.
        let len = u64::try_from(export_sqlite_bytes(&source)?.len())
            .map_err(|e| SyncError::Internal(e.to_string()))?;
        let limit = usize::try_from(len).map_err(|e| SyncError::Internal(e.to_string()))?;
        let refused = file_state.handle_spooled_upload(&mut by_file, Ok(len), &spool, limit);
        assert_eq!(
            refused.payload(SYNC_DB_BYTES_MAX)?,
            crate::collection::UPLOAD_TOO_LARGE_MESSAGE.as_bytes()
        );
        std::fs::write(&spool, b"not sqlite").map_err(|e| SyncError::Internal(e.to_string()))?;
        let corrupt =
            file_state.handle_spooled_upload(&mut by_file, Ok(10), &spool, SYNC_DB_BYTES_MAX);
        assert_eq!(
            corrupt.payload(SYNC_DB_BYTES_MAX)?,
            crate::collection::CORRUPT_UPLOAD_MESSAGE.as_bytes()
        );
        let failed = file_state.handle_spooled_upload(
            &mut by_file,
            Err(SyncError::PayloadTooLarge { limit: 1 }),
            &spool,
            1,
        );
        assert_eq!(failed.status, 413);

        let empty = encode_body(b"{}")?;
        let ctx = UserContext {
            col: &mut by_bytes,
            media: &mut media,
            clock: &clock,
            rng: &mut rng,
        };
        let in_memory = bytes_state.handle(ctx, SyncEndpoint::Download, &header, &empty);
        let download = dir.join("download");
        let len = file_state.handle_file_download(&mut by_file, &clock, &empty, &download)?;
        let streamed = std::fs::read(&download).map_err(|e| SyncError::Internal(e.to_string()))?;
        assert_eq!(
            u64::try_from(streamed.len()).map_err(|e| SyncError::Internal(e.to_string()))?,
            len
        );

        let (mut from_memory, mut from_file) = (
            Collection::open_in_memory(&clock)?,
            Collection::open_in_memory(&clock)?,
        );
        replace_from_sqlite_bytes(&mut from_memory, &in_memory.payload(SYNC_DB_BYTES_MAX)?)?;
        replace_from_sqlite_bytes(&mut from_file, &streamed)?;
        assert_eq!(
            compute_sanity_counts(&from_file, &clock)?,
            compute_sanity_counts(&from_memory, &clock)?
        );
        assert_eq!((graves(&from_file)?, graves(&from_memory)?), (0, 0));
        // Both bumped the server's usn and stamp identically.
        let (m, f) = (read_markers(&from_memory)?, read_markers(&from_file)?);
        assert_eq!((m.usn, m.modified_ms), (f.usn, f.modified_ms));
        assert_eq!(graves(&by_file)?, 1);
        std::fs::remove_dir_all(&dir).map_err(|e| SyncError::Internal(e.to_string()))?;
        Ok(())
    }

    #[test]
    fn start_rejects_out_of_range_crt_and_bad_chunk_keeps_session_alive() -> SyncResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut col = uploaded(&clock)?;
        let mut media = InMemoryMediaStore::new();
        let mut rng = DeterministicRng::from_seed(9);
        let mut state = UserSyncState::new(MediaIndex::open_in_memory()?);
        let header = SyncHeader::new("hk", "mata-test", "sess-1");

        // Out-of-range col.crt fails /sync/start with 400 (as upstream's timing check).
        col.anki_connection()
            .execute("UPDATE col SET crt = ?1 WHERE id = 1", [i64::MAX])?;
        let start_body = encode_body(br#"{"minUsn":0,"lnewer":true}"#)?;
        let resp = state.handle(
            UserContext {
                col: &mut col,
                media: &mut media,
                clock: &clock,
                rng: &mut rng,
            },
            SyncEndpoint::Start,
            &header,
            &start_body,
        );
        assert_eq!(resp.status, 400);
        assert!(!state.collection.has_active_session());

        // Restore a valid crt and open a session.
        col.anki_connection()
            .execute("UPDATE col SET crt = 1700000000 WHERE id = 1", [])?;
        let resp = state.handle(
            UserContext {
                col: &mut col,
                media: &mut media,
                clock: &clock,
                rng: &mut rng,
            },
            SyncEndpoint::Start,
            &header,
            &start_body,
        );
        assert_eq!(resp.status, 200);
        assert!(state.collection.has_active_session());

        // A card with negative flags fails JSON decoding (400) without aborting the session.
        let bad_chunk = encode_body(
            br#"{"chunk":{"done":true,"cards":[[1,1,1,0,1700000000,0,0,0,1,0,0,0,0,0,0,0,-1,"{}"]]}}"#,
        )?;
        let resp = state.handle(
            UserContext {
                col: &mut col,
                media: &mut media,
                clock: &clock,
                rng: &mut rng,
            },
            SyncEndpoint::ApplyChunk,
            &header,
            &bad_chunk,
        );
        assert_eq!(resp.status, 400);
        assert!(state.collection.has_active_session());

        // An empty session key answers 400 (missing skey), not 409, and leaves the session alive.
        let empty_skey = SyncHeader::new("hk", "mata-test", "");
        let resp = state.handle(
            UserContext {
                col: &mut col,
                media: &mut media,
                clock: &clock,
                rng: &mut rng,
            },
            SyncEndpoint::SanityCheck2,
            &empty_skey,
            &encode_body(br#"{"client":[[0,0,0],0,0,0,0,0,0,0]}"#)?,
        );
        assert_eq!(resp.status, 400);
        assert!(state.collection.has_active_session());

        // A start with minUsn outside i32 fails JSON decoding (400), not 409 on reused key.
        let resp = state.handle(
            UserContext {
                col: &mut col,
                media: &mut media,
                clock: &clock,
                rng: &mut rng,
            },
            SyncEndpoint::Start,
            &header,
            &encode_body(br#"{"minUsn":9223372036854775807,"lnewer":true}"#)?,
        );
        assert_eq!(resp.status, 400);
        assert!(state.collection.has_active_session());

        // Malformed schema-11 deck JSON in applyChanges fails with 400 without aborting.
        let resp = state.handle(
            UserContext {
                col: &mut col,
                media: &mut media,
                clock: &clock,
                rng: &mut rng,
            },
            SyncEndpoint::ApplyChanges,
            &header,
            &encode_body(
                br#"{"changes":{"models":[],"decks":[[{"id":"not-a-num"}],[]],"tags":[]}}"#,
            )?,
        );
        assert_eq!(resp.status, 400);
        assert!(state.collection.has_active_session());

        // A second chunk in the same session with the same mod does not overwrite a note
        // written by an earlier chunk (usn = -1 is pending for this session), and is
        // skipped before notetype validation even if its mid is unknown.
        let (nid, guid, mid): (i64, String, i64) = col.anki_connection().query_row(
            "SELECT id, guid, mid FROM notes ORDER BY id LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let mod_secs = 1_700_000_500_i64;
        let first = encode_body(
            serde_json::json!({
                "chunk": {
                    "done": true,
                    "notes": [[nid, guid, mid, mod_secs, 0, "", "first\x1fback", "", "", 0, ""]]
                }
            })
            .to_string()
            .as_bytes(),
        )?;
        let second = encode_body(
            serde_json::json!({
                "chunk": {
                    "done": true,
                    "notes": [[nid, guid, -999_999, mod_secs, 0, "", "mutated\x1fback", "", "", 0, ""]]
                }
            })
            .to_string()
            .as_bytes(),
        )?;
        for body in [&first, &second] {
            let resp = state.handle(
                UserContext {
                    col: &mut col,
                    media: &mut media,
                    clock: &clock,
                    rng: &mut rng,
                },
                SyncEndpoint::ApplyChunk,
                &header,
                body,
            );
            assert_eq!(resp.status, 200);
        }
        let finish = state.handle(
            UserContext {
                col: &mut col,
                media: &mut media,
                clock: &clock,
                rng: &mut rng,
            },
            SyncEndpoint::Finish,
            &header,
            &encode_body(b"{}")?,
        );
        assert_eq!(finish.status, 200);
        let flds: String = col.anki_connection().query_row(
            "SELECT flds FROM notes WHERE id = ?1",
            [nid],
            |r| r.get(0),
        )?;
        assert_eq!(flds, "first\x1fback");
        Ok(())
    }
}

//! A complete in-memory sync server behind [`SyncTransport`]: the same request
//! path as `mata-server` (framing, auth, per-user state) without sockets or
//! files. Used by `mata-sim` and by integration tests.

use std::collections::BTreeMap;

use mata_core::{Clock, Collection, DeterministicClock, DeterministicRng, InMemoryMediaStore};

use crate::auth::{AccountRegistry, login};
use crate::client::{SyncTransport, TransportError};
use crate::error::{SyncError, SyncResult};
use crate::framing::{SyncEndpoint, SyncRequest, SyncResponse, decode_body};
use crate::media::MediaIndex;
use crate::protocol::{HostKeyRequest, HostKeyResponse, parse_json};
use crate::server::{UserContext, UserSyncState};

/// One user's server-side data.
pub struct MemoryUser {
    pub col: Collection,
    pub media: InMemoryMediaStore,
    pub sync: UserSyncState,
}

pub struct InMemorySyncServer {
    pub clock: DeterministicClock,
    pub rng: DeterministicRng,
    pub registry: AccountRegistry,
    /// PBKDF2 work factor; simulations lower it, the HTTP server never does.
    pub password_iterations: u32,
    pub users: BTreeMap<String, MemoryUser>,
}

impl InMemorySyncServer {
    pub fn new(clock: DeterministicClock, seed: u64, password_iterations: u32) -> Self {
        Self {
            clock,
            rng: DeterministicRng::from_seed(seed),
            registry: AccountRegistry::new(),
            password_iterations,
            users: BTreeMap::new(),
        }
    }

    /// Provisions a sync account, as `mata-server user add` does for the real server.
    pub fn add_user(&mut self, username: &str, password: &str) -> SyncResult<String> {
        self.registry
            .add_user(username, password, &mut self.rng, self.password_iterations)
    }

    /// Returns (creating on first use) the user's server state.
    pub fn user_mut(&mut self, username: &str) -> SyncResult<&mut MemoryUser> {
        if !self.users.contains_key(username) {
            let user = MemoryUser {
                col: Collection::open_in_memory(&self.clock)?,
                media: InMemoryMediaStore::new(),
                sync: UserSyncState::new(MediaIndex::open_in_memory()?),
            };
            self.users.insert(username.to_string(), user);
        }
        self.users
            .get_mut(username)
            .ok_or_else(|| SyncError::Internal("user vanished".to_string()))
    }

    /// Simulates a process restart: in-flight sessions are lost, committed
    /// collections and media survive.
    pub fn restart(&mut self) {
        for user in self.users.values_mut() {
            user.sync.collection.abort();
        }
    }

    pub fn handle(&mut self, request: SyncRequest) -> SyncResponse {
        SyncResponse::from_result(self.handle_inner(request))
    }

    fn handle_inner(&mut self, request: SyncRequest) -> SyncResult<SyncResponse> {
        let header = request
            .header
            .ok_or_else(|| SyncError::BadRequest("missing anki-sync header".to_string()))?;
        if request.endpoint == SyncEndpoint::HostKey {
            let body = decode_body(&request.body, request.endpoint.body_bytes_max())?;
            let req: HostKeyRequest = parse_json(&body)?;
            let key = login(
                &self.registry,
                &req.username,
                &req.password,
                &mut self.rng,
                self.password_iterations,
            )?;
            return Ok(SyncResponse::ok_json(&HostKeyResponse { key }));
        }
        let username = self
            .registry
            .user_for_host_key(&header.host_key)
            .ok_or(SyncError::Forbidden)?
            .to_string();
        let clock = self.clock.clone();
        // Split borrows: the user entry and the server rng are disjoint fields.
        if !self.users.contains_key(&username) {
            self.user_mut(&username)?;
        }
        let user = self
            .users
            .get_mut(&username)
            .ok_or_else(|| SyncError::Internal("user vanished".to_string()))?;
        let ctx = UserContext {
            col: &mut user.col,
            media: &mut user.media,
            clock: &clock as &dyn Clock,
            rng: &mut self.rng,
        };
        Ok(user
            .sync
            .handle(ctx, request.endpoint, &header, &request.body))
    }
}

impl SyncTransport for InMemorySyncServer {
    fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
        Ok(self.handle(request))
    }
}

#[cfg(test)]
mod tests {
    use mata_core::{
        DeterministicClock, DeterministicRng, InMemoryMediaStore, MediaStore, NewNote,
        TemplateSpec, compute_sanity_counts,
    };

    use super::*;
    use mata_core::{MataError, StudyDay, StudyDayRecord, StudyDays};

    use crate::client::{
        ClientError, ClientMediaState, LayerOutcome, ReplayCheckpointsOutcome, StudyDaysOutcome,
        SyncClient, SyncOutcome,
    };
    use crate::collection::read_markers;

    fn note(
        col: &mut Collection,
        ntid: i64,
        word: &str,
        clock: &DeterministicClock,
        rng: &mut DeterministicRng,
    ) -> i64 {
        let fields = vec![word.to_string(), "back".to_string()];
        let (n, _) = col
            .add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id: ntid,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: false,
                },
                clock,
                rng,
            )
            .unwrap_or_else(|e| panic!("add_note: {e}"));
        n.id
    }

    #[test]
    fn two_devices_converge_through_server() -> Result<(), ClientError> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = InMemorySyncServer::new(clock.clone(), 9, 1);
        server.add_user("alice", "pw")?;
        let mut rng = DeterministicRng::from_seed(5);

        let mut a = Collection::open_in_memory(&clock)?;
        let nt = a.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        note(&mut a, nt.id, "one", &clock, &mut rng);

        let ca = SyncClient::login(&mut server, "alice", "pw", "test-a")?;
        let cb = SyncClient::login(&mut server, "alice", "pw", "test-b")?;
        ca.full_upload(&mut server, &mut a, &clock)?;

        let mut b = Collection::open_in_memory(&clock)?;
        cb.full_download(&mut server, &mut b)?;

        clock.advance_ms(1_000);
        server.clock = clock.clone();
        let from_a = note(&mut a, nt.id, "two", &clock, &mut rng);
        // Anki ids are millisecond timestamps; distinct devices write at distinct times.
        clock.advance_ms(1);
        let from_b = note(&mut b, nt.id, "three", &clock, &mut rng);

        let first = ca.sync(&mut server, &mut a, &clock, &mut rng);
        assert!(matches!(first, Ok(SyncOutcome::Normal { .. })), "{first:?}");
        assert!(matches!(
            cb.sync(&mut server, &mut b, &clock, &mut rng)?,
            SyncOutcome::Normal { .. }
        ));
        assert!(matches!(
            ca.sync(&mut server, &mut a, &clock, &mut rng)?,
            SyncOutcome::Normal { .. }
        ));
        assert_eq!(
            ca.sync(&mut server, &mut a, &clock, &mut rng)?,
            SyncOutcome::NoChanges
        );

        for col in [&a, &b] {
            for id in [from_a, from_b] {
                assert!(col.get_note(id)?.is_some(), "note {id} missing");
            }
        }
        assert_eq!(compute_sanity_counts(&a, &clock)?.notes, 3);
        assert!(
            compute_sanity_counts(&a, &clock)?.matches_remote(&compute_sanity_counts(&b, &clock)?)
        );

        // Deletions propagate through server graves.
        b.delete_notes(&[from_a], &clock)?;
        cb.sync(&mut server, &mut b, &clock, &mut rng)?;
        ca.sync(&mut server, &mut a, &clock, &mut rng)?;
        assert!(a.get_note(from_a)?.is_none());

        // Media.
        let mut ma = InMemoryMediaStore::new();
        let mut mb = InMemoryMediaStore::new();
        let (mut sa, mut sb) = (ClientMediaState::default(), ClientMediaState::default());
        ma.put_media("a.mp3", b"aaa")?;
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        cb.sync_media(&mut server, &mut mb, &mut sb)?;
        assert_eq!(mb.get_media("a.mp3")?, Some(b"aaa".to_vec()));
        mb.delete_media("a.mp3")?;
        cb.sync_media(&mut server, &mut mb, &mut sb)?;
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        assert_eq!(ma.get_media("a.mp3")?, None);
        Ok(())
    }

    fn server_usn(server: &InMemorySyncServer) -> Result<i64, ClientError> {
        let user = server
            .users
            .get("alice")
            .ok_or(ClientError::MediaSanityFailed)?;
        Ok(read_markers(&user.col)?.usn)
    }

    /// Upstream's server stamps a session's rows with its usn at `start` (what the
    /// client stamped its pushed rows with) and only then advances `col.usn`; a peer's
    /// new tags arrive collapsed, as `Tag::new` registers them.
    #[test]
    fn session_rows_carry_the_start_usn_and_peer_tags_arrive_collapsed() -> Result<(), ClientError>
    {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = InMemorySyncServer::new(clock.clone(), 9, 1);
        server.add_user("alice", "pw")?;
        let mut rng = DeterministicRng::from_seed(6);
        let mut a = Collection::open_in_memory(&clock)?;
        let nt = a.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        note(&mut a, nt.id, "one", &clock, &mut rng);
        let ca = SyncClient::login(&mut server, "alice", "pw", "test-a")?;
        let cb = SyncClient::login(&mut server, "alice", "pw", "test-b")?;
        ca.full_upload(&mut server, &mut a, &clock)?;
        let mut b = Collection::open_in_memory(&clock)?;
        cb.full_download(&mut server, &mut b)?;

        clock.advance_ms(1_000);
        server.clock = clock.clone();
        let fresh = note(&mut a, nt.id, "two", &clock, &mut rng);
        a.add_tags(&[fresh], &["peer".to_string()], &clock)?;
        let usn_at_start = server_usn(&server)?;
        ca.sync(&mut server, &mut a, &clock, &mut rng)?;
        cb.sync(&mut server, &mut b, &clock, &mut rng)?;

        let usn_of = |col: &Collection| -> Result<i64, mata_core::MataError> {
            Ok(col.anki_connection().query_row(
                "SELECT usn FROM notes WHERE id = ?1",
                [fresh],
                |r| r.get(0),
            )?)
        };
        assert_eq!(usn_of(&a)?, usn_at_start);
        assert_eq!(usn_of(&b)?, usn_at_start);
        // One finished session from each device.
        assert_eq!(server_usn(&server)?, usn_at_start + 2);
        let collapsed: bool = b
            .anki_connection()
            .query_row("SELECT collapsed FROM tags WHERE tag = 'peer'", [], |r| {
                r.get(0)
            })
            .map_err(mata_core::MataError::from)?;
        assert!(collapsed, "a peer's new tag must arrive collapsed");
        Ok(())
    }

    /// Files big enough that the server's download zips hold fewer than were asked for,
    /// as AnkiWeb's do.
    fn bulky_media(count: usize) -> Vec<(String, Vec<u8>)> {
        let size = crate::media::MEDIA_ZIP_TARGET_BYTES / 2 + 1;
        (0..count)
            .map(|i| {
                (
                    format!("audio-{i}.mp3"),
                    vec![u8::try_from(i % 251).unwrap_or(0); size],
                )
            })
            .collect()
    }

    fn media_server() -> Result<(InMemorySyncServer, SyncClient, SyncClient), ClientError> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = InMemorySyncServer::new(clock, 9, 1);
        server.add_user("alice", "pw")?;
        let ca = SyncClient::login(&mut server, "alice", "pw", "test-a")?;
        let cb = SyncClient::login(&mut server, "alice", "pw", "test-b")?;
        Ok((server, ca, cb))
    }

    #[test]
    fn media_larger_than_one_zip_reaches_the_other_device() -> Result<(), ClientError> {
        let (mut server, ca, cb) = media_server()?;
        let files = bulky_media(5);
        let mut ma = InMemoryMediaStore::new();
        for (fname, data) in &files {
            ma.put_media(fname, data)?;
        }
        let (mut sa, mut sb) = (ClientMediaState::default(), ClientMediaState::default());
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        let mut mb = InMemoryMediaStore::new();
        cb.sync_media(&mut server, &mut mb, &mut sb)?;
        for (fname, data) in &files {
            assert_eq!(mb.get_media(fname)?.as_ref(), Some(data), "{fname}");
        }
        assert_eq!(sb.synced, sa.synced);
        Ok(())
    }

    /// State that drifted from the server (here: a file recorded as synced past
    /// `last_usn` but missing locally, as an older client left it after truncated
    /// downloads) is repaired by the forced rerun instead of failing every sync.
    #[test]
    fn media_sanity_mismatch_resyncs_from_scratch() -> Result<(), ClientError> {
        let (mut server, ca, cb) = media_server()?;
        let mut ma = InMemoryMediaStore::new();
        ma.put_media("a.mp3", b"aaa")?;
        ma.put_media("b.mp3", b"bbb")?;
        let (mut sa, mut sb) = (ClientMediaState::default(), ClientMediaState::default());
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        let mut mb = InMemoryMediaStore::new();
        cb.sync_media(&mut server, &mut mb, &mut sb)?;

        mb.delete_media("b.mp3")?;
        sb.synced.remove("b.mp3");
        // A change elsewhere makes the next sync do work and so reach the sanity check.
        ma.put_media("c.mp3", b"ccc")?;
        ca.sync_media(&mut server, &mut ma, &mut sa)?;

        cb.sync_media(&mut server, &mut mb, &mut sb)?;
        assert_eq!(mb.get_media("b.mp3")?, Some(b"bbb".to_vec()));
        assert_eq!(mb.get_media("c.mp3")?, Some(b"ccc".to_vec()));
        assert_eq!(sb.synced.len(), 3);
        Ok(())
    }

    /// Counts how many times file contents are read.
    struct CountingReads {
        inner: InMemoryMediaStore,
        reads: std::cell::Cell<usize>,
    }

    impl MediaStore for CountingReads {
        fn put_media(&mut self, filename: &str, bytes: &[u8]) -> mata_core::MataResult<()> {
            self.inner.put_media(filename, bytes)
        }
        fn get_media(&self, filename: &str) -> mata_core::MataResult<Option<Vec<u8>>> {
            self.reads.set(self.reads.get() + 1);
            self.inner.get_media(filename)
        }
        fn list_media(&self) -> mata_core::MataResult<Vec<String>> {
            self.inner.list_media()
        }
        fn delete_media(&mut self, filename: &str) -> mata_core::MataResult<bool> {
            self.inner.delete_media(filename)
        }
        fn list_media_stamped(
            &self,
        ) -> mata_core::MataResult<Vec<(String, mata_core::MediaStamp)>> {
            self.inner.list_media_stamped()
        }
        fn media_stamp(
            &self,
            filename: &str,
        ) -> mata_core::MataResult<Option<mata_core::MediaStamp>> {
            self.inner.media_stamp(filename)
        }
    }

    /// A sync with nothing changed reads no file contents (it read and hashed the whole
    /// folder, twice, every time); a same-size edit and a deletion are still found.
    #[test]
    fn unchanged_media_is_not_reread() -> Result<(), ClientError> {
        let (mut server, ca, cb) = media_server()?;
        let mut ma = CountingReads {
            inner: InMemoryMediaStore::new(),
            reads: std::cell::Cell::new(0),
        };
        for i in 0..20 {
            ma.put_media(&format!("f{i}.mp3"), format!("data-{i:02}").as_bytes())?;
        }
        let mut sa = ClientMediaState::default();
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        assert_eq!(sa.scanned.len(), 20);

        ma.reads.set(0);
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        assert_eq!(ma.reads.get(), 0, "an unchanged folder is not read");

        ma.put_media("f3.mp3", b"DATA-03")?;
        ma.delete_media("f7.mp3")?;
        ma.reads.set(0);
        ca.sync_media(&mut server, &mut ma, &mut sa)?;
        assert!(
            ma.reads.get() <= 2,
            "only the edited file is read: {}",
            ma.reads.get()
        );
        let mut sb = ClientMediaState::default();
        let mut mb = InMemoryMediaStore::new();
        cb.sync_media(&mut server, &mut mb, &mut sb)?;
        assert_eq!(mb.get_media("f3.mp3")?, Some(b"DATA-03".to_vec()));
        assert_eq!(mb.get_media("f7.mp3")?, None);
        assert_eq!(mb.list_media()?.len(), 19);
        // Downloads record their stamps, so the next sync reads nothing either.
        let reads_before = mb.list_media()?.len();
        assert_eq!(sb.scanned.len(), reads_before);
        Ok(())
    }

    /// Forwards to the server but lets it see only the first change of each upload,
    /// so its reply reports fewer processed changes than were sent.
    struct ProcessesOneUpload<'a>(&'a mut InMemorySyncServer);

    impl SyncTransport for ProcessesOneUpload<'_> {
        fn send(&mut self, mut request: SyncRequest) -> Result<SyncResponse, TransportError> {
            if request.endpoint == SyncEndpoint::MediaUploadChanges {
                let raw = crate::framing::decode_body(&request.body, usize::MAX)
                    .map_err(|e| TransportError::Disconnected(e.to_string()))?;
                let changes = crate::media::unzip_uploaded_changes(&raw)
                    .map_err(|e| TransportError::Disconnected(e.to_string()))?;
                let zip = crate::media::zip_files_for_upload(&changes[..1])
                    .map_err(|e| TransportError::Disconnected(e.to_string()))?;
                request.body = crate::framing::encode_body(&zip)
                    .map_err(|e| TransportError::Disconnected(e.to_string()))?;
            }
            self.0.send(request)
        }
    }

    #[test]
    fn unprocessed_uploads_are_resent() -> Result<(), ClientError> {
        let (mut server, ca, cb) = media_server()?;
        let mut ma = InMemoryMediaStore::new();
        for fname in ["a.mp3", "b.mp3", "c.mp3"] {
            ma.put_media(fname, fname.as_bytes())?;
        }
        let (mut sa, mut sb) = (ClientMediaState::default(), ClientMediaState::default());
        ca.sync_media(&mut ProcessesOneUpload(&mut server), &mut ma, &mut sa)?;
        let mut mb = InMemoryMediaStore::new();
        cb.sync_media(&mut server, &mut mb, &mut sb)?;
        assert_eq!(mb.list_media()?, ["a.mp3", "b.mp3", "c.mp3"]);
        Ok(())
    }

    fn sighting(day: i32, cards_left: u32) -> Result<StudyDays, MataError> {
        StudyDays::observed(StudyDayRecord {
            day: StudyDay(day),
            cards_left,
            observed_at_ms: i64::from(day) * 86_400_000,
        })
    }

    #[test]
    fn study_days_meet_on_the_server() -> Result<(), ClientError> {
        // 2023-11-14 UTC: day 19_675.
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = InMemorySyncServer::new(clock.clone(), 9, 1);
        server.add_user("alice", "pw")?;
        let (a, b) = (
            Collection::open_in_memory(&clock)?,
            Collection::open_in_memory(&clock)?,
        );
        let ca = SyncClient::login(&mut server, "alice", "pw", "test-a")?;
        let cb = SyncClient::login(&mut server, "alice", "pw", "test-b")?;

        // A device with nothing yet still learns what the server holds.
        assert_eq!(
            cb.sync_study_days(&mut server, &b)?,
            StudyDaysOutcome::Exchanged { changed: false }
        );
        a.sidecar().merge_study_days(&sighting(19_670, 4)?)?;
        b.sidecar().merge_study_days(&sighting(19_670, 0)?)?;
        b.sidecar().merge_study_days(&sighting(19_674, 2)?)?;
        assert_eq!(
            ca.sync_study_days(&mut server, &a)?,
            StudyDaysOutcome::Exchanged { changed: false }
        );
        assert_eq!(
            cb.sync_study_days(&mut server, &b)?,
            StudyDaysOutcome::Exchanged { changed: false }
        );
        assert_eq!(
            ca.sync_study_days(&mut server, &a)?,
            StudyDaysOutcome::Exchanged { changed: true }
        );
        let held = a.sidecar().study_days()?;
        assert_eq!(held, b.sidecar().study_days()?);
        assert_eq!(
            held.map(|d| d
                .records
                .iter()
                .map(|r| (r.day.0, r.cards_left))
                .collect::<Vec<_>>()),
            Some(vec![(19_670, 0), (19_674, 2)])
        );
        Ok(())
    }

    #[test]
    fn study_days_from_the_future_are_refused() -> Result<(), ClientError> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = InMemorySyncServer::new(clock.clone(), 9, 1);
        server.add_user("alice", "pw")?;
        let col = Collection::open_in_memory(&clock)?;
        let client = SyncClient::login(&mut server, "alice", "pw", "test")?;
        // UTC+14 is already on UTC's tomorrow; the day after has not started anywhere.
        col.sidecar().merge_study_days(&sighting(19_676, 1)?)?;
        assert_eq!(
            client.sync_study_days(&mut server, &col)?,
            StudyDaysOutcome::Exchanged { changed: false }
        );
        col.sidecar().merge_study_days(&sighting(19_677, 1)?)?;
        let refused = client.sync_study_days(&mut server, &col);
        assert!(
            matches!(refused, Err(ClientError::Http { status: 400, .. })),
            "{refused:?}"
        );
        Ok(())
    }

    /// Answers like an Anki server, which routes only `/sync` and `/msync`.
    struct AnkiServer(InMemorySyncServer);

    impl SyncTransport for AnkiServer {
        fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
            if matches!(
                request.endpoint,
                SyncEndpoint::StudyDays | SyncEndpoint::Layer | SyncEndpoint::ReplayCheckpoints
            ) {
                return Ok(SyncResponse::error(&SyncError::NotFound(
                    "route".to_string(),
                )));
            }
            self.0.send(request)
        }
    }

    #[test]
    fn anki_servers_do_not_take_study_days() -> Result<(), ClientError> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = AnkiServer(InMemorySyncServer::new(clock.clone(), 9, 1));
        server.0.add_user("alice", "pw")?;
        let col = Collection::open_in_memory(&clock)?;
        col.sidecar().merge_study_days(&sighting(19_670, 0)?)?;
        let client = SyncClient::login(&mut server, "alice", "pw", "test")?;
        assert_eq!(
            client.sync_study_days(&mut server, &col)?,
            StudyDaysOutcome::Unsupported
        );
        Ok(())
    }

    #[test]
    fn anki_servers_do_not_take_the_layer() -> Result<(), ClientError> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = AnkiServer(InMemorySyncServer::new(clock.clone(), 9, 1));
        server.0.add_user("alice", "pw")?;
        let col = Collection::open_in_memory(&clock)?;
        let client = SyncClient::login(&mut server, "alice", "pw", "test")?;
        assert_eq!(
            client.sync_layer(&mut server, &col, "anki", &clock)?,
            LayerOutcome::Unsupported
        );
        Ok(())
    }

    /// Where Anki demands a full sync after a field is added, Mata devices replay the
    /// change through the server and keep syncing normally, edits on both sides intact.
    #[test]
    fn field_added_on_one_device_syncs_without_a_full_sync() -> Result<(), ClientError> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = InMemorySyncServer::new(clock.clone(), 9, 1);
        server.add_user("alice", "pw")?;
        let mut rng = DeterministicRng::from_seed(5);
        let mut a = Collection::open_in_memory(&clock)?;
        let nt = a.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        let shared = note(&mut a, nt.id, "one", &clock, &mut rng);
        let ca = SyncClient::login(&mut server, "alice", "pw", "test-a")?;
        let cb = SyncClient::login(&mut server, "alice", "pw", "test-b")?;
        ca.full_upload(&mut server, &mut a, &clock)?;
        let mut b = Collection::open_in_memory(&clock)?;
        cb.full_download(&mut server, &mut b)?;

        clock.advance_ms(1_000);
        server.clock = clock.clone();
        a.add_field(nt.id, "Notes", 2, &clock, &mut rng)?;
        // Meanwhile b edits the note in the old layout.
        b.update_note_fields(shared, &["one".to_string(), "back (b)".to_string()], &clock)?;

        let srv = "mem";
        assert!(matches!(
            ca.sync_layer(&mut server, &a, srv, &clock)?,
            LayerOutcome::Exchanged {
                schema_in_sync: true,
                ..
            }
        ));
        assert!(matches!(
            ca.sync(&mut server, &mut a, &clock, &mut rng)?,
            SyncOutcome::Normal { .. } | SyncOutcome::NoChanges
        ));

        // Without the layer, b would be told to full-sync.
        assert!(matches!(
            cb.sync(&mut server, &mut b, &clock, &mut rng),
            Err(ClientError::FullSyncRequired { .. })
        ));
        assert!(matches!(
            cb.sync_layer(&mut server, &b, srv, &clock)?,
            LayerOutcome::Exchanged {
                ops_replayed: 1,
                schema_in_sync: true,
                ..
            }
        ));
        assert!(matches!(
            cb.sync(&mut server, &mut b, &clock, &mut rng)?,
            SyncOutcome::Normal { .. }
        ));
        ca.sync(&mut server, &mut a, &clock, &mut rng)?;
        cb.sync_layer(&mut server, &b, srv, &clock)?;
        ca.sync_layer(&mut server, &a, srv, &clock)?;

        for col in [&a, &b] {
            let n = col
                .get_note(shared)?
                .ok_or_else(|| MataError::NotFound("note".to_string()))?;
            assert_eq!(
                n.fields,
                vec!["one".to_string(), "back (b)".to_string(), String::new()]
            );
            assert_eq!(col.get_notetype(nt.id)?.map(|t| t.fields.len()), Some(3));
        }
        assert!(
            compute_sanity_counts(&a, &clock)?.matches_remote(&compute_sanity_counts(&b, &clock)?)
        );
        // b's edit replaced the version a had: a now holds it in history too.
        assert!(
            a.note_history(shared)?
                .iter()
                .any(|r| r.fields[1] == "back")
        );
        Ok(())
    }

    /// Delivers every `/sync/chunk` twice and answers the second: the client gets the
    /// chunk after the one it asked for, as through a proxy that retried (issue 43).
    struct DuplicatesChunks<'a>(&'a mut InMemorySyncServer);

    impl SyncTransport for DuplicatesChunks<'_> {
        fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
            if request.endpoint == SyncEndpoint::Chunk {
                self.0.handle(SyncRequest {
                    endpoint: request.endpoint,
                    header: request.header.clone(),
                    body: request.body.clone(),
                });
            }
            self.0.send(request)
        }
    }

    /// Delivers the first `/sync/chunk` twice and answers the second, then behaves.
    struct DuplicatesFirstChunk<'a>(&'a mut InMemorySyncServer, bool);

    impl SyncTransport for DuplicatesFirstChunk<'_> {
        fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
            if request.endpoint == SyncEndpoint::Chunk && !self.1 {
                self.1 = true;
                self.0.handle(SyncRequest {
                    endpoint: request.endpoint,
                    header: request.header.clone(),
                    body: request.body.clone(),
                });
            }
            self.0.send(request)
        }
    }

    /// A skipped chunk that held rows new to the client fails sanityCheck2 (the counts
    /// differ); the sync opens one more session, which brings them, instead of failing.
    #[test]
    fn new_rows_a_duplicated_chunk_skipped_come_in_a_second_session() -> Result<(), ClientError> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = InMemorySyncServer::new(clock.clone(), 9, 1);
        server.add_user("alice", "pw")?;
        let mut rng = DeterministicRng::from_seed(5);
        let mut a = Collection::open_in_memory(&clock)?;
        let nt = a.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        note(&mut a, nt.id, "one", &clock, &mut rng);
        let ca = SyncClient::login(&mut server, "alice", "pw", "test-a")?;
        let cb = SyncClient::login(&mut server, "alice", "pw", "test-b")?;
        ca.full_upload(&mut server, &mut a, &clock)?;
        let mut b = Collection::open_in_memory(&clock)?;
        cb.full_download(&mut server, &mut b)?;

        clock.advance_ms(1_000);
        server.clock = clock.clone();
        let added = note(&mut a, nt.id, "two", &clock, &mut rng);
        ca.sync(&mut server, &mut a, &clock, &mut rng)?;

        // Every session skips its chunk: the second one fails too, and the caller hears.
        assert!(matches!(
            cb.sync(&mut DuplicatesChunks(&mut server), &mut b, &clock, &mut rng),
            Err(ClientError::SanityCheckFailed(_))
        ));
        assert!(b.get_note(added)?.is_none());
        assert!(matches!(
            cb.sync(
                &mut DuplicatesFirstChunk(&mut server, false),
                &mut b,
                &clock,
                &mut rng
            )?,
            SyncOutcome::Normal { .. }
        ));
        assert!(b.get_note(added)?.is_some());
        assert!(
            compute_sanity_counts(&a, &clock)?.matches_remote(&compute_sanity_counts(&b, &clock)?)
        );
        Ok(())
    }

    /// Anki Sync v11 cannot notice a duplicated chunk; the check after the sync finds
    /// the rows it skipped and one more sync brings them.
    #[test]
    fn rows_a_duplicated_chunk_skipped_are_repaired() -> Result<(), ClientError> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = InMemorySyncServer::new(clock.clone(), 9, 1);
        server.add_user("alice", "pw")?;
        let mut rng = DeterministicRng::from_seed(5);
        let mut a = Collection::open_in_memory(&clock)?;
        let nt = a.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        let shared = note(&mut a, nt.id, "one", &clock, &mut rng);
        let ca = SyncClient::login(&mut server, "alice", "pw", "test-a")?;
        let cb = SyncClient::login(&mut server, "alice", "pw", "test-b")?;
        ca.full_upload(&mut server, &mut a, &clock)?;
        let mut b = Collection::open_in_memory(&clock)?;
        cb.full_download(&mut server, &mut b)?;

        clock.advance_ms(1_000);
        server.clock = clock.clone();
        let edited = vec!["one".to_string(), "back (a)".to_string()];
        a.update_note_fields(shared, &edited, &clock)?;
        ca.sync(&mut server, &mut a, &clock, &mut rng)?;
        let fields = |col: &Collection| -> Result<Vec<String>, ClientError> {
            Ok(col
                .get_note(shared)?
                .ok_or_else(|| MataError::NotFound("note".to_string()))?
                .fields)
        };

        assert!(matches!(
            cb.sync(&mut DuplicatesChunks(&mut server), &mut b, &clock, &mut rng)?,
            SyncOutcome::Normal { .. }
        ));
        assert_ne!(fields(&b)?, edited, "the duplicated chunk went unnoticed");
        let LayerOutcome::Exchanged { rows_repaired, .. } =
            cb.sync_layer_after_sync(&mut server, &b, "mem", &clock)?
        else {
            return Err(ClientError::Refused("not a Mata server".to_string()));
        };
        assert!(rows_repaired > 0);
        assert!(matches!(
            cb.sync(&mut server, &mut b, &clock, &mut rng)?,
            SyncOutcome::Normal { .. }
        ));
        assert_eq!(fields(&b)?, edited);
        // Both sides agree again: the next check repairs nothing.
        assert!(matches!(
            cb.sync_layer_after_sync(&mut server, &b, "mem", &clock)?,
            LayerOutcome::Exchanged {
                rows_repaired: 0,
                ..
            }
        ));
        assert!(matches!(
            ca.sync_layer_after_sync(&mut server, &a, "mem", &clock)?,
            LayerOutcome::Exchanged {
                rows_repaired: 0,
                ..
            }
        ));
        Ok(())
    }

    fn replay_checkpoint(revlog_id: i64) -> mata_core::ReplayCheckpoint {
        mata_core::ReplayCheckpoint {
            revlog_id,
            new_count: 3,
            learn_count: 1,
            review_count: 20,
            borderline: 0,
            utc_offset_secs: 3600,
            paused_decks: vec![5],
            history_count: 40,
            history_hash: "ab".repeat(32),
            inputs_hash: "cd".repeat(32),
            model_hash: "ef".repeat(32),
            backend: "metal".to_string(),
        }
    }

    /// Counts the requests that reach the server.
    struct Counting<'a>(&'a mut InMemorySyncServer, usize);

    impl SyncTransport for Counting<'_> {
        fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
            self.1 += 1;
            self.0.send(request)
        }
    }

    #[test]
    fn replay_checkpoints_reach_the_server_in_chunks() -> Result<(), ClientError> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = InMemorySyncServer::new(clock.clone(), 9, 1);
        server.add_user("alice", "pw")?;
        let client = SyncClient::login(&mut server, "alice", "pw", "test")?;
        let one = serde_json::to_vec(&replay_checkpoint(1)).map_err(MataError::from)?;
        // Enough for two requests.
        let n = crate::SYNC_CHUNK_BYTES_MAX / one.len() + 1;
        let sent: Vec<_> = (1..=n as i64)
            .map(|i| replay_checkpoint(1_700_000_000_000 + i))
            .collect();
        let mut counting = Counting(&mut server, 0);
        assert_eq!(
            client.send_replay_checkpoints(&mut counting, &sent)?,
            ReplayCheckpointsOutcome::Stored
        );
        assert_eq!(counting.1, 2);
        // A resend after a lost reply stores nothing twice.
        assert_eq!(
            client.send_replay_checkpoints(&mut server, &sent[..3])?,
            ReplayCheckpointsOutcome::Stored
        );
        let held = server
            .user_mut("alice")?
            .col
            .sidecar()
            .replay_checkpoints()?;
        assert_eq!(held, sent);
        // Nothing to send sends nothing.
        let mut counting = Counting(&mut server, 0);
        client.send_replay_checkpoints(&mut counting, &[])?;
        assert_eq!(counting.1, 0);
        Ok(())
    }

    #[test]
    fn malformed_replay_checkpoints_are_refused() -> Result<(), ClientError> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = InMemorySyncServer::new(clock.clone(), 9, 1);
        server.add_user("alice", "pw")?;
        let client = SyncClient::login(&mut server, "alice", "pw", "test")?;
        let bad = mata_core::ReplayCheckpoint {
            paused_decks: vec![9, 2],
            ..replay_checkpoint(1_700_000_000_001)
        };
        let refused = client
            .send_replay_checkpoints(&mut server, &[replay_checkpoint(1_700_000_000_000), bad]);
        assert!(
            matches!(refused, Err(ClientError::Http { status: 400, .. })),
            "{refused:?}"
        );
        assert!(
            server
                .user_mut("alice")?
                .col
                .sidecar()
                .replay_checkpoints()?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn anki_servers_do_not_take_replay_checkpoints() -> Result<(), ClientError> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = AnkiServer(InMemorySyncServer::new(clock.clone(), 9, 1));
        server.0.add_user("alice", "pw")?;
        let client = SyncClient::login(&mut server, "alice", "pw", "test")?;
        assert_eq!(
            client.send_replay_checkpoints(&mut server, &[replay_checkpoint(1_700_000_000_000)])?,
            ReplayCheckpointsOutcome::Unsupported
        );
        Ok(())
    }
}

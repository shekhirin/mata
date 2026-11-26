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
        if header.host_key.is_empty() {
            return Err(SyncError::Unauthorized);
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
    use crate::client::{ClientError, ClientMediaState, SyncClient, SyncOutcome};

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
        ca.full_upload(&mut server, &mut a)?;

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
}

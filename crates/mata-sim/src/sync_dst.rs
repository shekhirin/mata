//! Multi-device Sync v11 + Media Sync DST.
//!
//! Several devices sync their own collections through the server's real
//! request path (`mata_sync::memory::InMemorySyncServer`) over a
//! fault-injecting [`SyncTransport`]: dropped requests and responses,
//! duplicated deliveries, stale replays of session requests, and server
//! restarts that lose in-flight sessions. The server's collection is also
//! written through the AnkiConnect dispatcher, and devices interleave reviews
//! and LIFO undo with syncs. Every seed must converge to identical state.

use std::fmt::Write as _;

use mata_ankiconnect::{
    AnkiConnectConfig, AnkiConnectContext, AnkiConnectDispatcher, AnkiConnectRequest,
    MockMediaSourceFetcher,
};
use mata_core::collection::TemplateSpec;
use mata_core::{
    Clock, Collection, DeterministicClock, DeterministicRng, InMemoryMediaStore, MediaStore,
    NewNote, Rng,
};
use mata_scheduler::synthetic::synthetic_bundle;
use mata_scheduler::{
    ComputeBackend, CpuBackend, ModelBundle, Rating, RwkvEngine, SchedTiming, SchedulerConfig,
    SchedulingMode, canonical_history, query_card, rank_instant, review_card,
};
use mata_sync::client::{ClientError, ClientMediaState, SyncClient, SyncTransport, TransportError};
use mata_sync::collection::{CLOCK_SKEW_SECS_MAX, read_markers};
use mata_sync::memory::InMemorySyncServer;
use mata_sync::{SyncEndpoint, SyncRequest, SyncResponse};
use std::sync::OnceLock;

const USER: &str = "sim";
const PASSWORD: &str = "sim-password";
const CLIENT_VERSION: &str = "mata-sim";
/// The DST exercises the protocol, not the KDF; one PBKDF2 round keeps it fast.
const SIM_PASSWORD_ITERATIONS: u32 = 1;
const DEVICES: usize = 3;
const ROUNDS: usize = 36;
/// Retries per sync under faults before the network is healed.
const SYNC_ATTEMPTS_MAX: usize = 10;
/// Simulated time per operation. Device clocks carry distinct millisecond
/// offsets below this step, so their timestamp-derived ids never collide.
const STEP_MS: i64 = 1_000;
const BASE_MS: i64 = 1_700_000_000_000;
const MS_PER_SEC: i64 = 1_000;
/// Trailing trace lines included in a failure report.
const TRACE_TAIL_LINES: usize = 80;

/// Per-mille probabilities of each fault per request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FaultRates {
    pub drop_request: u64,
    pub drop_response: u64,
    pub duplicate: u64,
    pub stale_replay: u64,
    pub server_restart: u64,
}

impl FaultRates {
    pub const NONE: Self = Self {
        drop_request: 0,
        drop_response: 0,
        duplicate: 0,
        stale_replay: 0,
        server_restart: 0,
    };
    pub const HOSTILE: Self = Self {
        drop_request: 50,
        drop_response: 50,
        duplicate: 40,
        stale_replay: 60,
        server_restart: 15,
    };
}

fn roll(rng: &mut DeterministicRng, per_mille: u64) -> bool {
    per_mille > 0 && rng.next_range_u64(1000) < per_mille
}

/// Requests whose redelivery the protocol can tell apart or absorb. `chunk`
/// is a cursor read whose body is always `{}`: a redelivered one is
/// indistinguishable from the request for the next chunk, so any server
/// (upstream's included) would silently skip a chunk. Its lost responses are
/// still exercised by dropped responses, which restart the session.
fn redeliverable(endpoint: SyncEndpoint) -> bool {
    endpoint != SyncEndpoint::Chunk
}

/// Full uploads/downloads and media uploads replace state and are never
/// replayed later (no client resends those either); other requests are
/// guarded by a session key or are read-only.
fn state_replacing(endpoint: SyncEndpoint) -> bool {
    matches!(
        endpoint,
        SyncEndpoint::HostKey
            | SyncEndpoint::Upload
            | SyncEndpoint::Download
            | SyncEndpoint::MediaUploadChanges
    )
}

/// Which deliberate defect a canary run injects into the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mutation {
    None,
    /// Acknowledges `applyChunk` without delivering it (silent data loss).
    SwallowApplyChunk,
    /// Scores with an RWKV engine that skipped syncing after pulling a peer's review
    /// (stale recurrent state).
    StaleRwkvEngine,
}

pub struct FaultyNetwork<'a> {
    pub server: &'a mut InMemorySyncServer,
    pub rng: &'a mut DeterministicRng,
    pub rates: FaultRates,
    pub mutation: Mutation,
    stale: Option<SyncRequest>,
    /// Event log, reported only when a scenario fails.
    pub trace: &'a mut Vec<String>,
}

impl<'a> FaultyNetwork<'a> {
    pub fn new(
        server: &'a mut InMemorySyncServer,
        rng: &'a mut DeterministicRng,
        rates: FaultRates,
        mutation: Mutation,
        trace: &'a mut Vec<String>,
    ) -> Self {
        Self {
            server,
            rng,
            rates,
            mutation,
            stale: None,
            trace,
        }
    }
}

impl SyncTransport for FaultyNetwork<'_> {
    fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
        let skey = request
            .header
            .as_ref()
            .map(|h| h.session_key.chars().take(6).collect::<String>())
            .unwrap_or_default();
        let label = format!("{} s={skey}", request.endpoint.path());
        if self.mutation == Mutation::SwallowApplyChunk
            && request.endpoint == SyncEndpoint::ApplyChunk
        {
            return Ok(SyncResponse::ok(b"null"));
        }
        if roll(self.rng, self.rates.server_restart) {
            self.trace.push("  server restart".to_string());
            self.server.restart();
        }
        if roll(self.rng, self.rates.stale_replay)
            && let Some(old) = self.stale.take()
        {
            let status = self.server.handle(old.clone()).status;
            self.trace.push(format!(
                "  stale replay {} -> {status}",
                old.endpoint.path()
            ));
        }
        // `redeliverable` is checked after the roll so that excluding an
        // endpoint leaves the rest of a seed's fault stream unchanged.
        if !state_replacing(request.endpoint)
            && roll(self.rng, self.rates.stale_replay)
            && redeliverable(request.endpoint)
        {
            self.stale = Some(request.clone());
        }
        if roll(self.rng, self.rates.drop_request) {
            self.trace.push(format!("  {label}: request dropped"));
            return Err(TransportError::Disconnected("request dropped".to_string()));
        }
        let mut response = self.server.handle(request.clone());
        if roll(self.rng, self.rates.duplicate) && redeliverable(request.endpoint) {
            self.trace.push(format!(
                "  {label}: duplicated (first -> {})",
                response.status
            ));
            response = self.server.handle(request);
        }
        if roll(self.rng, self.rates.drop_response) {
            self.trace
                .push(format!("  {label}: -> {} response lost", response.status));
            return Err(TransportError::Disconnected("response lost".to_string()));
        }
        self.trace
            .push(format!("  {label}: -> {}", response.status));
        Ok(response)
    }
}

struct Device {
    col: Collection,
    clock: DeterministicClock,
    skew_ms: i64,
    rng: DeterministicRng,
    client: Option<SyncClient>,
    media: InMemoryMediaStore,
    media_state: ClientMediaState,
    notetype_id: i64,
    reviewed_since_sync: bool,
    /// Long-lived RWKV-Instant engine, advanced incrementally like an app session.
    engine: RwkvEngine,
}

struct World {
    clock: DeterministicClock,
    server: InMemorySyncServer,
    net_rng: DeterministicRng,
    op_rng: DeterministicRng,
    devices: Vec<Device>,
    rates: FaultRates,
    mutation: Mutation,
    words: u64,
    trace: Vec<String>,
}

fn err<E: std::fmt::Display>(ctx: &str) -> impl FnOnce(E) -> String + '_ {
    move |e| format!("{ctx}: {e}")
}

impl World {
    fn new(seed: u64, rates: FaultRates, mutation: Mutation) -> Result<Self, String> {
        let clock = DeterministicClock::new(BASE_MS);
        let mut server =
            InMemorySyncServer::new(clock.clone(), seed ^ 0x5eed, SIM_PASSWORD_ITERATIONS);
        server.add_user(USER, PASSWORD).map_err(err("add user"))?;
        let mut devices = Vec::with_capacity(DEVICES);
        for idx in 0..DEVICES {
            // Distinct sub-step offsets (never 0, which is the server's). Anki ids
            // are millisecond timestamps bumped past the largest id seen, so a
            // device lagging whole seconds behind would mint ids that collide
            // with peers' in this frozen-clock world; large skew is covered by
            // `check_clock_skew_refused` instead.
            let idx_i64 = i64::try_from(idx).map_err(err("device index"))?;
            let skew_ms = (idx_i64 + 1) * 10;
            let device_clock = DeterministicClock::new(clock.now_epoch_ms() + skew_ms);
            devices.push(Device {
                col: Collection::open_in_memory(&device_clock).map_err(err("open device"))?,
                clock: device_clock,
                skew_ms,
                rng: DeterministicRng::from_seed(seed.wrapping_mul(31).wrapping_add(idx as u64)),
                client: None,
                media: InMemoryMediaStore::new(),
                media_state: ClientMediaState::default(),
                notetype_id: 0,
                reviewed_since_sync: false,
                engine: RwkvEngine::new(sim_bundle()?).map_err(err("rwkv engine"))?,
            });
        }
        Ok(Self {
            clock,
            server,
            net_rng: DeterministicRng::from_seed(seed ^ 0xfa17),
            op_rng: DeterministicRng::from_seed(seed ^ 0x0b5),
            devices,
            rates,
            mutation,
            words: 0,
            trace: Vec::new(),
        })
    }

    fn tick(&mut self) {
        self.clock.advance_ms(STEP_MS);
        self.server.clock = self.clock.clone();
        for dev in &mut self.devices {
            dev.clock = DeterministicClock::new(self.clock.now_epoch_ms() + dev.skew_ms);
        }
    }

    fn next_word(&mut self) -> String {
        self.words += 1;
        format!("w{}", self.words)
    }

    /// Runs `op` under faults, retrying; then once more on a healed network,
    /// where it must succeed.
    fn with_retries<T>(
        &mut self,
        idx: usize,
        what: &str,
        mut op: impl FnMut(&mut Device, &mut dyn SyncTransport) -> Result<T, ClientError>,
    ) -> Result<T, String> {
        let Self {
            server,
            net_rng,
            devices,
            rates,
            mutation,
            trace,
            ..
        } = self;
        trace.push(format!("device {idx} {what}"));
        let dev = &mut devices[idx];
        for _ in 0..SYNC_ATTEMPTS_MAX {
            let mut net = FaultyNetwork::new(server, net_rng, *rates, *mutation, trace);
            match op(dev, &mut net) {
                Ok(v) => return Ok(v),
                Err(ClientError::Refused(msg)) => return Err(format!("{what}: refused: {msg}")),
                Err(ClientError::FullSyncRequired { .. }) => {
                    return Err(format!("{what}: unexpected full sync requirement"));
                }
                Err(_) => continue,
            }
        }
        let mut net = FaultyNetwork::new(server, net_rng, FaultRates::NONE, *mutation, trace);
        op(dev, &mut net).map_err(|e| format!("device {idx} {what} on healed network: {e:?}"))
    }

    fn setup(&mut self) -> Result<(), String> {
        for idx in 0..DEVICES {
            let client = self.with_retries(idx, "login", |_, net| {
                SyncClient::login(net, USER, PASSWORD, CLIENT_VERSION)
            })?;
            self.devices[idx].client = Some(client);
        }

        let dev0 = &mut self.devices[0];
        let nt = dev0
            .col
            .create_notetype(
                "Basic",
                &["Front".to_string(), "Back".to_string()],
                &[TemplateSpec {
                    name: "Card 1".to_string(),
                    qfmt: "{{Front}}".to_string(),
                    afmt: "{{Back}}".to_string(),
                }],
                &dev0.clock,
            )
            .map_err(err("create notetype"))?;
        dev0.notetype_id = nt.id;
        for _ in 0..2 {
            let word = self.next_word();
            self.add_note(0, &word)?;
            self.tick();
        }
        self.with_retries(0, "full upload", |dev, net| {
            let client = dev.client.as_ref().ok_or(ClientError::MediaSanityFailed)?;
            client.full_upload(net, &mut dev.col)
        })?;
        for idx in 1..DEVICES {
            self.with_retries(idx, "full download", |dev, net| {
                let client = dev.client.as_ref().ok_or(ClientError::MediaSanityFailed)?;
                client.full_download(net, &mut dev.col)
            })?;
            self.devices[idx].notetype_id = nt.id;
        }
        Ok(())
    }

    fn add_note(&mut self, idx: usize, word: &str) -> Result<(), String> {
        let dev = &mut self.devices[idx];
        let fields = vec![word.to_string(), format!("dev{idx}")];
        dev.col
            .add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id: dev.notetype_id,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: true,
                },
                &dev.clock,
                &mut dev.rng,
            )
            .map_err(err("add note"))?;
        Ok(())
    }

    fn random_id(&mut self, idx: usize, sql: &str) -> Result<Option<i64>, String> {
        let ids: Vec<i64> = {
            let conn = self.devices[idx].col.anki_connection();
            let mut stmt = conn.prepare(sql).map_err(err("prepare"))?;
            let rows = stmt.query_map([], |r| r.get(0)).map_err(err("query"))?;
            rows.collect::<Result<_, _>>().map_err(err("rows"))?
        };
        if ids.is_empty() {
            return Ok(None);
        }
        let pick = self.op_rng.next_range_u64(ids.len() as u64);
        Ok(usize::try_from(pick).ok().and_then(|i| ids.get(i).copied()))
    }

    /// An RWKV-Instant review: half the time the card the ranking puts first (lowest
    /// predicted recall), otherwise a random one, with a random rating. The device's
    /// long-lived engine advances incrementally; peers' reviews arrive through sync.
    fn review(&mut self, idx: usize, undo: bool) -> Result<(), String> {
        let Some(random_card) = self.random_id(idx, "SELECT id FROM cards ORDER BY id")? else {
            return Ok(());
        };
        let by_rank = self.op_rng.next_range_u64(2) == 0;
        let rating =
            Rating::ALL[usize::try_from(self.op_rng.next_range_u64(4)).map_err(err("rating"))?];
        let cpu = sim_cpu()?;
        let config = SchedulerConfig::default();
        let dev = &mut self.devices[idx];
        let now = dev.clock.now_epoch_ms();
        let card_id = if by_rank {
            // Rank a seeded sample: exercises RWKV-Instant ordering without scoring the
            // whole deck on every review (forward passes dominate the sweep at opt-level 0).
            let all = card_ids(&dev.col)?;
            let mut cards: Vec<i64> = (0..RANK_SAMPLE.min(all.len()))
                .map(|i| {
                    all[(i * 7 + usize::try_from(random_card.unsigned_abs() % 101).unwrap_or(0))
                        % all.len()]
                })
                .collect();
            cards.sort_unstable();
            cards.dedup();
            rank_instant(&dev.col, &mut dev.engine, cpu, &cards, now, &config)
                .map_err(err("rank"))?
                .first()
                .map_or(random_card, |s| s.card_id)
        } else {
            random_card
        };
        let card = dev
            .col
            .get_card(card_id)
            .map_err(err("get card"))?
            .ok_or("card vanished")?;
        self.trace
            .push(format!("  rwkv review card {card_id} {rating:?}"));
        review_card(
            &mut dev.col,
            &mut dev.engine,
            SchedulingMode::RwkvInstant,
            card_id,
            rating,
            now,
            1_000,
            &config,
        )
        .map_err(err("rwkv review"))?;
        dev.reviewed_since_sync = true;
        if undo {
            let undone = dev.col.undo_last_review().map_err(err("undo"))?;
            if undone.restored_card.id != card_id || undone.restored_card.reps != card.reps {
                return Err(format!(
                    "LIFO undo restored card {} (reps {}), expected {card_id} (reps {})",
                    undone.restored_card.id, undone.restored_card.reps, card.reps
                ));
            }
        }
        Ok(())
    }

    fn server_ankiconnect_add(&mut self) -> Result<(), String> {
        let word = self.next_word();
        let InMemorySyncServer {
            clock, rng, users, ..
        } = &mut self.server;
        let Some(user) = users.get_mut(USER) else {
            return Ok(());
        };
        let req = AnkiConnectRequest::from_value(&serde_json::json!({
            "action": "addNote",
            "version": 6,
            "params": {"note": {
                "deckName": "Default",
                "modelName": "Basic",
                "fields": {"Front": word, "Back": "server"},
                "options": {"allowDuplicate": true}
            }}
        }))
        .map_err(err("ankiconnect request"))?;
        let fetcher = MockMediaSourceFetcher::new();
        let config = AnkiConnectConfig::default();
        let media = &mut user.media;
        let resp = user
            .sync
            .run_local_op(&mut user.col, &*clock, |col| {
                let mut ctx = AnkiConnectContext {
                    col,
                    media,
                    clock: &*clock,
                    rng,
                    fetcher: &fetcher,
                    gui_hooks: None,
                    sync_trigger: None,
                    config: &config,
                };
                AnkiConnectDispatcher::dispatch(&mut ctx, &req, None)
            })
            .map_err(err("ankiconnect local op"))?;
        match resp.error {
            None => Ok(()),
            Some(e) => Err(format!("server AnkiConnect addNote failed: {e}")),
        }
    }

    fn sync(&mut self, idx: usize) -> Result<(), String> {
        self.with_retries(idx, "sync", |dev, net| {
            let client = dev.client.as_ref().ok_or(ClientError::MediaSanityFailed)?;
            client.sync(net, &mut dev.col, &dev.clock, &mut dev.rng)
        })?;
        let dev = &mut self.devices[idx];
        // A sync is a hard undo boundary: reviews that reached peers can no
        // longer be retracted locally.
        if dev.reviewed_since_sync && dev.col.undo_last_review().is_ok() {
            return Err(format!(
                "device {idx}: undo succeeded across a sync boundary"
            ));
        }
        dev.reviewed_since_sync = false;
        self.with_retries(idx, "media sync", |dev, net| {
            let client = dev.client.as_ref().ok_or(ClientError::MediaSanityFailed)?;
            client.sync_media(net, &mut dev.media, &mut dev.media_state)
        })
    }

    fn step(&mut self) -> Result<(), String> {
        self.tick();
        let idx =
            usize::try_from(self.op_rng.next_range_u64(DEVICES as u64)).map_err(err("idx"))?;
        let op = self.op_rng.next_range_u64(10);
        self.trace.push(format!("op {op} device {idx}"));
        match op {
            0 | 1 => {
                let word = self.next_word();
                self.add_note(idx, &word)
            }
            2 => {
                if let Some(nid) = self.random_id(idx, "SELECT id FROM notes ORDER BY id")? {
                    let word = self.next_word();
                    let dev = &mut self.devices[idx];
                    dev.col
                        .update_note_fields(nid, &[word, format!("edit{idx}")], &dev.clock)
                        .map_err(err("edit note"))?;
                }
                Ok(())
            }
            3 => {
                if let Some(nid) = self.random_id(idx, "SELECT id FROM notes ORDER BY id")? {
                    self.trace.push(format!("  delete note {nid}"));
                    let dev = &mut self.devices[idx];
                    dev.col
                        .delete_notes(&[nid], &dev.clock)
                        .map_err(err("delete note"))?;
                }
                Ok(())
            }
            4 => {
                let undo = self.op_rng.next_range_u64(3) == 0;
                self.review(idx, undo)
            }
            5 => self.server_ankiconnect_add(),
            6 => {
                let n = self.op_rng.next_range_u64(4);
                let dev = &mut self.devices[idx];
                let fname = format!("m{n}.mp3");
                if dev.media.get_media(&fname).map_err(err("media"))?.is_some()
                    && n.is_multiple_of(2)
                {
                    dev.media
                        .delete_media(&fname)
                        .map_err(err("media delete"))?;
                } else {
                    let data = format!("dev{idx}-{}", self.words);
                    dev.media
                        .put_media(&fname, data.as_bytes())
                        .map_err(err("media put"))?;
                }
                Ok(())
            }
            _ => self.sync(idx),
        }
    }

    fn run(&mut self) -> Result<(), String> {
        self.setup()?;
        for _ in 0..ROUNDS {
            self.step()?;
        }
        self.converge()?;
        if self.mutation == Mutation::StaleRwkvEngine {
            // Guarantee device 0 pulls a peer's review after its engine last advanced,
            // while every collection still converges.
            for (idx, op) in [
                (0, "review"),
                (0, "sync"),
                (1, "review"),
                (1, "sync"),
                (0, "sync"),
                (2, "sync"),
            ] {
                self.tick();
                if op == "review" {
                    self.review(idx, false)?;
                } else {
                    self.sync(idx)?;
                }
            }
        }
        Ok(())
    }

    /// Heals the network and syncs everyone until changes have propagated.
    fn converge(&mut self) -> Result<(), String> {
        self.rates = FaultRates::NONE;
        for _ in 0..2 {
            for idx in 0..DEVICES {
                self.tick();
                self.sync(idx)?;
            }
        }
        Ok(())
    }
}

/// Stable textual fingerprint of a collection's synced content.
pub fn fingerprint(col: &Collection) -> Result<String, String> {
    let conn = col.anki_connection();
    let mut out = String::new();
    for (label, sql) in [
        (
            "notes",
            "SELECT id || ':' || guid || ':' || mid || ':' || flds || ':' || tags FROM notes ORDER BY id",
        ),
        (
            "cards",
            "SELECT id || ':' || nid || ':' || did || ':' || ord || ':' || type || ':' || queue || ':' || due || ':' || ivl || ':' || reps FROM cards ORDER BY id",
        ),
        (
            "revlog",
            "SELECT id || ':' || cid || ':' || ease FROM revlog ORDER BY id",
        ),
        ("decks", "SELECT id || ':' || name FROM decks ORDER BY id"),
        (
            "notetypes",
            "SELECT id || ':' || name FROM notetypes ORDER BY id",
        ),
    ] {
        let mut stmt = conn.prepare(sql).map_err(err("fingerprint"))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(err("fingerprint"))?;
        let _ = write!(out, "[{label}]");
        for row in rows {
            let _ = write!(out, "{};", row.map_err(err("fingerprint row"))?);
        }
    }
    Ok(out)
}

fn media_fingerprint(store: &dyn MediaStore) -> Result<String, String> {
    let mut out = String::new();
    for name in store.list_media().map_err(err("list media"))? {
        let data = store
            .get_media(&name)
            .map_err(err("get media"))?
            .unwrap_or_default();
        let _ = write!(out, "{name}={};", String::from_utf8_lossy(&data));
    }
    Ok(out)
}

/// Runs one seeded multi-device scenario; returns the converged fingerprint.
pub fn run_scenario(seed: u64, rates: FaultRates, mutation: Mutation) -> Result<String, String> {
    let mut world = World::new(seed, rates, mutation)?;
    let outcome = world.run();
    if let Err(e) = outcome {
        let tail = world.trace.len().saturating_sub(TRACE_TAIL_LINES);
        return Err(format!(
            "seed {seed}: {e}\nlast events:\n{}",
            world.trace[tail..].join("\n")
        ));
    }

    let server_user = world
        .server
        .users
        .get(USER)
        .ok_or("server has no collection for the sim user")?;
    let expected = fingerprint(&server_user.col)?;
    let expected_media = media_fingerprint(&server_user.media)?;
    for (idx, dev) in world.devices.iter().enumerate() {
        let got = fingerprint(&dev.col)?;
        if got != expected {
            return Err(format!(
                "seed {seed}: device {idx} diverged from server\n device: {got}\n server: {expected}"
            ));
        }
        let got_media = media_fingerprint(&dev.media)?;
        if got_media != expected_media {
            return Err(format!(
                "seed {seed}: device {idx} media diverged: {got_media} vs {expected_media}"
            ));
        }
        let markers = read_markers(&dev.col).map_err(err("markers"))?;
        let server_markers = read_markers(&server_user.col).map_err(err("markers"))?;
        // A device's usn is the server usn it last synced at; it can lag but
        // never lead.
        if markers.usn > server_markers.usn {
            return Err(format!(
                "seed {seed}: device {idx} usn {} is ahead of server usn {}",
                markers.usn, server_markers.usn
            ));
        }
    }
    let rwkv = check_rwkv_convergence(&mut world, seed)?;
    Ok(format!("{expected}|{expected_media}|{rwkv}"))
}

/// Recurrent RWKV state is a pure function of revlog, so once collections converge every
/// device must score every card bit-identically to a from-scratch replay of the server's
/// revlog: through its long-lived incrementally advanced engine and through a fresh engine
/// that resumes from the device's sidecar cache.
fn check_rwkv_convergence(world: &mut World, seed: u64) -> Result<String, String> {
    let now = world.clock.now_epoch_ms() + STEP_MS;
    let bundle = sim_bundle()?;
    let server_col = &world
        .server
        .users
        .get(USER)
        .ok_or("server has no collection for the sim user")?
        .col;
    let timing = SchedTiming::for_collection(server_col, now, 4, 0).map_err(err("timing"))?;
    let mut replayed = RwkvEngine::new(bundle).map_err(err("engine"))?;
    replayed
        .replay(
            &canonical_history(server_col).map_err(err("history"))?,
            &timing,
        )
        .map_err(err("replay"))?;
    let expected = rwkv_scores(server_col, &mut replayed, now, false)?;
    for (idx, dev) in world.devices.iter_mut().enumerate() {
        let stale = world.mutation == Mutation::StaleRwkvEngine && idx == 0;
        let live = rwkv_scores(&dev.col, &mut dev.engine, now, !stale)?;
        let mut fresh = RwkvEngine::new(bundle).map_err(err("engine"))?;
        let resumed = rwkv_scores(&dev.col, &mut fresh, now, true)?;
        for (label, got) in [("live engine", &live), ("sidecar-resumed engine", &resumed)] {
            if got != &expected {
                return Err(format!(
                    "seed {seed}: device {idx} RWKV {label} diverged from a replay of the server revlog"
                ));
            }
        }
    }
    Ok(format!("{expected:?}"))
}

const SIM_RWKV_SEED: u64 = 2026;
/// Candidates ranked per RWKV-Instant review in the DST.
const RANK_SAMPLE: usize = 4;

/// A Tiny synthetic bundle in the exact anki-rwkv export format (random weights: the DST
/// checks state plumbing and determinism, not learned behaviour).
fn sim_bundle() -> Result<&'static ModelBundle, String> {
    static BUNDLE: OnceLock<Result<ModelBundle, String>> = OnceLock::new();
    BUNDLE
        .get_or_init(|| {
            let syn = synthetic_bundle(SIM_RWKV_SEED, 1);
            ModelBundle::from_parts(&syn.architecture_json, &syn.manifest_json, &syn.weights_f32)
                .map_err(|e| format!("sim RWKV bundle: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// The CPU scorer for [`sim_bundle`], built once: decoding the weights dominates otherwise.
fn sim_cpu() -> Result<&'static CpuBackend, String> {
    static CPU: OnceLock<Result<CpuBackend, String>> = OnceLock::new();
    CPU.get_or_init(|| CpuBackend::new(sim_bundle()?).map_err(|e| format!("sim RWKV backend: {e}")))
        .as_ref()
        .map_err(Clone::clone)
}

fn card_ids(col: &Collection) -> Result<Vec<i64>, String> {
    let conn = col.anki_connection();
    let mut stmt = conn
        .prepare("SELECT id FROM cards ORDER BY id")
        .map_err(err("cards"))?;
    let rows = stmt.query_map([], |r| r.get(0)).map_err(err("cards"))?;
    rows.collect::<Result<_, _>>().map_err(err("cards"))
}

type ScoreBits = Vec<(i64, u32, [u32; 4])>;

/// Scores every card at `now`; `sync = false` uses the engine as-is (stale-state canary).
fn rwkv_scores(
    col: &Collection,
    engine: &mut RwkvEngine,
    now: i64,
    sync: bool,
) -> Result<ScoreBits, String> {
    let timing = SchedTiming::for_collection(col, now, 4, 0).map_err(err("timing"))?;
    if sync {
        engine.sync(col, &timing).map_err(err("engine sync"))?;
    }
    let mut rows = Vec::new();
    for card_id in card_ids(col)? {
        let (_, query) = query_card(col, card_id).map_err(err("query card"))?;
        rows.push(
            engine
                .query(col, &query, now, &timing)
                .map_err(err("query"))?,
        );
    }
    let scores = sim_cpu()?.score(&rows).map_err(err("score"))?;
    Ok(scores
        .iter()
        .map(|s| {
            (
                s.card_id,
                s.retrievability.to_bits(),
                s.button_probabilities.map(f32::to_bits),
            )
        })
        .collect())
}

/// Seed-sweep entry: hostile network, convergence, determinism, and the
/// clock-skew guard.
pub fn run_multi_device_sync(seed: u64) -> Result<(), String> {
    let first = run_scenario(seed, FaultRates::HOSTILE, Mutation::None)?;
    let second = run_scenario(seed, FaultRates::HOSTILE, Mutation::None)?;
    if first != second {
        return Err(format!(
            "seed {seed}: identical seeds produced different converged state"
        ));
    }
    check_clock_skew_refused(seed)
}

/// A device whose clock is off by more than the protocol tolerance must be
/// refused rather than allowed to stamp rows with a wrong time.
fn check_clock_skew_refused(seed: u64) -> Result<(), String> {
    let clock = DeterministicClock::new(BASE_MS);
    let mut server = InMemorySyncServer::new(clock.clone(), seed, SIM_PASSWORD_ITERATIONS);
    server.add_user(USER, PASSWORD).map_err(err("add user"))?;
    let client =
        SyncClient::login(&mut server, USER, PASSWORD, CLIENT_VERSION).map_err(err("login"))?;
    let mut skewed = clock.clone();
    skewed.advance_ms((CLOCK_SKEW_SECS_MAX + 1) * MS_PER_SEC);
    let mut col = Collection::open_in_memory(&skewed).map_err(err("open"))?;
    let mut rng = DeterministicRng::from_seed(seed);
    match client.sync(&mut server, &mut col, &skewed, &mut rng) {
        Err(ClientError::Refused(_)) => Ok(()),
        other => Err(format!(
            "seed {seed}: skewed clock was not refused: {other:?}"
        )),
    }
}

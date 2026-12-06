//! The Mata layer (`mata_core::format`) between three devices and a Mata sync server,
//! over a link that loses requests and replies, duplicates them, and restarts the server.
//! Devices edit fields and tags concurrently, one adds fields (a schema change Anki
//! would answer with a full sync), and all set field kinds and link notes. Each sync is
//! what the apps do: the Anki sync, the layer exchange plus a retry when Anki demands a
//! full sync, and the layer exchange again afterwards.
//!
//! Invariants, once every device has synced without loss: no full sync was ever needed;
//! every replica holds the same notes, notetype fields (by stable id), note revisions,
//! field kinds and links; and no value any edit wrote was destroyed: each is in the
//! server's notes or revisions, or recorded as the losing side of a sync conflict.
//!
//! `layer_sync` runs against `InMemorySyncServer`; `layer_sync_http` against the real
//! `mata-server` HTTP stack in-process (`crate::http_server`), whose restarts are
//! process restarts; `layer_hostile_http` adds an attacker replaying the devices' own
//! layer requests mutated (`hostile`), each of which must get the typed answer its
//! mutation calls for and leave the server's collection and layer as they were.

use mata_core::collection::TemplateSpec;
use mata_core::format::field_types::FieldKind;
use mata_core::format::links::LinkKind;
use mata_core::{
    Collection, DeckQueueCounts, DeterministicClock, DeterministicRng, NewNote, ReviewCommit,
    ReviewKind, RevlogInterval, Rng, SYNC_CHUNK_BYTES_MAX, StepCounts,
};
use mata_sync::client::ClientError;
use mata_sync::framing::{decode_body, encode_body};
use mata_sync::memory::InMemorySyncServer;
use mata_sync::{
    LayerOutcome, SyncClient, SyncEndpoint, SyncRequest, SyncResponse, SyncTransport,
    TransportError,
};

use crate::hostile::{self, Hostility};
use crate::http_server::HttpServer;

const DEVICES: usize = 3;
const NOTES: usize = 4;
const USER: &str = "alice";
const PASSWORD: &str = "pw";
const SERVER_NAME: &str = "sim";
/// Device 0 alone changes the schema: concurrent schema changes need a full sync in
/// Mata as in Anki (`format::exchange`), which this scenario shows is otherwise never
/// needed.
const SCHEMA_DEVICE: usize = 0;

fn swallow_rows(body: &[u8]) -> Result<Vec<u8>, String> {
    let json = decode_body(body, SYNC_CHUNK_BYTES_MAX).map_err(s)?;
    let mut value: serde_json::Value = serde_json::from_slice(&json).map_err(s)?;
    value["rows"] = serde_json::json!({ "tables": {} });
    encode_body(&serde_json::to_vec(&value).map_err(s)?).map_err(s)
}

/// A Mata sync server the scenario can drive, restart and observe.
pub(crate) trait SimServer {
    fn handle(&mut self, request: SyncRequest) -> SyncResponse;
    fn restart(&mut self);
    fn set_now(&mut self, clock: &DeterministicClock);
    /// Checks the server's collection is sane, then hands it to `check`.
    fn observe(
        &mut self,
        clock: &DeterministicClock,
        check: &mut dyn FnMut(&Collection) -> Result<(), String>,
    ) -> Result<(), String>;
}

impl SimServer for InMemorySyncServer {
    fn handle(&mut self, request: SyncRequest) -> SyncResponse {
        InMemorySyncServer::handle(self, request)
    }

    fn restart(&mut self) {
        InMemorySyncServer::restart(self);
    }

    fn set_now(&mut self, clock: &DeterministicClock) {
        self.clock = clock.clone();
    }

    fn observe(
        &mut self,
        _clock: &DeterministicClock,
        check: &mut dyn FnMut(&Collection) -> Result<(), String>,
    ) -> Result<(), String> {
        let col = &self.user_mut(USER).map_err(s)?.col;
        col.sanity_check()
            .map_err(|e| format!("server collection: {e}"))?;
        check(col)
    }
}

impl SimServer for HttpServer {
    fn handle(&mut self, request: SyncRequest) -> SyncResponse {
        HttpServer::handle(self, request)
    }

    fn restart(&mut self) {
        HttpServer::restart(self);
    }

    fn set_now(&mut self, clock: &DeterministicClock) {
        HttpServer::set_now(self, mata_core::Clock::now_epoch_ms(clock));
    }

    /// The server's files belong to its workers; what it holds is what a new device
    /// gets from it: its collection by full download, then its whole layer.
    fn observe(
        &mut self,
        clock: &DeterministicClock,
        check: &mut dyn FnMut(&Collection) -> Result<(), String>,
    ) -> Result<(), String> {
        let client = SyncClient::login(self, USER, PASSWORD, "observer").map_err(s)?;
        let mut col = Collection::open_in_memory(clock).map_err(s)?;
        client
            .full_download(self, &mut col)
            .map_err(|e| format!("observer download: {e}"))?;
        match client
            .sync_layer(self, &col, SERVER_NAME, clock)
            .map_err(|e| format!("observer layer: {e}"))?
        {
            LayerOutcome::Exchanged {
                schema_in_sync: true,
                ..
            } => {}
            other => return Err(format!("observer layer: {other:?}")),
        }
        col.sanity_check()
            .map_err(|e| format!("server collection: {e}"))?;
        check(&col)
    }
}

impl SyncTransport for HttpServer {
    fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
        Ok(self.handle(request))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    Faithful,
    /// Delivers layer exchanges without their rows: history never spreads.
    SwallowLayerRows,
    /// Under faults, delivers every `/sync/chunk` twice and every other request once,
    /// so the client receives the chunk after the one it asked for and silently skips
    /// rows (issue 43).
    DuplicateChunks,
}

/// Whether devices check their Anki rows against the server's after each sync.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Repair {
    Enabled,
    /// Canary: the check is skipped, so a skipped chunk stays skipped.
    Disabled,
}

/// Whether the undo delete triggers on `mata.review_step_counts` and
/// `mata.review_step_deck_counts` stay installed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StepCountUndo {
    Enabled,
    /// Canary: drops the collection trigger so undone reviews leak orphaned step counts.
    DropTrigger,
    /// Canary: drops the per-deck trigger so undone reviews leak orphaned deck splits.
    DropDeckTrigger,
}

/// The two home decks recorded step counts are split across.
const STEP_DECKS: [i64; 2] = [1, 1_700_000_000_000];

struct LossyLink<'a> {
    server: &'a mut dyn SimServer,
    rng: &'a mut DeterministicRng,
    faults: bool,
    link: Link,
}

impl SyncTransport for LossyLink<'_> {
    fn send(&mut self, mut request: SyncRequest) -> Result<SyncResponse, TransportError> {
        if self.link == Link::SwallowLayerRows && request.endpoint == SyncEndpoint::Layer {
            // Rewritten through the framing, so the server sees a well-formed request
            // that merely lacks rows rather than refusing garbage.
            request.body = swallow_rows(&request.body).map_err(TransportError::Disconnected)?;
        }
        let fault = match (self.faults, self.link, request.endpoint) {
            (false, _, _) => 9,
            (true, Link::DuplicateChunks, SyncEndpoint::Chunk) => 2,
            // Every other request delivered, so syncs get as far as their chunks.
            (true, Link::DuplicateChunks, _) => 9,
            (true, Link::Faithful | Link::SwallowLayerRows, _) => self.rng.next_range_u64(10),
        };
        match fault {
            0 => Err(TransportError::Disconnected("request lost".into())),
            1 => {
                self.server.handle(request);
                Err(TransportError::Disconnected("reply lost".into()))
            }
            2 => {
                self.server.handle(SyncRequest {
                    endpoint: request.endpoint,
                    header: request.header.clone(),
                    body: request.body.clone(),
                });
                Ok(self.server.handle(request))
            }
            3 => {
                self.server.restart();
                Ok(self.server.handle(request))
            }
            _ => Ok(self.server.handle(request)),
        }
    }
}

fn s(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Lost messages are expected under faults, and so is the server refusing a session a
/// restart or a duplicated request ended (409); the client rolls back and retries on
/// the next sync. So is a failed sanity check: a repeated `/sync/chunk` can skip rows
/// new to the client in each session the sync opens, and nothing commits. The heal
/// phase runs without faults, so a real divergence still fails there. Anything else is
/// a failure.
fn tolerate<T>(
    result: Result<T, ClientError>,
    what: &str,
    faults: bool,
) -> Result<Option<T>, String> {
    match result {
        Ok(v) => Ok(Some(v)),
        Err(ClientError::Transport(_))
        | Err(ClientError::Http { status: 409, .. })
        | Err(ClientError::SanityCheckFailed(_))
            if faults =>
        {
            Ok(None)
        }
        Err(err) => Err(format!("{what}: {err}")),
    }
}

/// One app sync. Returns an error only for outcomes the invariants forbid.
fn sync_device(
    client: &SyncClient,
    col: &mut Collection,
    transport: &mut LossyLink<'_>,
    clock: &DeterministicClock,
    rng: &mut DeterministicRng,
    repair: Repair,
) -> Result<(), String> {
    let faults = transport.faults;
    let mut outcome = client.sync(transport, col, clock, rng);
    if let Err(ClientError::FullSyncRequired { .. }) = outcome {
        match tolerate(
            client.sync_layer(transport, col, SERVER_NAME, clock),
            "layer",
            faults,
        )? {
            Some(LayerOutcome::Exchanged {
                schema_in_sync: true,
                ..
            }) => {
                outcome = client.sync(transport, col, clock, rng);
            }
            Some(other) => return Err(format!("the layer could not reconcile schemas: {other:?}")),
            None => return Ok(()),
        }
    }
    if tolerate(outcome, "sync", faults)?.is_none() {
        return Ok(());
    }
    let after = match repair {
        Repair::Enabled => client.sync_layer_after_sync(transport, col, SERVER_NAME, clock),
        Repair::Disabled => client.sync_layer(transport, col, SERVER_NAME, clock),
    };
    // As the apps: one more sync carries the repairs, and its own layer exchange the
    // history it records. No check after it, so a sync ends in a bounded number of rounds.
    if let Some(LayerOutcome::Exchanged {
        rows_repaired: 1.., ..
    }) = tolerate(after, "layer after sync", faults)?
        && tolerate(
            client.sync(transport, col, clock, rng),
            "sync after repair",
            faults,
        )?
        .is_some()
    {
        tolerate(
            client.sync_layer(transport, col, SERVER_NAME, clock),
            "layer after repair",
            faults,
        )?;
    }
    Ok(())
}

pub fn run_layer_sync(seed: u64) -> Result<(), String> {
    let clock = DeterministicClock::new(START_MS);
    let mut server = InMemorySyncServer::new(clock.clone(), seed, 1);
    server.add_user(USER, PASSWORD).map_err(s)?;
    simulate(
        seed,
        Link::Faithful,
        Hostility::None,
        Repair::Enabled,
        &mut server,
    )
}

pub fn run_layer_sync_http(seed: u64) -> Result<(), String> {
    let mut server = HttpServer::start("layer_sync_http", seed, START_MS, &[(USER, PASSWORD)])?;
    simulate(
        seed,
        Link::Faithful,
        Hostility::None,
        Repair::Enabled,
        &mut server,
    )
}

pub fn run_layer_hostile_http(seed: u64) -> Result<(), String> {
    let mut server = HttpServer::start("layer_hostile_http", seed, START_MS, &[(USER, PASSWORD)])?;
    simulate(
        seed,
        Link::Faithful,
        Hostility::Mutate,
        Repair::Enabled,
        &mut server,
    )
}

const START_MS: i64 = 1_790_000_000_000;
const MS_PER_SECOND: i64 = 1_000;

fn simulate(
    seed: u64,
    link: Link,
    hostility: Hostility,
    repair: Repair,
    server: &mut dyn SimServer,
) -> Result<(), String> {
    simulate_with(
        seed,
        link,
        hostility,
        repair,
        StepCountUndo::Enabled,
        server,
    )
}

fn simulate_with(
    seed: u64,
    link: Link,
    hostility: Hostility,
    repair: Repair,
    step_undo: StepCountUndo,
    server: &mut dyn SimServer,
) -> Result<(), String> {
    let mut rng = DeterministicRng::from_seed(seed ^ 0x1A7E_5000_0000_0001);
    let mut clock = DeterministicClock::new(START_MS);
    let clients: Vec<SyncClient> = (0..DEVICES)
        .map(|i| {
            SyncClient::login(
                &mut SimTransport(&mut *server),
                USER,
                PASSWORD,
                format!("device-{i}").as_str(),
            )
            .map_err(s)
        })
        .collect::<Result<_, _>>()?;

    let mut first = Collection::open_in_memory(&clock).map_err(s)?;
    let notetype = first
        .create_notetype(
            "Two",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )
        .map_err(s)?
        .id;
    let mut notes = Vec::new();
    let mut cards = Vec::new();
    for i in 0..NOTES {
        let fields = vec![format!("front {i}"), format!("back {i}")];
        let (note, note_cards) = first
            .add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id: notetype,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: true,
                },
                &clock,
                &mut rng,
            )
            .map_err(s)?;
        notes.push(note.id);
        cards.push(note_cards[0].id);
        clock.advance_ms(1);
    }
    {
        let mut t = LossyLink {
            server: &mut *server,
            rng: &mut rng,
            faults: false,
            link,
        };
        clients[0]
            .full_upload(&mut t, &mut first, &clock)
            .map_err(s)?;
    }
    let mut devices = vec![first];
    for client in &clients[1..] {
        let mut col = Collection::open_in_memory(&clock).map_err(s)?;
        let mut t = LossyLink {
            server: &mut *server,
            rng: &mut rng,
            faults: false,
            link,
        };
        client.full_download(&mut t, &mut col).map_err(s)?;
        devices.push(col);
    }
    let dropped = match step_undo {
        StepCountUndo::Enabled => None,
        StepCountUndo::DropTrigger => Some("mata_review_step_counts_on_revlog_delete"),
        StepCountUndo::DropDeckTrigger => Some("mata_review_step_deck_counts_on_revlog_delete"),
    };
    if let Some(trigger) = dropped {
        for col in &devices {
            col.anki_connection()
                .execute_batch(&format!("DROP TRIGGER IF EXISTS temp.{trigger};"))
                .map_err(s)?;
        }
    }

    let mut written: Vec<String> = Vec::new();
    let mut expected_step_counts: Vec<i64> = Vec::new();
    for step in 0..80 {
        clock.advance_ms(1 + rng.next_range_u64(3_000) as i64);
        server.set_now(&clock);
        let label = format!("seed {seed} step {step}");
        // Drawn only when hostile, so the other scenarios' seeds replay as before.
        if hostility != Hostility::None && rng.next_range_u64(HOSTILE_ONE_IN) == 0 {
            let device = rng.next_range_u64(DEVICES as u64) as usize;
            hostile::attack(
                &mut *server,
                &clients[device],
                &devices[device],
                notetype,
                SERVER_NAME,
                hostility,
                &mut rng,
            )
            .map_err(|e| format!("{label}: hostile request as device {device}: {e}"))?;
            continue;
        }
        let device = rng.next_range_u64(DEVICES as u64) as usize;
        let note_idx = rng.next_range_u64(NOTES as u64) as usize;
        let note = notes[note_idx];
        let card_id = cards[note_idx];
        let col = &mut devices[device];
        match rng.next_range_u64(11) {
            0..=3 => {
                let mut fields = col
                    .get_note(note)
                    .map_err(s)?
                    .ok_or("note vanished")?
                    .fields;
                let ord = rng.next_range_u64(fields.len() as u64) as usize;
                let value = format!("d{device}s{step}");
                fields[ord] = value.clone();
                col.update_note_fields(note, &fields, &clock)
                    .map_err(|e| format!("{label}: {e}"))?;
                written.push(value);
            }
            4 => {
                col.add_tags(&[note], &[format!("t{step}")], &clock)
                    .map_err(|e| format!("{label}: {e}"))?;
            }
            5 => {
                // Anki settles notetypes by mtime in whole seconds and takes the incoming
                // copy on a tie, on both ends of a sync, so two devices' notetype edits
                // within one second trade places, between Anki clients too. Each edit
                // gets a second of its own.
                clock.advance_ms(
                    MS_PER_SECOND - mata_core::Clock::now_epoch_ms(&clock) % MS_PER_SECOND,
                );
                server.set_now(&clock);
                let nt = col.get_notetype(notetype).map_err(s)?.ok_or("notetype")?;
                let ids: Vec<i64> = nt.field_ids.iter().flatten().copied().collect();
                let id = ids[rng.next_range_u64(ids.len() as u64) as usize];
                let len = nt.fields.len() as u64;
                // Renames are ordinary notetype edits any device makes; only one device
                // changes the layout, since concurrent layout changes need a full sync.
                match rng.next_range_u64(3) {
                    0 if device == SCHEMA_DEVICE => {
                        let ord = rng.next_range_u64(len + 1) as u32;
                        col.add_field(notetype, &format!("F{step}"), ord, &clock, &mut rng)
                            .map_err(|e| format!("{label}: {e}"))?;
                    }
                    1 if device == SCHEMA_DEVICE => {
                        let ord = rng.next_range_u64(len) as u32;
                        col.move_field(notetype, id, ord, &clock, &mut rng)
                            .map_err(|e| format!("{label}: {e}"))?;
                    }
                    _ => {
                        col.rename_field(notetype, id, &format!("R{device}s{step}"), &clock)
                            .map_err(|e| format!("{label}: {e}"))?;
                    }
                }
            }
            6 => {
                let ids = col
                    .get_notetype(notetype)
                    .map_err(s)?
                    .ok_or("notetype")?
                    .field_ids;
                let id =
                    ids[rng.next_range_u64(ids.len() as u64) as usize].ok_or("field without id")?;
                let kind = if rng.next_range_u64(2) == 0 {
                    FieldKind::Audio
                } else {
                    FieldKind::Image
                };
                col.set_field_kind(notetype, id, &kind, &clock)
                    .map_err(|e| format!("{label}: {e}"))?;
            }
            7 => {
                let other = notes[rng.next_range_u64(NOTES as u64) as usize];
                if other != note {
                    col.link_notes(note, other, LinkKind::Sibling, &clock)
                        .map_err(|e| format!("{label}: {e}"))?;
                }
            }
            // Not over duplicated chunks: a skipped chunk holding new revlog rows fails
            // sanityCheck2, so nothing commits until the faultless heal. That link is
            // about the rows sanityCheck2 cannot see, edits of rows the device has.
            8 if link != Link::DuplicateChunks => {
                let now_ms = mata_core::Clock::now_epoch_ms(&clock);
                let rev = col
                    .commit_review(
                        ReviewCommit {
                            card_id,
                            now_epoch_ms: now_ms,
                            ease: 3,
                            kind: ReviewKind::Learning,
                            time_ms: 1_000,
                            revlog_ivl: RevlogInterval::Days(1),
                            revlog_last_ivl: RevlogInterval::Days(0),
                            next_card_type: 2,
                            next_queue: 2,
                            next_due: 1,
                            next_ivl: 1,
                            next_factor: 2500,
                            next_reps: 1,
                            next_lapses: 0,
                            next_left: 0,
                        },
                        None,
                    )
                    .map_err(|e| format!("{label}: {e}"))?;
                let counts = StepCounts {
                    revlog_id: rev.id,
                    new_count: rng.next_range_u64(20) as u32,
                    learn_count: rng.next_range_u64(10) as u32,
                    review_count: rng.next_range_u64(100) as u32,
                };
                // Split without drawing, so seeds replay as before the deck split existed.
                let split = |n: u32| [n / 2, n - n / 2];
                let (new, learn, review) = (
                    split(counts.new_count),
                    split(counts.learn_count),
                    split(counts.review_count),
                );
                let decks: Vec<DeckQueueCounts> = (0..STEP_DECKS.len())
                    .map(|i| DeckQueueCounts {
                        deck_id: STEP_DECKS[i],
                        new_count: new[i],
                        learn_count: learn[i],
                        review_count: review[i],
                    })
                    .filter(|d| d.new_count + d.learn_count + d.review_count > 0)
                    .collect();
                col.record_step_counts_with_decks(counts, &decks)
                    .map_err(|e| format!("{label}: {e}"))?;
                if rng.next_range_u64(3) == 0 {
                    col.undo_last_review()
                        .map_err(|e| format!("{label}: undo: {e}"))?;
                } else {
                    expected_step_counts.push(rev.id);
                }
            }
            _ => {
                // Session keys come from this: every sync draws its own.
                let mut sync_rng = DeterministicRng::from_seed(rng.next_u64());
                let mut t = LossyLink {
                    server: &mut *server,
                    rng: &mut rng,
                    faults: true,
                    link,
                };
                sync_device(
                    &clients[device],
                    &mut devices[device],
                    &mut t,
                    &clock,
                    &mut sync_rng,
                    repair,
                )
                .map_err(|e| format!("{label}: device {device}: {e}"))?;
            }
        }
    }

    // Heal: three faultless rounds, so what one device sent reaches all the others.
    for _ in 0..3 {
        for device in 0..DEVICES {
            clock.advance_ms(1_000);
            server.set_now(&clock);
            let mut sync_rng = DeterministicRng::from_seed(rng.next_u64());
            let mut t = LossyLink {
                server: &mut *server,
                rng: &mut rng,
                faults: false,
                link,
            };
            sync_device(
                &clients[device],
                &mut devices[device],
                &mut t,
                &clock,
                &mut sync_rng,
                repair,
            )
            .map_err(|e| format!("seed {seed} heal: device {device}: {e}"))?;
        }
    }
    let label = format!("seed {seed} healed");
    server.observe(&clock, &mut |server_col| {
        check_converged(
            &devices,
            server_col,
            &written,
            &expected_step_counts,
            &label,
        )
    })
}

/// One step in this many is a hostile request in `layer_hostile_http`.
const HOSTILE_ONE_IN: u64 = 4;

/// The server as a faultless transport, for logins.
struct SimTransport<'a>(&'a mut dyn SimServer);

impl SyncTransport for SimTransport<'_> {
    fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
        Ok(self.0.handle(request))
    }
}

type Rows = Vec<Vec<String>>;

fn rows(col: &Collection, sql: &str) -> Result<Rows, String> {
    let conn = col.anki_connection();
    let mut stmt = conn.prepare(sql).map_err(s)?;
    let n = stmt.column_count();
    let mut out = Vec::new();
    let mut q = stmt.query([]).map_err(s)?;
    while let Some(row) = q.next().map_err(s)? {
        let mut cells = Vec::with_capacity(n);
        for i in 0..n {
            let v: rusqlite::types::Value = row.get(i).map_err(s)?;
            cells.push(format!("{v:?}"));
        }
        out.push(cells);
    }
    Ok(out)
}

const VIEWS: &[(&str, &str)] = &[
    ("notes", "SELECT id, mid, flds, tags FROM notes ORDER BY id"),
    (
        "fields",
        "SELECT ntid, ord, name, config FROM fields ORDER BY ntid, ord",
    ),
    (
        "revisions",
        "SELECT key FROM mata.note_revisions ORDER BY key",
    ),
    (
        "field kinds",
        "SELECT field_id, kind, deleted FROM mata.field_types ORDER BY field_id",
    ),
    (
        "links",
        "SELECT id, kind, deleted FROM mata.note_links ORDER BY id",
    ),
    (
        "step counts",
        "SELECT revlog_id, new_count, learn_count, review_count FROM mata.review_step_counts ORDER BY revlog_id",
    ),
    (
        "deck step counts",
        "SELECT revlog_id, decks FROM mata.review_step_deck_counts ORDER BY revlog_id",
    ),
];

fn check_converged(
    devices: &[Collection],
    server: &Collection,
    written: &[String],
    expected_step_counts: &[i64],
    label: &str,
) -> Result<(), String> {
    for (name, sql) in VIEWS {
        let expected = rows(server, sql)?;
        for (i, device) in devices.iter().enumerate() {
            let got = rows(device, sql)?;
            if got != expected {
                let only_device: Vec<_> = got.iter().filter(|r| !expected.contains(r)).collect();
                let only_server: Vec<_> = expected.iter().filter(|r| !got.contains(r)).collect();
                return Err(format!(
                    "{label}: device {i} disagrees with the server on {name}: device has {only_device:?}, server has {only_server:?}"
                ));
            }
        }
    }
    let mut kept = rows(
        server,
        "SELECT flds FROM notes UNION ALL SELECT flds FROM mata.note_revisions",
    )?
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    for device in devices {
        kept.extend(
            rows(device, "SELECT lost FROM mata.sync_conflicts")?
                .into_iter()
                .flatten(),
        );
    }
    for value in written {
        if !kept.iter().any(|k| k.contains(value.as_str())) {
            return Err(format!("{label}: the edit writing {value:?} was destroyed"));
        }
    }
    for table in ["review_step_counts", "review_step_deck_counts"] {
        let orphans = rows(
            server,
            &format!(
                "SELECT revlog_id FROM mata.{table} WHERE revlog_id NOT IN (SELECT id FROM revlog)"
            ),
        )?;
        if !orphans.is_empty() {
            return Err(format!(
                "{label}: orphaned {table} rows without revlog: {orphans:?}"
            ));
        }
    }
    let deck_rows: Vec<_> = server
        .deck_step_counts_in_range(0, i64::MAX)
        .map_err(s)?
        .into_iter()
        .map(|row| row.revlog_id)
        .collect();
    for &revlog_id in expected_step_counts {
        if server.step_count_for(revlog_id).map_err(s)?.is_none() {
            return Err(format!(
                "{label}: committed step count for revlog {revlog_id} was lost"
            ));
        }
        if deck_rows.binary_search(&revlog_id).is_err() {
            return Err(format!(
                "{label}: committed deck step counts for revlog {revlog_id} were lost"
            ));
        }
    }
    Ok(())
}

/// A link that carries layer exchanges without their rows must be caught.
pub fn canary_layer_swallowed_rows_detected() -> Result<(), String> {
    canary(
        "layer_swallowed_rows_detected",
        "swallowed layer rows",
        |seed| {
            let clock = DeterministicClock::new(START_MS);
            let mut server = InMemorySyncServer::new(clock, seed, 1);
            server.add_user(USER, PASSWORD).map_err(s)?;
            Ok(simulate(
                seed,
                Link::SwallowLayerRows,
                Hostility::None,
                Repair::Enabled,
                &mut server,
            ))
        },
    )
}

/// The same through the HTTP stack: the observer, not the server's own files, must
/// show the loss.
pub fn canary_layer_http_swallowed_rows_detected() -> Result<(), String> {
    canary(
        "layer_http_swallowed_rows_detected",
        "swallowed layer rows",
        |seed| {
            let mut server =
                HttpServer::start("layer_http_canary", seed, START_MS, &[(USER, PASSWORD)])?;
            Ok(simulate(
                seed,
                Link::SwallowLayerRows,
                Hostility::None,
                Repair::Enabled,
                &mut server,
            ))
        },
    )
}

/// Hostile requests sent unmutated are ordinary exchanges the server accepts; the
/// attacker's expectations must notice they were not refused.
pub fn canary_layer_hostile_unmutated_detected() -> Result<(), String> {
    canary(
        "layer_hostile_unmutated_detected",
        "unmutated hostile requests",
        |seed| {
            let mut server =
                HttpServer::start("layer_hostile_canary", seed, START_MS, &[(USER, PASSWORD)])?;
            Ok(simulate(
                seed,
                Link::Faithful,
                Hostility::Unmutated,
                Repair::Enabled,
                &mut server,
            ))
        },
    )
}

/// With the check after each sync skipped, the rows a duplicated `/sync/chunk` made a
/// device skip must be caught.
pub fn canary_layer_unrepaired_chunks_detected() -> Result<(), String> {
    canary(
        "layer_unrepaired_chunks_detected",
        "rows skipped by duplicated chunks",
        |seed| {
            let clock = DeterministicClock::new(START_MS);
            let mut server = InMemorySyncServer::new(clock, seed, 1);
            server.add_user(USER, PASSWORD).map_err(s)?;
            Ok(simulate(
                seed,
                Link::DuplicateChunks,
                Hostility::None,
                Repair::Disabled,
                &mut server,
            ))
        },
    )
}

/// Without the undo delete trigger, undone reviews leak orphaned step counts that must be
/// caught by the convergence invariant.
pub fn canary_layer_step_counts_orphan_detected() -> Result<(), String> {
    canary(
        "layer_step_counts_orphan_detected",
        "orphaned step counts from undone reviews",
        |seed| {
            let clock = DeterministicClock::new(START_MS);
            let mut server = InMemorySyncServer::new(clock, seed, 1);
            server.add_user(USER, PASSWORD).map_err(s)?;
            Ok(simulate_with(
                seed,
                Link::Faithful,
                Hostility::None,
                Repair::Enabled,
                StepCountUndo::DropTrigger,
                &mut server,
            ))
        },
    )
}

/// Without the per-deck undo trigger, undone reviews leak orphaned deck splits that the
/// convergence invariant must catch even though the collection-wide rows are clean.
pub fn canary_layer_step_deck_counts_orphan_detected() -> Result<(), String> {
    canary(
        "layer_step_deck_counts_orphan_detected",
        "orphaned deck step counts from undone reviews",
        |seed| {
            let clock = DeterministicClock::new(START_MS);
            let mut server = InMemorySyncServer::new(clock, seed, 1);
            server.add_user(USER, PASSWORD).map_err(s)?;
            Ok(simulate_with(
                seed,
                Link::Faithful,
                Hostility::None,
                Repair::Enabled,
                StepCountUndo::DropDeckTrigger,
                &mut server,
            ))
        },
    )
}

/// Seeds a canary tries before declaring its fault unnoticed.
const CANARY_SEEDS: u64 = 16;

/// `run` sets a seed up (an `Err` there is the canary's own failure, not a catch)
/// and answers what the faulty simulation returned.
fn canary(
    name: &str,
    fault: &str,
    run: impl Fn(u64) -> Result<Result<(), String>, String>,
) -> Result<(), String> {
    for seed in 0..CANARY_SEEDS {
        if run(seed)
            .map_err(|e| format!("{name}: seed {seed} setup: {e}"))?
            .is_err()
        {
            return Ok(());
        }
    }
    Err(format!("{name}: {fault} went unnoticed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first failure a faulty run reports, over the canary seeds.
    fn first_failure(
        run: impl Fn(u64) -> Result<Result<(), String>, String>,
    ) -> Result<String, String> {
        for seed in 0..CANARY_SEEDS {
            if let Err(failure) = run(seed)? {
                return Ok(failure);
            }
        }
        Err("no seed failed".into())
    }

    /// Canaries must fail for their fault, not for a request the server could not read.
    #[test]
    fn swallowed_rows_are_caught_as_divergence() -> Result<(), String> {
        let failure = first_failure(|seed| {
            let mut server = HttpServer::start(
                "layer_http_canary_test",
                seed,
                START_MS,
                &[(USER, PASSWORD)],
            )?;
            Ok(simulate(
                seed,
                Link::SwallowLayerRows,
                Hostility::None,
                Repair::Enabled,
                &mut server,
            ))
        })?;
        assert!(
            failure.contains("disagrees with the server") || failure.contains("was destroyed"),
            "{failure}"
        );
        Ok(())
    }

    /// What the canary breaks, the check repairs: every duplicated chunk's skipped rows
    /// reach the device, over every canary seed.
    #[test]
    fn duplicated_chunks_are_repaired() -> Result<(), String> {
        for seed in 0..CANARY_SEEDS {
            let clock = DeterministicClock::new(START_MS);
            let mut server = InMemorySyncServer::new(clock, seed, 1);
            server.add_user(USER, PASSWORD).map_err(s)?;
            simulate(
                seed,
                Link::DuplicateChunks,
                Hostility::None,
                Repair::Enabled,
                &mut server,
            )?;
        }
        Ok(())
    }

    #[test]
    fn unrepaired_chunks_are_caught_as_divergence() -> Result<(), String> {
        let failure = first_failure(|seed| {
            let clock = DeterministicClock::new(START_MS);
            let mut server = InMemorySyncServer::new(clock, seed, 1);
            server.add_user(USER, PASSWORD).map_err(s)?;
            Ok(simulate(
                seed,
                Link::DuplicateChunks,
                Hostility::None,
                Repair::Disabled,
                &mut server,
            ))
        })?;
        assert!(failure.contains("disagrees with the server"), "{failure}");
        Ok(())
    }

    #[test]
    fn unmutated_hostile_requests_are_caught_by_their_expectations() -> Result<(), String> {
        let failure = first_failure(|seed| {
            let mut server = HttpServer::start(
                "layer_hostile_canary_test",
                seed,
                START_MS,
                &[(USER, PASSWORD)],
            )?;
            Ok(simulate(
                seed,
                Link::Faithful,
                Hostility::Unmutated,
                Repair::Enabled,
                &mut server,
            ))
        })?;
        assert!(
            failure.contains("hostile request") && failure.contains("expected"),
            "{failure}"
        );
        Ok(())
    }
}

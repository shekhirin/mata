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

use mata_core::collection::TemplateSpec;
use mata_core::format::field_types::FieldKind;
use mata_core::format::links::LinkKind;
use mata_core::{Collection, DeterministicClock, DeterministicRng, NewNote, Rng};
use mata_sync::client::ClientError;
use mata_sync::memory::InMemorySyncServer;
use mata_sync::{LayerOutcome, SyncClient, SyncEndpoint, SyncRequest, SyncResponse, SyncTransport, TransportError};

const DEVICES: usize = 3;
const NOTES: usize = 4;
const USER: &str = "alice";
const PASSWORD: &str = "pw";
const SERVER_NAME: &str = "sim";
/// Device 0 alone changes the schema: concurrent schema changes need a full sync in
/// Mata as in Anki (`format::exchange`), which this scenario shows is otherwise never
/// needed.
const SCHEMA_DEVICE: usize = 0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    Faithful,
    /// Delivers layer exchanges without their rows: history never spreads.
    SwallowLayerRows,
}

struct LossyLink<'a> {
    server: &'a mut InMemorySyncServer,
    rng: &'a mut DeterministicRng,
    faults: bool,
    link: Link,
}

impl SyncTransport for LossyLink<'_> {
    fn send(&mut self, mut request: SyncRequest) -> Result<SyncResponse, TransportError> {
        if self.link == Link::SwallowLayerRows && request.endpoint == SyncEndpoint::Layer {
            let mut value: serde_json::Value = serde_json::from_slice(&request.body).unwrap_or_default();
            value["rows"] = serde_json::json!({ "tables": {} });
            request.body = serde_json::to_vec(&value).unwrap_or_default();
        }
        let fault = if self.faults { self.rng.next_range_u64(10) } else { 9 };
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
/// the next sync. Anything else is a failure.
fn tolerate<T>(result: Result<T, ClientError>, what: &str, faults: bool) -> Result<Option<T>, String> {
    match result {
        Ok(v) => Ok(Some(v)),
        Err(ClientError::Transport(_)) | Err(ClientError::Http { status: 409, .. }) if faults => Ok(None),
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
) -> Result<(), String> {
    let faults = transport.faults;
    let mut outcome = client.sync(transport, col, clock, rng);
    if let Err(ClientError::FullSyncRequired { .. }) = outcome {
        match tolerate(client.sync_layer(transport, col, SERVER_NAME, clock), "layer", faults)? {
            Some(LayerOutcome::Exchanged { schema_in_sync: true, .. }) => {
                outcome = client.sync(transport, col, clock, rng);
            }
            Some(other) => return Err(format!("the layer could not reconcile schemas: {other:?}")),
            None => return Ok(()),
        }
    }
    if tolerate(outcome, "sync", faults)?.is_none() {
        return Ok(());
    }
    tolerate(client.sync_layer(transport, col, SERVER_NAME, clock), "layer after sync", faults)?;
    Ok(())
}

pub fn run_layer_sync(seed: u64) -> Result<(), String> {
    simulate(seed, Link::Faithful)
}

fn simulate(seed: u64, link: Link) -> Result<(), String> {
    let mut rng = DeterministicRng::from_seed(seed ^ 0x1A7E_5000_0000_0001);
    let mut clock = DeterministicClock::new(1_790_000_000_000);
    let mut server = InMemorySyncServer::new(clock.clone(), seed, 1);
    server.add_user(USER, PASSWORD).map_err(s)?;
    let clients: Vec<SyncClient> = (0..DEVICES)
        .map(|i| SyncClient::login(&mut server, USER, PASSWORD, format!("device-{i}").as_str()).map_err(s))
        .collect::<Result<_, _>>()?;

    let mut first = Collection::open_in_memory(&clock).map_err(s)?;
    let notetype = first
        .create_notetype(
            "Two",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec { name: "Card 1".to_string(), qfmt: "{{Front}}".to_string(), afmt: "{{Back}}".to_string() }],
            &clock,
        )
        .map_err(s)?
        .id;
    let mut notes = Vec::new();
    for i in 0..NOTES {
        let fields = vec![format!("front {i}"), format!("back {i}")];
        let (note, _) = first
            .add_note(
                &NewNote { deck_id: 1, notetype_id: notetype, fields: &fields, tags: &[], allow_duplicate: true },
                &clock,
                &mut rng,
            )
            .map_err(s)?;
        notes.push(note.id);
        clock.advance_ms(1);
    }
    {
        let mut t = LossyLink { server: &mut server, rng: &mut rng, faults: false, link };
        clients[0].full_upload(&mut t, &mut first).map_err(s)?;
    }
    let mut devices = vec![first];
    for client in &clients[1..] {
        let mut col = Collection::open_in_memory(&clock).map_err(s)?;
        let mut t = LossyLink { server: &mut server, rng: &mut rng, faults: false, link };
        client.full_download(&mut t, &mut col).map_err(s)?;
        devices.push(col);
    }

    let mut written: Vec<String> = Vec::new();
    for step in 0..80 {
        clock.advance_ms(1 + rng.next_range_u64(3_000) as i64);
        server.clock = clock.clone();
        let label = format!("seed {seed} step {step}");
        let device = rng.next_range_u64(DEVICES as u64) as usize;
        let note = notes[rng.next_range_u64(NOTES as u64) as usize];
        let col = &mut devices[device];
        match rng.next_range_u64(10) {
            0..=3 => {
                let mut fields = col.get_note(note).map_err(s)?.ok_or("note vanished")?.fields;
                let ord = rng.next_range_u64(fields.len() as u64) as usize;
                let value = format!("d{device}s{step}");
                fields[ord] = value.clone();
                col.update_note_fields(note, &fields, &clock).map_err(|e| format!("{label}: {e}"))?;
                written.push(value);
            }
            4 => {
                col.add_tags(&[note], &[format!("t{step}")], &clock).map_err(|e| format!("{label}: {e}"))?;
            }
            5 if device == SCHEMA_DEVICE => {
                let len = col.get_notetype(notetype).map_err(s)?.ok_or("notetype")?.fields.len();
                let ord = rng.next_range_u64(len as u64 + 1) as u32;
                col.add_field(notetype, &format!("F{step}"), ord, &clock, &mut rng)
                    .map_err(|e| format!("{label}: {e}"))?;
            }
            6 => {
                let ids = col.get_notetype(notetype).map_err(s)?.ok_or("notetype")?.field_ids;
                let id = ids[rng.next_range_u64(ids.len() as u64) as usize].ok_or("field without id")?;
                let kind = if rng.next_range_u64(2) == 0 { FieldKind::Audio } else { FieldKind::Image };
                col.set_field_kind(notetype, id, &kind, &clock).map_err(|e| format!("{label}: {e}"))?;
            }
            7 => {
                let other = notes[rng.next_range_u64(NOTES as u64) as usize];
                if other != note {
                    col.link_notes(note, other, LinkKind::Sibling, &clock).map_err(|e| format!("{label}: {e}"))?;
                }
            }
            _ => {
                // Session keys come from this: every sync draws its own.
                let mut sync_rng = DeterministicRng::from_seed(rng.next_u64());
                let mut t = LossyLink { server: &mut server, rng: &mut rng, faults: true, link };
                sync_device(&clients[device], &mut devices[device], &mut t, &clock, &mut sync_rng)
                    .map_err(|e| format!("{label}: device {device}: {e}"))?;
            }
        }
    }

    // Heal: three faultless rounds, so what one device sent reaches all the others.
    for _ in 0..3 {
        for device in 0..DEVICES {
            clock.advance_ms(1_000);
            server.clock = clock.clone();
            let mut sync_rng = DeterministicRng::from_seed(rng.next_u64());
            let mut t = LossyLink { server: &mut server, rng: &mut rng, faults: false, link };
            sync_device(&clients[device], &mut devices[device], &mut t, &clock, &mut sync_rng)
                .map_err(|e| format!("seed {seed} heal: device {device}: {e}"))?;
        }
    }
    let server_col = &server.user_mut(USER).map_err(s)?.col;
    check_converged(&devices, server_col, &written, &format!("seed {seed} healed"))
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
    ("fields", "SELECT ntid, ord, name, config FROM fields ORDER BY ntid, ord"),
    ("revisions", "SELECT key FROM mata.note_revisions ORDER BY key"),
    ("field kinds", "SELECT field_id, kind, deleted FROM mata.field_types ORDER BY field_id"),
    ("links", "SELECT id, kind, deleted FROM mata.note_links ORDER BY id"),
];

fn check_converged(devices: &[Collection], server: &Collection, written: &[String], label: &str) -> Result<(), String> {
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
    let mut kept = rows(server, "SELECT flds FROM notes UNION ALL SELECT flds FROM mata.note_revisions")?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    for device in devices {
        kept.extend(rows(device, "SELECT lost FROM mata.sync_conflicts")?.into_iter().flatten());
    }
    for value in written {
        if !kept.iter().any(|k| k.contains(value.as_str())) {
            return Err(format!("{label}: the edit writing {value:?} was destroyed"));
        }
    }
    Ok(())
}

/// A link that carries layer exchanges without their rows must be caught.
pub fn canary_layer_swallowed_rows_detected() -> Result<(), String> {
    if (0..16).any(|seed| simulate(seed, Link::SwallowLayerRows).is_err()) {
        Ok(())
    } else {
        Err("canary_layer_swallowed_rows_detected: swallowed layer rows went unnoticed".into())
    }
}

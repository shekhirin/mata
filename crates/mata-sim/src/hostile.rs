//! A hostile client of `/mata/v1/layer`: it takes the request a device would send next,
//! mutates it, sends it under that device's host key, and checks the server's answer.
//! Only Mata servers have this endpoint, so nothing upstream is compared; the
//! invariants are the server's own:
//!
//! - malformed, oversized and inconsistent requests get the typed 4xx their fault calls
//!   for, never a 5xx or no answer;
//! - a refused request changes nothing: the server's schema stamp is what it was (the
//!   scenario's convergence and sanity checks then cover the rest of its state);
//! - replays and reorderings of a device's own ops are answered normally: ops are
//!   idempotent by id, and an op whose `before_scm` is not the server's is declined
//!   (`ops_accepted: false`), not applied.

use mata_core::format::exchange::{self, LayerRequest, LayerResponse};
use mata_core::format::replicate::{self, Cell, Cursor};
use mata_core::format::schema::{SchemaOp, SchemaOpRecord};
use mata_core::{Collection, DeterministicRng, Rng, SYNC_CHUNK_BYTES_MAX};
use mata_sync::framing::encode_body;
use mata_sync::{SyncClient, SyncEndpoint, SyncHeader, SyncRequest, SyncResponse};

use crate::layer_dst::SimServer;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hostility {
    None,
    Mutate,
    /// Canary: requests go out as the device built them while the attacker still
    /// expects its mutation's answer.
    Unmutated,
}

#[derive(Clone, Copy, Debug)]
enum Mutation {
    TruncatedJson,
    UnknownTable,
    RowTooWide,
    RowTooNarrow,
    Oversized,
    ZstdBomb,
    UnknownHostKey,
    DuplicatedOps,
    ReversedOps,
    StaleCursor,
    FutureCursor,
    WrongBeforeScm,
    StampNotAdvancing,
    OpOnMissingField,
    OpPastTheEnd,
}

const MUTATIONS: [Mutation; 15] = [
    Mutation::TruncatedJson,
    Mutation::UnknownTable,
    Mutation::RowTooWide,
    Mutation::RowTooNarrow,
    Mutation::Oversized,
    Mutation::ZstdBomb,
    Mutation::UnknownHostKey,
    Mutation::DuplicatedOps,
    Mutation::ReversedOps,
    Mutation::StaleCursor,
    Mutation::FutureCursor,
    Mutation::WrongBeforeScm,
    Mutation::StampNotAdvancing,
    Mutation::OpOnMissingField,
    Mutation::OpPastTheEnd,
];

/// What the server must answer.
#[derive(Debug, PartialEq, Eq)]
enum Expect {
    Status(u16),
    /// An ordinary exchange; `declined` when the request's ops must not be applied.
    Answer {
        declined: bool,
    },
}

const BAD_REQUEST: u16 = 400;
const FORBIDDEN: u16 = 403;
const PAYLOAD_TOO_LARGE: u16 = 413;
const OK: u16 = 200;

const HOSTILE_CLIENT: &str = "mata-sim,hostile";

/// One hostile request as `client`, built from what `device` would send next.
pub fn attack(
    server: &mut dyn SimServer,
    client: &SyncClient,
    device: &Collection,
    notetype_id: i64,
    server_name: &str,
    hostility: Hostility,
    rng: &mut DeterministicRng,
) -> Result<(), String> {
    let mutation = MUTATIONS[rng.next_range_u64(MUTATIONS.len() as u64) as usize];
    let (genuine, _) = exchange::request(
        device.anki_connection(),
        server_name,
        SYNC_CHUNK_BYTES_MAX,
        &mut exchange::Outbox::none(),
    )
    .map_err(|e| format!("build request: {e}"))?;
    let before = server_scm(server, client)?;
    let unmutated = layer_request(client.host_key(), &json(&genuine)?)?;
    let (request, expect) = mutate(mutation, genuine, client, before, notetype_id, rng)?;
    let request = if hostility == Hostility::Unmutated {
        unmutated
    } else {
        request
    };
    let resp = server.handle(request);
    let what = format!("{mutation:?}");
    match expect {
        Expect::Status(status) => {
            if resp.status != status {
                return Err(format!(
                    "{what}: expected {status}, got {} {}",
                    resp.status,
                    body_text(&resp)
                ));
            }
            let after = server_scm(server, client)?;
            if after != before {
                return Err(format!(
                    "{what}: refused, yet the server's schema moved from {before} to {after}"
                ));
            }
        }
        Expect::Answer { declined } => {
            if resp.status != OK {
                return Err(format!(
                    "{what}: expected an answer, got {} {}",
                    resp.status,
                    body_text(&resp)
                ));
            }
            let answer: LayerResponse = decode(&resp)?;
            if declined && (answer.ops_accepted || answer.server_scm != before) {
                return Err(format!(
                    "{what}: ops from {} applied over the server's schema {before} (accepted {}, now {})",
                    answer.server_scm, answer.ops_accepted, answer.server_scm
                ));
            }
        }
    }
    Ok(())
}

fn mutate(
    mutation: Mutation,
    mut req: LayerRequest,
    client: &SyncClient,
    server_scm: i64,
    notetype_id: i64,
    rng: &mut DeterministicRng,
) -> Result<(SyncRequest, Expect), String> {
    let key = client.host_key();
    let refused = Expect::Status(BAD_REQUEST);
    let answered = Expect::Answer { declined: false };
    Ok(match mutation {
        Mutation::TruncatedJson => {
            let body = json(&req)?;
            // Any proper prefix of a JSON object is not one.
            let cut = rng.next_range_u64(body.len() as u64) as usize;
            (layer_request(key, &body[..cut])?, refused)
        }
        Mutation::UnknownTable => {
            req.rows
                .tables
                .insert("no_such_table".to_string(), vec![vec![Cell::Null]]);
            (layer_request(key, &json(&req)?)?, refused)
        }
        Mutation::RowTooWide | Mutation::RowTooNarrow => {
            let tables: Vec<_> = replicate::synced_tables().collect();
            let table = tables[rng.next_range_u64(tables.len() as u64) as usize];
            let width = match mutation {
                Mutation::RowTooWide => table.columns.len() + 1,
                _ => table.columns.len() - 1,
            };
            req.rows
                .tables
                .entry(table.table.to_string())
                .or_default()
                .push(vec![Cell::Null; width]);
            (layer_request(key, &json(&req)?)?, refused)
        }
        Mutation::Oversized => {
            // Valid JSON one byte past the bound: the size alone must refuse it.
            let mut body = json(&req)?;
            let pad = (SYNC_CHUNK_BYTES_MAX + 1).saturating_sub(body.len());
            body.extend(std::iter::repeat_n(b' ', pad));
            (raw_request(key, body), Expect::Status(PAYLOAD_TOO_LARGE))
        }
        Mutation::ZstdBomb => {
            let body =
                encode_body(&vec![b' '; SYNC_CHUNK_BYTES_MAX + 1]).map_err(|e| e.to_string())?;
            (raw_request(key, body), Expect::Status(PAYLOAD_TOO_LARGE))
        }
        Mutation::UnknownHostKey => {
            let mut request = layer_request(key, &json(&req)?)?;
            request.header = Some(SyncHeader::new("not-a-host-key", HOSTILE_CLIENT, ""));
            (request, Expect::Status(FORBIDDEN))
        }
        Mutation::DuplicatedOps => {
            let ops = req.ops.clone();
            req.ops.extend(ops);
            (layer_request(key, &json(&req)?)?, answered)
        }
        Mutation::ReversedOps => {
            req.ops.reverse();
            (layer_request(key, &json(&req)?)?, answered)
        }
        Mutation::StaleCursor => {
            req.after = Cursor::default();
            (layer_request(key, &json(&req)?)?, answered)
        }
        Mutation::FutureCursor => {
            req.after = Cursor {
                lusn: i64::MAX,
                table: usize::MAX,
                rowid: i64::MAX,
            };
            (layer_request(key, &json(&req)?)?, answered)
        }
        Mutation::WrongBeforeScm => {
            // A valid op whose base is a schema the server never had.
            req.ops = vec![fresh_add(
                notetype_id,
                server_scm + 1,
                server_scm + 2,
                0,
                rng,
            )];
            (
                layer_request(key, &json(&req)?)?,
                Expect::Answer { declined: true },
            )
        }
        Mutation::StampNotAdvancing => {
            // Stamps only grow along a chain; one that does not would make the chain
            // unservable (`schema::chain_from`).
            let after = server_scm - rng.next_range_u64(2) as i64;
            req.ops = vec![fresh_add(notetype_id, server_scm, after, 0, rng)];
            (layer_request(key, &json(&req)?)?, refused)
        }
        Mutation::OpOnMissingField => {
            let op = SchemaOp::RemoveField {
                notetype_id,
                field_id: missing_id(rng),
            };
            req.ops = vec![record(op, server_scm, rng)];
            (layer_request(key, &json(&req)?)?, refused)
        }
        Mutation::OpPastTheEnd => {
            req.ops = vec![fresh_add(
                notetype_id,
                server_scm,
                server_scm + 1,
                u32::MAX,
                rng,
            )];
            (layer_request(key, &json(&req)?)?, refused)
        }
    })
}

/// Field and op ids drawn here are negative: real ones are positive (timestamps and
/// random positive ids), so they never collide.
fn missing_id(rng: &mut DeterministicRng) -> i64 {
    -1 - (rng.next_u64() >> 2) as i64
}

fn record(op: SchemaOp, before_scm: i64, rng: &mut DeterministicRng) -> SchemaOpRecord {
    SchemaOpRecord {
        id: format!("hostile-{}", rng.next_u64()),
        before_scm,
        after_scm: before_scm + 1,
        op,
        mod_secs: 0,
    }
}

fn fresh_add(
    notetype_id: i64,
    before_scm: i64,
    after_scm: i64,
    ord: u32,
    rng: &mut DeterministicRng,
) -> SchemaOpRecord {
    let field_id = missing_id(rng);
    let op = SchemaOp::AddField {
        notetype_id,
        field_id,
        name: format!("hostile{}", rng.next_u64()),
        ord,
    };
    SchemaOpRecord {
        after_scm,
        ..record(op, before_scm, rng)
    }
}

/// The server's schema stamp, from an exchange that sends nothing and asks for nothing.
fn server_scm(server: &mut dyn SimServer, client: &SyncClient) -> Result<i64, String> {
    let probe = LayerRequest {
        client_scm: 0,
        after: Cursor {
            lusn: i64::MAX,
            table: usize::MAX,
            rowid: i64::MAX,
        },
        ops: Vec::new(),
        rows: Default::default(),
        digest: None,
        restamp: Vec::new(),
    };
    let resp = server.handle(layer_request(client.host_key(), &json(&probe)?)?);
    if resp.status != OK {
        return Err(format!("probe: {} {}", resp.status, body_text(&resp)));
    }
    let answer: LayerResponse = decode(&resp)?;
    Ok(answer.server_scm)
}

fn json(req: &LayerRequest) -> Result<Vec<u8>, String> {
    serde_json::to_vec(req).map_err(|e| e.to_string())
}

fn layer_request(host_key: &str, body: &[u8]) -> Result<SyncRequest, String> {
    Ok(raw_request(
        host_key,
        encode_body(body).map_err(|e| e.to_string())?,
    ))
}

fn raw_request(host_key: &str, body: Vec<u8>) -> SyncRequest {
    SyncRequest {
        endpoint: SyncEndpoint::Layer,
        header: Some(SyncHeader::new(host_key, HOSTILE_CLIENT, "")),
        body,
    }
}

fn decode(resp: &SyncResponse) -> Result<LayerResponse, String> {
    let body = resp
        .payload(SYNC_CHUNK_BYTES_MAX)
        .map_err(|e| e.to_string())?;
    serde_json::from_slice(&body).map_err(|e| format!("answer: {e}"))
}

/// Answers are zstd-framed only on success; errors come as plain text.
fn body_text(resp: &SyncResponse) -> String {
    let body = resp
        .payload(SYNC_CHUNK_BYTES_MAX)
        .unwrap_or_else(|_| resp.body.clone());
    String::from_utf8_lossy(&body)
        .chars()
        .take(BODY_SHOWN_CHARS)
        .collect()
}

/// Enough of an error body to name the failure without flooding the report.
const BODY_SHOWN_CHARS: usize = 200;

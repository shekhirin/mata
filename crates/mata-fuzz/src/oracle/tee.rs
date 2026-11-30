//! A lockstep tee for sync servers: a loopback proxy that forwards every request a client
//! sends to two servers, answers the client with the *primary* server's response, and
//! hands both responses to the caller for comparison.
//!
//! Both servers start empty and see the same request stream, so a correct pair stays in
//! the same state and answers identically, except for what each server mints itself:
//! host keys (`hostKey`) and media session keys (`msync/begin`). The tee learns those
//! from the paired responses and rewrites the client's `anki-sync` header for the shadow.
//!
//! It can also inject requests the client never sent: seeded mutations of the request it
//! just forwarded, sent to both servers and never answered to the client.
//!
//! Mata-only endpoints (`/mata/v1/*`, such as the layer exchange) go to `mata-server`
//! alone, which answers the client whichever server is primary: upstream has no such
//! endpoint, and a Mata client asks it of any server only to learn it is not Mata's.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};

use mata_core::{DeterministicRng, Rng};
use mata_sync::SyncEndpoint;
use mata_sync::framing::{decode_body, encode_body};
use serde_json::Value;

use super::REPLY_TIMEOUT;
use super::http::{self, Response};
use crate::harness::{mutate_bytes, mutate_json, pick};

/// Largest request head a sync client sends: a request line, a host, a content type and
/// one `anki-sync` header of four short fields. Anything larger is not a sync client.
const REQUEST_HEAD_BYTES_MAX: usize = 16 * 1024;
const HEADER: &str = "anki-sync";
/// Response headers a sync client reads; everything else is per-server framing.
const FORWARDED_RESPONSE_HEADERS: [&str; 3] = ["anki-original-size", "content-type", "location"];

/// Which server answers the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Primary {
    Upstream,
    Mata,
}

/// A request as the client sent it (`Injected`: as the tee mutated it), with the header
/// value the primary server received.
#[derive(Clone, Debug)]
pub struct Sent {
    pub path: String,
    pub header: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Client,
    Injected,
}

/// One request and what each server answered, labelled by implementation (not by role).
pub struct Exchange {
    pub seq: u64,
    pub origin: Origin,
    pub sent: Sent,
    /// `None` for a Mata-only endpoint, which upstream never saw.
    pub upstream: Option<Result<Response, String>>,
    pub mata: Result<Response, String>,
}

/// Whether `path` is an endpoint only Mata servers have.
pub fn mata_only(path: &str) -> bool {
    SyncEndpoint::from_path(path).is_some_and(|e| e.path().starts_with(MATA_PREFIX))
}

/// Paths of every Mata-only endpoint start with this (`SyncEndpoint::path`).
const MATA_PREFIX: &str = "mata/";

/// How often, out of `per`, the tee injects a mutated copy after a client request.
#[derive(Clone, Copy, Debug)]
pub struct Injection {
    pub seed: u64,
    pub one_in: u64,
}

/// Mutations of Mata-only requests draw from a stream of their own, so adding such
/// requests leaves every seed's mutations of Anki requests as they were.
struct Injector {
    anki: DeterministicRng,
    mata_only: DeterministicRng,
    one_in: u64,
}

/// Separates the Mata-only stream from the Anki one drawn from the same seed.
const MATA_ONLY_STREAM: u64 = 0x4D41_5441_4C41_5952;

pub struct Tee {
    pub addr: SocketAddr,
    exchanges: Receiver<Exchange>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Tee {
    pub fn start(
        upstream: SocketAddr,
        mata: SocketAddr,
        primary: Primary,
        injection: Option<Injection>,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("tee bind: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("tee addr: {e}"))?;
        let (tx, exchanges) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let mut state = State {
            upstream,
            mata,
            primary,
            keys: BTreeMap::new(),
            seq: 0,
            injection: injection.map(|i| Injector {
                anki: DeterministicRng::from_seed(i.seed),
                mata_only: DeterministicRng::from_seed(i.seed ^ MATA_ONLY_STREAM),
                one_in: i.one_in,
            }),
            tx,
        };
        let worker = thread::spawn(move || {
            // Clients send one request at a time (each waits for its answer), so serving
            // connections in turn keeps the two servers' request order identical.
            for stream in listener.incoming() {
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                state.serve(stream);
            }
        });
        Ok(Self {
            addr,
            exchanges,
            stop,
            worker: Some(worker),
        })
    }

    /// Every exchange since the last drain, in order.
    pub fn drain(&self) -> Vec<Exchange> {
        self.exchanges.try_iter().collect()
    }
}

impl Drop for Tee {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the accept loop so it sees the flag.
        let _ = TcpStream::connect(self.addr);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct State {
    upstream: SocketAddr,
    mata: SocketAddr,
    primary: Primary,
    /// Primary's key → shadow's key, for host keys and media session keys.
    keys: BTreeMap<String, String>,
    seq: u64,
    injection: Option<Injector>,
    tx: Sender<Exchange>,
}

impl State {
    fn serve(&mut self, mut stream: TcpStream) {
        let _ = stream.set_read_timeout(Some(REPLY_TIMEOUT));
        let _ = stream.set_write_timeout(Some(REPLY_TIMEOUT));
        let sent = match read_request(&mut stream) {
            Ok(sent) => sent,
            Err(err) => {
                let _ = write_response(&mut stream, 400, &[], err.as_bytes());
                return;
            }
        };
        let (upstream, mata) = self.forward(&sent);
        let primary = match (self.primary, &upstream) {
            (Primary::Upstream, Some(upstream)) => upstream,
            _ => &mata,
        };
        // On an error the client sees a dropped connection, as it would from that server.
        if let Ok(resp) = primary {
            let headers: Vec<(&str, &str)> = resp
                .headers
                .iter()
                .filter(|(k, _)| {
                    FORWARDED_RESPONSE_HEADERS
                        .iter()
                        .any(|h| k.eq_ignore_ascii_case(h))
                })
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let _ = write_response(&mut stream, resp.status, &headers, &resp.body);
        }
        drop(stream);
        self.learn_keys(&sent, &upstream, &mata);
        self.record(Origin::Client, sent.clone(), upstream, mata);
        self.inject(&sent);
    }

    fn forward(&self, sent: &Sent) -> (Option<Result<Response, String>>, Result<Response, String>) {
        let shadow_header = sent.header.as_deref().map(|h| self.shadow_header(h));
        let (primary_addr, shadow_addr) = match self.primary {
            Primary::Upstream => (self.upstream, self.mata),
            Primary::Mata => (self.mata, self.upstream),
        };
        let send = |addr: SocketAddr, header: Option<&str>| {
            let mut headers = vec![("Content-Type", "application/octet-stream")];
            if let Some(h) = header {
                headers.push((HEADER, h));
            }
            http::request(addr, "POST", &sent.path, &headers, &sent.body)
        };
        if mata_only(&sent.path) {
            let header = match self.primary {
                Primary::Mata => sent.header.as_deref(),
                Primary::Upstream => shadow_header.as_deref(),
            };
            return (None, send(self.mata, header));
        }
        let primary = send(primary_addr, sent.header.as_deref());
        let shadow = send(shadow_addr, shadow_header.as_deref());
        match self.primary {
            Primary::Upstream => (Some(primary), shadow),
            Primary::Mata => (Some(shadow), primary),
        }
    }

    /// The client's header with every key the primary minted replaced by the shadow's.
    /// Swaps the session key in the raw header text. Re-encoding through `Value` would
    /// normalize the mutated header (dropping a duplicated key, reordering), so upstream
    /// would answer a cleaner request than Mata received.
    fn shadow_header(&self, raw: &str) -> String {
        let Ok(Value::Object(header)) = serde_json::from_str::<Value>(raw) else {
            return raw.to_string();
        };
        let Some(Value::String(key)) = header.get("k") else {
            return raw.to_string();
        };
        let Some(shadow) = self.keys.get(key) else {
            return raw.to_string();
        };
        match (serde_json::to_string(key), serde_json::to_string(shadow)) {
            // Session keys are random hex, so their quoted form appears only as values.
            (Ok(from), Ok(to)) => raw.replace(&from, &to),
            _ => raw.to_string(),
        }
    }

    fn learn_keys(
        &mut self,
        sent: &Sent,
        upstream: &Option<Result<Response, String>>,
        mata: &Result<Response, String>,
    ) {
        let Some(upstream) = upstream else { return };
        let pointer = match SyncEndpoint::from_path(&sent.path) {
            Some(SyncEndpoint::HostKey) => "/key",
            Some(SyncEndpoint::MediaBegin) => "/data/sk",
            _ => return,
        };
        let key = |resp: &Result<Response, String>| -> Option<String> {
            let resp = resp.as_ref().ok().filter(|r| r.status == 200)?;
            let body = decode_body(&resp.body, mata_sync::SYNC_CHUNK_BYTES_MAX).ok()?;
            let json: Value = serde_json::from_slice(&body).ok()?;
            json.pointer(pointer)?.as_str().map(str::to_string)
        };
        let (primary, shadow) = match self.primary {
            Primary::Upstream => (key(upstream), key(mata)),
            Primary::Mata => (key(mata), key(upstream)),
        };
        if let (Some(primary), Some(shadow)) = (primary, shadow) {
            self.keys.insert(primary, shadow);
        }
    }

    fn record(
        &mut self,
        origin: Origin,
        sent: Sent,
        upstream: Option<Result<Response, String>>,
        mata: Result<Response, String>,
    ) {
        self.seq += 1;
        let _ = self.tx.send(Exchange {
            seq: self.seq,
            origin,
            sent,
            upstream,
            mata,
        });
    }

    fn inject(&mut self, original: &Sent) {
        let Some(injector) = self.injection.as_mut() else {
            return;
        };
        let one_in = injector.one_in;
        let rng = if mata_only(&original.path) {
            &mut injector.mata_only
        } else {
            &mut injector.anki
        };
        if rng.next_range_u64(one_in) != 0 {
            return;
        }
        let mutated = mutate_request(rng, original);
        let (upstream, mata) = self.forward(&mutated);
        self.learn_keys(&mutated, &upstream, &mata);
        self.record(Origin::Injected, mutated, upstream, mata);
    }
}

/// One seeded change to a request a client really sent: its compressed body, its JSON, its
/// header, or the endpoint it goes to.
fn mutate_request(rng: &mut DeterministicRng, original: &Sent) -> Sent {
    let mut out = original.clone();
    match pick(rng, 5) {
        0 => out.body = mutate_bytes(rng, &original.body),
        1 => {
            let json = decode_body(&original.body, mata_sync::SYNC_DB_BYTES_MAX)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
            match json {
                Some(json) => {
                    let mutated = mutate_json(rng, &json);
                    out.body = encode_body(mutated.to_string().as_bytes())
                        .unwrap_or_else(|_| original.body.clone());
                }
                None => out.body = mutate_bytes(rng, &original.body),
            }
        }
        2 => {
            // The header stays present: without one upstream falls back to the legacy
            // multipart transport, which mata-server does not implement (400 there,
            // and upstream resets the connection), so there is nothing to compare.
            out.header =
                original
                    .header
                    .as_ref()
                    .map(|raw| match serde_json::from_str::<Value>(raw) {
                        Ok(json) if pick(rng, 2) == 0 => mutate_json(rng, &json).to_string(),
                        _ => {
                            String::from_utf8_lossy(&mutate_bytes(rng, raw.as_bytes())).into_owned()
                        }
                    });
        }
        3 => {
            // Mata's own `/mata/v1/*` extensions are 404 on Anki servers by design.
            let endpoints: Vec<SyncEndpoint> = SyncEndpoint::ALL
                .into_iter()
                .filter(|e| !e.path().starts_with(MATA_PREFIX))
                .collect();
            out.path = format!("/{}", endpoints[pick(rng, endpoints.len())].path());
        }
        _ => {
            // The same request again: a client retrying after a lost response.
        }
    }
    out
}

fn read_request(stream: &mut TcpStream) -> Result<Sent, String> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let split = loop {
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if raw.len() > REQUEST_HEAD_BYTES_MAX {
            return Err("request head too large".to_string());
        }
        let n = stream
            .read(&mut buf)
            .map_err(|e| format!("tee read: {e}"))?;
        if n == 0 {
            return Err("client closed before the request head".to_string());
        }
        raw.extend_from_slice(&buf[..n]);
    };
    let head = std::str::from_utf8(&raw[..split]).map_err(|e| format!("request head: {e}"))?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("bad request line {request_line:?}"))?
        .to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let get = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };
    let mut rest = raw[split + 4..].to_vec();
    let body = if get("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        while !rest.ends_with(b"0\r\n\r\n") {
            let n = stream
                .read(&mut buf)
                .map_err(|e| format!("tee read: {e}"))?;
            if n == 0 {
                return Err("client closed inside a chunked body".to_string());
            }
            rest.extend_from_slice(&buf[..n]);
        }
        http::dechunk(&rest)?
    } else {
        let len: usize = get("content-length")
            .map(|v| v.parse().map_err(|e| format!("content-length {v:?}: {e}")))
            .transpose()?
            .unwrap_or(0);
        if len > mata_sync::SYNC_DB_BYTES_MAX {
            return Err(format!("request body of {len} bytes"));
        }
        while rest.len() < len {
            let n = stream
                .read(&mut buf)
                .map_err(|e| format!("tee read: {e}"))?;
            if n == 0 {
                return Err("client closed inside the body".to_string());
            }
            rest.extend_from_slice(&buf[..n]);
        }
        rest.truncate(len);
        rest
    };
    Ok(Sent {
        path,
        header: get(HEADER),
        body,
    })
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nConnection: close\r\nContent-Length: {}\r\n",
        reason(status),
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        _ => "Status",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_mata_endpoints_skip_upstream() {
        assert!(mata_only(&format!("/{}", SyncEndpoint::Layer.path())));
        assert!(!mata_only(&format!("/{}", SyncEndpoint::Meta.path())));
        assert!(!mata_only("/no/such/endpoint"));
    }
}

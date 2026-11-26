//! Suite plumbing: verdicts, panic capture and deterministic input mutation.

use std::cell::RefCell;
use std::panic::{self, AssertUnwindSafe};

use mata_core::{DeterministicRng, Rng};
use serde_json::{Map, Value};

/// What a suite concluded. Counts only, never timings, so output is reproducible.
pub enum Verdict {
    Pass { cases: u64, note: String },
    Skip(String),
}

pub type SuiteResult = Result<Verdict, String>;

pub fn pass(cases: u64, note: impl Into<String>) -> SuiteResult {
    Ok(Verdict::Pass {
        cases,
        note: note.into(),
    })
}

thread_local! {
    static LAST_PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Routes panic reports into [`guard`] instead of stderr, so a caught panic becomes a
/// suite failure with its location rather than noise interleaved with the summary.
pub fn install_panic_capture() {
    panic::set_hook(Box::new(|info| {
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic payload".to_string());
        let at = info
            .location()
            .map(|l| format!(" at {}:{}", l.file(), l.line()))
            .unwrap_or_default();
        LAST_PANIC.with(|p| *p.borrow_mut() = Some(format!("{msg}{at}")));
    }));
}

/// Runs `f`, turning a panic into `Err` with the panic message and location. Every input
/// the fuzzer feeds production code goes through here: a panic is always a bug.
pub fn guard<T>(what: &str, f: impl FnOnce() -> T) -> Result<T, String> {
    panic::catch_unwind(AssertUnwindSafe(f)).map_err(|_| {
        let msg = LAST_PANIC
            .with(|p| p.borrow_mut().take())
            .unwrap_or_else(|| "unknown panic".to_string());
        format!("{what}: panicked: {msg}")
    })
}

pub fn pick(rng: &mut DeterministicRng, bound: usize) -> usize {
    if bound == 0 {
        return 0;
    }
    usize::try_from(rng.next_range_u64(bound as u64)).unwrap_or(0)
}

/// Byte values that commonly sit on parser boundaries.
const INTERESTING_BYTES: [u8; 8] = [0x00, 0x01, 0x7f, 0x80, 0xff, b'{', b'"', b'\\'];

/// Applies 1-3 seeded structural mutations: bit flips, boundary bytes, truncation,
/// deletion, duplication and insertion.
pub fn mutate_bytes(rng: &mut DeterministicRng, input: &[u8]) -> Vec<u8> {
    let mut out = input.to_vec();
    let ops = 1 + pick(rng, 3);
    for _ in 0..ops {
        let len = out.len();
        match pick(rng, 6) {
            0 if len > 0 => {
                let i = pick(rng, len);
                out[i] ^= 1 << pick(rng, 8);
            }
            1 if len > 0 => {
                let i = pick(rng, len);
                out[i] = INTERESTING_BYTES[pick(rng, INTERESTING_BYTES.len())];
            }
            2 if len > 0 => out.truncate(pick(rng, len)),
            3 if len > 1 => {
                let start = pick(rng, len);
                let end = (start + 1 + pick(rng, 64)).min(len);
                out.drain(start..end);
            }
            4 if len > 0 => {
                let start = pick(rng, len);
                let end = (start + 1 + pick(rng, 64)).min(len);
                let chunk = out[start..end].to_vec();
                let at = pick(rng, out.len() + 1);
                out.splice(at..at, chunk);
            }
            _ => {
                let at = pick(rng, len + 1);
                let n = 1 + pick(rng, 8);
                let bytes: Vec<u8> = (0..n).map(|_| (rng.next_u64() & 0xff) as u8).collect();
                out.splice(at..at, bytes);
            }
        }
    }
    out
}

fn random_scalar(rng: &mut DeterministicRng) -> Value {
    match pick(rng, 8) {
        0 => Value::Null,
        1 => Value::Bool(rng.next_u64() & 1 == 1),
        2 => Value::from(-1),
        3 => Value::from(i64::MAX),
        4 => Value::from(rng.next_u64() as i64),
        5 => Value::from(1.5e300),
        6 => Value::from(""),
        _ => Value::from("\u{1f}::\u{0}<b>x</b>"),
    }
}

/// Mutates one randomly chosen node of a JSON document: replace it with a scalar of a
/// different type, drop an object key or array element, or wrap it in an array.
pub fn mutate_json(rng: &mut DeterministicRng, value: &Value) -> Value {
    let mut out = value.clone();
    let mut node = &mut out;
    loop {
        let descend = pick(rng, 3) != 0;
        let next = match node {
            Value::Object(map) if descend && !map.is_empty() => {
                let key = map.keys().nth(pick(rng, map.len())).cloned();
                key.map(|k| (Some(k), None))
            }
            Value::Array(items) if descend && !items.is_empty() => {
                Some((None, Some(pick(rng, items.len()))))
            }
            _ => None,
        };
        match next {
            Some((Some(key), _)) => {
                if pick(rng, 4) == 0
                    && let Value::Object(map) = &mut *node
                {
                    map.remove(&key);
                    return out;
                }
                let Value::Object(map) = node else { return out };
                let Some(child) = map.get_mut(&key) else {
                    return out;
                };
                node = child;
            }
            Some((None, Some(idx))) => {
                if pick(rng, 4) == 0
                    && let Value::Array(items) = &mut *node
                {
                    items.remove(idx);
                    return out;
                }
                let Value::Array(items) = node else {
                    return out;
                };
                let Some(child) = items.get_mut(idx) else {
                    return out;
                };
                node = child;
            }
            _ => break,
        }
    }
    *node = match pick(rng, 4) {
        0 => Value::Array(vec![node.take()]),
        1 => Value::Object(Map::new()),
        _ => random_scalar(rng),
    };
    out
}

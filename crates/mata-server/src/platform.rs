//! Real clock and OS randomness for the server process. Deterministic crates
//! only ever see these through the `Clock` and `Rng` traits.

use std::fs::File;
use std::io::Read;
use std::time::{SystemTime, UNIX_EPOCH};

use mata_core::{Clock, Rng};

#[derive(Debug, Clone, Copy)]
pub struct SystemClock;

impl SystemClock {
    pub fn read() -> Result<i64, String> {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|err| format!("system clock is before the Unix epoch: {err}"))?;
        i64::try_from(elapsed.as_millis())
            .map_err(|err| format!("system clock overflows epoch milliseconds: {err}"))
    }
}

impl Clock for SystemClock {
    fn now_epoch_ms(&self) -> i64 {
        match Self::read() {
            Ok(ms) => ms,
            // `main` validates the clock at startup, so this only fires if the host clock
            // is moved before 1970 while running; continuing would corrupt mtimes and ids.
            Err(msg) => panic!("{msg}"),
        }
    }
}

/// Cryptographically secure randomness from the kernel (host keys, salts).
pub struct OsRng {
    source: File,
}

impl OsRng {
    pub fn open() -> Result<Self, String> {
        File::open("/dev/urandom")
            .map(|source| Self { source })
            .map_err(|err| format!("open /dev/urandom: {err}"))
    }
}

impl Rng for OsRng {
    fn next_u64(&mut self) -> u64 {
        let mut buf = [0u8; 8];
        match self.source.read_exact(&mut buf) {
            Ok(()) => u64::from_le_bytes(buf),
            // Reads from an open /dev/urandom do not fail; if they do, issuing
            // predictable host keys would be worse than stopping.
            Err(err) => panic!("reading /dev/urandom failed: {err}"),
        }
    }
}

use std::time::{SystemTime, UNIX_EPOCH};

use mata_core::Clock;

use crate::error::{FfiResult, MataFfiError};

/// Wall clock for the app process; the deterministic core only sees it through `Clock`.
pub(crate) struct SystemClock;

impl SystemClock {
    pub(crate) fn read() -> FfiResult<i64> {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|err| MataFfiError::invalid(format!("system clock is before 1970: {err}")))?;
        i64::try_from(elapsed.as_millis())
            .map_err(|err| MataFfiError::invalid(format!("system clock overflows i64 ms: {err}")))
    }
}

impl Clock for SystemClock {
    fn now_epoch_ms(&self) -> i64 {
        match Self::read() {
            Ok(ms) => ms,
            // `MataCollection::open` validates the clock first, so this only fires if the
            // device clock is moved before 1970 mid-session; continuing would corrupt ids.
            Err(err) => panic!("{err}"),
        }
    }
}

/// Seed for GUID/id entropy. Reproducibility is a non-goal for the live app (DST covers
/// determinism); collisions across devices are what matter, so mix time with the pid.
pub(crate) fn entropy_seed(now_ms: i64) -> u64 {
    now_ms.cast_unsigned() ^ u64::from(std::process::id()).rotate_left(32)
}

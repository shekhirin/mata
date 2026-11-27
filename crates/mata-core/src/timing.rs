//! Upstream's day count since collection creation (rslib `scheduler/timing.rs`), which
//! review-card due dates are relative to.

use rusqlite::{Connection, OptionalExtension};

use crate::error::MataResult;

const SECS_PER_DAY: i64 = 86_400;
/// Upstream `fixed_offset_from_minutes` bounds offsets to ±23 hours.
const OFFSET_MINUTES_MAX: i64 = 23 * 60;
/// Upstream's v2 default when a collection lacks `rollover`.
const DEFAULT_ROLLOVER_HOUR: i64 = 4;

/// A config value from the `config` table, or from `col.conf` in a Schema 11
/// collection (legacy packages), where upstream keeps the same keys.
fn config_i64(conn: &Connection, key: &str) -> MataResult<Option<i64>> {
    let has_table: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'config'",
        [],
        |r| r.get(0),
    )?;
    if has_table > 0 {
        let raw: Option<Vec<u8>> = conn
            .query_row("SELECT val FROM config WHERE KEY = ?1", [key], |r| r.get(0))
            .optional()?;
        return Ok(raw.and_then(|v| {
            serde_json::from_slice::<serde_json::Value>(&v)
                .ok()?
                .as_i64()
        }));
    }
    let conf: String = conn.query_row("SELECT conf FROM col LIMIT 1", [], |r| r.get(0))?;
    Ok(serde_json::from_str::<serde_json::Value>(&conf)
        .ok()
        .and_then(|v| v.get(key)?.as_i64()))
}

/// Seconds east of UTC for upstream's "minutes west" config values.
fn east_secs(minutes_west: i64) -> i64 {
    -minutes_west.clamp(-OFFSET_MINUTES_MAX, OFFSET_MINUTES_MAX) * 60
}

/// Days since the collection's creation at `now_secs`, as upstream's
/// `timing_today().days_elapsed`. The current UTC offset is the collection's
/// `localOffset` (upstream's server-side source); without one it is UTC, since Mata's
/// core has no wall-clock timezone.
pub fn sched_days_elapsed(conn: &Connection, now_secs: i64) -> MataResult<u32> {
    let crt: i64 = conn.query_row("SELECT crt FROM col WHERE id = 1", [], |r| r.get(0))?;
    let sched_v1 = config_i64(conn, "schedVer")?.is_none_or(|v| v == 1);
    if sched_v1 {
        return Ok(clamp_days((now_secs - crt).div_euclid(SECS_PER_DAY)));
    }
    let rollover = config_i64(conn, "rollover")?.unwrap_or(DEFAULT_ROLLOVER_HOUR);
    let current_east = east_secs(config_i64(conn, "localOffset")?.unwrap_or(0));
    let now_local = now_secs + current_east;
    match config_i64(conn, "creationOffset")? {
        // Legacy cutoff: the creation day at rollover, in the current offset.
        None => {
            let crt_local = crt + current_east;
            let crt_at_rollover =
                crt_local.div_euclid(SECS_PER_DAY) * SECS_PER_DAY + rollover * 3600 - current_east;
            Ok(clamp_days(
                (now_secs - crt_at_rollover).div_euclid(SECS_PER_DAY),
            ))
        }
        Some(creation_west) => {
            let created_day = (crt + east_secs(creation_west)).div_euclid(SECS_PER_DAY);
            let today = now_local.div_euclid(SECS_PER_DAY);
            let rollover_passed = now_local.rem_euclid(SECS_PER_DAY) >= rollover * 3600;
            let days = today - created_day - i64::from(!rollover_passed);
            Ok(clamp_days(days))
        }
    }
}

/// Upstream stores the count as `u32` and never goes below day 0.
fn clamp_days(days: i64) -> u32 {
    u32::try_from(days.max(0)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{init_schema_v18, open_anki_in_memory};

    fn col(crt: i64, sched: &str, creation: Option<&str>) -> MataResult<Connection> {
        let c = open_anki_in_memory()?;
        init_schema_v18(&c, crt, crt * 1000)?;
        c.execute("UPDATE col SET crt = ?1", [crt])?;
        c.execute(
            "UPDATE config SET val = ?1 WHERE KEY = 'schedVer'",
            [sched.as_bytes()],
        )?;
        match creation {
            Some(v) => c.execute(
                "INSERT OR REPLACE INTO config (KEY, usn, mtime_secs, val) VALUES ('creationOffset', 0, 0, ?1)",
                [v.as_bytes()],
            )?,
            None => c.execute("DELETE FROM config WHERE KEY = 'creationOffset'", [])?,
        };
        Ok(c)
    }

    #[test]
    fn matches_upstream_day_rules() -> MataResult<()> {
        // 2019-12-01 02:00 UTC, upstream's own test date.
        let crt = 1_575_165_600;
        let new = col(crt, "2", Some("0"))?;
        assert_eq!(sched_days_elapsed(&new, crt)?, 0);
        assert_eq!(
            sched_days_elapsed(&new, crt - SECS_PER_DAY)?,
            0,
            "never negative"
        );
        assert_eq!(
            sched_days_elapsed(&new, crt + 24 * 3600)?,
            0,
            "2am next day: before rollover"
        );
        assert_eq!(
            sched_days_elapsed(&new, crt + 26 * 3600)?,
            1,
            "4am next day rolls over"
        );
        let legacy = col(crt, "2", None)?;
        assert_eq!(sched_days_elapsed(&legacy, crt + 26 * 3600)?, 1);
        let v1 = col(crt, "1", None)?;
        assert_eq!(sched_days_elapsed(&v1, crt + 3 * SECS_PER_DAY + 1)?, 3);
        Ok(())
    }
}

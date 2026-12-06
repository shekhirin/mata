//! Answering cards: Mata's review path (`mata-ffi`, what the apps call) against upstream's
//! v3 `answer_card`, from the same collection file at the same instants.
//!
//! Each seed builds a collection in upstream (Basic and reversed notes, random learning and
//! relearning steps, maximum answer time), copies the file to Mata, and then answers random
//! cards with random ratings and answer times on both, advancing a shared clock by seconds
//! to weeks. Upstream reads the time from the OS, so its process runs under libfaketime
//! with the clock frozen at each instant (`MATA_LIBFAKETIME`, pinned in `flake.nix`), and
//! with `ANKI_TEST_MODE` so it draws no interval fuzz (Mata has none).
//!
//! Seeds alternate between upstream's FSRS and SM-2 modes. After every answer both
//! collections must agree on the study day and, for every card, type, queue, left, reps,
//! lapses and due (seconds after the answer for intraday learning, days after today for day
//! learning and reviews), ivl and factor; and the new revlog row on ease, type, ivl,
//! lastIvl, factor and time. Some differences are by design and listed in
//! `divergences.json`: review intervals (Mata's FSRS-5 shadow against upstream's own),
//! FSRS's sub-day intervals, and the difficulty upstream's FSRS mode writes to
//! `revlog.factor`. Everything else must match.
//!
//! So every answer starts from the same card, Mata's answered card then takes upstream's
//! row: a difference is reported once, where it arises, not again on every later answer.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use mata_core::{Clock, DeterministicRng, Rng};
use mata_ffi::{MataCollection, Rating, StudyScope};
use serde_json::{Value, json};

use super::verdict;
use crate::harness::{SuiteResult, guard, pick};
use crate::oracle::OracleEnv;
use crate::oracle::canon::Divergences;

const SUITE: &str = "diff/answers";
/// Seeds the release gate runs; the hourly fuzzer draws its own.
const GATE_SEEDS: u64 = 8;
const ANSWERS: u64 = 40;
/// 2024-03-01T00:00:00Z: an ordinary day, far from leap seconds and year ends.
const BASE_SECS: i64 = 1_709_251_200;
const DAY_SECS: i64 = 86_400;
/// Step lengths in minutes that deck options offer and users pick: minutes to two days.
const STEP_MINUTES: &[f64] = &[1.0, 5.0, 10.0, 15.0, 30.0, 60.0, 180.0, 1440.0, 2880.0];

#[derive(Clone)]
struct SharedClock(Arc<AtomicI64>);

impl Clock for SharedClock {
    fn now_epoch_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// A Mata-side fault the canary injects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    None,
    /// Every learning card's `left` drifts by one after each answer.
    LeftDrift,
}

/// Upstream's frozen clock: libfaketime reads this file on every time call.
struct FakeTime {
    file: PathBuf,
}

impl FakeTime {
    fn set(&self, secs: i64, ticking: bool) -> Result<(), String> {
        let stamp = utc_stamp(secs);
        // `@` starts the clock there and lets it run; a bare stamp freezes it.
        let text = if ticking { format!("@{stamp}") } else { stamp };
        std::fs::write(&self.file, text).map_err(|e| format!("write faketime: {e}"))
    }
}

/// `YYYY-MM-DD HH:MM:SS` in UTC, libfaketime's format.
fn utc_stamp(secs: i64) -> String {
    let days = secs.div_euclid(DAY_SECS);
    let rem = secs.rem_euclid(DAY_SECS);
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// `ANKI_TEST_MODE` also moves upstream's clock back two hours between 02:00 and 04:00
/// local time (a pylib test hack, `rslib/src/timestamp.rs`); answers skip that window.
fn outside_test_mode_shift(secs: i64) -> i64 {
    let hour = secs.rem_euclid(DAY_SECS) / 3600;
    if (2..4).contains(&hour) {
        secs - secs.rem_euclid(DAY_SECS) + 4 * 3600 + secs.rem_euclid(3600)
    } else {
        secs
    }
}

fn rating_of(index: usize) -> Rating {
    match index {
        0 => Rating::Again,
        1 => Rating::Hard,
        2 => Rating::Good,
        _ => Rating::Easy,
    }
}

/// One side's rows: cards by id and the revlog in id order.
#[derive(Debug, Default)]
struct Rows {
    today: i64,
    cards: BTreeMap<i64, Vec<i64>>,
    revlog: Vec<Vec<i64>>,
}

const CARD_FIELDS: [&str; 11] = [
    "id", "type", "queue", "due", "ivl", "factor", "reps", "lapses", "left", "odue", "odid",
];
const REVLOG_FIELDS: [&str; 8] = [
    "id", "cid", "ease", "ivl", "lastIvl", "factor", "time", "type",
];

fn ints(v: &Value) -> Result<Vec<i64>, String> {
    v.as_array()
        .ok_or_else(|| format!("not a row: {v}"))?
        .iter()
        .map(|x| x.as_i64().ok_or_else(|| format!("not an integer: {x}")))
        .collect()
}

fn upstream_rows(v: &Value) -> Result<Rows, String> {
    let mut rows = Rows {
        today: v["today"].as_i64().ok_or("no today")?,
        ..Rows::default()
    };
    for c in v["cards"].as_array().ok_or("no cards")? {
        let r = ints(c)?;
        rows.cards.insert(r[0], r);
    }
    for r in v["revlog"].as_array().ok_or("no revlog")? {
        rows.revlog.push(ints(r)?);
    }
    Ok(rows)
}

fn mata_rows(db: &Path, today: i64) -> Result<Rows, String> {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("open {}: {e}", db.display()))?;
    let query = |sql: &str, n: usize| -> Result<Vec<Vec<i64>>, String> {
        let mut stmt = conn.prepare(sql).map_err(|e| format!("{sql}: {e}"))?;
        stmt.query_map([], |row| (0..n).map(|i| row.get::<_, i64>(i)).collect())
            .map_err(|e| format!("{sql}: {e}"))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("{sql}: {e}"))
    };
    let mut rows = Rows {
        today,
        ..Rows::default()
    };
    for r in query(
        "SELECT id, type, queue, due, ivl, factor, reps, lapses, left, odue, odid FROM cards ORDER BY id",
        CARD_FIELDS.len(),
    )? {
        rows.cards.insert(r[0], r);
    }
    rows.revlog = query(
        "SELECT id, cid, ease, ivl, lastIvl, factor, time, type FROM revlog ORDER BY id",
        REVLOG_FIELDS.len(),
    )?;
    Ok(rows)
}

/// Card fields normalised to what both sides must agree on: `due` relative to the answer
/// (learning, in seconds) or to today (day learning and review, in days).
fn card_view(row: &[i64], now_secs: i64, today: i64) -> BTreeMap<&'static str, i64> {
    let mut out = BTreeMap::new();
    for (i, name) in CARD_FIELDS.iter().enumerate().skip(1) {
        out.insert(*name, row[i]);
    }
    let queue = row[2];
    let due = row[3];
    match queue {
        1 => {
            out.insert("due", due - now_secs);
        }
        2 | 3 => {
            out.insert("due", due - today);
        }
        _ => {}
    }
    out
}

struct Run<'a> {
    seed: u64,
    /// Upstream's mode, in every failure line.
    mode: &'static str,
    fault: Fault,
    rng: DeterministicRng,
    up: crate::oracle::Pylib,
    time: FakeTime,
    now: Arc<AtomicI64>,
    col: Arc<MataCollection>,
    db: PathBuf,
    failures: &'a mut Vec<String>,
}

struct Setup {
    up: crate::oracle::Pylib,
    time: FakeTime,
    rng: DeterministicRng,
    start: i64,
    fsrs: bool,
    notes: String,
}

fn setup(env: &OracleEnv, seed: u64, work: &Path) -> Result<Setup, String> {
    let mut rng = DeterministicRng::from_seed(seed ^ 0xA25E_0000_0000_0001);
    let time = FakeTime {
        file: work.join("faketime"),
    };
    let start = outside_test_mode_shift(BASE_SECS + rng.next_range_u64(DAY_SECS as u64) as i64);
    time.set(start, true)?;
    let mut up = env.pylib_timed(work, &time.file)?;
    up.open()?;
    let mut ops = Vec::new();
    for i in 0..2 + rng.next_range_u64(5) {
        let notetype = if rng.next_range_u64(3) == 0 {
            "Basic (and reversed card)"
        } else {
            "Basic"
        };
        ops.push(
            json!({"op": "add_note", "notetype": notetype, "deck": "Default",
            "fields": [format!("front {i}"), format!("back {i}")], "tags": []}),
        );
    }
    let added = up.ok(json!({"op": "apply", "ops": ops}))?;
    if let Some(bad) = added
        .as_array()
        .and_then(|a| a.iter().find(|r| r["ok"] != true))
    {
        return Err(format!("upstream add_note failed: {bad}"));
    }
    let steps = |rng: &mut DeterministicRng, max: u64| -> Vec<f64> {
        let mut s: Vec<f64> = (0..rng.next_range_u64(max + 1))
            .map(|_| STEP_MINUTES[pick(rng, STEP_MINUTES.len())])
            .collect();
        s.sort_by(f64::total_cmp);
        s
    };
    let learn = steps(&mut rng, 3);
    let relearn = steps(&mut rng, 2);
    let fsrs = seed.is_multiple_of(2);
    up.ok(json!({"op": "set_steps", "learn": learn, "relearn": relearn, "fsrs": fsrs}))?;
    let notes = format!("fsrs {fsrs}, learn {learn:?}, relearn {relearn:?}");
    Ok(Setup {
        up,
        time,
        rng,
        start,
        fsrs,
        notes,
    })
}

impl Run<'_> {
    fn fail(&mut self, at: &str, what: String) {
        self.failures
            .push(format!("seed {} {} {at}: {what}", self.seed, self.mode));
    }

    fn compare(&mut self, at: &str, card: i64, up: &Rows, mata: &Rows, now_secs: i64) {
        if up.today != mata.today {
            self.fail(
                at,
                format!("today: mata {} upstream {}", mata.today, up.today),
            );
        }
        // Upstream's FSRS turns an interval under a day into a (re)learning delay with no
        // step left (`left` 0); Mata's day-granular shadow has no such state, so the card
        // and its revlog row differ as a whole: one line, not one per field.
        let short_term = up
            .cards
            .get(&card)
            .is_some_and(|u| matches!(u[2], 1 | 3) && u[8] == 0);
        if short_term {
            let u = &up.cards[&card];
            let m = mata.cards.get(&card).map(|m| (m[1], m[2], m[4]));
            self.fail(
                at,
                format!(
                    "card {card} FSRS sub-day interval: upstream type {} queue {}, mata (type, queue, ivl) {m:?}",
                    u[1], u[2]
                ),
            );
        }
        let ids: std::collections::BTreeSet<i64> =
            up.cards.keys().chain(mata.cards.keys()).copied().collect();
        for id in ids {
            if short_term && id == card {
                continue;
            }
            match (up.cards.get(&id), mata.cards.get(&id)) {
                (Some(u), Some(m)) => {
                    let (u, m) = (
                        card_view(u, now_secs, up.today),
                        card_view(m, now_secs, mata.today),
                    );
                    let (kind, queue) = (u["type"], u["queue"]);
                    for (name, uv) in &u {
                        if m[name] != *uv {
                            self.fail(
                                at,
                                format!(
                                    "card {id} type {kind} queue {queue} {name}: mata {} upstream {uv}",
                                    m[name]
                                ),
                            );
                        }
                    }
                }
                (u, m) => self.fail(at, format!("card {id}: mata {m:?} upstream {u:?}")),
            }
        }
        if up.revlog.len() != mata.revlog.len() {
            self.fail(
                at,
                format!(
                    "revlog rows: mata {} upstream {}",
                    mata.revlog.len(),
                    up.revlog.len()
                ),
            );
            return;
        }
        if short_term {
            return;
        }
        if let (Some(u), Some(m)) = (up.revlog.last(), mata.revlog.last()) {
            // ids are answer instants, the same on both sides.
            for (i, name) in REVLOG_FIELDS.iter().enumerate() {
                if u[i] != m[i] {
                    let kind = if u[3] < 0 { "step" } else { "review" };
                    self.fail(
                        at,
                        format!("revlog ({kind}) {name}: mata {} upstream {}", m[i], u[i]),
                    );
                }
            }
        }
    }

    /// Gives Mata's `card` upstream's row (see the module docs).
    fn adopt(&self, card: i64, up: &Rows) -> Result<(), String> {
        let Some(u) = up.cards.get(&card) else {
            return Ok(());
        };
        let conn = rusqlite::Connection::open(&self.db).map_err(|e| format!("open: {e}"))?;
        conn.execute(
            "UPDATE cards SET type = ?2, queue = ?3, due = ?4, ivl = ?5, factor = ?6, reps = ?7, \
             lapses = ?8, left = ?9 WHERE id = ?1",
            rusqlite::params![card, u[1], u[2], u[3], u[4], u[5], u[6], u[7], u[8]],
        )
        .map_err(|e| format!("adopt card {card}: {e}"))?;
        Ok(())
    }

    async fn answer(&mut self, n: u64, at_secs: i64) -> Result<(), String> {
        let up = upstream_rows(&self.up.ok(json!({"op": "card_rows"}))?)?;
        let cards: Vec<i64> = up.cards.keys().copied().collect();
        let card = cards[pick(&mut self.rng, cards.len())];
        let rating = pick(&mut self.rng, 4);
        // Past upstream's default 60 s cap now and then.
        let ms = 500 + self.rng.next_range_u64(90_000) as i64;
        self.time.set(at_secs, false)?;
        self.now.store(at_secs * 1000, Ordering::SeqCst);
        let at = format!(
            "answer {n} (card {card} rating {} at {at_secs})",
            rating + 1
        );
        let up_result = self
            .up
            .call(&json!({"op": "answer", "card": card, "rating": rating, "ms": ms}))?;
        let session = self
            .col
            .study_session(StudyScope::Collection)
            .await
            .map_err(|e| format!("session: {e:?}"))?;
        let mata_result = session.answer(card, rating_of(rating), ms as u32).await;
        match (&up_result, &mata_result) {
            (Ok(_), Ok(_)) => {}
            (Err(u), Err(m)) => {
                self.fail(
                    &at,
                    format!(
                        "both rejected (mata {m:?}, upstream {}: {})",
                        u.kind, u.error
                    ),
                );
                return Ok(());
            }
            _ => {
                self.fail(
                    &at,
                    format!(
                        "outcome: mata {:?} upstream {:?}",
                        mata_result.as_ref().map(|_| "ok"),
                        up_result.as_ref().map(|_| "ok").map_err(|r| &r.error)
                    ),
                );
                return Ok(());
            }
        }
        if self.fault == Fault::LeftDrift {
            let conn = rusqlite::Connection::open(&self.db).map_err(|e| format!("open: {e}"))?;
            conn.execute("UPDATE cards SET left = left + 1 WHERE queue IN (1, 3)", [])
                .map_err(|e| format!("drift: {e}"))?;
        }
        let up = upstream_rows(&self.up.ok(json!({"op": "card_rows"}))?)?;
        let today = self
            .col
            .study_view()
            .await
            .map_err(|e| format!("view: {e:?}"))?
            .today;
        let mata = mata_rows(&self.db, today)?;
        self.compare(&at, card, &up, &mata, at_secs);
        self.adopt(card, &up)
    }
}

fn run_seed(env: &OracleEnv, seed: u64, fault: Fault) -> Result<(Vec<String>, String), String> {
    let work = env.scratch(&format!("diff-answers-{seed}"))?;
    let Setup {
        mut up,
        time,
        mut rng,
        start,
        fsrs,
        notes,
    } = setup(env, seed, &work)?;
    let mata_dir = work.join("mata");
    std::fs::create_dir_all(&mata_dir).map_err(|e| format!("mata dir: {e}"))?;
    let db = mata_dir.join("collection.anki2");
    up.ok(json!({"op": "export_db", "path": db.to_string_lossy()}))?;
    let now = Arc::new(AtomicI64::new(start * 1000));
    let col = MataCollection::open_simulated(mata_dir, Box::new(SharedClock(now.clone())), seed)
        .map_err(|e| format!("open mata: {e:?}"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    let mut failures = Vec::new();
    let mut run = Run {
        seed,
        mode: if fsrs { "fsrs" } else { "sm2" },
        fault,
        rng: DeterministicRng::from_seed(rng.next_u64()),
        up,
        time,
        now,
        col,
        db,
        failures: &mut failures,
    };
    let mut at = start + 60;
    runtime.block_on(async {
        for n in 0..ANSWERS {
            run.answer(n, at).await?;
            let gap = match run.rng.next_range_u64(10) {
                // Within a step or two: how a session goes.
                0..=5 => 1 + run.rng.next_range_u64(1800) as i64,
                // Hours: later the same day or across the rollover.
                6..=7 => 3600 + run.rng.next_range_u64(20 * 3600) as i64,
                // Days to weeks: reviews come due.
                _ => DAY_SECS + run.rng.next_range_u64(21 * DAY_SECS as u64) as i64,
            };
            at = outside_test_mode_shift(at + gap);
        }
        Ok::<(), String>(())
    })?;
    Ok((failures, notes))
}

pub fn answers() -> SuiteResult {
    let env = OracleEnv::locate()?;
    let divergences = Divergences::load(SUITE)?;
    let mut failures = Vec::new();
    for seed in 0..GATE_SEEDS {
        let (f, _) = guard(SUITE, || run_seed(&env, seed, Fault::None))??;
        failures.extend(f);
    }
    let failures = divergences.filter(failures);
    verdict(
        SUITE,
        GATE_SEEDS * ANSWERS,
        format!("{GATE_SEEDS} seeds of {ANSWERS} answers alike in Mata and upstream"),
        failures,
        &divergences,
    )
}

pub fn fuzz_seed(seed: u64) -> Result<(), String> {
    let env = OracleEnv::locate()?;
    let divergences = Divergences::load(SUITE)?;
    let (failures, notes) = run_seed(&env, seed, Fault::None)?;
    let failures = divergences.filter(failures);
    if failures.is_empty() {
        return Ok(());
    }
    let log = crate::oracle::write_log(&format!("{SUITE}-{seed}"), &failures);
    Err(format!(
        "{} differences from upstream ({notes}; first: {}; all in {log})",
        failures.len(),
        failures[0]
    ))
}

/// A Mata collection whose learning cards drift a step must show up against upstream.
pub fn canary_answers(env: &OracleEnv) -> Result<(), String> {
    let divergences = Divergences::load(SUITE)?;
    for seed in 0..GATE_SEEDS {
        let (failures, _) = run_seed(env, seed, Fault::LeftDrift)?;
        if !divergences.filter(failures).is_empty() {
            return Ok(());
        }
    }
    Err("canary_answers: learning steps drifting by one went unnoticed".to_string())
}

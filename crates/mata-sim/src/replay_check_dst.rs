//! Replay checks (`mata_core::replay_check`) end to end: a device answers through the apps'
//! API while a server-side `ReplayCopy` replays its synced answers and judges the counts
//! the device recorded after each one.
//!
//! Each seed builds a few decks and notes, seeds the copy from the device, then interleaves
//! answers with random ratings, answer-then-undo, time-zone changes, pausing decks, new-card
//! limit edits, clock jumps of minutes to days, and syncs (the device's checkpoints go to
//! the copy, which replays everything after where it stands and reseeds when it falls out
//! of step).
//!
//! Invariants:
//! - no check is ever a mismatch: the same answers from the same inputs give the same
//!   counts;
//! - an answer made while the copy held everything the device held (no edit since the last
//!   seed) is compared and matches exactly (both sides run the CPU reference), however the
//!   device's time zone and paused decks moved;
//! - such a batch leaves the copy in step with the device;
//! - every checkpoint gets a verdict, and none is lost to undo (an undone answer's
//!   checkpoint goes with it);
//! - the whole run, verdicts included, replays bit-identically from its seed.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use mata_core::{Clock, DeterministicRng, NotComparable, ReplayCheckpoint, ReplayVerdict, Rng};
use mata_ffi::replay::ReplayCopy;
use mata_ffi::{MataCollection, NewNoteInput, Rating, StudyScope};

const BASE_MS: i64 = 1_700_000_000_000;
const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;
const STEPS: u64 = 48;
const ENDPOINT: &str = "https://sim.invalid/";

/// A deliberately broken check, standing in for the bugs the invariants exist to catch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// The device reports a count one higher than it showed.
    CorruptCount,
    /// The replay counts as if no deck were paused.
    IgnorePaused,
    /// The replay counts in UTC whatever the device's time zone.
    IgnoreOffset,
}

#[derive(Clone)]
struct SimClock(Arc<AtomicI64>);

impl Clock for SimClock {
    fn now_epoch_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// A run's directories, removed when the run ends.
struct RunDir(PathBuf);

impl RunDir {
    fn new(seed: u64, run: u32) -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!(
            "mata-sim-replay-{seed}-{run}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| format!("clear {}: {e}", dir.display()))?;
        }
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        Ok(Self(dir))
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn err<E: std::fmt::Debug>(ctx: &'static str) -> impl FnOnce(E) -> String {
    move |e| format!("{ctx}: {e:?}")
}

/// The copy blocks on its worker, as the server's replay thread does; tokio refuses that on
/// a runtime thread, so each call runs on a thread of its own.
fn blocking<T: Send>(f: impl FnOnce() -> T + Send) -> Result<T, String> {
    std::thread::scope(|s| {
        s.spawn(f)
            .join()
            .map_err(|_| "replay copy call panicked".to_string())
    })
}

fn rating(rng: &mut DeterministicRng) -> Rating {
    match rng.next_range_u64(10) {
        0..=1 => Rating::Again,
        2 => Rating::Hard,
        3..=8 => Rating::Good,
        _ => Rating::Easy,
    }
}

struct Run {
    seed: u64,
    fault: Option<Fault>,
    rng: DeterministicRng,
    now: Arc<AtomicI64>,
    dir: PathBuf,
    col: Arc<MataCollection>,
    copy: ReplayCopy,
    decks: Vec<i64>,
    paused: BTreeSet<i64>,
    /// An edit the copy cannot see happened since it was last seeded.
    edited: bool,
    /// Answers made while the copy held everything the device held.
    clean: BTreeSet<i64>,
    /// Checkpoints the device holds, which the next sync judges.
    unsent: BTreeSet<i64>,
    compared: usize,
    trace: Vec<String>,
}

impl Run {
    async fn new(seed: u64, dir: &RunDir, fault: Option<Fault>) -> Result<Self, String> {
        let mut rng = DeterministicRng::from_seed(seed ^ 0x2E91_A7C4_0000_0001);
        let now = Arc::new(AtomicI64::new(
            BASE_MS + rng.next_range_u64(DAY_MS as u64) as i64,
        ));
        let col = MataCollection::open_simulated(
            dir.0.join("device"),
            Box::new(SimClock(now.clone())),
            seed,
        )
        .map_err(err("open device"))?;
        let copy_dir = dir.0.join("copy");
        let copy = blocking(move || ReplayCopy::open(copy_dir))?.map_err(err("open copy"))?;
        let mut run = Self {
            seed,
            fault,
            rng,
            now,
            dir: dir.0.clone(),
            col,
            copy,
            decks: vec![1],
            paused: BTreeSet::new(),
            edited: false,
            clean: BTreeSet::new(),
            unsent: BTreeSet::new(),
            compared: 0,
            trace: Vec::new(),
        };
        run.populate().await?;
        run.col
            .record_replay_checkpoints(ENDPOINT.to_string())
            .await
            .map_err(err("record checkpoints"))?;
        run.seed_copy().await?;
        Ok(run)
    }

    async fn populate(&mut self) -> Result<(), String> {
        for name in ["Lang", "Lang::Vocab", "Geo"] {
            if self.rng.next_range_u64(3) != 0 {
                let id = self
                    .col
                    .create_deck(name.to_string())
                    .await
                    .map_err(err("create deck"))?;
                self.decks.push(id);
            }
        }
        let notetypes = self.col.notetypes().await.map_err(err("notetypes"))?;
        let basic = notetypes
            .iter()
            .find(|n| n.name == "Basic")
            .map(|n| n.id)
            .ok_or("no Basic notetype")?;
        for i in 0..6 + self.rng.next_range_u64(14) {
            let deck_id = self.decks[self.rng.next_range_u64(self.decks.len() as u64) as usize];
            self.col
                .add_note(NewNoteInput {
                    deck_id,
                    notetype_id: basic,
                    fields: vec![format!("front {i}"), format!("back {i}")],
                    tags: Vec::new(),
                    allow_duplicate: false,
                })
                .await
                .map_err(err("add note"))?;
            self.tick(1_000);
        }
        Ok(())
    }

    fn tick(&self, ms: i64) {
        self.now.fetch_add(ms, Ordering::SeqCst);
    }

    fn fail(&self, step: u64, what: String) -> String {
        format!(
            "seed {} step {step}: {what}\n  trace tail: {:?}",
            self.seed,
            &self.trace[self.trace.len().saturating_sub(8)..]
        )
    }

    async fn seed_copy(&mut self) -> Result<(), String> {
        let (anki, layer) = (self.dir.join("seed.anki2"), self.dir.join("seed.mata"));
        self.col
            .snapshot_files(anki.clone(), layer.clone())
            .await
            .map_err(err("snapshot"))?;
        let copy = &self.copy;
        blocking(|| copy.seed(&anki, &layer))?.map_err(err("seed copy"))?;
        for file in [&anki, &layer] {
            std::fs::remove_file(file).map_err(err("remove snapshot"))?;
        }
        self.edited = false;
        Ok(())
    }

    /// The fault, applied to what the replay is handed.
    fn tamper(&self, checkpoints: &mut [ReplayCheckpoint]) {
        for c in checkpoints {
            match self.fault {
                None => {}
                Some(Fault::CorruptCount) => c.review_count += 1,
                Some(Fault::IgnorePaused) => c.paused_decks.clear(),
                Some(Fault::IgnoreOffset) => c.utc_offset_secs = 0,
            }
        }
    }

    async fn sync(&mut self, step: u64) -> Result<(), String> {
        let copy = &self.copy;
        let after = blocking(|| copy.last_revlog_id())?.map_err(err("copy cursor"))?;
        let (answers, mut checkpoints, live) = self
            .col
            .replay_inputs(after)
            .await
            .map_err(err("replay inputs"))?;
        let sent: BTreeSet<i64> = checkpoints.iter().map(|c| c.revlog_id).collect();
        if sent != self.unsent {
            return Err(self.fail(
                step,
                format!(
                    "device holds checkpoints {sent:?}, answers left {:?}",
                    self.unsent
                ),
            ));
        }
        self.tamper(&mut checkpoints);
        let copy = &self.copy;
        let run = blocking(|| copy.replay(answers, checkpoints, live))?.map_err(err("replay"))?;
        if run.checks.len() != sent.len() {
            return Err(self.fail(
                step,
                format!(
                    "{} checkpoints sent, {} judged",
                    sent.len(),
                    run.checks.len()
                ),
            ));
        }
        let mut all_clean = true;
        for check in &run.checks {
            let id = check.device.revlog_id;
            self.trace
                .push(format!("{step} verdict {id} {:?}", check.verdict));
            if check.verdict == ReplayVerdict::Mismatch {
                return Err(self.fail(
                    step,
                    format!(
                        "mismatch at {id}: device {:?} replay {:?}",
                        check.device, check.replay
                    ),
                ));
            }
            if self.clean.remove(&id) {
                if check.verdict != ReplayVerdict::Match {
                    return Err(self.fail(
                        step,
                        format!(
                            "answer {id} from the copy's own inputs judged {:?}: device {:?} replay {:?}",
                            check.verdict, check.device, check.replay
                        ),
                    ));
                }
                self.compared += 1;
            } else {
                all_clean = false;
                if matches!(
                    check.verdict,
                    ReplayVerdict::NotComparable(
                        NotComparable::Late | NotComparable::MissingAnswer
                    )
                ) {
                    return Err(self.fail(step, format!("answer {id} judged {:?}", check.verdict)));
                }
            }
        }
        if all_clean && !self.edited && !run.in_step {
            return Err(self.fail(step, "a clean batch left the copy out of step".to_string()));
        }
        self.col
            .forget_replay_checkpoints(sent.into_iter().collect())
            .await
            .map_err(err("forget checkpoints"))?;
        self.unsent.clear();
        self.trace.push(format!(
            "{step} sync replayed={} in_step={}",
            run.replayed, run.in_step
        ));
        if !run.in_step {
            self.seed_copy().await?;
        }
        Ok(())
    }

    async fn answer(&mut self, step: u64, undo: bool) -> Result<(), String> {
        let session = self
            .col
            .study_session(StudyScope::Collection)
            .await
            .map_err(err("session"))?;
        let Some(next) = session.next_card().await.map_err(err("next card"))? else {
            self.trace.push(format!("{step} done"));
            return Ok(());
        };
        let think = 2_000 + self.rng.next_range_u64(20_000) as i64;
        self.tick(think);
        let rating = rating(&mut self.rng);
        let answered = session
            .answer(next.card.id, rating, 3_000)
            .await
            .map_err(err("answer"))?;
        if undo {
            let undone = session.undo().await.map_err(err("undo"))?;
            if undone.removed_revlog_id != answered.revlog_id {
                return Err(self.fail(step, format!("undo removed {}", undone.removed_revlog_id)));
            }
            self.trace
                .push(format!("{step} answer-undo {} {rating:?}", next.card.id));
            return Ok(());
        }
        self.unsent.insert(answered.revlog_id);
        if !self.edited {
            self.clean.insert(answered.revlog_id);
        }
        self.trace.push(format!(
            "{step} answer {} {rating:?} -> {}",
            next.card.id, answered.revlog_id
        ));
        Ok(())
    }

    async fn step(&mut self, step: u64) -> Result<(), String> {
        match self.rng.next_range_u64(100) {
            0..=54 => self.answer(step, false).await?,
            55..=59 => self.answer(step, true).await?,
            60..=66 => {
                let hours = self.rng.next_range_u64(29) as i32 - 14;
                self.col
                    .set_utc_offset(hours * 3600)
                    .await
                    .map_err(err("utc offset"))?;
                self.trace.push(format!("{step} utc {hours}h"));
            }
            67..=73 => {
                let deck = self.decks[self.rng.next_range_u64(self.decks.len() as u64) as usize];
                let paused = !self.paused.contains(&deck);
                self.col
                    .set_deck_paused(deck, paused)
                    .await
                    .map_err(err("pause"))?;
                if paused {
                    self.paused.insert(deck);
                } else {
                    self.paused.remove(&deck);
                }
                self.trace.push(format!("{step} pause {deck} {paused}"));
            }
            74..=76 => {
                let deck = self.decks[self.rng.next_range_u64(self.decks.len() as u64) as usize];
                let limit = self.rng.next_range_u64(8) as u32;
                self.col
                    .set_deck_new_limit(deck, Some(limit))
                    .await
                    .map_err(err("new limit"))?;
                self.edited = true;
                self.trace.push(format!("{step} limit {deck} {limit}"));
            }
            77..=86 => {
                let ms = match self.rng.next_range_u64(3) {
                    0 => self.rng.next_range_u64(30 * MINUTE_MS as u64),
                    1 => self.rng.next_range_u64(12 * HOUR_MS as u64),
                    _ => self.rng.next_range_u64(4 * DAY_MS as u64),
                } as i64;
                self.tick(ms);
                self.trace.push(format!("{step} wait {ms}"));
            }
            _ => self.sync(step).await?,
        }
        Ok(())
    }
}

async fn run_once(
    seed: u64,
    run: u32,
    fault: Option<Fault>,
) -> Result<(Vec<String>, usize), String> {
    let dir = RunDir::new(seed, run)?;
    let mut sim = Run::new(seed, &dir, fault).await?;
    for step in 0..STEPS {
        sim.step(step).await?;
    }
    sim.sync(STEPS).await?;
    Ok((sim.trace, sim.compared))
}

fn check(seed: u64, fault: Option<Fault>) -> Result<usize, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(err("runtime"))?;
    runtime.block_on(async {
        let (first, compared) = run_once(seed, 0, fault).await?;
        let (second, _) = run_once(seed, 1, fault).await?;
        if let Some(i) = (0..first.len().max(second.len())).find(|&i| first.get(i) != second.get(i))
        {
            return Err(format!(
                "seed {seed}: replay diverged at trace line {i}: {:?} vs {:?}",
                first.get(i),
                second.get(i)
            ));
        }
        Ok(compared)
    })
}

pub fn run_replay_check(seed: u64) -> Result<(), String> {
    check(seed, None).map(drop)
}

fn canary(name: &str, fault: Fault) -> Result<(), String> {
    for seed in 0..8 {
        if check(seed, Some(fault)).is_err() {
            return Ok(());
        }
    }
    Err(format!("{name}: {fault:?} passed 8 seeds"))
}

pub fn canary_replay_corrupt_count_detected() -> Result<(), String> {
    canary("replay_corrupt_count_detected", Fault::CorruptCount)
}

pub fn canary_replay_ignores_paused_detected() -> Result<(), String> {
    canary("replay_ignores_paused_detected", Fault::IgnorePaused)
}

pub fn canary_replay_ignores_offset_detected() -> Result<(), String> {
    canary("replay_ignores_offset_detected", Fault::IgnoreOffset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_get_compared() -> Result<(), String> {
        let compared: usize = (0..2).map(check_none).sum::<Result<usize, String>>()?;
        assert!(compared > 0, "no answer was ever compared");
        Ok(())
    }

    fn check_none(seed: u64) -> Result<usize, String> {
        check(seed, None)
    }
}

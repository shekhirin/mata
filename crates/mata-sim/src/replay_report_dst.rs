//! What `MataCollection::prepare_scheduler` reports, which the apps act on.
//!
//! Until the model has replayed the review history (after a full download, a model
//! change, or an undo), RWKV-Instant queues and counts fall back to calendar order. The
//! apps run `prepare_scheduler` in the background and reload the counts they show only
//! when it says it replayed something; a missed report leaves a calendar count on screen
//! (a few dozen instead of hundreds) until something else reloads it.
//!
//! Each seed builds a history longer than one replay chunk, then interleaves reopening
//! without the RWKV cache (as a full download leaves it), undo, answers and clock jumps
//! with `prepare_scheduler` calls.
//!
//! Invariants, after each event:
//! - `prepare_scheduler` reports a replay exactly when the queue read just before it
//!   ranked its reviews by calendar;
//! - once it returns, the queue ranks every review with the model.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use mata_core::{Clock, DeterministicRng, Rng};
use mata_ffi::{MataCollection, NewNoteInput, QueueKind, Rating, StudyScope};

const BASE_MS: i64 = 1_700_000_000_000;
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;
/// `scheduling::REBUILD_ROWS_PER_CHECK`: a history longer than this stays mid-replay after
/// the zero-length slice a queue build gives it, so calendar queues actually occur.
const REPLAY_CHUNK: u64 = 64;
const EVENTS: u64 = 6;

#[derive(Clone)]
struct SimClock(Arc<AtomicI64>);

impl Clock for SimClock {
    fn now_epoch_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// A run's collection directory, removed when the run ends.
struct RunDir(PathBuf);

impl RunDir {
    fn new(seed: u64) -> Result<Self, String> {
        // Only the location differs between processes and threads; nothing reads it.
        let dir = std::env::temp_dir().join(format!(
            "mata-sim-replay-{seed}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| format!("clear {}: {e}", dir.display()))?;
        }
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

fn rating(rng: &mut DeterministicRng) -> Rating {
    match rng.next_range_u64(10) {
        0 => Rating::Again,
        1 => Rating::Hard,
        2 => Rating::Easy,
        _ => Rating::Good,
    }
}

/// How `prepare_scheduler`'s report is read; the canary drops it.
type Report = fn(bool) -> bool;

struct Run {
    seed: u64,
    rng: DeterministicRng,
    now: Arc<AtomicI64>,
    dir: PathBuf,
    /// `None` only while reopening.
    col: Option<Arc<MataCollection>>,
    report: Report,
    trace: Vec<String>,
}

impl Run {
    fn col(&self) -> Result<&Arc<MataCollection>, String> {
        self.col
            .as_ref()
            .ok_or_else(|| "collection is closed".to_string())
    }

    fn tick(&self, ms: i64) {
        self.now.fetch_add(ms, Ordering::SeqCst);
    }

    fn fail(&self, what: String) -> String {
        format!("seed {}: {what}\n  trace: {:?}", self.seed, self.trace)
    }

    async fn populate(&mut self) -> Result<(), String> {
        let notetypes = self.col()?.notetypes().await.map_err(err("notetypes"))?;
        let basic = notetypes
            .iter()
            .find(|n| n.name == "Basic")
            .map(|n| n.id)
            .ok_or("no Basic notetype")?;
        let notes = REPLAY_CHUNK / 2 + self.rng.next_range_u64(REPLAY_CHUNK / 2);
        let mut cards = Vec::new();
        for i in 0..notes {
            let added = self
                .col()?
                .add_note(NewNoteInput {
                    deck_id: 1,
                    notetype_id: basic,
                    fields: vec![format!("front {i}"), format!("back {i}")],
                    tags: Vec::new(),
                    allow_duplicate: false,
                })
                .await
                .map_err(err("add note"))?;
            cards.extend(added.card_ids);
        }
        // Three answers per card put the history past one replay chunk.
        let session = self
            .col()?
            .study_session(StudyScope::Collection)
            .await
            .map_err(err("session"))?;
        for _ in 0..3 {
            for &card in &cards {
                let r = rating(&mut self.rng);
                let ms = 1_000 + self.rng.next_range_u64(20_000) as u32;
                session.answer(card, r, ms).await.map_err(err("answer"))?;
                self.tick(1_000);
            }
            let gap = DAY_MS + self.rng.next_range_u64((40 * DAY_MS) as u64) as i64;
            self.tick(gap);
        }
        // Far enough on that the calendar has reviews due.
        let gap = 30 * DAY_MS + self.rng.next_range_u64((120 * DAY_MS) as u64) as i64;
        self.tick(gap);
        Ok(())
    }

    /// Reopens without the RWKV cache, as after a full download or a model change.
    fn reopen_cold(&mut self) -> Result<(), String> {
        drop(self.col.take());
        std::fs::remove_file(self.dir.join("mata_state.db")).map_err(err("drop RWKV cache"))?;
        self.col = Some(
            MataCollection::open_simulated(
                self.dir.clone(),
                Box::new(SimClock(self.now.clone())),
                self.seed,
            )
            .map_err(err("reopen"))?,
        );
        Ok(())
    }

    async fn event(&mut self, n: u64) -> Result<(), String> {
        let session = self
            .col()?
            .study_session(StudyScope::Collection)
            .await
            .map_err(err("session"))?;
        // The first event always reopens cold, so every seed meets a pending replay.
        let kind = if n == 0 {
            0
        } else {
            self.rng.next_range_u64(5)
        };
        match kind {
            0 => {
                drop(session);
                self.reopen_cold()?;
            }
            1 => match session.undo().await {
                Ok(_) | Err(mata_ffi::MataFfiError::NotFound { .. }) => {}
                Err(e) => return Err(format!("undo: {e:?}")),
            },
            2 => {
                if let Some(next) = session.next_card().await.map_err(err("next card"))? {
                    let r = rating(&mut self.rng);
                    session
                        .answer(next.card.id, r, 4_000)
                        .await
                        .map_err(err("answer"))?;
                }
            }
            3 => {
                let gap = HOUR_MS + self.rng.next_range_u64((10 * DAY_MS) as u64) as i64;
                self.tick(gap);
            }
            _ => {}
        }
        self.trace.push(format!("{n} event {kind}"));
        self.prepare(n).await
    }

    async fn reviews(&self) -> Result<Vec<Option<f32>>, String> {
        let (cards, _) = self
            .col()?
            .study_queue(StudyScope::Collection)
            .await
            .map_err(err("study queue"))?;
        Ok(cards
            .iter()
            .filter(|q| q.kind == QueueKind::Review)
            .map(|q| q.retrievability)
            .collect())
    }

    async fn prepare(&mut self, n: u64) -> Result<(), String> {
        let before = self.reviews().await?;
        let by_calendar = before.iter().any(Option::is_none);
        let replayed = (self.report)(
            self.col()?
                .prepare_scheduler(None)
                .await
                .map_err(err("prepare"))?,
        );
        self.trace.push(format!(
            "{n} prepare {} reviews calendar={by_calendar} replayed={replayed}",
            before.len()
        ));
        if !before.is_empty() && replayed != by_calendar {
            return Err(self.fail(format!(
                "prepare_scheduler reported replayed={replayed} after a queue of {} reviews \
                 ranked by calendar={by_calendar}",
                before.len()
            )));
        }
        let after = self.reviews().await?;
        if after.iter().any(Option::is_none) {
            return Err(self.fail(format!(
                "prepare_scheduler returned but {} queued reviews are still in calendar order",
                after.iter().filter(|r| r.is_none()).count()
            )));
        }
        Ok(())
    }
}

fn check(seed: u64, report: Report) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(err("runtime"))?;
    runtime.block_on(async {
        let dir = RunDir::new(seed)?;
        let now = Arc::new(AtomicI64::new(BASE_MS));
        let col =
            MataCollection::open_simulated(dir.0.clone(), Box::new(SimClock(now.clone())), seed)
                .map_err(err("open"))?;
        let mut run = Run {
            seed,
            rng: DeterministicRng::from_seed(seed ^ 0x5EB1_A700_0000_0001),
            now,
            dir: dir.0.clone(),
            col: Some(col),
            report,
            trace: Vec::new(),
        };
        run.populate().await?;
        for n in 0..EVENTS {
            run.event(n).await?;
        }
        Ok(())
    })
}

pub fn run_scheduler_replay_report(seed: u64) -> Result<(), String> {
    check(seed, |replayed| replayed)
}

/// The bug this pins: the apps had no report at all, so a calendar count stayed on screen
/// after the replay; a report that never says "replayed" is the same bug.
pub fn canary_scheduler_replay_unreported_detected() -> Result<(), String> {
    for seed in 0..8 {
        if check(seed, |_| false).is_err() {
            return Ok(());
        }
    }
    Err("scheduler_replay_unreported_detected: a report that never replays passed 8 seeds".into())
}

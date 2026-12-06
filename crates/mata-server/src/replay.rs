//! Replay checks (`mata_core::replay_check`): a thread per user replays the answers its
//! devices synced through a private copy of the collection and judges the study counts
//! the devices recorded after them. A mismatch is a scheduler that does not replay; the
//! verdicts become `mata_replay_checks_total` and one log event per answer, which is
//! also what the dashboard's due-left chart reads.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::thread;

use mata_core::{ReplayCheckpoint, ReplayVerdict};
use mata_ffi::replay::{CollectionSummary, LoggedAnswer, ReplayCheck, ReplayCopy};

use crate::telemetry;
use crate::users::UserHandle;

/// Whether the server replays the answers devices sync (`crate::users::Users::with_replay_checks`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayChecks {
    Off,
    On,
}

/// What one replay reads from the user's collection, read in one worker command so the
/// three agree.
pub struct ReplayInputs {
    pub answers: Vec<LoggedAnswer>,
    pub checkpoints: Vec<ReplayCheckpoint>,
    pub live: CollectionSummary,
}

const SEED_ANKI: &str = "seed-anki.spool";
const SEED_LAYER: &str = "seed-layer.spool";

/// Starts the user's replay thread. It runs once for checkpoints left from before a
/// restart, then once per wake (the worker sends one after each stored batch), and ends
/// with the worker.
pub(crate) fn spawn(handle: UserHandle, user: String, dir: PathBuf, wake: Receiver<()>) {
    thread::spawn(move || {
        let mut checker = Checker {
            handle,
            user,
            dir,
            copy: None,
            reseed: false,
        };
        loop {
            if let Err(err) = checker.run() {
                tracing::error!(user = %checker.user, error = %err, "replay check failed");
            }
            if wake.recv().is_err() {
                break;
            }
        }
    });
}

struct Checker {
    handle: UserHandle,
    user: String,
    /// The copy's own directory, inside the user's.
    dir: PathBuf,
    copy: Option<ReplayCopy>,
    /// The copy may not hold what the user's collection held: seed it before replaying.
    reseed: bool,
}

impl Checker {
    fn run(&mut self) -> Result<(), String> {
        let pending = self.handle.replay_checkpoints_blocking()?;
        if pending.is_empty() {
            return Ok(());
        }
        let mut judged: Vec<i64> = pending.iter().map(|c| c.revlog_id).collect();
        let replayed = self.replay(&mut judged);
        if replayed.is_err() {
            self.reseed = true;
        }
        // Each checkpoint gets one replay: the device has already let go of it, and a
        // later replay would start past its answer anyway.
        let deleted = self.handle.delete_replay_checkpoints_blocking(judged);
        replayed.and(deleted.map(drop))
    }

    fn replay(&mut self, judged: &mut Vec<i64>) -> Result<(), String> {
        if self.copy.is_none() {
            std::fs::create_dir_all(&self.dir)
                .map_err(|err| format!("create {}: {err}", self.dir.display()))?;
            self.copy = Some(ReplayCopy::open(self.dir.clone()).map_err(|e| e.to_string())?);
        }
        let copy = self.copy.as_ref().ok_or("replay copy did not open")?;
        // A new copy is empty: replaying the whole history would only judge answers whose
        // checkpoints are long gone.
        if self.reseed || copy.last_revlog_id().map_err(|e| e.to_string())? == 0 {
            seed(&self.handle, &self.dir, copy)?;
            self.reseed = false;
        }
        let after = copy.last_revlog_id().map_err(|e| e.to_string())?;
        let inputs = self.handle.replay_inputs_blocking(after)?;
        judged.extend(inputs.checkpoints.iter().map(|c| c.revlog_id));
        let run = copy
            .replay(inputs.answers, inputs.checkpoints, inputs.live)
            .map_err(|e| e.to_string())?;
        for check in &run.checks {
            record(&self.user, check);
        }
        if let Some(why) = &run.stopped {
            tracing::warn!(user = %self.user, replayed = run.replayed, reason = %why, "replay stopped early");
        }
        if !run.in_step {
            tracing::info!(user = %self.user, replayed = run.replayed, "replay copy fell out of step; reseeding");
            seed(&self.handle, &self.dir, copy)?;
        }
        Ok(())
    }
}

/// Replaces the copy's collection with a snapshot of the user's.
fn seed(handle: &UserHandle, dir: &Path, copy: &ReplayCopy) -> Result<(), String> {
    let (anki, layer) = (dir.join(SEED_ANKI), dir.join(SEED_LAYER));
    remove(&anki)?;
    remove(&layer)?;
    let seeded = handle
        .snapshot_blocking(&anki, &layer)
        .and_then(|()| copy.seed(&anki, &layer).map_err(|e| e.to_string()));
    let removed = remove(&anki).and(remove(&layer));
    seeded.and(removed)
}

fn remove(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("remove {}: {err}", path.display())),
    }
}

/// The backends a device may report; anything else is one label, so a client cannot grow
/// the metric's series.
fn backend_label(backend: &str) -> &'static str {
    match backend {
        "cpu" => "cpu",
        "metal" => "metal",
        _ => "other",
    }
}

fn record(user: &str, check: &ReplayCheck) {
    let device = &check.device;
    let (result, reason) = (check.verdict.result(), check.verdict.reason());
    metrics::counter!(
        telemetry::REPLAY_CHECKS,
        "user" => user.to_string(),
        "result" => result,
        "reason" => reason,
        "backend" => backend_label(&device.backend),
    )
    .increment(1);
    let due = |c: &ReplayCheckpoint| c.new_count + c.learn_count + c.review_count;
    let replay = check.replay.as_ref();
    macro_rules! event {
        ($level:ident, $message:literal) => {
            tracing::$level!(
                user = %user,
                revlog_id = device.revlog_id,
                // Revlog ids are the answer's epoch milliseconds (one higher on a collision).
                answered_at_ms = device.revlog_id,
                ease = check.ease,
                utc_offset_secs = device.utc_offset_secs,
                backend = %device.backend,
                device_new = device.new_count,
                device_learn = device.learn_count,
                device_review = device.review_count,
                device_due = due(device),
                borderline = device.borderline,
                replay_new = replay.map(|r| r.new_count),
                replay_learn = replay.map(|r| r.learn_count),
                replay_review = replay.map(|r| r.review_count),
                replay_due = replay.map(due),
                result,
                reason,
                $message
            )
        };
    }
    match check.verdict {
        ReplayVerdict::Mismatch => event!(warn, "replay check"),
        _ => event!(info, "replay check"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_backends_share_a_label() {
        assert_eq!(backend_label("metal"), "metal");
        assert_eq!(backend_label("cpu"), "cpu");
        assert_eq!(backend_label("vulkan-of-the-future"), "other");
    }
}

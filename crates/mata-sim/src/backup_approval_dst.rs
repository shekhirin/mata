//! The approval flow of a backup (`mata_sync::backup::Ledger`): scheduled runs plan
//! snapshots that grow, shrink, or repeat; uploads take a while, then succeed or fail;
//! several devices fetch the status at different times and answer what they last saw,
//! concurrently, late, and while an upload runs; the server restarts from its persisted
//! ledger, losing the upload in flight.
//!
//! Invariants: every upload is a snapshot the guard cleared against what the backup
//! held, or one a device approved after seeing exactly it; a snapshot gets at most one
//! decision; an accepted approval is uploaded before anything else; a snapshot someone
//! kept is never uploaded; the backup never goes back to older content.

use std::collections::{BTreeMap, BTreeSet};

use mata_core::{DeterministicRng, Rng};
use mata_sync::backup::{
    Ledger, Phase, Plan, Resolution, ResolveError, ShrinkLimit, Summary, Verdict, guard,
};

const DEVICES: usize = 3;
const STEPS: usize = 200;
const SHRINK_PER_MILLE: u16 = 100;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Resolve {
    Faithful,
    /// Approves whatever waits now, whatever the device saw.
    IgnoresId,
    /// Accepts a decision on a snapshot already decided.
    Redecides,
    /// Leaves a blocked snapshot waiting when a newer one is uploaded past it.
    KeepsBlocked,
}

fn resolve(
    ledger: &mut Ledger,
    id: &str,
    resolution: Resolution,
    how: Resolve,
) -> Result<(), ResolveError> {
    match how {
        Resolve::Faithful | Resolve::KeepsBlocked => ledger.resolve(id, resolution),
        Resolve::IgnoresId => match &ledger.phase {
            Phase::Blocked { snapshot } => {
                let current = snapshot.id();
                ledger.resolve(&current, resolution)
            }
            _ => ledger.resolve(id, resolution),
        },
        Resolve::Redecides => {
            let decided = match &ledger.phase {
                Phase::Approved { snapshot } if snapshot.id() == id => Some(snapshot.clone()),
                _ => None,
            };
            match decided {
                Some(snapshot) => {
                    ledger.phase = match resolution {
                        Resolution::Upload => Phase::Approved { snapshot },
                        Resolution::Keep => Phase::Idle {
                            declined: Some(snapshot.id()),
                        },
                    };
                    Ok(())
                }
                None => ledger.resolve(id, resolution),
            }
        }
    }
}

fn next_summary(prev: &Summary, rng: &mut DeterministicRng, tag: &mut u64) -> Summary {
    let mut next = prev.clone();
    match rng.next_range_u64(6) {
        0 => return next,
        1 => {
            next.notes = 0;
            next.cards = 0;
            next.reviews = 0;
        }
        2 => next.reviews = next.reviews.saturating_sub(1 + rng.next_range_u64(3)),
        3 => {
            let lost = 1 + rng.next_range_u64(next.notes.max(1));
            next.notes = next.notes.saturating_sub(lost);
            next.cards = next.cards.saturating_sub(lost);
        }
        _ => {
            let added = 1 + rng.next_range_u64(20);
            next.notes += added;
            next.cards += added;
            next.reviews += added + rng.next_range_u64(40);
        }
    }
    *tag += 1;
    next.digest = [0; 32];
    next.digest[..8].copy_from_slice(&tag.to_le_bytes());
    next
}

pub fn run_backup_approval(seed: u64) -> Result<(), String> {
    simulate(seed, Resolve::Faithful)
}

fn simulate(seed: u64, how: Resolve) -> Result<(), String> {
    let mut rng = DeterministicRng::from_seed(seed ^ 0xBAC0_0000_0000_0002);
    let limit = ShrinkLimit::from_per_mille(SHRINK_PER_MILLE).map_err(|e| e.to_string())?;
    let mut ledger = Ledger::default();
    let mut tag = 0u64;
    let mut collection = Summary {
        notes: 0,
        cards: 0,
        reviews: 0,
        deck_cards: BTreeMap::new(),
        digest: [0; 32],
    };
    let mut views: [Option<String>; DEVICES] = Default::default();
    let mut decided: BTreeMap<String, Resolution> = BTreeMap::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut now = 0i64;
    // Capture order of every snapshot, by id: the backup must never go back in it.
    let mut order: BTreeMap<String, u64> = BTreeMap::new();
    order.insert(collection.id(), 0);
    let mut inflight: Option<Summary> = None;

    for step in 0..STEPS {
        now += 1 + rng.next_range_u64(1_000) as i64;
        let label = format!("seed {seed} step {step}");
        match rng.next_range_u64(12) {
            0..=1 if inflight.is_none() => {
                collection = next_summary(&collection, &mut rng, &mut tag);
                order.entry(collection.id()).or_insert(tag);
                if let Some(approved) = ledger.approved().cloned() {
                    let id = approved.id();
                    if decided.get(&id) != Some(&Resolution::Upload) {
                        return Err(format!("{label}: uploading {id}, which nobody approved"));
                    }
                    inflight = Some(approved.summary);
                    continue;
                }
                let cleared = guard(ledger.baseline.as_ref(), &collection, limit) == Verdict::Clear;
                let before = ledger.phase.clone();
                match ledger.plan(&collection, limit, now) {
                    Plan::Skip => {}
                    Plan::Block(snapshot) => ledger.block(snapshot),
                    Plan::Upload => {
                        if !cleared {
                            return Err(format!(
                                "{label}: planned an upload the guard did not clear"
                            ));
                        }
                        if how == Resolve::KeepsBlocked {
                            ledger.phase = before;
                        }
                        inflight = Some(collection.clone());
                    }
                }
            }
            // Uploads take several steps, so decisions land while they run.
            0..=1 => {}
            2..=3 => {
                let Some(uploading) = inflight.take() else {
                    continue;
                };
                if rng.next_range_u64(4) == 0 {
                    ledger.failed("lost".into(), now);
                    continue;
                }
                let id = uploading.id();
                let waiting = ledger.approved().map(|s| s.id());
                if let Some(waiting) = waiting.filter(|w| *w != id) {
                    return Err(format!(
                        "{label}: uploaded {id} while approved {waiting} still waited"
                    ));
                }
                if decided.get(&id) == Some(&Resolution::Keep) {
                    return Err(format!("{label}: uploaded {id}, which someone kept out"));
                }
                let held = ledger
                    .baseline
                    .as_ref()
                    .map(|b| order.get(&b.id()).copied().unwrap_or(0));
                if held.is_some_and(|held| order.get(&id).copied().unwrap_or(0) < held) {
                    return Err(format!(
                        "{label}: the backup went back to older content {id}"
                    ));
                }
                ledger.uploaded(&uploading, now);
            }
            4..=6 => {
                let device = rng.next_range_u64(DEVICES as u64) as usize;
                views[device] = match &ledger.phase {
                    Phase::Blocked { snapshot } => Some(snapshot.id()),
                    _ => None,
                };
                seen.extend(views[device].clone());
            }
            7..=10 => {
                let device = rng.next_range_u64(DEVICES as u64) as usize;
                let Some(id) = views[device].take() else {
                    continue;
                };
                let resolution = if rng.next_range_u64(2) == 0 {
                    Resolution::Upload
                } else {
                    Resolution::Keep
                };
                let before = ledger.clone();
                match resolve(&mut ledger, &id, resolution, how) {
                    Ok(()) => {
                        if decided.contains_key(&id) {
                            return Err(format!("{label}: {id} was decided twice"));
                        }
                        decided.insert(id.clone(), resolution);
                        let waiting = match &ledger.phase {
                            Phase::Approved { snapshot } => Some(snapshot.id()),
                            Phase::Idle { declined } => declined.clone(),
                            Phase::Blocked { .. } => None,
                        };
                        if waiting.as_deref() != Some(id.as_str()) {
                            return Err(format!(
                                "{label}: deciding on {id} decided on {waiting:?}"
                            ));
                        }
                    }
                    Err(ResolveError::Superseded(_)) => {
                        if ledger != before {
                            return Err(format!("{label}: a rejected decision changed the ledger"));
                        }
                    }
                }
            }
            _ => {
                // Restart: the server comes back from what it persisted.
                if inflight.take().is_some() {
                    ledger.failed("restarted".into(), now);
                }
                let json = serde_json::to_string(&ledger).map_err(|e| e.to_string())?;
                ledger = serde_json::from_str(&json).map_err(|e| e.to_string())?;
            }
        }
        if let Some(baseline) = &ledger.baseline {
            let id = baseline.id();
            if decided.get(&id) == Some(&Resolution::Keep) {
                return Err(format!(
                    "{label}: the backup holds {id}, which someone kept out"
                ));
            }
        }
        for id in decided.keys() {
            if !seen.contains(id) {
                return Err(format!("{label}: {id} was decided without being shown"));
            }
        }
    }
    Ok(())
}

fn caught(how: Resolve, name: &str) -> Result<(), String> {
    // The races these canaries plant need a block, a growth past it, and a decision in
    // the upload's window to line up; 64 seeds take well under a second.
    if (0..64).any(|seed| simulate(seed, how).is_err()) {
        Ok(())
    } else {
        Err(format!("{name}: went unnoticed"))
    }
}

/// Approving whatever waits, rather than the snapshot the device saw, must be caught.
pub fn canary_backup_stale_approval_detected() -> Result<(), String> {
    caught(Resolve::IgnoresId, "canary_backup_stale_approval_detected")
}

/// Leaving an outgrown blocked snapshot open to approval must be caught.
pub fn canary_backup_outgrown_block_detected() -> Result<(), String> {
    caught(
        Resolve::KeepsBlocked,
        "canary_backup_outgrown_block_detected",
    )
}

/// Taking a second decision on an already decided snapshot must be caught.
pub fn canary_backup_second_decision_detected() -> Result<(), String> {
    caught(Resolve::Redecides, "canary_backup_second_decision_detected")
}

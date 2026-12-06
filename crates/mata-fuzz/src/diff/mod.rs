//! Differential suites against the pinned upstream Anki and AnkiConnect (`crate::oracle`).
//!
//! Each suite drives Mata and upstream with identical inputs and compares canonical views
//! of the results (`oracle::canon`). Known, deliberate differences live in
//! `corpus/divergences.json` with a reason; anything else fails the suite.

pub mod ankiconnect;
pub mod answers;
pub mod core;
pub mod sync;

use crate::harness::{SuiteResult, Verdict};
use crate::oracle::canon::Divergences;

/// Most differences worth printing in one failure; the full list is in the suite's log.
const REPORTED_DIFFS: usize = 12;

/// Fails with the remaining differences, or passes noting the divergences that applied.
pub fn verdict(
    suite: &str,
    cases: u64,
    note: String,
    failures: Vec<String>,
    divergences: &Divergences,
) -> SuiteResult {
    let unused = divergences.unused();
    if !failures.is_empty() {
        let shown: Vec<&String> = failures.iter().take(REPORTED_DIFFS).collect();
        let log = crate::oracle::write_log(suite, &failures);
        return Err(format!(
            "{} differences from upstream (first {}; all in {log}):\n    {}",
            failures.len(),
            shown.len(),
            shown
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("\n    ")
        ));
    }
    if !unused.is_empty() {
        return Err(format!(
            "divergences.json entries matched nothing (fixed? remove them): {}",
            unused.join(", ")
        ));
    }
    Ok(Verdict::Pass {
        cases,
        note: if divergences.count() == 0 {
            note
        } else {
            format!("{note}; {} known divergences", divergences.count())
        },
    })
}

/// Each differential must catch an injected Mata-side fault (AGENTS.md: every invariant
/// ships with a canary proving the check can fail).
pub fn canaries() -> SuiteResult {
    let env = crate::oracle::OracleEnv::locate()?;
    let work = env.scratch("diff-canaries")?;
    let mut up = env.pylib(&work)?;
    core::canary_collection(&mut up, &work)?;
    answers::canary_answers(&env)?;
    sync::canary_sync(&env)?;
    sync::canary_lockstep(&env)?;
    sync::canary_layer(&env)?;
    ankiconnect::canary_normalizer()?;
    if verdict(
        "diff/canaries",
        0,
        String::new(),
        Vec::new(),
        &Divergences::stale_canary(),
    )
    .is_ok()
    {
        return Err("a divergences.json entry that matched nothing was not reported".to_string());
    }
    Ok(Verdict::Pass {
        cases: 7,
        note: "corrupted note and card flag, drifted learning steps, drifted sync device, drifted sync server, skipped layer exchange, wrong AnkiConnect id, stale divergence: all caught"
            .to_string(),
    })
}

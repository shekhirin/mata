mod backup_approval_dst;
mod backup_dst;
mod browser_ops_dst;
mod hostile;
mod http_server;
mod instant_skew_dst;
mod layer_dst;
mod leech_dst;
mod limits_dst;
mod maintenance_dst;
mod media_dst;
mod negative_time_dst;
mod replay_check_dst;
mod replay_report_dst;
mod scenarios;
mod spacing_dst;
mod study_days_dst;
mod study_session_dst;
mod sync_dst;
mod tidy;
mod undo_rewind_dst;
mod vocab_dst;

use std::ops::Range;
use std::panic;
use std::path::PathBuf;
use std::process::ExitCode;

use scenarios::{CANARIES, Canary, SCENARIOS, Scenario};

const USAGE: &str = "usage: mata-sim [--tidy] [--seeds N | --seeds A..B] [--scenario NAME]... \
[--canaries | --canary NAME...] [--list]";

enum Canaries {
    None,
    All,
    Named(Vec<&'static Canary>),
}

struct Args {
    tidy: bool,
    list: bool,
    seeds: Option<Range<u64>>,
    scenarios: Vec<&'static Scenario>,
    canaries: Canaries,
}

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.is_empty() {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    }
    let args = match parse(&raw) {
        Ok(args) => args,
        Err(err) => {
            eprintln!("{err}\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };

    if args.list {
        for scenario in SCENARIOS {
            println!("SCENARIO {}", scenario.name);
        }
        for canary in CANARIES {
            println!("CANARY {}", canary.name);
        }
    }

    if args.tidy {
        let root = PathBuf::from(".");
        if let Err(violations) = tidy::check_workspace(&root) {
            for violation in &violations {
                eprintln!("TIDY VIOLATION: {violation}");
            }
            return ExitCode::FAILURE;
        }
        println!("tidy: ok (0 violations)");
    }

    if let Some(seeds) = args.seeds {
        let selected: Vec<&Scenario> = if args.scenarios.is_empty() {
            SCENARIOS.iter().collect()
        } else {
            args.scenarios
        };
        if sweep(&selected, seeds) > 0 {
            return ExitCode::FAILURE;
        }
    }

    let canaries: Vec<&Canary> = match args.canaries {
        Canaries::None => Vec::new(),
        Canaries::All => CANARIES.iter().collect(),
        Canaries::Named(named) => named,
    };
    if !canaries.is_empty() && !run_canaries(&canaries) {
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn parse(raw: &[String]) -> Result<Args, String> {
    let mut args = Args {
        tidy: false,
        list: false,
        seeds: None,
        scenarios: Vec::new(),
        canaries: Canaries::None,
    };
    let mut iter = raw.iter();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--tidy" => args.tidy = true,
            "--list" => args.list = true,
            "--canaries" => args.canaries = Canaries::All,
            "--seeds" => {
                let val = iter
                    .next()
                    .ok_or("--seeds requires a positive integer or A..B")?;
                args.seeds = Some(parse_seeds(val)?);
            }
            "--scenario" => {
                let name = iter.next().ok_or("--scenario requires a name")?;
                let found = SCENARIOS
                    .iter()
                    .find(|s| s.name == name)
                    .ok_or_else(|| format!("unknown scenario: {name} (see --list)"))?;
                if !args.scenarios.iter().any(|s| s.name == found.name) {
                    args.scenarios.push(found);
                }
            }
            "--canary" => {
                let name = iter.next().ok_or("--canary requires a name")?;
                let found = CANARIES
                    .iter()
                    .find(|c| c.name == name)
                    .ok_or_else(|| format!("unknown canary: {name} (see --list)"))?;
                match &mut args.canaries {
                    Canaries::All => {}
                    Canaries::None => args.canaries = Canaries::Named(vec![found]),
                    Canaries::Named(named) => {
                        if !named.iter().any(|c| c.name == found.name) {
                            named.push(found);
                        }
                    }
                }
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if !args.scenarios.is_empty() && args.seeds.is_none() {
        return Err("--scenario requires --seeds".to_string());
    }
    Ok(args)
}

/// `N` keeps its historic meaning of `0..N`; `A..B` is half-open so a replay of seed `S`
/// is always `S..S+1`.
fn parse_seeds(val: &str) -> Result<Range<u64>, String> {
    let range = match val.split_once("..") {
        Some((start, end)) => {
            let start = start
                .parse::<u64>()
                .map_err(|_| format!("invalid --seeds value: {val}"))?;
            let end = end
                .parse::<u64>()
                .map_err(|_| format!("invalid --seeds value: {val}"))?;
            start..end
        }
        None => {
            let count = val
                .parse::<u64>()
                .map_err(|_| format!("invalid --seeds value: {val}"))?;
            0..count
        }
    };
    if range.is_empty() {
        return Err(format!("invalid --seeds value: {val} (empty range)"));
    }
    Ok(range)
}

/// Runs every selected scenario on every seed and keeps going past failures, so one run
/// reports all failing seeds; each gets a single parseable `FAIL` line on stdout with its
/// replay command, and the full error goes to stderr.
fn sweep(selected: &[&Scenario], seeds: Range<u64>) -> u64 {
    let seed_count = seeds.end - seeds.start;
    let mut passed = 0u64;
    let mut failed = 0u64;
    for seed in seeds {
        for scenario in selected {
            match guarded(|| (scenario.run)(seed)) {
                Ok(()) => passed += 1,
                Err(err) => {
                    failed += 1;
                    let next = seed + 1;
                    println!(
                        "FAIL scenario={} seed={seed} :: replay: mata-sim --scenario {} --seeds {seed}..{next}",
                        scenario.name, scenario.name
                    );
                    eprintln!("{} seed {seed}: {err}", scenario.name);
                }
            }
        }
    }
    println!("RESULT passed={passed} failed={failed}");
    if failed > 0 {
        eprintln!("SIM FAILURE: {failed} of {} runs failed", passed + failed);
        return failed;
    }
    println!("sim: ok ({seed_count} seeds passed)");
    0
}

fn run_canaries(selected: &[&Canary]) -> bool {
    let mut failed = 0usize;
    for canary in selected {
        if let Err(err) = guarded(canary.run) {
            failed += 1;
            println!(
                "FAIL canary={} :: replay: mata-sim --canary {}",
                canary.name, canary.name
            );
            eprintln!("canary {}: {err}", canary.name);
        }
    }
    if failed > 0 {
        eprintln!(
            "CANARY FAILURE: {failed} of {} injected faults were not caught",
            selected.len()
        );
        return false;
    }
    println!("canaries: ok (all injected faults caught)");
    true
}

/// A panic is a failing seed like any other: catching it lets the sweep report it with a
/// replay line and continue. The default hook has already printed the message and location.
fn guarded(run: impl FnOnce() -> Result<(), String> + panic::UnwindSafe) -> Result<(), String> {
    match panic::catch_unwind(run) {
        Ok(result) => result,
        Err(payload) => {
            let message = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "non-string panic payload".to_string());
            Err(format!("panicked: {message}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn odd_seeds_fail(seed: u64) -> Result<(), String> {
        if seed % 2 == 1 {
            return Err(format!("odd seed {seed}"));
        }
        Ok(())
    }

    fn seed_four_panics(seed: u64) -> Result<(), String> {
        assert_ne!(seed, 4, "seed four");
        Ok(())
    }

    const FLAKY: &[Scenario] = &[
        Scenario {
            name: "odd_seeds_fail",
            run: odd_seeds_fail,
        },
        Scenario {
            name: "seed_four_panics",
            run: seed_four_panics,
        },
    ];

    #[test]
    fn sweep_reports_every_failure_including_panics() {
        let selected: Vec<&Scenario> = FLAKY.iter().collect();
        assert_eq!(sweep(&selected, 0..6), 4);
        assert_eq!(sweep(&selected, 4..5), 1);
        assert_eq!(sweep(&selected, 6..8), 1);
        assert_eq!(sweep(&selected, 8..9), 0);
    }

    #[test]
    fn seeds_parse_counts_and_half_open_ranges() {
        assert_eq!(parse_seeds("8"), Ok(0..8));
        assert_eq!(parse_seeds("5..9"), Ok(5..9));
        assert!(parse_seeds("0").is_err());
        assert!(parse_seeds("9..5").is_err());
        assert!(parse_seeds("1..").is_err());
        assert!(parse_seeds("-1").is_err());
    }
}

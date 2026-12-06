//! `mata-fuzz`: offline differential replay and mutation fuzzing for Mata.
//!
//! `--replay` runs every suite over committed corpora and seeded mutations; output lists
//! case counts only (no timings), so identical inputs print identical summaries.
//! `--differential` runs the `diff/*` suites against the pinned upstream Anki and
//! AnkiConnect installed by `scripts/fetch-oracles` (offline; a missing install fails).
//! `--record` refreshes `corpus/ankiconnect_upstream.json` from the real AnkiConnect.
//! `--check-*` replays one input file from disk through the matching harness.
//! `--differential --suite NAME --seeds A..B` runs a seeded differential suite on other
//! seeds than the release gate's (what `scripts/fuzz` does on random ones), printing one
//! `FAIL scenario=… seed=…` line with its replay command per failing seed.

mod ankiconnect;
mod core;
mod diff;
mod harness;
mod oracle;
mod rwkv;
mod sync;

use std::path::PathBuf;
use std::process::ExitCode;

use harness::{SuiteResult, Verdict, guard, install_panic_capture};
use mata_core::DeterministicClock;

const USAGE: &str = "usage: mata-fuzz [--replay] [--differential] [--suite NAME]... | --list | --record
       mata-fuzz --differential --suite NAME --seeds A..B
       mata-fuzz [--replay] --check-apkg FILE | --check-ankiconnect FILE | --check-sync FILE | --check-rwkv PATH";

type Suite = (&'static str, fn() -> SuiteResult);

const SUITES: [Suite; 14] = [
    ("core/apkg-roundtrip", core::apkg_roundtrip),
    ("core/apkg-mutations", core::apkg_mutations),
    ("core/template-vectors", core::template_vectors),
    ("core/template-mutations", core::template_mutations),
    ("core/schema-mutations", core::schema_mutations),
    ("core/search-mutations", core::search_mutations),
    ("core/schema11-upstream-golden", core::schema11_golden),
    ("sync/session-shapes", sync::session_shapes),
    ("sync/request-mutations", sync::request_mutations),
    ("sync/frame-mutations", sync::frame_mutations),
    ("ankiconnect/yomitan-corpus", ankiconnect::yomitan),
    ("ankiconnect/hoshi-reader-corpus", ankiconnect::hoshi),
    (
        "ankiconnect/upstream-captures",
        diff::ankiconnect::upstream_captures,
    ),
    ("ankiconnect/request-mutations", ankiconnect::mutations),
];

const RWKV_SUITES: [Suite; 3] = [
    ("rwkv/synthetic-parity", rwkv::synthetic_parity),
    ("rwkv/reference-vectors", rwkv::reference_vectors),
    ("rwkv/bundle-mutations", rwkv::bundle_mutations),
];

const DIFF_SUITES: [Suite; 8] = [
    ("diff/core-ops", diff::core::core_ops),
    ("diff/apkg-cross", diff::core::apkg_cross),
    ("diff/templates", diff::core::templates),
    ("diff/search", diff::core::search),
    ("diff/sync", diff::sync::sync),
    ("diff/answers", diff::answers::answers),
    ("diff/ankiconnect", diff::ankiconnect::ankiconnect),
    ("diff/canaries", diff::canaries),
];

/// Runs one seed of a differential suite.
type SeedRun = fn(u64) -> Result<(), String>;

/// Differential suites that take arbitrary seeds.
const SEEDED_DIFF_SUITES: [(&str, SeedRun); 2] = [
    ("diff/sync", diff::sync::fuzz_seed),
    ("diff/answers", diff::answers::fuzz_seed),
];

enum Check {
    Apkg(PathBuf),
    AnkiConnect(PathBuf),
    Sync(PathBuf),
    Rwkv(PathBuf),
}

struct Args {
    replay: bool,
    differential: bool,
    record: bool,
    list: bool,
    suites: Vec<String>,
    seeds: Option<std::ops::Range<u64>>,
    checks: Vec<Check>,
}

fn parse_args(mut argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        replay: false,
        differential: false,
        record: false,
        list: false,
        suites: Vec::new(),
        seeds: None,
        checks: Vec::new(),
    };
    while let Some(flag) = argv.next() {
        let mut path = |name: &str| {
            argv.next()
                .map(PathBuf::from)
                .ok_or_else(|| format!("{name} requires a path"))
        };
        match flag.as_str() {
            "--replay" => args.replay = true,
            "--differential" => args.differential = true,
            "--list" => args.list = true,
            "--record" => args.record = true,
            "--suite" => args
                .suites
                .push(path("--suite")?.to_string_lossy().into_owned()),
            "--seeds" => {
                let raw = path("--seeds")?.to_string_lossy().into_owned();
                args.seeds = Some(parse_seeds(&raw)?);
            }
            "--check-apkg" => args.checks.push(Check::Apkg(path("--check-apkg")?)),
            "--check-ankiconnect" => args
                .checks
                .push(Check::AnkiConnect(path("--check-ankiconnect")?)),
            "--check-sync" => args.checks.push(Check::Sync(path("--check-sync")?)),
            "--check-rwkv" => args.checks.push(Check::Rwkv(path("--check-rwkv")?)),
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("unknown option: {other}")),
        }
    }
    if !args.replay && !args.differential && !args.record && !args.list && args.checks.is_empty() {
        return Err("nothing to do".to_string());
    }
    Ok(args)
}

fn parse_seeds(raw: &str) -> Result<std::ops::Range<u64>, String> {
    let bad = || format!("invalid --seeds value: {raw} (want A..B)");
    let (start, end) = raw.split_once("..").ok_or_else(bad)?;
    let range = start.parse().map_err(|_| bad())?..end.parse().map_err(|_| bad())?;
    if range.is_empty() {
        return Err(bad());
    }
    Ok(range)
}

/// Every seed in `seeds` through each named seeded suite, past failures, so one run
/// reports every failing seed (the `mata-sim` sweep's output shape).
fn sweep_seeds(suites: &[String], seeds: std::ops::Range<u64>) -> ExitCode {
    let mut selected = Vec::new();
    for wanted in suites {
        match SEEDED_DIFF_SUITES.iter().find(|(name, _)| name == wanted) {
            Some(suite) => selected.push(suite),
            None => {
                eprintln!("mata-fuzz: --seeds needs a seeded differential suite, not {wanted}");
                return ExitCode::from(2);
            }
        }
    }
    if selected.is_empty() {
        eprintln!("mata-fuzz: --seeds needs --suite NAME");
        return ExitCode::from(2);
    }
    // A missing or stale install, or an unbuilt mata-server, fails every seed alike;
    // that is not a finding.
    if let Err(err) = oracle::OracleEnv::locate().and_then(|_| oracle::OracleEnv::mata_server_bin())
    {
        eprintln!("mata-fuzz: {err}");
        return ExitCode::from(3);
    }
    let (mut passed, mut failed) = (0u64, 0u64);
    for seed in seeds {
        for (name, run) in &selected {
            match guard(name, || run(seed)).and_then(|r| r) {
                Ok(()) => passed += 1,
                Err(err) => {
                    failed += 1;
                    let next = seed + 1;
                    println!(
                        "FAIL scenario={name} seed={seed} :: replay: mata-fuzz --differential --suite {name} --seeds {seed}..{next}"
                    );
                    eprintln!("{name} seed {seed}: {err}");
                }
            }
        }
    }
    println!("RESULT passed={passed} failed={failed}");
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn all_suites() -> impl Iterator<Item = &'static Suite> {
    SUITES
        .iter()
        .chain(RWKV_SUITES.iter())
        .chain(DIFF_SUITES.iter())
}

fn is_diff(name: &str) -> bool {
    name.starts_with("diff/")
}

fn run_check(check: &Check) -> Result<String, String> {
    let read = |p: &PathBuf| std::fs::read(p).map_err(|e| format!("read {}: {e}", p.display()));
    match check {
        Check::Apkg(p) => {
            let bytes = read(p)?;
            let clock = DeterministicClock::new(1_700_000_000_000);
            Ok(
                match core::check_apkg_bytes("check-apkg", &bytes, &clock)? {
                    true => "check apkg: imported into a valid collection".to_string(),
                    false => "check apkg: rejected with an error".to_string(),
                },
            )
        }
        Check::AnkiConnect(p) => Ok(format!(
            "check ankiconnect: {}",
            ankiconnect::check_file(&read(p)?)?
        )),
        Check::Sync(p) => Ok(format!("check sync: {}", sync::check_file(&read(p)?)?)),
        Check::Rwkv(p) => Ok(format!("check rwkv: {}", rwkv::check_path(p)?)),
    }
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(msg) => {
            if !msg.is_empty() {
                eprintln!("mata-fuzz: {msg}");
            }
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    if args.list {
        for (name, _) in all_suites() {
            println!("{name}");
        }
        return ExitCode::SUCCESS;
    }
    install_panic_capture();
    if args.record {
        return match guard("record", diff::ankiconnect::record).and_then(|r| r) {
            Ok(line) => {
                println!("{line}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                println!("FAIL  record: {err}");
                ExitCode::FAILURE
            }
        };
    }

    let mut failed = 0;
    if !args.checks.is_empty() {
        for check in &args.checks {
            match guard("check", || run_check(check)).and_then(|r| r) {
                Ok(line) => println!("{line}"),
                Err(err) => {
                    println!("FAIL  {err}");
                    failed += 1;
                }
            }
        }
        return if failed == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    if let Some(seeds) = args.seeds.clone() {
        if !args.differential {
            eprintln!("mata-fuzz: --seeds runs differential suites; add --differential");
            return ExitCode::from(2);
        }
        return sweep_seeds(&args.suites, seeds);
    }
    for wanted in &args.suites {
        if !all_suites().any(|(name, _)| name == wanted || name.starts_with(&format!("{wanted}/")))
        {
            eprintln!("mata-fuzz: unknown suite: {wanted}");
            return ExitCode::from(2);
        }
    }
    match (args.replay, args.differential) {
        (true, true) => println!("mata-fuzz: offline replay + differential vs upstream"),
        (false, true) => println!("mata-fuzz differential: Mata vs pinned upstream oracles"),
        _ => println!("mata-fuzz replay: offline corpora + seeded mutations"),
    }
    let (mut passed, mut skipped) = (0, 0);
    for (name, run) in all_suites() {
        let wanted_kind = if is_diff(name) {
            args.differential
        } else {
            args.replay || !args.differential
        };
        let selected = wanted_kind
            && (args.suites.is_empty()
                || args
                    .suites
                    .iter()
                    .any(|w| name == w || name.starts_with(&format!("{w}/"))));
        if !selected {
            continue;
        }
        match guard(name, run).and_then(|r| r) {
            Ok(Verdict::Pass { cases, note }) => {
                println!("PASS  {name:<32} {cases:>6} cases  {note}");
                passed += 1;
            }
            Ok(Verdict::Skip(why)) => {
                println!("SKIP  {name:<32} {why}");
                skipped += 1;
            }
            Err(err) => {
                println!("FAIL  {name:<32} {err}");
                failed += 1;
            }
        }
    }
    println!("replay: {passed} suites passed, {skipped} skipped, {failed} failed");
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

//! `mata-fuzz`: offline differential replay and mutation fuzzing for Mata.
//!
//! `--replay` runs every suite over committed corpora and seeded mutations; output lists
//! case counts only (no timings), so identical inputs print identical summaries.
//! `--check-*` replays one input file from disk through the matching harness.

mod ankiconnect;
mod core;
mod harness;
mod rwkv;
mod sync;

use std::path::PathBuf;
use std::process::ExitCode;

use harness::{SuiteResult, Verdict, guard, install_panic_capture};
use mata_core::DeterministicClock;

const USAGE: &str = "usage: mata-fuzz --replay [--suite NAME]... | --list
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
        "ankiconnect/expected-responses",
        ankiconnect::expected_responses,
    ),
    ("ankiconnect/request-mutations", ankiconnect::mutations),
];

const RWKV_SUITES: [Suite; 3] = [
    ("rwkv/synthetic-parity", rwkv::synthetic_parity),
    ("rwkv/reference-vectors", rwkv::reference_vectors),
    ("rwkv/bundle-mutations", rwkv::bundle_mutations),
];

enum Check {
    Apkg(PathBuf),
    AnkiConnect(PathBuf),
    Sync(PathBuf),
    Rwkv(PathBuf),
}

struct Args {
    replay: bool,
    list: bool,
    suites: Vec<String>,
    checks: Vec<Check>,
}

fn parse_args(mut argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        replay: false,
        list: false,
        suites: Vec::new(),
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
            "--list" => args.list = true,
            "--suite" => args
                .suites
                .push(path("--suite")?.to_string_lossy().into_owned()),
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
    if !args.replay && !args.list && args.checks.is_empty() {
        return Err("nothing to do".to_string());
    }
    Ok(args)
}

fn all_suites() -> impl Iterator<Item = &'static Suite> {
    SUITES.iter().chain(RWKV_SUITES.iter())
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

    for wanted in &args.suites {
        if !all_suites().any(|(name, _)| name == wanted || name.starts_with(&format!("{wanted}/")))
        {
            eprintln!("mata-fuzz: unknown suite: {wanted}");
            return ExitCode::from(2);
        }
    }
    println!("mata-fuzz replay: offline corpora + seeded mutations");
    let (mut passed, mut skipped) = (0, 0);
    for (name, run) in all_suites() {
        let selected = args.suites.is_empty()
            || args
                .suites
                .iter()
                .any(|w| name == w || name.starts_with(&format!("{w}/")));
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

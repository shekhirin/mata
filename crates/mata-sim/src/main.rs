mod scenarios;
mod sync_dst;
mod tidy;

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: mata-sim [--tidy] [--seeds N] [--canaries]");
        return ExitCode::FAILURE;
    }

    let mut run_tidy = false;
    let mut seeds: Option<u64> = None;
    let mut run_canaries = false;

    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--tidy" => run_tidy = true,
            "--canaries" => run_canaries = true,
            "--seeds" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    eprintln!("--seeds requires a positive integer");
                    return ExitCode::FAILURE;
                };
                match val.parse::<u64>() {
                    Ok(n) if n > 0 => seeds = Some(n),
                    _ => {
                        eprintln!("invalid --seeds value: {val}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::FAILURE;
            }
        }
        idx += 1;
    }

    if run_tidy {
        let root = PathBuf::from(".");
        if let Err(violations) = tidy::check_workspace(&root) {
            for violation in &violations {
                eprintln!("TIDY VIOLATION: {violation}");
            }
            return ExitCode::FAILURE;
        }
        println!("tidy: ok (0 violations)");
    }

    if let Some(seed_count) = seeds {
        if let Err(err) = scenarios::run_seed_sweep(seed_count) {
            eprintln!("SIM FAILURE: {err}");
            return ExitCode::FAILURE;
        }
        println!("sim: ok ({seed_count} seeds passed)");
    }

    if run_canaries {
        if let Err(err) = scenarios::run_canaries() {
            eprintln!("CANARY FAILURE: {err}");
            return ExitCode::FAILURE;
        }
        println!("canaries: ok (all injected faults caught)");
    }

    ExitCode::SUCCESS
}

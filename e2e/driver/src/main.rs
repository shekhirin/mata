mod core_cmds;
mod sched_cmds;

use std::io::{self, Read, Write};
use std::process::ExitCode;

use serde::{Deserialize, Serialize};

/// Default upper bound for `zstd-decompress` output (64 MiB) to prevent decompression bombs.
const DEFAULT_ZSTD_MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Serialize)]
pub struct DriverSuccess<T: Serialize> {
    pub ok: bool,
    pub result: T,
}

#[derive(Debug, Serialize)]
pub struct DriverFailure {
    pub ok: bool,
    pub error_kind: String,
    pub error: String,
}

pub fn emit_ok<T: Serialize>(value: T) -> ExitCode {
    let payload = DriverSuccess {
        ok: true,
        result: value,
    };
    match serde_json::to_string(&payload) {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("failed to serialize driver success response: {err}");
            ExitCode::FAILURE
        }
    }
}

pub fn emit_err(error_kind: &str, error: impl Into<String>) -> ExitCode {
    let payload = DriverFailure {
        ok: false,
        error_kind: error_kind.to_string(),
        error: error.into(),
    };
    match serde_json::to_string(&payload) {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("failed to serialize driver error response: {err}");
            ExitCode::FAILURE
        }
    }
}

#[allow(dead_code)]
pub fn read_stdin_json<T: for<'de> Deserialize<'de>>() -> Result<T, String> {
    let mut buf = Vec::new();
    io::stdin()
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read stdin: {e}"))?;
    if buf.is_empty() {
        return Err("expected JSON payload on stdin, got empty input".to_string());
    }
    serde_json::from_slice(&buf).map_err(|e| format!("invalid JSON input: {e}"))
}

#[derive(Debug, Serialize, Deserialize)]
struct SelfTestPayload {
    message: String,
    values: Vec<i64>,
}

fn run_self_test() -> ExitCode {
    let sample = SelfTestPayload {
        message: "mata-e2e-driver self-test: 日本語テスト".to_string(),
        values: vec![1, 18, 42, 1024],
    };
    let json_bytes = match serde_json::to_vec(&sample) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("json encode error: {err}");
            return ExitCode::FAILURE;
        }
    };
    let decoded_json: SelfTestPayload = match serde_json::from_slice(&json_bytes) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("json decode error: {err}");
            return ExitCode::FAILURE;
        }
    };
    if decoded_json.message != sample.message || decoded_json.values != sample.values {
        eprintln!("json roundtrip mismatch");
        return ExitCode::FAILURE;
    }

    let mut raw = Vec::with_capacity(70_000);
    for i in 0..70_000usize {
        raw.push((i % 251) as u8);
    }

    let compressed = match zstd::stream::encode_all(raw.as_slice(), 3) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("zstd compress error: {err}");
            return ExitCode::FAILURE;
        }
    };
    let decompressed = match zstd_decompress_bounded(&compressed, 1024 * 1024) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("zstd decompress error: {err}");
            return ExitCode::FAILURE;
        }
    };
    if decompressed != raw {
        eprintln!("zstd roundtrip byte mismatch");
        return ExitCode::FAILURE;
    }

    #[derive(Serialize)]
    struct SelfTestResult {
        zstd_input_bytes: usize,
        zstd_compressed_bytes: usize,
        json_roundtrip: bool,
        core_api_enabled: bool,
        scheduler_api_enabled: bool,
    }

    emit_ok(SelfTestResult {
        zstd_input_bytes: raw.len(),
        zstd_compressed_bytes: compressed.len(),
        json_roundtrip: true,
        core_api_enabled: cfg!(feature = "core-api"),
        scheduler_api_enabled: cfg!(feature = "scheduler-api"),
    })
}

fn zstd_decompress_bounded(input: &[u8], max_bytes: usize) -> Result<Vec<u8>, String> {
    if input.len() < 4 {
        return Err("truncated zstd frame (< 4 bytes)".to_string());
    }
    let decoder = zstd::stream::read::Decoder::new(input)
        .map_err(|e| format!("zstd decoder init failed: {e}"))?;
    let mut bounded = decoder.take((max_bytes as u64).saturating_add(1));
    let mut out = Vec::new();
    bounded
        .read_to_end(&mut out)
        .map_err(|e| format!("zstd decompression failed: {e}"))?;
    if out.len() > max_bytes {
        return Err(format!(
            "zstd decompressed output exceeded max_bytes limit ({max_bytes})"
        ));
    }
    Ok(out)
}

fn run_zstd_compress(args: &[String]) -> ExitCode {
    let mut level: i32 = 3;
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--level" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    eprintln!("--level requires an integer");
                    return ExitCode::FAILURE;
                };
                match val.parse::<i32>() {
                    Ok(n) => level = n,
                    Err(_) => {
                        eprintln!("invalid --level value: {val}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            other => {
                eprintln!("unknown argument for zstd-compress: {other}");
                return ExitCode::FAILURE;
            }
        }
        idx += 1;
    }

    let mut input = Vec::new();
    if let Err(err) = io::stdin().read_to_end(&mut input) {
        eprintln!("failed to read stdin: {err}");
        return ExitCode::FAILURE;
    }

    let compressed = match zstd::stream::encode_all(input.as_slice(), level) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("zstd compression failed: {err}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = io::stdout().write_all(&compressed) {
        eprintln!("failed to write stdout: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run_zstd_decompress(args: &[String]) -> ExitCode {
    let mut max_bytes = DEFAULT_ZSTD_MAX_BYTES;
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--max-bytes" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    eprintln!("--max-bytes requires a non-negative integer");
                    return ExitCode::FAILURE;
                };
                match val.parse::<usize>() {
                    Ok(n) => max_bytes = n,
                    Err(_) => {
                        eprintln!("invalid --max-bytes value: {val}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            other => {
                eprintln!("unknown argument for zstd-decompress: {other}");
                return ExitCode::FAILURE;
            }
        }
        idx += 1;
    }

    let mut input = Vec::new();
    if let Err(err) = io::stdin().read_to_end(&mut input) {
        eprintln!("failed to read stdin: {err}");
        return ExitCode::FAILURE;
    }

    let decompressed = match zstd_decompress_bounded(&input, max_bytes) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = io::stdout().write_all(&decompressed) {
        eprintln!("failed to write stdout: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, rest)) = args.split_first() else {
        eprintln!(
            "usage: mata-e2e-driver <self-test|zstd-compress|zstd-decompress|core-*|sched-*>"
        );
        return ExitCode::FAILURE;
    };

    match cmd.as_str() {
        "self-test" => run_self_test(),
        "zstd-compress" => run_zstd_compress(rest),
        "zstd-decompress" => run_zstd_decompress(rest),
        c if c.starts_with("core-") => core_cmds::dispatch(c),
        c if c.starts_with("sched-") => sched_cmds::dispatch(c),
        other => {
            eprintln!("unknown subcommand: {other}");
            ExitCode::FAILURE
        }
    }
}

use std::fs;
use std::path::{Path, PathBuf};

const DETERMINISTIC_CRATES: &[&str] = &[
    "crates/mata-core/src",
    "crates/mata-scheduler/src",
    "crates/mata-sync/src",
    "crates/mata-ankiconnect/src",
];

const PLATFORM_AGNOSTIC_CRATES: &[&str] = &[
    "crates/mata-core/src",
    "crates/mata-sync/src",
    "crates/mata-ankiconnect/src",
];

/// Nondeterministic APIs banned in core/protocol/scheduler crates.
const BANNED_NONDETERMINISTIC_TOKENS: &[(&str, &str)] = &[
    ("SystemTime::now", "use injected Clock trait"),
    ("Instant::now", "use injected Clock trait"),
    ("getrandom", "use injected Rng trait"),
    ("std::collections::HashMap", "use BTreeMap for deterministic iteration"),
    ("std::collections::HashSet", "use BTreeSet for deterministic iteration"),
];

/// Platform/FFI tokens banned from platform-agnostic crates.
const BANNED_PLATFORM_LEAKS: &[(&str, &str)] = &[
    ("objc2", "Apple Objective-C/Metal types must not leak into platform-agnostic crates"),
    ("uniffi", "UniFFI bindings must stay inside crates/mata-ffi"),
];

pub fn check_workspace(root: &Path) -> Result<(), Vec<String>> {
    let mut violations = Vec::new();

    for dir in DETERMINISTIC_CRATES {
        let full = root.join(dir);
        let files = collect_rs_files(&full);
        for file in files {
            scan_file(&file, BANNED_NONDETERMINISTIC_TOKENS, &mut violations);
        }
    }

    for dir in PLATFORM_AGNOSTIC_CRATES {
        let full = root.join(dir);
        let files = collect_rs_files(&full);
        for file in files {
            scan_file(&file, BANNED_PLATFORM_LEAKS, &mut violations);
        }
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

fn collect_rs_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];

    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        children.sort();

        for path in children {
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn scan_file(path: &Path, rules: &[(&str, &str)], violations: &mut Vec<String>) {
    let Ok(content) = fs::read_to_string(path) else {
        violations.push(format!("{}: failed to read file", path.display()));
        return;
    };

    for (line_idx, raw_line) in content.lines().enumerate() {
        let code_part = raw_line.split("//").next().unwrap_or("");
        for (token, reason) in rules {
            if code_part.contains(token) {
                violations.push(format!(
                    "{}:{}: banned `{token}` ({reason})",
                    path.display(),
                    line_idx + 1
                ));
            }
        }
    }
}

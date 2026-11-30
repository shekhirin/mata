//! `mata-sim --tidy`: static invariants the compiler cannot enforce (AGENTS.md):
//! determinism of the core crates, crate-boundary isolation (in sources and in manifests),
//! the `unsafe` policy, and Schema v18 purity of the Anki database.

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
    (
        "std::collections::HashMap",
        "use BTreeMap for deterministic iteration",
    ),
    (
        "std::collections::HashSet",
        "use BTreeSet for deterministic iteration",
    ),
];

/// Platform/FFI tokens banned from platform-agnostic crates.
const BANNED_PLATFORM_LEAKS: &[(&str, &str)] = &[
    (
        "objc2",
        "Apple Objective-C/Metal types must not leak into platform-agnostic crates",
    ),
    ("uniffi", "UniFFI bindings must stay inside crates/mata-ffi"),
];

/// Manifest dependencies each crate must not take (dependency direction: Apple/FFI
/// crates depend on the core, never the reverse).
const BANNED_DEPENDENCIES: &[(&str, &[&str])] = &[
    (
        "crates/mata-core",
        &[
            "mata-ffi",
            "mata-metal",
            "mata-scheduler",
            "mata-sync",
            "objc2",
            "uniffi",
        ],
    ),
    (
        "crates/mata-sync",
        &["mata-ffi", "mata-metal", "objc2", "uniffi"],
    ),
    (
        "crates/mata-ankiconnect",
        &["mata-ffi", "mata-metal", "objc2", "uniffi"],
    ),
    (
        "crates/mata-scheduler",
        &["mata-ffi", "mata-metal", "objc2", "uniffi"],
    ),
];

/// The only file allowed to contain `unsafe` code: the Metal C ABI boundary, whose crate
/// lints `unsafe_code = "deny"` with per-block `allow`s and SAFETY comments. (UniFFI's
/// scaffolding in mata-ffi is macro-generated, so no `unsafe` appears in its sources.)
const UNSAFE_ALLOWED_FILES: &[&str] = &["crates/mata-metal/src/ffi.rs"];

/// Keywords that start an `unsafe` item or block.
const UNSAFE_FORMS: &[&str] = &["{", "fn", "impl", "extern", "trait"];

/// Tables of Anki's Schema v18 (`collection.anki2`) and, for the legacy `anki2` package
/// format, its pre-v18 subset. Mata-only state lives in `mata_state.db` (sidecar.rs).
const ANKI_TABLES: &[&str] = &[
    "col",
    "notes",
    "cards",
    "revlog",
    "graves",
    "deck_config",
    "config",
    "fields",
    "templates",
    "notetypes",
    "decks",
    "tags",
];

/// The sidecar database: device-local Mata-only tables.
const SIDECAR_FILE: &str = "crates/mata-core/src/sidecar.rs";

/// The Mata layer (`collection.mata`, attached as schema `mata`): Mata-only tables
/// that sync between Mata devices. Every table there is created qualified as `mata.`,
/// so none can land in `collection.anki2`.
const MATA_LAYER_DIR: &str = "crates/mata-core/src/format/";
const MATA_LAYER_SCHEMA: &str = "mata.";

pub fn check_workspace(root: &Path) -> Result<(), Vec<String>> {
    let mut violations = Vec::new();

    for dir in DETERMINISTIC_CRATES {
        for file in collect_rs_files(&root.join(dir)) {
            scan_file(&file, BANNED_NONDETERMINISTIC_TOKENS, &mut violations);
        }
    }
    for dir in PLATFORM_AGNOSTIC_CRATES {
        for file in collect_rs_files(&root.join(dir)) {
            scan_file(&file, BANNED_PLATFORM_LEAKS, &mut violations);
        }
    }
    check_manifests(root, &mut violations);
    check_unsafe(root, &mut violations);
    check_schema_purity(root, &mut violations);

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

/// Code with line comments removed (doc comments included), one entry per line.
fn code_lines(path: &Path, violations: &mut Vec<String>) -> Option<Vec<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Some(
            content
                .lines()
                .map(|line| line.split("//").next().unwrap_or("").to_string())
                .collect(),
        ),
        Err(_) => {
            violations.push(format!("{}: failed to read file", path.display()));
            None
        }
    }
}

/// Production code only: everything before the first `#[cfg(test)]` (the workspace
/// convention puts unit tests last), so negative tests may construct violations.
fn production_lines(path: &Path, violations: &mut Vec<String>) -> Option<Vec<String>> {
    let lines = code_lines(path, violations)?;
    let end = lines
        .iter()
        .position(|l| l.trim_start().starts_with("#[cfg(test)]"))
        .unwrap_or(lines.len());
    Some(lines[..end].to_vec())
}

/// A line with the contents of its (single-line) string literals removed, so prose and
/// fixtures inside strings are not mistaken for code.
fn strip_strings(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in line.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
                out.push(ch);
            }
        } else {
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
        }
    }
    out
}

fn scan_file(path: &Path, rules: &[(&str, &str)], violations: &mut Vec<String>) {
    let Some(lines) = code_lines(path, violations) else {
        return;
    };
    for (line_idx, code) in lines.iter().enumerate() {
        for (token, reason) in rules {
            if code.contains(token) {
                violations.push(format!(
                    "{}:{}: banned `{token}` ({reason})",
                    path.display(),
                    line_idx + 1
                ));
            }
        }
    }
}

/// Crate directories under `crates/`, sorted.
fn crate_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root.join("crates")) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Dependency direction, from the manifests: a core crate that merely *depends* on an
/// Apple/FFI crate leaks it even if no source line names it.
fn check_manifests(root: &Path, violations: &mut Vec<String>) {
    for (crate_dir, banned) in BANNED_DEPENDENCIES {
        let manifest = root.join(crate_dir).join("Cargo.toml");
        let Ok(content) = fs::read_to_string(&manifest) else {
            continue;
        };
        for (line_idx, raw) in content.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            let Some(name) = line
                .split(['=', '.', ' '])
                .next()
                .map(|n| n.trim_matches('"'))
                .filter(|n| !n.is_empty() && !line.starts_with('['))
            else {
                continue;
            };
            if banned.contains(&name) {
                violations.push(format!(
                    "{}:{}: banned dependency `{name}` (crate boundary: {crate_dir} must not depend on it)",
                    manifest.display(),
                    line_idx + 1
                ));
            }
        }
    }
}

/// Byte offsets of `unsafe` used as a keyword (not inside an identifier).
fn unsafe_keyword_at(code: &str) -> Option<&'static str> {
    let bytes = code.as_bytes();
    let mut start = 0;
    while let Some(rel) = code[start..].find("unsafe") {
        let at = start + rel;
        let end = at + "unsafe".len();
        let before_ok = at == 0 || !is_ident_byte(bytes[at - 1]);
        let after_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if before_ok && after_ok {
            let rest = code[end..].trim_start();
            if let Some(form) = UNSAFE_FORMS.iter().find(|f| rest.starts_with(**f)) {
                return Some(form);
            }
        }
        start = end;
    }
    None
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// `unsafe` is forbidden workspace-wide except at the documented Metal C ABI boundary.
fn check_unsafe(root: &Path, violations: &mut Vec<String>) {
    for dir in crate_dirs(root) {
        let mut files = collect_rs_files(&dir.join("src"));
        files.extend(collect_rs_files(&dir.join("tests")));
        let build = dir.join("build.rs");
        if build.is_file() {
            files.push(build);
        }
        for file in files {
            let rel = relative(root, &file);
            if UNSAFE_ALLOWED_FILES.contains(&rel.as_str()) {
                continue;
            }
            let Some(lines) = code_lines(&file, violations) else {
                continue;
            };
            for (line_idx, code) in lines.iter().enumerate() {
                if let Some(form) = unsafe_keyword_at(&strip_strings(code)) {
                    violations.push(format!(
                        "{}:{}: uncontrolled `unsafe {form}` (unsafe code is only allowed in {})",
                        file.display(),
                        line_idx + 1,
                        UNSAFE_ALLOWED_FILES.join(", ")
                    ));
                }
            }
        }
    }
}

/// Mata must never add tables or columns to Anki's database: every `CREATE TABLE` in
/// mata-core outside the sidecar and the Mata layer names an Anki table, every one in the
/// Mata layer is qualified `mata.`, and nothing alters Anki tables.
fn check_schema_purity(root: &Path, violations: &mut Vec<String>) {
    for file in collect_rs_files(&root.join("crates/mata-core/src")) {
        if relative(root, &file) == SIDECAR_FILE {
            continue;
        }
        let Some(lines) = production_lines(&file, violations) else {
            continue;
        };
        for (line_idx, code) in lines.iter().enumerate() {
            let upper = code.to_ascii_uppercase();
            if let Some(at) = upper.find("CREATE TABLE") {
                let rest = code[at + "CREATE TABLE".len()..].trim_start();
                let rest = rest
                    .strip_prefix("IF NOT EXISTS")
                    .or_else(|| rest.strip_prefix("if not exists"))
                    .unwrap_or(rest)
                    .trim_start();
                if relative(root, &file).starts_with(MATA_LAYER_DIR) {
                    if !rest.starts_with(MATA_LAYER_SCHEMA) {
                        violations.push(format!(
                            "{}:{}: Mata layer tables must be created as `{MATA_LAYER_SCHEMA}<name>` so they never land in collection.anki2",
                            file.display(),
                            line_idx + 1
                        ));
                    }
                    continue;
                }
                let table: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !table.is_empty() && !ANKI_TABLES.contains(&table.as_str()) {
                    violations.push(format!(
                        "{}:{}: `CREATE TABLE {table}` pollutes Anki's Schema v18 (Mata-only state belongs in {SIDECAR_FILE})",
                        file.display(),
                        line_idx + 1
                    ));
                }
            }
            if upper.contains("ALTER TABLE") && upper.contains("ADD COLUMN") {
                violations.push(format!(
                    "{}:{}: `ALTER TABLE ... ADD COLUMN` pollutes Anki's Schema v18",
                    file.display(),
                    line_idx + 1
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "mata-tidy-{}-{}",
            std::process::id(),
            files.len() + files.first().map_or(0, |f| f.1.len())
        ));
        let _ = fs::remove_dir_all(&root);
        for (path, body) in files {
            let full = root.join(path);
            if let Some(parent) = full.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(full, body);
        }
        root
    }

    fn violations(files: &[(&str, &str)]) -> Vec<String> {
        let root = workspace(files);
        let out = check_workspace(&root).err().unwrap_or_default();
        let _ = fs::remove_dir_all(&root);
        out
    }

    #[test]
    fn unsafe_keyword_detection() {
        assert_eq!(unsafe_keyword_at("unsafe { }"), Some("{"));
        assert_eq!(unsafe_keyword_at("pub unsafe fn x()"), Some("fn"));
        assert_eq!(unsafe_keyword_at("unsafe impl Send for X {}"), Some("impl"));
        assert_eq!(unsafe_keyword_at("#![deny(unsafe_op_in_unsafe_fn)]"), None);
        assert_eq!(unsafe_keyword_at("\"unsafe characters in name\""), None);
        assert_eq!(unsafe_keyword_at("let not_unsafe = 1;"), None);
        assert_eq!(strip_strings("f(\"a \\\" b\", c)"), "f(\"\", c)");
    }

    #[test]
    fn flags_unsafe_outside_the_metal_boundary() {
        let v = violations(&[
            ("crates/mata-sync/src/lib.rs", "pub fn f() { unsafe { } }\n"),
            (
                "crates/mata-metal/src/ffi.rs",
                "pub fn g() { unsafe { } }\n",
            ),
        ]);
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("crates/mata-sync/src/lib.rs:1"), "{v:?}");
    }

    #[test]
    fn flags_boundary_dependencies_in_manifests() {
        let v = violations(&[(
            "crates/mata-scheduler/Cargo.toml",
            "[dependencies]\nmata-core.workspace = true\nmata-metal = { path = \"../mata-metal\" }\n# mata-ffi in a comment\n",
        )]);
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("mata-metal"), "{v:?}");
    }

    #[test]
    fn flags_schema_pollution_but_not_the_sidecar() {
        let v = violations(&[
            (
                "crates/mata-core/src/schema.rs",
                "\"CREATE TABLE IF NOT EXISTS notes (id)\";\n\"CREATE TABLE mata_extra (id)\";\n\"ALTER TABLE cards ADD COLUMN x\";\n",
            ),
            (
                "crates/mata-core/src/sidecar.rs",
                "\"CREATE TABLE IF NOT EXISTS rwkv_states (id)\";\n",
            ),
        ]);
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(
            v[0].contains("mata_extra") && v[1].contains("ADD COLUMN"),
            "{v:?}"
        );
    }

    #[test]
    fn mata_layer_tables_must_be_schema_qualified() {
        let v = violations(&[(
            "crates/mata-core/src/format/history.rs",
            "\"CREATE TABLE mata.note_revisions (id)\";\n\"CREATE TABLE note_revisions (id)\";\n",
        )]);
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("history.rs:2"), "{v:?}");
    }
}

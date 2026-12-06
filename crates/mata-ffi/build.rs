//! Points `include_bytes!` at the SM113 release model, the only model Mata runs. Its
//! weights are never committed: they come from the anki-rwkv checkout pinned in
//! `oracles/pins.json`, which `scripts/fetch-oracles` installs under `output/oracles/`
//! (`MATA_RWKV_REFERENCE_DIR` overrides that location). A secondary `jj workspace` has an
//! empty `output/`, so it falls back to the default workspace's install.

use std::path::{Path, PathBuf};

const FILES: [&str; 3] = ["architecture.json", "manifest.json", "weights.f32.bin"];

fn main() {
    println!("cargo:rerun-if-env-changed=MATA_RWKV_REFERENCE_DIR");
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let root = std::env::var_os("MATA_RWKV_REFERENCE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| default_reference_dir(&manifest_dir.join("../..")));
    let model = root.join("qt/aqt/rwkv_inference/sm113");
    for file in FILES {
        let path = model.join(file);
        if !path.is_file() {
            panic!(
                "mata-ffi embeds the SM113 RWKV model, but {} is missing: run scripts/fetch-oracles \
                 (or set MATA_RWKV_REFERENCE_DIR to an anki-rwkv checkout at the commit pinned in \
                 oracles/pins.json)",
                path.display()
            );
        }
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let model = model.canonicalize().unwrap_or(model);
    println!("cargo:rustc-env=MATA_SM113_DIR={}", model.display());
}

/// `<workspace>/output/oracles/anki-rwkv`, or the default workspace's when this one has no
/// install: in a secondary jj workspace `.jj/repo` is a file holding the path of the
/// default workspace's `.jj/repo` directory.
fn default_reference_dir(workspace: &Path) -> PathBuf {
    let own = workspace.join("output/oracles/anki-rwkv");
    if own.is_dir() {
        return own;
    }
    let pointer = workspace.join(".jj/repo");
    println!("cargo:rerun-if-changed={}", own.display());
    let Ok(repo) = std::fs::read_to_string(&pointer) else {
        return own;
    };
    let repo = workspace.join(".jj").join(repo.trim());
    match repo.parent().and_then(Path::parent) {
        Some(default_root) => default_root.join("output/oracles/anki-rwkv"),
        None => own,
    }
}

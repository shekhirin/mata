//! Writes the small synthetic anki-rwkv bundle that Swift tests load as their model, since
//! Mata cannot schedule without one. `scripts/build-xcframework.sh` runs it into
//! `output/ffi/test-model`.

use std::process::ExitCode;

use mata_scheduler::synthetic::synthetic_bundle;

/// The seed and layer count the Rust FFI tests use, so both sides test the same model.
const SEED: u64 = 7;
const CARD_LAYERS: usize = 2;

fn main() -> ExitCode {
    let Some(dir) = std::env::args().nth(1) else {
        eprintln!("usage: write_synthetic_bundle <dir>");
        return ExitCode::from(2);
    };
    if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| {
        synthetic_bundle(SEED, CARD_LAYERS)
            .write_to(std::path::Path::new(&dir))
            .map_err(std::io::Error::other)
    }) {
        eprintln!("write_synthetic_bundle: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

//! Golden parity with `JSchoreels/anki-rwkv`: Mata's forward pass must reproduce the
//! reference's published vectors (`rslib/src/rwkv/testdata/<model>-vectors.json.gz`) for the
//! real release models, at both weight precisions, within the reference's own 1e-5 bound.
//!
//! Needs a checkout of the reference: `MATA_RWKV_REFERENCE_DIR`, else
//! `$HOME/projects/oss/anki-rwkv`. Skipped (with a message) only when the variable is unset
//! and the default checkout is absent; weights are never committed to Mata.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;

use mata_scheduler::{ModelBundle, ModuleState, SrsModel, StreamStates, WeightPrecision};
use serde::Deserialize;

#[derive(Deserialize)]
struct Row {
    features: Vec<f32>,
    ids: [i64; 5],
    skip: bool,
    elapsed: f32,
    fp32: Vec<f32>,
    int8: Vec<f32>,
}

#[derive(Deserialize)]
struct User {
    name: String,
    sweep: Vec<f32>,
    rows: Vec<Row>,
}

/// The reference asserts `|a - b| <= 1e-5`; Mata keeps the same bound.
const TOLERANCE: f32 = 1e-5;

/// An explicit `MATA_RWKV_REFERENCE_DIR` makes the reference mandatory: `scripts/check --full`
/// and nightly always set it, so a missing or wrong checkout fails the gate instead of
/// silently skipping parity. Unset, the conventional checkout is used when present.
fn reference_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("MATA_RWKV_REFERENCE_DIR").map(PathBuf::from) {
        assert!(
            dir.join("qt/aqt/rwkv_inference").is_dir(),
            "MATA_RWKV_REFERENCE_DIR={} is not an anki-rwkv checkout (no qt/aqt/rwkv_inference)",
            dir.display()
        );
        return Some(dir);
    }
    let dir = PathBuf::from(std::env::var_os("HOME")?).join("projects/oss/anki-rwkv");
    dir.join("qt/aqt/rwkv_inference").is_dir().then_some(dir)
}

fn check(package: &str) -> Option<[f32; 2]> {
    let Some(root) = reference_dir() else {
        eprintln!("SKIP {package}: set MATA_RWKV_REFERENCE_DIR to an anki-rwkv checkout");
        return None;
    };
    let mut json = Vec::new();
    let gz = std::fs::read(root.join(format!("rslib/src/rwkv/testdata/{package}-vectors.json.gz")))
        .unwrap_or_else(|e| panic!("{package} vectors: {e}"));
    flate2::read::GzDecoder::new(&gz[..])
        .read_to_end(&mut json)
        .unwrap_or_else(|e| panic!("{e}"));
    let users: Vec<User> = serde_json::from_slice(&json).unwrap_or_else(|e| panic!("{e}"));
    let dir = root.join("qt/aqt/rwkv_inference").join(package);
    let mut maxima = [0.0_f32; 2];
    for (slot, precision) in [WeightPrecision::F32, WeightPrecision::Int8].into_iter().enumerate() {
        let bundle = ModelBundle::load_dir(&dir, precision).unwrap_or_else(|e| panic!("{e}"));
        let model = SrsModel::new(&bundle).unwrap_or_else(|e| panic!("{e}"));
        for user in &users {
            // Stream states keyed by (stream, id); ids = [card, deck, note, preset, user].
            let mut states: [BTreeMap<i64, ModuleState>; 4] = Default::default();
            let mut global: Option<ModuleState> = None;
            for (index, row) in user.rows.iter().enumerate() {
                let refs: StreamStates<'_> = [
                    states[0].get(&row.ids[0]),
                    states[1].get(&row.ids[1]),
                    states[2].get(&row.ids[2]),
                    states[3].get(&row.ids[3]),
                    global.as_ref(),
                ];
                let heads = model.review(&row.features, refs).unwrap_or_else(|e| panic!("{e}"));
                let mut actual = vec![heads.retrievability.clamp(1e-5, 1.0 - 1e-5)];
                actual.extend(heads.button_probabilities);
                actual.push(heads.curve.predict(row.elapsed));
                actual.extend(user.sweep.iter().map(|&t| heads.curve.predict(t)));
                let expected = if slot == 0 { &row.fp32 } else { &row.int8 };
                assert_eq!(actual.len(), expected.len(), "{package} output count");
                for (head, (&a, &b)) in actual.iter().zip(expected).enumerate() {
                    let err = (a - b).abs();
                    maxima[slot] = maxima[slot].max(err);
                    assert!(
                        err <= TOLERANCE,
                        "{package} {precision:?} {} row {index} head {head}: {a} != {b}",
                        user.name
                    );
                }
                if !row.skip {
                    let [c, d, n, p, u] = heads.next_state;
                    states[0].insert(row.ids[0], c);
                    states[1].insert(row.ids[1], d);
                    states[2].insert(row.ids[2], n);
                    states[3].insert(row.ids[3], p);
                    global = Some(u);
                }
            }
        }
    }
    eprintln!(
        "{package}: max |Mata - reference| f32 {:.3e}, int8 {:.3e}",
        maxima[0], maxima[1]
    );
    Some(maxima)
}

#[test]
fn sm98_small_instant_only_matches_reference() {
    check("sm98");
}

#[test]
fn sm92_small_two_head_matches_reference() {
    check("sm92");
}

#[test]
fn sm101_tiny_instant_only_matches_reference() {
    check("sm101");
}

#[test]
fn sm106_tiny_two_head_matches_reference() {
    check("sm106");
}

#[test]
fn big_model_is_rejected_as_unsupported() {
    let Some(root) = reference_dir() else {
        eprintln!("SKIP: no reference checkout");
        return;
    };
    let dir = root.join("qt/aqt/rwkv_inference/sm99");
    let err = ModelBundle::load_dir(&dir, WeightPrecision::F32)
        .err()
        .unwrap_or_else(|| panic!("sm99 must be rejected"));
    assert_eq!(err.kind, mata_scheduler::BundleErrorKind::UnsupportedArchitecture, "{err}");
}

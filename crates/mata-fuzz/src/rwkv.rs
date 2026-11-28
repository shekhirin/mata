//! RWKV differential replay: CPU vs anki-rwkv's published reference vectors on the real
//! release models, Metal vs CPU on synthetic and real bundles, deterministic replay, and
//! bundle-file mutations.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use mata_core::{Collection, DeterministicClock, DeterministicRng, NewNote, Rng};
use mata_metal::{METAL_CPU_TOLERANCE, MetalBackend, max_abs_diff};
use mata_scheduler::synthetic::{SyntheticBundle, synthetic_bundle};
use mata_scheduler::{
    ComputeBackend, CpuBackend, ModelBundle, ModuleState, PROB_CLAMP, QueryOutput, QueryRow,
    Rating, RwkvEngine, SchedTiming, SchedulerConfig, SchedulingMode, SrsModel, StreamStates,
    WeightPrecision, canonical_history, query_card, rank_instant, review_card,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::harness::{SuiteResult, Verdict, guard, mutate_bytes, mutate_json, pass, pick};

const BASE_MS: i64 = 1_700_000_000_000;
const HOUR_MS: i64 = 3_600_000;
/// anki-rwkv's own test bound for its published vectors (`|a - b| <= 1e-5`).
const REFERENCE_TOLERANCE: f32 = 1e-5;
/// Release models whose architecture Mata implements (Small and Tiny families).
const REFERENCE_PACKAGES: [&str; 4] = ["sm98", "sm92", "sm101", "sm106"];
/// Rows replayed per model and precision: a prefix of the users in file order. The
/// complete vector files run in `cargo test` (mata-scheduler `reference_parity`); the
/// replay keeps a fixed prefix so the gate stays fast at opt-level 0.
const REFERENCE_ROWS_PER_MODEL: usize = 250;
/// Curve probe points for parity: a minute, a day, a month.
const PROBE_SECONDS: [f32; 3] = [60.0, 86_400.0, 2_592_000.0];
const SYNTH_NOTES: usize = 16;
const SYNTH_REVIEWS: usize = 48;
const BUNDLE_MUTATIONS_PER_FILE: u64 = 32;

fn e<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> String + '_ {
    move |err| format!("{what}: {err}")
}

fn bundle_from(syn: &SyntheticBundle, precision: WeightPrecision) -> Result<ModelBundle, String> {
    let weights = match precision {
        WeightPrecision::F32 => &syn.weights_f32,
        WeightPrecision::Int8 => &syn.weights_int8,
    };
    ModelBundle::from_parts(&syn.architecture_json, &syn.manifest_json, weights)
        .map_err(e("synthetic bundle"))
}

/// A collection with seeded RWKV-Instant study history: each review answers the card
/// the ranking puts first (lowest predicted recall) or a random one, with random ratings.
fn studied_collection(
    bundle: &ModelBundle,
    seed: u64,
) -> Result<(Collection, RwkvEngine, i64), String> {
    let clock = DeterministicClock::new(BASE_MS);
    let mut rng = DeterministicRng::from_seed(seed);
    let mut col = Collection::open_in_memory(&clock).map_err(e("open"))?;
    let stock = col.add_stock_notetypes(&clock).map_err(e("stock"))?;
    let basic = stock.first().ok_or("no stock notetypes")?.id;
    let deck = col.create_deck("RWKV::Sub", &clock).map_err(e("deck"))?.id;
    for i in 0..SYNTH_NOTES {
        let fields = vec![format!("word {i}"), "meaning".to_string()];
        col.add_note(
            &NewNote {
                deck_id: if i % 3 == 0 { deck } else { 1 },
                notetype_id: basic,
                fields: &fields,
                tags: &[],
                allow_duplicate: true,
            },
            &clock,
            &mut rng,
        )
        .map_err(e("add note"))?;
    }
    let cards = all_cards(&col)?;
    let mut engine = RwkvEngine::new(bundle).map_err(e("engine"))?;
    let cpu = CpuBackend::new(bundle).map_err(e("cpu backend"))?;
    let config = SchedulerConfig::default();
    let mut now = BASE_MS + HOUR_MS;
    for _ in 0..SYNTH_REVIEWS {
        now += HOUR_MS * (1 + pick(&mut rng, 72) as i64);
        let card = if pick(&mut rng, 2) == 0 {
            let ranked =
                rank_instant(&col, &mut engine, &cpu, &cards, now, &config).map_err(e("rank"))?;
            ranked.first().ok_or("empty ranking")?.card_id
        } else {
            cards[pick(&mut rng, cards.len())]
        };
        let rating = Rating::ALL[pick(&mut rng, 4)];
        let duration = 2_000 + (rng.next_u64() % 20_000) as i64;
        review_card(
            &mut col,
            &mut engine,
            SchedulingMode::RwkvInstant,
            card,
            rating,
            now,
            duration,
            &config,
        )
        .map_err(e("review"))?;
    }
    Ok((col, engine, now + HOUR_MS))
}

fn all_cards(col: &Collection) -> Result<Vec<i64>, String> {
    let conn = col.anki_connection();
    let mut stmt = conn
        .prepare("SELECT id FROM cards ORDER BY id")
        .map_err(e("cards"))?;
    let rows = stmt.query_map([], |r| r.get(0)).map_err(e("cards"))?;
    rows.collect::<Result<_, _>>().map_err(e("cards"))
}

fn query_rows(
    col: &Collection,
    engine: &mut RwkvEngine,
    now: i64,
) -> Result<Vec<QueryRow>, String> {
    let timing = SchedTiming::for_collection(col, now, 4, 0).map_err(e("timing"))?;
    let mut rows = Vec::new();
    for card_id in all_cards(col)? {
        let (_, query) = query_card(col, card_id).map_err(e("query card"))?;
        rows.push(
            engine
                .query(col, &query, now, &timing)
                .map_err(e("query"))?,
        );
    }
    Ok(rows)
}

fn bits(outputs: &[QueryOutput]) -> Vec<(i64, u32, [u32; 4])> {
    outputs
        .iter()
        .map(|o| {
            (
                o.card_id,
                o.retrievability.to_bits(),
                o.button_probabilities.map(f32::to_bits),
            )
        })
        .collect()
}

/// The Metal backend for `bundle` on Apple targets (`None` elsewhere). Building one compiles
/// the shader and uploads the weights, so callers build it once per bundle.
fn metal_backend(bundle: &ModelBundle) -> Result<Option<MetalBackend>, String> {
    if !cfg!(target_vendor = "apple") {
        return Ok(None);
    }
    MetalBackend::new(bundle)
        .map(Some)
        .map_err(e("metal backend"))
}

fn metal_vs_cpu(
    metal: Option<&MetalBackend>,
    rows: &[QueryRow],
    cpu: &[QueryOutput],
) -> Result<Option<f32>, String> {
    let Some(metal) = metal else {
        return Ok(None);
    };
    let gpu = guard("metal score", || metal.score(rows))?.map_err(e("metal score"))?;
    let diff = max_abs_diff(cpu, &gpu, &PROBE_SECONDS);
    if diff.is_nan() || diff > METAL_CPU_TOLERANCE {
        return Err(format!(
            "Metal vs CPU max |diff| {diff:e} > {METAL_CPU_TOLERANCE:e}"
        ));
    }
    Ok(Some(diff))
}

/// Synthetic Small/Tiny bundles at both precisions: a studied collection's queries score
/// identically after a from-scratch replay (state is a pure function of revlog), and the
/// Metal backend matches the CPU reference.
pub fn synthetic_parity() -> SuiteResult {
    let mut cases = 0u64;
    let mut metal_checked = 0;
    for (layers, precision) in [
        (1, WeightPrecision::F32),
        (1, WeightPrecision::Int8),
        (2, WeightPrecision::F32),
        (2, WeightPrecision::Int8),
    ] {
        let what = format!("synthetic {layers}-layer {precision:?}");
        let syn = synthetic_bundle(2026 + layers as u64, layers);
        let bundle = bundle_from(&syn, precision)?;
        let (col, mut engine, now) =
            guard(&what, || studied_collection(&bundle, layers as u64))?.map_err(e(&what))?;
        let cpu = CpuBackend::new(&bundle).map_err(e(&what))?;
        let rows = query_rows(&col, &mut engine, now)?;
        let live = cpu.score(&rows).map_err(e(&what))?;

        let timing = SchedTiming::for_collection(&col, now, 4, 0).map_err(e(&what))?;
        let mut fresh = RwkvEngine::new(&bundle).map_err(e(&what))?;
        let history = canonical_history(&col).map_err(e(&what))?;
        fresh.replay(&history, &timing).map_err(e(&what))?;
        let replayed = cpu
            .score(&query_rows(&col, &mut fresh, now)?)
            .map_err(e(&what))?;
        if bits(&live) != bits(&replayed) {
            return Err(format!(
                "{what}: incremental engine and from-scratch replay disagree"
            ));
        }
        let metal = metal_backend(&bundle)?;
        if metal_vs_cpu(metal.as_ref(), &rows, &live)?.is_some() {
            metal_checked += 1;
        }
        cases += rows.len() as u64;
    }
    let metal = if metal_checked > 0 {
        format!("Metal matched CPU on {metal_checked} bundles")
    } else {
        "CPU only (no Metal on this target)".to_string()
    };
    pass(
        cases,
        format!("cards scored; replay bit-identical; {metal}"),
    )
}

/// An explicit `MATA_RWKV_REFERENCE_DIR` makes the reference mandatory: `scripts/check --full`
/// and nightly always set it, so a missing or wrong checkout fails the gate instead of
/// silently skipping parity. Unset, the conventional checkout is used when present.
pub fn reference_dir() -> Result<Option<PathBuf>, String> {
    if let Some(dir) = std::env::var_os("MATA_RWKV_REFERENCE_DIR").map(PathBuf::from) {
        if !dir.join("qt/aqt/rwkv_inference").is_dir() {
            return Err(format!(
                "MATA_RWKV_REFERENCE_DIR={} is not an anki-rwkv checkout (no qt/aqt/rwkv_inference)",
                dir.display()
            ));
        }
        return Ok(Some(dir));
    }
    let Some(home) = std::env::var_os("HOME") else {
        return Ok(None);
    };
    let dir = PathBuf::from(home).join("projects/oss/anki-rwkv");
    Ok(dir.join("qt/aqt/rwkv_inference").is_dir().then_some(dir))
}

fn floats(v: &Value) -> Vec<f32> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_f64)
        .map(|f| f as f32)
        .collect()
}

/// CPU forward pass vs anki-rwkv's published vectors for every supported release model
/// at both precisions; the same rows then go through Metal and must match the CPU.
pub fn reference_vectors() -> SuiteResult {
    let Some(root) = reference_dir()? else {
        return Ok(Verdict::Skip(
            "no anki-rwkv checkout (set MATA_RWKV_REFERENCE_DIR)".to_string(),
        ));
    };
    let mut cases = 0u64;
    let mut worst = [0.0_f32; 2];
    for package in REFERENCE_PACKAGES {
        let gz_path = root.join(format!("rslib/src/rwkv/testdata/{package}-vectors.json.gz"));
        let gz = std::fs::read(&gz_path).map_err(e(package))?;
        let mut json = Vec::new();
        flate2::read::GzDecoder::new(&gz[..])
            .read_to_end(&mut json)
            .map_err(e(package))?;
        let users: Value = serde_json::from_slice(&json).map_err(e(package))?;
        let dir = root.join("qt/aqt/rwkv_inference").join(package);
        for (slot, precision) in [WeightPrecision::F32, WeightPrecision::Int8]
            .into_iter()
            .enumerate()
        {
            let what = format!("{package} {precision:?}");
            let bundle = ModelBundle::load_dir(&dir, precision).map_err(e(&what))?;
            let model = SrsModel::new(&bundle).map_err(e(&what))?;
            let metal = metal_backend(&bundle)?;
            let mut done = 0usize;
            for user in users.as_array().into_iter().flatten() {
                if done >= REFERENCE_ROWS_PER_MODEL {
                    break;
                }
                let limit = REFERENCE_ROWS_PER_MODEL - done;
                let (rows, cpu_out, max) = replay_user(&what, &model, user, slot, limit)?;
                worst[slot] = worst[slot].max(max);
                metal_vs_cpu(metal.as_ref(), &rows, &cpu_out).map_err(e(&what))?;
                done += rows.len();
                cases += rows.len() as u64;
            }
        }
    }
    let metal = if cfg!(target_vendor = "apple") {
        ", Metal matched CPU"
    } else {
        ""
    };
    pass(
        cases,
        format!(
            "rows (prefix of each user set) on {} release models within {REFERENCE_TOLERANCE:e} (f32 max {:.1e}, int8 max {:.1e}){metal}",
            REFERENCE_PACKAGES.len(),
            worst[0],
            worst[1]
        ),
    )
}

/// Replays one reference user's rows, carrying stream states exactly as the reference
/// does; returns the query rows (for backend parity) and the largest deviation.
fn replay_user(
    what: &str,
    model: &SrsModel,
    user: &Value,
    slot: usize,
    limit: usize,
) -> Result<(Vec<QueryRow>, Vec<QueryOutput>, f32), String> {
    let mut states: [BTreeMap<i64, ModuleState>; 4] = Default::default();
    let mut global: Option<ModuleState> = None;
    let sweep = floats(&user["sweep"]);
    let mut rows = Vec::new();
    let mut outputs = Vec::new();
    let mut max = 0.0_f32;
    // States only depend on earlier rows, so any prefix is a complete check of itself.
    for (index, row) in user["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .take(limit)
        .enumerate()
    {
        let features = floats(&row["features"]);
        let ids: Vec<i64> = row["ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_i64)
            .collect();
        let [c, d, n, p, ..] = ids[..] else {
            return Err(format!("{what}: row {index} ids"));
        };
        let refs: StreamStates<'_> = [
            states[0].get(&c),
            states[1].get(&d),
            states[2].get(&n),
            states[3].get(&p),
            global.as_ref(),
        ];
        let heads = model.review(&features, refs).map_err(e(what))?;
        rows.push(QueryRow {
            card_id: index as i64,
            features: features.clone(),
            states: refs.map(|s| s.cloned().map(std::sync::Arc::new)),
            curve: None,
            elapsed_days: None,
            elapsed_seconds: None,
        });
        // What `CpuBackend::score` returns for this row, without a second forward pass.
        outputs.push(QueryOutput {
            card_id: index as i64,
            retrievability: heads.retrievability.clamp(PROB_CLAMP, 1.0 - PROB_CLAMP),
            button_probabilities: heads.button_probabilities,
            curve: heads.curve.clone(),
        });
        let elapsed = row["elapsed"].as_f64().unwrap_or(0.0) as f32;
        let mut actual = vec![heads.retrievability.clamp(1e-5, 1.0 - 1e-5)];
        actual.extend(heads.button_probabilities);
        actual.push(heads.curve.predict(elapsed));
        actual.extend(sweep.iter().map(|&t| heads.curve.predict(t)));
        let expected = floats(&row[if slot == 0 { "fp32" } else { "int8" }]);
        if actual.len() != expected.len() {
            return Err(format!(
                "{what}: row {index} has {} outputs, reference {}",
                actual.len(),
                expected.len()
            ));
        }
        for (head, (a, b)) in actual.iter().zip(&expected).enumerate() {
            let err = (a - b).abs();
            max = max.max(err);
            if err.is_nan() || err > REFERENCE_TOLERANCE {
                return Err(format!(
                    "{what}: row {index} head {head}: Mata {a} vs reference {b}"
                ));
            }
        }
        if !row["skip"].as_bool().unwrap_or(false) {
            let [cs, ds, ns, ps, us] = heads.next_state;
            states[0].insert(c, cs);
            states[1].insert(d, ds);
            states[2].insert(n, ns);
            states[3].insert(p, ps);
            global = Some(us);
        }
    }
    Ok((rows, outputs, max))
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Rewrites a manifest so it vouches for the given files, letting mutations reach the
/// architecture and weight parsers instead of stopping at the checksum gate.
fn vouch(manifest: &[u8], arch: &[u8], weights: (&str, &[u8])) -> Vec<u8> {
    let Ok(mut doc) = serde_json::from_slice::<Value>(manifest) else {
        return manifest.to_vec();
    };
    let Some(obj) = doc.as_object_mut() else {
        return manifest.to_vec();
    };
    if let Ok(arch_value) = serde_json::from_slice::<Value>(arch) {
        obj.insert("architecture".to_string(), arch_value);
    }
    let files = obj
        .entry("files")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !files.is_object() {
        *files = Value::Object(serde_json::Map::new());
    }
    for (name, bytes) in [("architecture.json", arch), weights] {
        if let Some(map) = files.as_object_mut() {
            map.insert(
                name.to_string(),
                serde_json::json!({"bytes": bytes.len(), "sha256": sha256_hex(bytes)}),
            );
        }
    }
    serde_json::to_vec(&doc).unwrap_or_else(|_| manifest.to_vec())
}

/// Loads a candidate bundle and, if accepted, runs the model on a small studied
/// collection: either outcome is fine, a panic is not.
fn exercise(what: &str, arch: &[u8], manifest: &[u8], weights: &[u8]) -> Result<bool, String> {
    let loaded = guard(what, || ModelBundle::from_parts(arch, manifest, weights))?;
    let Ok(bundle) = loaded else { return Ok(false) };
    let ran = guard(what, || -> Result<(), String> {
        let model = SrsModel::new(&bundle).map_err(e("model"))?;
        let features = vec![0.0; bundle.spec().card_features];
        model.review(&features, [None; 5]).map_err(e("review"))?;
        Ok(())
    })?;
    Ok(ran.is_ok())
}

/// Mutations of each bundle file, raw (must fail the checksum gate) and re-vouched by
/// the manifest (must be rejected by the parsers or load into a working model).
pub fn bundle_mutations() -> SuiteResult {
    let syn = synthetic_bundle(77, 1);
    let mut rng = DeterministicRng::from_seed(0xb0d1);
    let (mut accepted, mut rejected) = (0u64, 0u64);
    let mut cases = 0u64;
    for precision in [WeightPrecision::F32, WeightPrecision::Int8] {
        let weights = match precision {
            WeightPrecision::F32 => &syn.weights_f32,
            WeightPrecision::Int8 => &syn.weights_int8,
        };
        let name = precision.file_name();
        if !exercise(
            "clean bundle",
            &syn.architecture_json,
            &syn.manifest_json,
            weights,
        )? {
            return Err(format!("clean synthetic {precision:?} bundle was rejected"));
        }
        for target in 0..3 {
            for m in 0..BUNDLE_MUTATIONS_PER_FILE {
                let what = format!("{precision:?} file {target} mutation {m}");
                let mut arch = syn.architecture_json.clone();
                let mut manifest = syn.manifest_json.clone();
                let mut w = weights.clone();
                let structural = pick(&mut rng, 2) == 0;
                let mutate = |rng: &mut DeterministicRng, bytes: &[u8]| -> Vec<u8> {
                    match serde_json::from_slice::<Value>(bytes) {
                        Ok(v) if structural => {
                            serde_json::to_vec(&mutate_json(rng, &v)).unwrap_or_default()
                        }
                        _ => mutate_bytes(rng, bytes),
                    }
                };
                match target {
                    0 => arch = mutate(&mut rng, &arch),
                    1 => manifest = mutate(&mut rng, &manifest),
                    _ => w = mutate_bytes(&mut rng, &w),
                }
                let raw_ok = exercise(&what, &arch, &manifest, &w)?;
                if raw_ok && target != 1 && (arch != syn.architecture_json || &w != weights) {
                    return Err(format!(
                        "{what}: a file changed under the manifest but its checksum was accepted"
                    ));
                }
                let vouched = vouch(&manifest, &arch, (name, &w));
                if exercise(&what, &arch, &vouched, &w)? {
                    accepted += 1;
                } else {
                    rejected += 1;
                }
                cases += 2;
            }
        }
    }
    pass(
        cases,
        format!("re-vouched: {accepted} still load, {rejected} rejected by parsers"),
    )
}

/// `--check-rwkv PATH`: a bundle directory, or a single weight file wrapped in a
/// synthetic architecture and a manifest that vouches for it.
pub fn check_path(path: &Path) -> Result<String, String> {
    if path.is_dir() {
        let mut out = Vec::new();
        for precision in [WeightPrecision::F32, WeightPrecision::Int8] {
            let res = guard("load bundle", || ModelBundle::load_dir(path, precision))?;
            out.push(match res {
                Ok(b) => format!(
                    "{precision:?} loaded ({} parameters)",
                    b.summary().parameters
                ),
                Err(err) => format!("{precision:?} rejected ({:?})", err.kind),
            });
        }
        return Ok(out.join(", "));
    }
    let weights = std::fs::read(path).map_err(e("read weights"))?;
    let syn = synthetic_bundle(1, 1);
    let mut outcomes = Vec::new();
    for precision in [WeightPrecision::F32, WeightPrecision::Int8] {
        let manifest = vouch(
            &syn.manifest_json,
            &syn.architecture_json,
            (precision.file_name(), &weights),
        );
        let res = guard("load weights", || {
            ModelBundle::from_parts(&syn.architecture_json, &manifest, &weights)
        })?;
        outcomes.push(match res {
            Ok(_) => format!("as {precision:?}: loaded"),
            Err(err) => format!("as {precision:?}: rejected ({:?})", err.kind),
        });
    }
    Ok(outcomes.join(", "))
}

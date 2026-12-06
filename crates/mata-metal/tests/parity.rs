#![cfg(target_vendor = "apple")]
//! Metal vs CPU parity for the query forward pass, on synthetic SM113-shaped bundles and (when a reference checkout is available) on the real SM113 model.

use std::path::PathBuf;

use mata_core::{Collection, DeterministicClock, DeterministicRng, NewNote, TemplateSpec};
use mata_metal::{METAL_CPU_TOLERANCE, MetalBackend, max_abs_diff};
use mata_scheduler::synthetic::synthetic_bundle;
use mata_scheduler::{
    ComputeBackend, CpuBackend, ModelBundle, QueryRow, Rating, RwkvEngine, SchedTiming,
    SchedulerConfig, query_card, review_card,
};

const T0: i64 = 1_700_000_000_000;
const DAY: i64 = 86_400_000;

fn from_files(b: &mata_scheduler::synthetic::SyntheticBundle) -> ModelBundle {
    ModelBundle::from_parts(&b.architecture_json, &b.manifest_json, &b.weights_f32)
        .unwrap_or_else(|e| panic!("{e}"))
}

/// Query rows for `cards` cards across several moments, with real recurrent history.
fn rows(bundle: &ModelBundle, cards: usize, moments: usize) -> Vec<QueryRow> {
    let clock = DeterministicClock::new(T0);
    let mut col = Collection::open_in_memory(&clock).unwrap_or_else(|e| panic!("{e}"));
    let deck = col
        .create_deck("Deck", &clock)
        .unwrap_or_else(|e| panic!("{e}"));
    let nt = col
        .create_notetype(
            "Basic",
            &["Front".into(), "Back".into()],
            &[TemplateSpec {
                name: "Card 1".into(),
                qfmt: "{{Front}}".into(),
                afmt: "{{Back}}".into(),
            }],
            &clock,
        )
        .unwrap_or_else(|e| panic!("{e}"));
    let mut rng = DeterministicRng::from_seed(1);
    let mut ids = Vec::new();
    for i in 0..cards {
        let fields = [format!("w{i}"), format!("m{i}")];
        let (_, added) = col
            .add_note(
                &NewNote {
                    deck_id: deck.id,
                    notetype_id: nt.id,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: true,
                },
                &clock,
                &mut rng,
            )
            .unwrap_or_else(|e| panic!("{e}"));
        ids.push(added[0].id);
    }
    let mut engine = RwkvEngine::new(bundle).unwrap_or_else(|e| panic!("{e}"));
    let config = SchedulerConfig::default();
    // Leave a quarter of the cards new so cold-start (no state) rows are covered too.
    for round in 0..3 {
        for (i, &card) in ids.iter().enumerate().take(cards * 3 / 4) {
            let now = T0 + DAY + round as i64 * 2 * DAY + i as i64 * 1000;
            review_card(
                &mut col,
                &mut engine,
                card,
                Rating::ALL[(i + round) % 4],
                now,
                2500,
                &config,
            )
            .unwrap_or_else(|e| panic!("{e}"));
        }
    }
    let mut out = Vec::new();
    for m in 0..moments {
        let now = T0 + 8 * DAY + m as i64 * (DAY / 3);
        let timing = SchedTiming::for_collection(&col, now, 4, 0).unwrap_or_else(|e| panic!("{e}"));
        for &card in &ids {
            let (_, q) = query_card(&col, card).unwrap_or_else(|e| panic!("{e}"));
            out.push(
                engine
                    .query(&col, &q, now, &timing)
                    .unwrap_or_else(|e| panic!("{e}")),
            );
        }
    }
    out
}

fn parity(bundle: &ModelBundle, rows: &[QueryRow]) -> f32 {
    let cpu = CpuBackend::new(bundle).unwrap_or_else(|e| panic!("{e}"));
    let metal = MetalBackend::new(bundle).unwrap_or_else(|e| panic!("Metal unavailable: {e}"));
    let a = cpu.score(rows).unwrap_or_else(|e| panic!("{e}"));
    let b = metal.score(rows).unwrap_or_else(|e| panic!("{e}"));
    let diff = max_abs_diff(&a, &b);
    assert!(diff <= METAL_CPU_TOLERANCE, "Metal vs CPU {diff}");
    // Repeated dispatches are bit-identical.
    let again = metal.score(rows).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(b, again);
    diff
}

#[test]
fn synthetic_parity() {
    for seed in 41..45 {
        let bundle = from_files(&synthetic_bundle(seed));
        let rows = rows(&bundle, 24, 5);
        let diff = parity(&bundle, &rows);
        eprintln!(
            "synthetic seed {seed}: max |Metal - CPU| {diff:.3e} over {} rows",
            rows.len()
        );
    }
}

#[test]
fn empty_batch_and_shape_errors() {
    let bundle = from_files(&synthetic_bundle(3));
    let metal = MetalBackend::new(&bundle).unwrap_or_else(|e| panic!("{e}"));
    assert!(
        metal
            .score(&[])
            .unwrap_or_else(|e| panic!("{e}"))
            .is_empty()
    );
    let mut bad = rows(&bundle, 2, 1);
    bad[0].features.pop();
    assert!(metal.score(&bad).is_err());
}

#[test]
fn real_models_parity_when_reference_available() {
    // An explicit MATA_RWKV_REFERENCE_DIR (always set by `scripts/check --full` and nightly)
    // makes the reference mandatory; only an unset variable with no default checkout skips.
    let dir = match std::env::var_os("MATA_RWKV_REFERENCE_DIR").map(PathBuf::from) {
        Some(root) => {
            let dir = root.join("qt/aqt/rwkv_inference");
            assert!(
                dir.is_dir(),
                "MATA_RWKV_REFERENCE_DIR={} is not an anki-rwkv checkout",
                root.display()
            );
            dir
        }
        None => {
            let Some(dir) = std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join("projects/oss/anki-rwkv/qt/aqt/rwkv_inference"))
                .filter(|d| d.is_dir())
            else {
                eprintln!("SKIP: set MATA_RWKV_REFERENCE_DIR to an anki-rwkv checkout");
                return;
            };
            dir
        }
    };
    let bundle = ModelBundle::load_dir(&dir.join("sm113")).unwrap_or_else(|e| panic!("{e}"));
    let rows = rows(&bundle, 16, 4);
    let diff = parity(&bundle, &rows);
    eprintln!(
        "sm113: max |Metal - CPU| {diff:.3e} over {} rows",
        rows.len()
    );
}

/// States stay resident on the GPU between batches and only new ones are written, so
/// every batch of a session — after answers replaced some states, with cards dropped and
/// back, and from a second engine with equal states in other allocations — must still
/// match the CPU, which has no residency.
#[test]
fn resident_states_follow_changing_batches() {
    let bundle = from_files(&synthetic_bundle(77));
    let cpu = CpuBackend::new(&bundle).unwrap_or_else(|e| panic!("{e}"));
    let metal = MetalBackend::new(&bundle).unwrap_or_else(|e| panic!("Metal unavailable: {e}"));
    let clock = DeterministicClock::new(T0);
    let mut col = Collection::open_in_memory(&clock).unwrap_or_else(|e| panic!("{e}"));
    let deck = col
        .create_deck("Deck", &clock)
        .unwrap_or_else(|e| panic!("{e}"));
    let nt = col
        .create_notetype(
            "Basic",
            &["Front".into(), "Back".into()],
            &[TemplateSpec {
                name: "Card 1".into(),
                qfmt: "{{Front}}".into(),
                afmt: "{{Back}}".into(),
            }],
            &clock,
        )
        .unwrap_or_else(|e| panic!("{e}"));
    let mut rng = DeterministicRng::from_seed(5);
    let mut ids = Vec::new();
    for i in 0..12 {
        let fields = [format!("w{i}"), format!("m{i}")];
        let (_, added) = col
            .add_note(
                &NewNote {
                    deck_id: deck.id,
                    notetype_id: nt.id,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: true,
                },
                &clock,
                &mut rng,
            )
            .unwrap_or_else(|e| panic!("{e}"));
        ids.push(added[0].id);
    }
    let config = SchedulerConfig::default();
    let mut engine = RwkvEngine::new(&bundle).unwrap_or_else(|e| panic!("{e}"));
    let check = |engine: &mut RwkvEngine, col: &Collection, cards: &[i64], now: i64| {
        let timing = SchedTiming::for_collection(col, now, 4, 0).unwrap_or_else(|e| panic!("{e}"));
        engine.sync(col, &timing).unwrap_or_else(|e| panic!("{e}"));
        let rows: Vec<QueryRow> = cards
            .iter()
            .map(|&card| {
                let (_, q) = query_card(col, card).unwrap_or_else(|e| panic!("{e}"));
                engine
                    .query(col, &q, now, &timing)
                    .unwrap_or_else(|e| panic!("{e}"))
            })
            .collect();
        let a = cpu.score(&rows).unwrap_or_else(|e| panic!("{e}"));
        let b = metal.score(&rows).unwrap_or_else(|e| panic!("{e}"));
        let diff = max_abs_diff(&a, &b);
        assert!(diff <= METAL_CPU_TOLERANCE, "Metal vs CPU {diff} at {now}");
    };
    let mut now = T0 + DAY;
    for round in 0..6 {
        // Answer a few cards: their card/note states and the shared deck, preset and user
        // states are replaced by new allocations.
        for (i, &card) in ids.iter().enumerate().filter(|(i, _)| (i + round) % 3 == 0) {
            review_card(
                &mut col,
                &mut engine,
                card,
                Rating::ALL[(i + round) % 4],
                now,
                2500,
                &config,
            )
            .unwrap_or_else(|e| panic!("{e}"));
            now += 60_000;
        }
        now += DAY;
        check(&mut engine, &col, &ids, now);
        // A smaller batch frees slots; the next full batch reuses them.
        check(&mut engine, &col, &ids[round % 4..round % 4 + 5], now);
    }
    // Equal states in other allocations (a second engine) are placed afresh.
    let mut other = RwkvEngine::new(&bundle).unwrap_or_else(|e| panic!("{e}"));
    check(&mut other, &col, &ids, now);
    check(&mut engine, &col, &ids, now);
}

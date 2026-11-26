use mata_core::{Collection, DeterministicClock, MataError, NewNote, TemplateSpec};
use mata_scheduler::{
    ComputeBackend, CpuBackend, FSRS5_DEFAULT_WEIGHTS, FsrsScheduler, Head, Rating,
    RwkvCurveScheduler, RwkvInstantScheduler, Scheduler, StateBatch, WeightPackage, model,
};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../e2e/fixtures/rwkv");
const DAY_MS: i64 = 86_400_000;
const T0: i64 = 1_700_000_000_000;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{FIXTURES}/synthetic_{name}.bin")).unwrap_or_default()
}

fn package(name: &str) -> WeightPackage {
    match WeightPackage::from_bytes(&fixture(name)) {
        Ok(p) => p,
        Err(e) => panic!("fixture {name}: {e}"),
    }
}

#[test]
fn weight_packages_round_trip_and_reject_corruption() {
    for name in ["f32", "int8", "t24"] {
        let bytes = fixture(name);
        let pkg = package(name);
        assert_eq!(pkg.to_structured_bytes(), bytes, "{name} round trip");

        let mut bad_crc = bytes.clone();
        let last = bad_crc.len() - 1;
        bad_crc[last] ^= 0xFF;
        assert!(matches!(
            WeightPackage::from_bytes(&bad_crc),
            Err(MataError::InvalidInput(_))
        ));
        assert!(matches!(
            WeightPackage::from_bytes(&bytes[..bytes.len() / 2]),
            Err(MataError::InvalidInput(_))
        ));
    }
    assert!(matches!(
        WeightPackage::from_bytes(b"BADMAGIC0000000000000000000000000000"),
        Err(MataError::InvalidInput(_))
    ));
}

#[test]
fn retrievability_is_monotone_and_batch_independent() {
    let cpu = CpuBackend::new(package("f32"));
    let days = [0.0, 1e-5, 1.0, 7.0, 30.0, 1_000_000.0];
    let all = cpu
        .score_batch(&[1, 2, 3, 4, 5, 6], &days)
        .unwrap_or_default();
    assert_eq!(all.len(), days.len());
    assert!((all[0].retrievability - 1.0).abs() < 1e-6);
    for pair in all.windows(2) {
        assert!(pair[0].retrievability >= pair[1].retrievability);
    }
    let single = cpu.score_batch(&[9], &[7.0]).unwrap_or_default();
    assert_eq!(single[0].retrievability, all[3].retrievability);
    assert!(matches!(
        cpu.score_batch(&[1], &[-1.0]),
        Err(MataError::InvalidInput(_))
    ));
}

#[test]
fn state_blob_round_trips_and_rejects_wrong_shape() {
    let pkg = package("t24");
    let state = model::RecurrentState {
        values: (0..model::state_len(&pkg))
            .map(|i| (i as f32 / 100.0).sin())
            .collect(),
    };
    let blob = model::encode_state(&pkg, &state);
    assert_eq!(model::decode_state(&pkg, &blob).ok(), Some(state));
    assert!(model::decode_state(&pkg, &blob[..blob.len() - 4]).is_err());
    let mut out_of_range = blob;
    let tail = out_of_range.len() - 4;
    out_of_range[tail..].copy_from_slice(&2.0_f32.to_le_bytes());
    assert!(model::decode_state(&pkg, &out_of_range).is_err());
}

#[test]
fn fsrs5_matches_reference_sequence() {
    let fsrs = FsrsScheduler::default_with_retention(0.9);
    assert_eq!(fsrs.weights(), &FSRS5_DEFAULT_WEIGHTS);
    let steps = [
        (Rating::Good, 0.0, 3.173, 5.282434422319005, 3.0),
        (
            Rating::Good,
            3.0,
            10.73892584613159,
            5.272967931287446,
            11.0,
        ),
        (
            Rating::Again,
            10.0,
            2.146380692406721,
            6.790567694566929,
            2.0,
        ),
        (Rating::Good, 1.0, 4.19197137208953, 6.774163790483029, 4.0),
        (
            Rating::Good,
            0.0,
            5.901336630631476,
            6.7578353443579156,
            6.0,
        ),
    ];
    let mut state = None;
    for (rating, elapsed, s, d, ivl) in steps {
        let step = match fsrs.step(state, rating, elapsed) {
            Ok(step) => step,
            Err(e) => panic!("fsrs step failed: {e}"),
        };
        assert!((step.memory_state.stability - s).abs() < 1e-5);
        assert!((step.memory_state.difficulty - d).abs() < 1e-5);
        assert_eq!(step.interval_days, ivl);
        state = Some(step.memory_state);
    }
    assert!(FsrsScheduler::with_weights(&[0.5; 18], 0.9).is_err());
}

fn collection_with_cards(count: usize) -> (Collection, Vec<i64>) {
    let clock = DeterministicClock::new(T0);
    let mut col = match Collection::open_in_memory(&clock) {
        Ok(c) => c,
        Err(e) => panic!("open: {e}"),
    };
    let template = TemplateSpec {
        name: "Card 1".to_string(),
        qfmt: "{{Front}}".to_string(),
        afmt: "{{Back}}".to_string(),
    };
    let notetype = match col.create_notetype(
        "Basic",
        &["Front".to_string(), "Back".to_string()],
        &[template],
        &clock,
    ) {
        Ok(nt) => nt,
        Err(e) => panic!("notetype: {e}"),
    };
    let mut rng = mata_core::DeterministicRng::from_seed(7);
    let mut cards = Vec::new();
    for i in 0..count {
        let fields = [format!("front {i}"), "back".to_string()];
        let note = NewNote {
            deck_id: 1,
            notetype_id: notetype.id,
            fields: &fields,
            tags: &[],
            allow_duplicate: true,
        };
        match col.add_note(&note, &clock, &mut rng) {
            Ok((_, added)) => cards.push(added[0].id),
            Err(e) => panic!("add note: {e}"),
        }
    }
    (col, cards)
}

#[test]
fn curve_intervals_are_ordered_and_persisted() {
    let cpu = CpuBackend::new(package("f32"));
    let (mut col, cards) = collection_with_cards(1);
    let curve = RwkvCurveScheduler::new(&cpu, 0.9, None);
    let mut now = T0;
    for rating in [Rating::Good, Rating::Easy, Rating::Again, Rating::Hard] {
        now += 3 * DAY_MS;
        let outcome = match curve.schedule_review(&mut col, cards[0], rating, now) {
            Ok(o) => o,
            Err(e) => panic!("schedule: {e}"),
        };
        assert!(outcome.ivl >= 1);
    }
    let record = col
        .sidecar()
        .get_rwkv_state(mata_scheduler::RWKV_SCOPE_CARD, cards[0]);
    assert!(matches!(record, Ok(Some(_))));

    // A cached state and a full revlog replay must agree exactly.
    let ranked_cached = RwkvInstantScheduler::new(&col, &cpu)
        .rank_due_cards(&cards, now + DAY_MS)
        .unwrap_or_default();
    assert!(matches!(
        col.sidecar()
            .delete_rwkv_state(mata_scheduler::RWKV_SCOPE_CARD, cards[0]),
        Ok(true)
    ));
    let ranked_replayed = RwkvInstantScheduler::new(&col, &cpu)
        .rank_due_cards(&cards, now + DAY_MS)
        .unwrap_or_default();
    assert_eq!(ranked_cached, ranked_replayed);
    assert!(matches!(
        curve.schedule_review(&mut col, cards[0], Rating::Good, now - DAY_MS),
        Err(MataError::InvalidInput(_))
    ));
}

#[test]
fn instant_ranking_sorts_by_retrievability_then_card_id() {
    let cpu = CpuBackend::new(package("int8"));
    let (col, cards) = collection_with_cards(5);
    let reversed: Vec<i64> = cards.iter().rev().copied().collect();
    let ranked = RwkvInstantScheduler::new(&col, &cpu)
        .rank_due_cards(&reversed, T0 + DAY_MS)
        .unwrap_or_default();
    let ids: Vec<i64> = ranked.iter().map(|s| s.card_id).collect();
    assert_eq!(ids, cards, "new cards tie on R and must sort by card id");
    assert!(matches!(
        RwkvInstantScheduler::new(&col, &cpu).rank_due_cards(&[424242], T0),
        Err(MataError::NotFound(_))
    ));
    let curve = cpu
        .predict(StateBatch::Zero, &[1.0], Head::Curve)
        .unwrap_or_default();
    assert_eq!(curve.len(), 1);
}

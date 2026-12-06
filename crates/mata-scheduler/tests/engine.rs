//! Bundle validation, cache/replay consistency and scheduling semantics on synthetic
//! bundles (random weights in the real export format).

use mata_core::{
    Collection, DeterministicClock, DeterministicRng, NewNote, ReviewCommit, ReviewKind,
    RevlogInterval, TemplateSpec,
};
use mata_scheduler::synthetic::synthetic_bundle;
use mata_scheduler::{
    BundleErrorKind, ComputeBackend, CpuBackend, MODULE_LAYERS, ModelBundle, Rating, RwkvEngine,
    SchedTiming, SchedulerConfig, SyncOutcome, SyncStart, canonical_history, card_history,
    query_card, rank_instant, review_card,
};

const T0: i64 = 1_700_000_000_000;
const DAY: i64 = 86_400_000;

fn bundle(seed: u64) -> ModelBundle {
    let b = synthetic_bundle(seed);
    ModelBundle::from_parts(&b.architecture_json, &b.manifest_json, &b.weights_f32)
        .unwrap_or_else(|e| panic!("{e}"))
}

fn collection(cards: usize) -> (Collection, Vec<i64>) {
    let clock = DeterministicClock::new(T0);
    let mut col = Collection::open_in_memory(&clock).unwrap_or_else(|e| panic!("{e}"));
    let deck = col
        .create_deck("Japanese", &clock)
        .unwrap_or_else(|e| panic!("{e}"));
    let nt = col
        .create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".into(),
                qfmt: "{{Front}}".into(),
                afmt: "{{Back}}".into(),
            }],
            &clock,
        )
        .unwrap_or_else(|e| panic!("{e}"));
    let mut rng = DeterministicRng::from_seed(7);
    let mut ids = Vec::new();
    for i in 0..cards {
        let fields = [format!("word {i}"), format!("meaning {i}")];
        let (_, added) = col
            .add_note(
                &NewNote {
                    deck_id: deck.id,
                    notetype_id: nt.id,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: true,
                },
                &DeterministicClock::new(T0 + i as i64),
                &mut rng,
            )
            .unwrap_or_else(|e| panic!("{e}"));
        ids.push(added[0].id);
    }
    (col, ids)
}

fn config() -> SchedulerConfig {
    SchedulerConfig::default()
}

/// Answers every card on a few days with varied buttons.
fn study(col: &mut Collection, engine: &mut RwkvEngine, cards: &[i64]) {
    for day in 0..4 {
        for (i, &card) in cards.iter().enumerate() {
            let rating = Rating::ALL[(i + day) % 4];
            let now = T0 + DAY + day as i64 * 3 * DAY + i as i64 * 60_000;
            review_card(
                col,
                engine,
                card,
                rating,
                now,
                3_000 + i as i64 * 10,
                &config(),
            )
            .unwrap_or_else(|e| panic!("{e}"));
        }
    }
}

#[test]
fn synthetic_bundle_loads() {
    let s = bundle(11).summary();
    assert_eq!(s.module_layers, MODULE_LAYERS);
    assert_eq!(s.model_hash.len(), 64);
}

#[test]
fn bundle_validation_errors_are_typed() {
    let b = synthetic_bundle(3);
    let load = |arch: &[u8], manifest: &[u8], weights: &[u8]| {
        ModelBundle::from_parts(arch, manifest, weights)
            .err()
            .map(|e| e.kind)
    };
    let mut tampered = b.weights_f32.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 1;
    assert_eq!(
        load(&b.architecture_json, &b.manifest_json, &tampered),
        Some(BundleErrorKind::ChecksumMismatch)
    );
    let reformat = String::from_utf8_lossy(&b.architecture_json)
        .replace("anki-rwkv small-model export", "ANKIRWKV");
    assert_eq!(
        load(reformat.as_bytes(), &b.manifest_json, &b.weights_f32),
        Some(BundleErrorKind::UnsupportedFormat)
    );
    let version = String::from_utf8_lossy(&b.architecture_json)
        .replace("\"spec_version\": 1", "\"spec_version\": 2");
    assert_eq!(
        load(version.as_bytes(), &b.manifest_json, &b.weights_f32),
        Some(BundleErrorKind::UnsupportedSpecVersion)
    );
    assert_eq!(
        load(b"{", &b.manifest_json, &b.weights_f32),
        Some(BundleErrorKind::Malformed)
    );
    assert_eq!(
        load(&b.architecture_json, &b.manifest_json, b"T24!"),
        Some(BundleErrorKind::WeightLayout)
    );
    // Only SM113's layout is accepted: a Tiny-style single card layer is an architecture
    // Mata does not run.
    let mut tiny: serde_json::Value =
        serde_json::from_slice(&b.architecture_json).unwrap_or_else(|e| panic!("{e}"));
    tiny["streams"][0]["n_layers"] = 1.into();
    tiny["streams"][0]["channel_mixer_stripped_layers"] = serde_json::json!([]);
    tiny["layer_steps"] = serde_json::json!([
        [0, 0],
        [1, 0],
        [2, 0],
        [3, 0],
        [4, 0],
        [1, 1],
        [3, 1],
        [4, 1],
        [1, 2],
        [3, 2],
        [4, 2],
        [1, 3]
    ]);
    let tiny = serde_json::to_vec(&tiny).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        load(&tiny, &b.manifest_json, &b.weights_f32),
        Some(BundleErrorKind::UnsupportedArchitecture)
    );
    let other = synthetic_bundle(4);
    assert_eq!(
        load(&b.architecture_json, &b.manifest_json, &other.weights_f32),
        Some(BundleErrorKind::ChecksumMismatch)
    );
}

#[test]
fn cached_state_equals_full_replay_and_survives_reopen() {
    let b = bundle(21);
    let (mut col, cards) = collection(6);
    let mut engine = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
    study(&mut col, &mut engine, &cards);
    let now = T0 + 20 * DAY;
    let timing = SchedTiming::for_collection(&col, now, 4, 0).unwrap_or_else(|e| panic!("{e}"));

    // A fresh engine resumes from the sidecar cache without replaying anything...
    let mut cached = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        cached.sync(&col, &timing).unwrap_or_else(|e| panic!("{e}")),
        SyncOutcome::UpToDate
    );
    // ...and predicts bit-identically to a from-scratch replay of the history.
    let mut replayed = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
    let rows = canonical_history(&col).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(rows.len(), 4 * cards.len());
    replayed
        .replay(&rows, &timing)
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(cached.cursor(), replayed.cursor());
    for &card in &cards {
        let (_, q) = query_card(&col, card).unwrap_or_else(|e| panic!("{e}"));
        let a = cached
            .query(&col, &q, now, &timing)
            .unwrap_or_else(|e| panic!("{e}"));
        let r = replayed
            .query(&col, &q, now, &timing)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(a, r, "card {card}");
    }
}

#[test]
fn undo_and_model_change_trigger_rebuild() {
    let b = bundle(5);
    let (mut col, cards) = collection(3);
    let mut engine = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
    study(&mut col, &mut engine, &cards);
    let timing =
        SchedTiming::for_collection(&col, T0 + 30 * DAY, 4, 0).unwrap_or_else(|e| panic!("{e}"));
    col.undo_last_review().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        engine.sync(&col, &timing).unwrap_or_else(|e| panic!("{e}")),
        SyncOutcome::Rebuilt(11)
    );
    assert_eq!(
        engine.sync(&col, &timing).unwrap_or_else(|e| panic!("{e}")),
        SyncOutcome::UpToDate
    );

    let other = bundle(6);
    let mut switched = RwkvEngine::new(&other).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        switched
            .sync(&col, &timing)
            .unwrap_or_else(|e| panic!("{e}")),
        SyncOutcome::Rebuilt(11)
    );
}

#[test]
fn instant_ranks_lowest_recall_first_and_answers_write_shadow_intervals() {
    let b = bundle(9);
    let backend = CpuBackend::new(&b).unwrap_or_else(|e| panic!("{e}"));
    let (mut col, cards) = collection(8);
    let mut engine = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
    study(&mut col, &mut engine, &cards[..5]);
    let ranked = rank_instant(
        &col,
        &mut engine,
        &backend,
        &cards,
        T0 + 25 * DAY,
        &config(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(ranked.len(), cards.len());
    assert!(
        ranked
            .windows(2)
            .all(|w| w[0].retrievability <= w[1].retrievability)
    );
    assert!(
        ranked
            .iter()
            .all(|s| (1e-5..=1.0 - 1e-5).contains(&s.retrievability))
    );
    assert_eq!(backend.name(), "cpu");

    let outcome = review_card(
        &mut col,
        &mut engine,
        cards[6],
        Rating::Good,
        T0 + 26 * DAY,
        4_000,
        &config(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert!(outcome.ivl >= 1);
    let card = col
        .get_card(cards[6])
        .unwrap_or_else(|e| panic!("{e}"))
        .unwrap_or_else(|| panic!("card"));
    assert_eq!((card.ivl, card.due), (outcome.ivl, outcome.due));
}

#[test]
fn corrupt_cache_records_heal_by_rebuilding() {
    use mata_scheduler::{RWKV_SCOPE_CARD, RWKV_SCOPE_GLOBAL};
    let b = bundle(31);
    let backend = CpuBackend::new(&b).unwrap_or_else(|e| panic!("{e}"));
    let (mut col, cards) = collection(3);
    let mut engine = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
    study(&mut col, &mut engine, &cards);
    let now = T0 + 20 * DAY;
    let expected = rank_instant(&col, &mut engine, &backend, &cards, now, &config())
        .unwrap_or_else(|e| panic!("{e}"));

    for (kind, id) in [(RWKV_SCOPE_CARD, cards[1]), (RWKV_SCOPE_GLOBAL, 0)] {
        let mut record = col
            .sidecar()
            .get_rwkv_state(kind, id)
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap_or_else(|| panic!("record {kind}/{id} missing"));
        record.state_blob = b"garbage".to_vec();
        col.sidecar()
            .put_rwkv_state(&record)
            .unwrap_or_else(|e| panic!("{e}"));
        let mut fresh = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
        let ranked = rank_instant(&col, &mut fresh, &backend, &cards, now, &config())
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(ranked, expected, "after corrupting {kind}/{id}");
    }
}

#[test]
fn card_history_matches_the_full_history_per_card() {
    let b = bundle(31);
    let (mut col, cards) = collection(5);
    let mut engine = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
    study(&mut col, &mut engine, &cards);
    col.undo_last_review().unwrap_or_else(|e| panic!("{e}"));
    // A manual "forget" reset row: earlier answers of that card leave its history.
    col.anki_connection()
        .execute(
            "INSERT INTO revlog (id, cid, usn, ease, ivl, lastIvl, factor, time, type)
             VALUES (?1, ?2, -1, 0, 0, 0, 0, 0, 4)",
            (T0 + 9 * DAY, cards[1]),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    let full = canonical_history(&col).unwrap_or_else(|e| panic!("{e}"));
    for &card in &cards {
        let per_card = card_history(&col, card).unwrap_or_else(|e| panic!("{e}"));
        let expected: Vec<_> = full.iter().filter(|r| r.card_id == card).cloned().collect();
        assert_eq!(per_card, expected, "card {card}");
    }
}

#[test]
fn sliced_rebuild_equals_one_shot_sync() {
    let b = bundle(41);
    let (mut col, cards) = collection(5);
    let mut engine = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
    study(&mut col, &mut engine, &cards);
    let now = T0 + 20 * DAY;
    let timing = SchedTiming::for_collection(&col, now, 4, 0).unwrap_or_else(|e| panic!("{e}"));

    let rows = canonical_history(&col).unwrap_or_else(|e| panic!("{e}"));

    // A different model has no usable cache, so this engine must replay everything.
    let other = bundle(42);
    let mut sliced = RwkvEngine::new(&other).unwrap_or_else(|e| panic!("{e}"));
    let mut reference = RwkvEngine::new(&other).unwrap_or_else(|e| panic!("{e}"));
    reference
        .replay(&rows, &timing)
        .unwrap_or_else(|e| panic!("{e}"));
    let SyncStart::Rebuild(mut rebuild) = sliced
        .start_sync(&col, &timing)
        .unwrap_or_else(|e| panic!("{e}"))
    else {
        panic!("expected a rebuild for an uncached model");
    };
    assert_eq!(rebuild.progress(), (0, rows.len()));
    let mut slices = 0;
    while !sliced
        .continue_rebuild(&mut rebuild, 3)
        .unwrap_or_else(|e| panic!("{e}"))
    {
        slices += 1;
    }
    assert!(slices > 1, "the rebuild should take several slices");
    assert_eq!(
        sliced
            .finish_rebuild(&col, rebuild)
            .unwrap_or_else(|e| panic!("{e}")),
        SyncOutcome::Rebuilt(rows.len())
    );
    assert_eq!(sliced.cursor(), reference.cursor());
    for &card in &cards {
        let (_, q) = query_card(&col, card).unwrap_or_else(|e| panic!("{e}"));
        let a = sliced
            .query(&col, &q, now, &timing)
            .unwrap_or_else(|e| panic!("{e}"));
        let r = reference
            .query(&col, &q, now, &timing)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(a, r, "card {card}");
    }
}

#[test]
fn sync_fast_path_still_sees_new_reviews() {
    let b = bundle(51);
    let (mut col, cards) = collection(3);
    let mut engine = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
    study(&mut col, &mut engine, &cards);
    let now = T0 + 30 * DAY;
    let timing = SchedTiming::for_collection(&col, now, 4, 0).unwrap_or_else(|e| panic!("{e}"));
    engine.sync(&col, &timing).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        engine.sync(&col, &timing).unwrap_or_else(|e| panic!("{e}")),
        SyncOutcome::UpToDate
    );
    review_card(
        &mut col,
        &mut engine,
        cards[0],
        Rating::Good,
        now,
        2_000,
        &config(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let later =
        SchedTiming::for_collection(&col, now + 60_000, 4, 0).unwrap_or_else(|e| panic!("{e}"));
    let outcome = engine.sync(&col, &later).unwrap_or_else(|e| panic!("{e}"));
    assert!(
        matches!(outcome, SyncOutcome::Appended(1) | SyncOutcome::UpToDate),
        "unexpected {outcome:?}"
    );
    let rows = canonical_history(&col).unwrap_or_else(|e| panic!("{e}"));
    let mut replayed = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
    replayed
        .replay(&rows, &later)
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(engine.cursor(), replayed.cursor());
}

/// The engine's state must equal a from-scratch replay of the current history.
fn assert_matches_replay(
    col: &Collection,
    engine: &RwkvEngine,
    b: &ModelBundle,
    timing: &SchedTiming,
) {
    let rows = canonical_history(col).unwrap_or_else(|e| panic!("{e}"));
    let mut replayed = RwkvEngine::new(b).unwrap_or_else(|e| panic!("{e}"));
    replayed
        .replay(&rows, timing)
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(engine.cursor(), replayed.cursor());
}

/// Commits one answer through the engine; returns whether it followed without a re-read.
fn commit_answer(
    col: &mut Collection,
    engine: &mut RwkvEngine,
    timing: &SchedTiming,
    card_id: i64,
    kind: ReviewKind,
    at: i64,
) -> bool {
    let card = col
        .get_card(card_id)
        .unwrap_or_else(|e| panic!("{e}"))
        .unwrap_or_else(|| panic!("card {card_id}"));
    let review = ReviewCommit {
        card_id,
        now_epoch_ms: at,
        ease: 3,
        kind,
        time_ms: 4_000,
        revlog_ivl: RevlogInterval::Days(3),
        revlog_last_ivl: RevlogInterval::Days(1),
        next_card_type: 2,
        next_queue: 2,
        next_due: card.due + 3,
        next_ivl: 3,
        next_factor: card.factor,
        next_reps: card.reps + 1,
        next_lapses: card.lapses,
        next_left: 0,
    };
    engine
        .commit_review(col, review, timing)
        .unwrap_or_else(|e| panic!("{e}"))
        .followed
}

#[test]
fn following_own_answers_equals_full_replay() {
    let b = bundle(61);
    let (mut col, cards) = collection(4);
    let mut engine = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
    study(&mut col, &mut engine, &cards);
    let now = T0 + 30 * DAY;
    let timing = SchedTiming::for_collection(&col, now, 4, 0).unwrap_or_else(|e| panic!("{e}"));
    let sync = |col: &Collection, engine: &mut RwkvEngine| {
        engine.sync(col, &timing).unwrap_or_else(|e| panic!("{e}"))
    };
    sync(&col, &mut engine);

    for (i, &card) in cards.iter().enumerate() {
        let at = now + i as i64 * 60_000;
        assert!(
            commit_answer(&mut col, &mut engine, &timing, card, ReviewKind::Review, at),
            "an ordinary answer appends"
        );
        assert_eq!(
            sync(&col, &mut engine),
            SyncOutcome::UpToDate,
            "synced to the new token"
        );
        assert_matches_replay(&col, &engine, &b, &timing);
    }

    // A learn-type answer after reviews is a learning start: the full history drops the
    // card's earlier answers, which appending cannot express, so the next sync rebuilds.
    assert!(!commit_answer(
        &mut col,
        &mut engine,
        &timing,
        cards[0],
        ReviewKind::Learning,
        now + DAY / 2
    ));
    assert!(matches!(sync(&col, &mut engine), SyncOutcome::Rebuilt(_)));
    assert_matches_replay(&col, &engine, &b, &timing);

    // A forgotten card (back to new) has no canonical answers, so its relearning answer
    // is its whole history: a plain append.
    col.anki_connection()
        .execute(
            "UPDATE cards SET type = 0, queue = 0 WHERE id = ?1",
            [cards[3]],
        )
        .unwrap_or_else(|e| panic!("{e}"));
    sync(&col, &mut engine);
    assert!(commit_answer(
        &mut col,
        &mut engine,
        &timing,
        cards[3],
        ReviewKind::Learning,
        now + DAY / 2 + 30_000
    ));
    assert_matches_replay(&col, &engine, &b, &timing);

    // Another write since the engine last synced leaves the history alone: the engine
    // catches up and still follows the answer, so its undo snapshot survives.
    col.anki_connection()
        .execute("UPDATE cards SET did = did WHERE id = ?1", [cards[2]])
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(commit_answer(
        &mut col,
        &mut engine,
        &timing,
        cards[1],
        ReviewKind::Review,
        now + DAY / 2 + 60_000
    ));
    assert_eq!(sync(&col, &mut engine), SyncOutcome::UpToDate);
    assert_matches_replay(&col, &engine, &b, &timing);
}

#[test]
fn rank_instant_handles_clock_skew_behind_latest_review() {
    let b = bundle(73);
    let backend = CpuBackend::new(&b).unwrap_or_else(|e| panic!("{e}"));
    let (mut col, cards) = collection(3);
    let mut engine = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
    study(&mut col, &mut engine, &cards);
    // Simulate a review synced from a device whose clock is 5 days ahead.
    let future_ms = T0 + 10 * DAY;
    let _ = review_card(
        &mut col,
        &mut engine,
        cards[0],
        Rating::Good,
        future_ms,
        2_000,
        &config(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    // Ranking at a local clock 5 days earlier must succeed with finite scores.
    let local_now = T0 + 5 * DAY;
    let ranked = rank_instant(&col, &mut engine, &backend, &cards, local_now, &config())
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(ranked.len(), cards.len());
    assert!(ranked.iter().all(|s| s.retrievability.is_finite()));
}

#[test]
fn undo_last_review_rewinds_without_rebuild() {
    let b = bundle(79);
    let backend = CpuBackend::new(&b).unwrap_or_else(|e| panic!("{e}"));
    let (mut col, cards) = collection(4);
    let mut engine = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
    let now = T0 + 10 * DAY;
    let timing = SchedTiming::for_collection(&col, now, 4, 0).unwrap_or_else(|e| panic!("{e}"));
    engine.sync(&col, &timing).unwrap_or_else(|e| panic!("{e}"));

    // Commit three answers through the engine (including first-ever answers for cards).
    let mut before_scores = Vec::new();
    for (i, &card) in cards[..3].iter().enumerate() {
        let at = now + (i as i64 + 1) * 60_000;
        let scores = rank_instant(&col, &mut engine, &backend, &cards, at, &config())
            .unwrap_or_else(|e| panic!("{e}"));
        before_scores.push((at, scores));
        let _ = review_card(
            &mut col,
            &mut engine,
            card,
            Rating::Good,
            at,
            3_000,
            &config(),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    }

    // Benign non-history write (flag) between answer and undo still rewinds in place.
    col.anki_connection()
        .execute("UPDATE cards SET flags = 2 WHERE id = ?1", [cards[3]])
        .unwrap_or_else(|e| panic!("{e}"));

    // Unwind all three answers in LIFO order back to 0 reviews without rebuilding.
    for (at, expected) in before_scores.into_iter().rev() {
        let undo_timing =
            SchedTiming::for_collection(&col, at, 4, 0).unwrap_or_else(|e| panic!("{e}"));
        let undone = engine
            .undo_last_review(&mut col, &undo_timing)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(undone.rewound, "expected O(1) rewind on undo");
        assert!(matches!(
            engine
                .start_sync(&col, &undo_timing)
                .unwrap_or_else(|e| panic!("{e}")),
            SyncStart::Done(SyncOutcome::UpToDate)
        ));
        let got = rank_instant(&col, &mut engine, &backend, &cards, at, &config())
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(got, expected);
    }

    // A fresh engine (simulating restart) has no in-memory snapshot, so rewound is false.
    let at = now + 5 * 60_000;
    let _ = review_card(
        &mut col,
        &mut engine,
        cards[0],
        Rating::Good,
        at,
        2_000,
        &config(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let mut restarted = RwkvEngine::new(&b).unwrap_or_else(|e| panic!("{e}"));
    restarted
        .sync(&col, &timing)
        .unwrap_or_else(|e| panic!("{e}"));
    let undone = restarted
        .undo_last_review(&mut col, &timing)
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(!undone.rewound);
}

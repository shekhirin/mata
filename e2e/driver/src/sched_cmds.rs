#[cfg(not(feature = "scheduler-api"))]
pub fn dispatch(cmd: &str) -> std::process::ExitCode {
    crate::emit_err(
        "FeatureNotEnabled",
        format!(
            "subcommand `{cmd}` requires compiling mata-e2e-driver with `--features scheduler-api`"
        ),
    )
}

#[cfg(feature = "scheduler-api")]
mod enabled {
    //! Scheduler subcommands. Models are `anki-rwkv` export bundles: `bundle_dir` holds
    //! `architecture.json`, `manifest.json` and `weights.{f32,int8}.bin`; `precision` picks
    //! the weight file (`"F32"` default, `"Int8"`).

    use std::path::{Path, PathBuf};
    use std::process::ExitCode;

    use mata_core::{Collection, DeterministicClock, MataError};
    use mata_scheduler::synthetic::synthetic_bundle;
    use mata_scheduler::{
        ComputeBackend, CpuBackend, FeatureState, FsrsScheduler, ModelBundle, QueryRow, Rating,
        ReviewInput, RwkvEngine, SchedTiming, SchedulerConfig, SchedulingMode, SyncOutcome,
        WeightPrecision, query_card, rank_instant, review_card, review_card_fsrs,
    };
    use serde::Deserialize;

    use crate::{emit_err, emit_ok, read_stdin_json};

    pub(super) fn map_mata_err(err: MataError) -> ExitCode {
        let kind = match &err {
            MataError::InvalidInput(msg) if msg.starts_with("RWKV bundle ") => {
                // `RWKV bundle <Kind>: …` from `BundleError`.
                let kind = msg["RWKV bundle ".len()..].split(':').next().unwrap_or("");
                return emit_err(kind, err.to_string());
            }
            MataError::InvalidInput(_) => "InvalidInput",
            MataError::SchemaViolation(_) => "SchemaViolation",
            MataError::NotFound(_) => "NotFound",
            MataError::DuplicateNote { .. } => "DuplicateNote",
            MataError::BoundExceeded { .. } => "BoundExceeded",
            MataError::Template(_) => "Template",
            MataError::Storage(_) => "Storage",
            MataError::Serialization(_) => "Serialization",
            #[allow(unreachable_patterns)]
            _ => "MataError",
        };
        emit_err(kind, err.to_string())
    }

    fn parse_rating(r: u8) -> Result<Rating, ExitCode> {
        Rating::from_ease(i64::from(r))
            .ok_or_else(|| emit_err("InvalidInput", format!("invalid rating {r}, expected 1..=4")))
    }

    fn precision(raw: Option<&str>) -> Result<WeightPrecision, ExitCode> {
        match raw.unwrap_or("F32") {
            "F32" => Ok(WeightPrecision::F32),
            "Int8" => Ok(WeightPrecision::Int8),
            other => Err(emit_err(
                "InvalidInput",
                format!("unknown precision {other:?} (expected \"F32\" or \"Int8\")"),
            )),
        }
    }

    #[derive(Deserialize)]
    pub(super) struct BundleRef {
        bundle_dir: String,
        #[serde(default)]
        precision: Option<String>,
    }

    pub(super) fn load_bundle(r: &BundleRef) -> Result<ModelBundle, ExitCode> {
        let precision = precision(r.precision.as_deref())?;
        ModelBundle::load_dir(Path::new(&r.bundle_dir), precision)
            .map_err(|e| emit_err(&format!("{:?}", e.kind), e.to_string()))
    }

    #[derive(Deserialize, Default)]
    struct Policy {
        #[serde(default)]
        target_retention: Option<f32>,
        #[serde(default)]
        max_interval_days: Option<u32>,
        #[serde(default)]
        rollover_hour: Option<u8>,
        #[serde(default)]
        utc_offset_secs: Option<i32>,
    }

    impl Policy {
        fn config(&self) -> SchedulerConfig {
            let d = SchedulerConfig::default();
            SchedulerConfig {
                target_retention: self.target_retention.unwrap_or(d.target_retention),
                max_interval_days: self.max_interval_days.unwrap_or(d.max_interval_days),
                rollover_hour: self.rollover_hour.unwrap_or(d.rollover_hour),
                utc_offset_secs: self.utc_offset_secs.unwrap_or(d.utc_offset_secs),
            }
        }
    }

    fn open(anki: &str, sidecar: &str, now_ms: i64) -> Result<Collection, ExitCode> {
        let clock = DeterministicClock::new(now_ms);
        Collection::open_files(&PathBuf::from(anki), &PathBuf::from(sidecar), &clock)
            .map_err(map_mata_err)
    }

    fn sync_json(outcome: SyncOutcome) -> serde_json::Value {
        match outcome {
            SyncOutcome::UpToDate => serde_json::json!({"kind": "UpToDate", "replayed": 0}),
            SyncOutcome::Appended(n) => serde_json::json!({"kind": "Appended", "replayed": n}),
            SyncOutcome::Rebuilt(n) => serde_json::json!({"kind": "Rebuilt", "replayed": n}),
        }
    }

    // ---- bundles -----------------------------------------------------------------------

    #[derive(Deserialize)]
    struct SynthReq {
        dir: String,
        #[serde(default)]
        seed: u64,
        #[serde(default = "two")]
        card_layers: usize,
    }

    fn two() -> usize {
        2
    }

    /// Writes a synthetic (random-weight) bundle in the exact export format.
    fn cmd_synth_bundle() -> ExitCode {
        let req: SynthReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        if !matches!(req.card_layers, 1 | 2) {
            return emit_err("InvalidInput", "card_layers must be 1 (Tiny) or 2 (Small)");
        }
        let bundle = synthetic_bundle(req.seed, req.card_layers);
        if let Err(e) = bundle.write_to(Path::new(&req.dir)) {
            return emit_err("Io", e.to_string());
        }
        emit_ok(serde_json::json!({"dir": req.dir}))
    }

    fn cmd_load_weights() -> ExitCode {
        let req: BundleRef = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        match load_bundle(&req) {
            Ok(bundle) => emit_ok(bundle.summary()),
            Err(code) => code,
        }
    }

    // ---- cold-start scoring (no collection) ---------------------------------------------

    #[derive(Deserialize)]
    pub(super) struct ColdReq {
        #[serde(flatten)]
        pub bundle: BundleRef,
        pub card_ids: Vec<i64>,
        pub elapsed_days: Vec<f64>,
    }

    /// Queries for cards with no history (every stream cold) after `elapsed_days` since the
    /// card's creation, through one feature state so encodings are deterministic.
    pub(super) fn cold_rows(req: &ColdReq) -> Result<Vec<QueryRow>, MataError> {
        if req.card_ids.len() != req.elapsed_days.len() {
            return Err(MataError::InvalidInput(format!(
                "batch length mismatch: {} cards but {} elapsed_days",
                req.card_ids.len(),
                req.elapsed_days.len()
            )));
        }
        if req.card_ids.len() > mata_scheduler::SCORE_BATCH_MAX {
            return Err(MataError::BoundExceeded {
                name: "score_batch_cards",
                limit: mata_scheduler::SCORE_BATCH_MAX,
            });
        }
        let features = FeatureState::default();
        req.card_ids
            .iter()
            .zip(&req.elapsed_days)
            .enumerate()
            .map(|(i, (&card_id, &days))| {
                if !days.is_finite() || days < 0.0 {
                    return Err(MataError::InvalidInput(format!(
                        "elapsed_days[{i}] = {days} must be finite and non-negative"
                    )));
                }
                let seconds = (days * 86_400.0).round() as i64;
                let input = ReviewInput {
                    card_id,
                    note_id: card_id,
                    deck_id: 1,
                    preset_id: 1,
                    is_query: true,
                    ease: None,
                    duration_millis: None,
                    card_type: None,
                    day_offset: seconds / 86_400,
                    elapsed_days: Some(seconds / 86_400),
                    elapsed_seconds: Some(seconds),
                };
                Ok(QueryRow {
                    card_id,
                    features: features.features_for(&input),
                    states: Default::default(),
                    curve: None,
                    elapsed_days: input.elapsed_days,
                    elapsed_seconds: input.elapsed_seconds,
                })
            })
            .collect()
    }

    pub(super) fn scores_json(
        backend: &dyn ComputeBackend,
        rows: &[QueryRow],
    ) -> Result<serde_json::Value, MataError> {
        let out = backend.score(rows)?;
        let scores: Vec<_> = out
            .iter()
            .zip(rows)
            .map(|(o, row)| {
                let curve_r = row
                    .elapsed_seconds
                    .map(|s| o.curve.predict(s.max(0) as f32));
                serde_json::json!({
                    "card_id": o.card_id,
                    "retrievability": o.retrievability,
                    "button_probabilities": o.button_probabilities,
                    "curve_retrievability": curve_r,
                })
            })
            .collect();
        Ok(serde_json::json!({"backend": backend.name(), "scores": scores}))
    }

    fn cmd_cpu_score() -> ExitCode {
        let req: ColdReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        let bundle = match load_bundle(&req.bundle) {
            Ok(b) => b,
            Err(code) => return code,
        };
        let result = cold_rows(&req).and_then(|rows| {
            let backend = CpuBackend::new(&bundle)?;
            scores_json(&backend, &rows)
        });
        match result {
            Ok(v) => emit_ok(v),
            Err(e) => map_mata_err(e),
        }
    }

    // ---- collection scheduling ----------------------------------------------------------

    #[derive(Deserialize)]
    pub(super) struct RankReq {
        pub anki_db_path: String,
        pub sidecar_db_path: String,
        #[serde(flatten)]
        pub bundle: BundleRef,
        pub candidate_card_ids: Vec<i64>,
        pub now_epoch_ms: i64,
        #[serde(default)]
        pub daily_cap: Option<usize>,
        #[serde(default)]
        pub backend: Option<String>,
        #[serde(flatten)]
        policy: Policy,
    }

    fn cmd_instant_rank() -> ExitCode {
        let req: RankReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        let bundle = match load_bundle(&req.bundle) {
            Ok(b) => b,
            Err(code) => return code,
        };
        let col = match open(&req.anki_db_path, &req.sidecar_db_path, req.now_epoch_ms) {
            Ok(c) => c,
            Err(code) => return code,
        };
        let backend: Box<dyn ComputeBackend> = match req.backend.as_deref().unwrap_or("cpu") {
            "cpu" => match CpuBackend::new(&bundle) {
                Ok(b) => Box::new(b),
                Err(e) => return map_mata_err(e),
            },
            #[cfg(feature = "metal-api")]
            "metal" => match mata_metal::MetalBackend::new(&bundle) {
                Ok(b) => Box::new(b),
                Err(e) => return map_mata_err(e),
            },
            other => return emit_err("InvalidInput", format!("unknown backend {other:?}")),
        };
        let mut engine = match RwkvEngine::new(&bundle) {
            Ok(e) => e,
            Err(e) => return map_mata_err(e),
        };
        let config = req.policy.config();
        match rank_instant(
            &col,
            &mut engine,
            backend.as_ref(),
            &req.candidate_card_ids,
            req.now_epoch_ms,
            &config,
        ) {
            Ok(mut ranked) => {
                if let Some(cap) = req.daily_cap {
                    ranked.truncate(cap);
                }
                emit_ok(serde_json::json!({
                    "mode": SchedulingMode::RwkvInstant,
                    "default_mode": SchedulingMode::default(),
                    "backend": backend.name(),
                    "model_hash": bundle.model_hash(),
                    "ranked": ranked,
                }))
            }
            Err(e) => map_mata_err(e),
        }
    }

    #[derive(Deserialize)]
    struct ReviewReq {
        anki_db_path: String,
        sidecar_db_path: String,
        #[serde(default)]
        bundle_dir: Option<String>,
        #[serde(default)]
        precision: Option<String>,
        #[serde(default)]
        mode: Option<SchedulingMode>,
        card_id: i64,
        rating: u8,
        now_epoch_ms: i64,
        #[serde(default)]
        duration_ms: Option<i64>,
        #[serde(flatten)]
        policy: Policy,
    }

    fn review(default_mode: SchedulingMode) -> ExitCode {
        let req: ReviewReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        let rating = match parse_rating(req.rating) {
            Ok(r) => r,
            Err(code) => return code,
        };
        let mode = req.mode.unwrap_or(default_mode);
        let mut col = match open(&req.anki_db_path, &req.sidecar_db_path, req.now_epoch_ms) {
            Ok(c) => c,
            Err(code) => return code,
        };
        let config = req.policy.config();
        let duration = req.duration_ms.unwrap_or(0);
        let outcome = if mode == SchedulingMode::Fsrs {
            let fsrs = FsrsScheduler::default_with_retention(config.target_retention);
            review_card_fsrs(&mut col, &fsrs, req.card_id, rating, req.now_epoch_ms, duration, &config)
        } else {
            let Some(dir) = req.bundle_dir else {
                return emit_err("DriverInput", "RWKV modes need `bundle_dir`");
            };
            let bundle = match load_bundle(&BundleRef {
                bundle_dir: dir,
                precision: req.precision,
            }) {
                Ok(b) => b,
                Err(code) => return code,
            };
            RwkvEngine::new(&bundle).and_then(|mut engine| {
                review_card(&mut col, &mut engine, mode, req.card_id, rating, req.now_epoch_ms, duration, &config)
            })
        };
        let today = SchedTiming::for_collection(&col, req.now_epoch_ms, config.rollover_hour, config.utc_offset_secs)
            .map(|t| t.days_elapsed);
        match (outcome, today) {
            (Ok(outcome), Ok(today)) => emit_ok(serde_json::json!({
                "mode": mode,
                "today": today,
                "outcome": outcome,
            })),
            (Err(e), _) | (_, Err(e)) => map_mata_err(e),
        }
    }

    #[derive(Deserialize)]
    struct SyncReq {
        anki_db_path: String,
        sidecar_db_path: String,
        #[serde(flatten)]
        bundle: BundleRef,
        now_epoch_ms: i64,
        #[serde(default)]
        card_ids: Vec<i64>,
        #[serde(flatten)]
        policy: Policy,
    }

    /// Syncs a fresh engine with the collection and reports how (cache reuse vs. replay),
    /// plus the cursor and optional per-card query features for inspection.
    fn cmd_sync() -> ExitCode {
        let req: SyncReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        let bundle = match load_bundle(&req.bundle) {
            Ok(b) => b,
            Err(code) => return code,
        };
        let col = match open(&req.anki_db_path, &req.sidecar_db_path, req.now_epoch_ms) {
            Ok(c) => c,
            Err(code) => return code,
        };
        let config = req.policy.config();
        let result = (|| {
            let timing = SchedTiming::for_collection(&col, req.now_epoch_ms, config.rollover_hour, config.utc_offset_secs)?;
            let mut engine = RwkvEngine::new(&bundle)?;
            let outcome = engine.sync(&col, &timing)?;
            let mut cards = Vec::new();
            for &card_id in &req.card_ids {
                let (_, q) = query_card(&col, card_id)?;
                let row = engine.query(&col, &q, req.now_epoch_ms, &timing)?;
                cards.push(serde_json::json!({
                    "card_id": card_id,
                    "features": row.features,
                    "has_state": row.states[0].is_some(),
                    "elapsed_days": row.elapsed_days,
                }));
            }
            let cursor = engine.cursor();
            Ok::<_, MataError>(serde_json::json!({
                "sync": sync_json(outcome),
                "reviews": cursor.count,
                "last_review_id": cursor.last_review_id,
                "model_hash": bundle.model_hash(),
                "cards": cards,
            }))
        })();
        match result {
            Ok(v) => emit_ok(v),
            Err(e) => map_mata_err(e),
        }
    }

    // ---- FSRS ---------------------------------------------------------------------------

    #[derive(Deserialize)]
    struct FsrsStepInput {
        rating: u8,
        elapsed_days: f32,
    }

    #[derive(Deserialize)]
    struct FsrsScheduleReq {
        weights: Option<Vec<f32>>,
        steps: Vec<FsrsStepInput>,
        #[serde(default = "default_retention")]
        desired_retention: f32,
    }

    fn default_retention() -> f32 {
        0.9
    }

    fn cmd_fsrs_schedule() -> ExitCode {
        let req: FsrsScheduleReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        let scheduler = match req.weights {
            Some(w) => match FsrsScheduler::with_weights(&w, req.desired_retention) {
                Ok(s) => s,
                Err(e) => return map_mata_err(e),
            },
            None => FsrsScheduler::default_with_retention(req.desired_retention),
        };
        let mut state = None;
        let mut trace = Vec::with_capacity(req.steps.len());
        for step in req.steps {
            let rating = match parse_rating(step.rating) {
                Ok(r) => r,
                Err(code) => return code,
            };
            match scheduler.step(state, rating, step.elapsed_days) {
                Ok(next) => {
                    trace.push(next.clone());
                    state = Some(next.memory_state);
                }
                Err(e) => return map_mata_err(e),
            }
        }
        emit_ok(serde_json::json!({
            "default_weights": scheduler.weights(),
            "trace": trace,
        }))
    }

    // ---- Metal --------------------------------------------------------------------------

    #[cfg(feature = "metal-api")]
    mod metal {
        use std::process::ExitCode;

        use mata_core::MataError;
        use mata_metal::{METAL_CPU_TOLERANCE, MetalBackend, max_abs_diff};
        use mata_scheduler::{ComputeBackend, CpuBackend, QueryRow, RwkvEngine, SchedTiming, query_card};
        use serde::Deserialize;

        use super::{BundleRef, ColdReq, cold_rows, load_bundle, map_mata_err, open, scores_json};
        use crate::{emit_err, emit_ok, read_stdin_json};

        /// Either cold queries (`card_ids` + `elapsed_days`) or a collection's queries.
        #[derive(Deserialize)]
        struct MetalReq {
            #[serde(flatten)]
            bundle: BundleRef,
            #[serde(default)]
            card_ids: Vec<i64>,
            #[serde(default)]
            elapsed_days: Vec<f64>,
            #[serde(default)]
            anki_db_path: Option<String>,
            #[serde(default)]
            sidecar_db_path: Option<String>,
            #[serde(default)]
            now_epoch_ms: Option<i64>,
        }

        fn rows(req: MetalReq, bundle: &mata_scheduler::ModelBundle) -> Result<Vec<QueryRow>, ExitCode> {
            match (req.anki_db_path, req.sidecar_db_path, req.now_epoch_ms) {
                (Some(anki), Some(sidecar), Some(now)) => {
                    let col = open(&anki, &sidecar, now)?;
                    let build = || {
                        let timing = SchedTiming::for_collection(&col, now, 4, 0)?;
                        let mut engine = RwkvEngine::new(bundle)?;
                        engine.sync(&col, &timing)?;
                        req.card_ids
                            .iter()
                            .map(|&card| {
                                let (_, q) = query_card(&col, card)?;
                                engine.query(&col, &q, now, &timing)
                            })
                            .collect::<Result<Vec<_>, MataError>>()
                    };
                    build().map_err(map_mata_err)
                }
                (None, None, None) => cold_rows(&ColdReq {
                    bundle: req.bundle,
                    card_ids: req.card_ids,
                    elapsed_days: req.elapsed_days,
                })
                .map_err(map_mata_err),
                _ => Err(emit_err(
                    "DriverInput",
                    "collection queries need anki_db_path, sidecar_db_path and now_epoch_ms",
                )),
            }
        }

        fn prepare() -> Result<(mata_scheduler::ModelBundle, Vec<QueryRow>), ExitCode> {
            let req: MetalReq = read_stdin_json().map_err(|e| emit_err("DriverInput", e))?;
            let bundle = load_bundle(&req.bundle)?;
            let rows = rows(req, &bundle)?;
            Ok((bundle, rows))
        }

        pub fn score() -> ExitCode {
            let (bundle, rows) = match prepare() {
                Ok(v) => v,
                Err(code) => return code,
            };
            let result = MetalBackend::new(&bundle).and_then(|b| scores_json(&b, &rows));
            match result {
                Ok(v) => emit_ok(v),
                Err(e) => map_mata_err(e),
            }
        }

        const PROBES: [f32; 6] = [60.0, 3600.0, 86_400.0, 604_800.0, 2_592_000.0, 31_536_000.0];

        pub fn parity() -> ExitCode {
            let (bundle, rows) = match prepare() {
                Ok(v) => v,
                Err(code) => return code,
            };
            let result = (|| {
                let cpu = CpuBackend::new(&bundle)?.score(&rows)?;
                let gpu_backend = MetalBackend::new(&bundle)?;
                let gpu = gpu_backend.score(&rows)?;
                Ok::<_, MataError>((max_abs_diff(&cpu, &gpu, &PROBES), gpu_backend.name()))
            })();
            match result {
                Ok((diff, name)) => emit_ok(serde_json::json!({
                    "backend": name,
                    "count": rows.len(),
                    "max_abs_diff": diff,
                    "tolerance": METAL_CPU_TOLERANCE,
                    "within_tolerance": diff <= METAL_CPU_TOLERANCE,
                })),
                Err(e) => map_mata_err(e),
            }
        }
    }

    #[cfg(not(feature = "metal-api"))]
    fn metal_missing(cmd: &str) -> ExitCode {
        emit_err(
            "FeatureNotEnabled",
            format!("{cmd} requires `--features metal-api` (crates/mata-metal)"),
        )
    }

    pub fn dispatch(cmd: &str) -> ExitCode {
        match cmd {
            "sched-synth-bundle" => cmd_synth_bundle(),
            "sched-load-weights" => cmd_load_weights(),
            "sched-cpu-score" => cmd_cpu_score(),
            "sched-instant-rank" => cmd_instant_rank(),
            "sched-curve-schedule" => review(SchedulingMode::RwkvCurve),
            "sched-review" => review(SchedulingMode::RwkvInstant),
            "sched-sync" => cmd_sync(),
            "sched-fsrs-schedule" => cmd_fsrs_schedule(),
            #[cfg(feature = "metal-api")]
            "sched-metal-score" => metal::score(),
            #[cfg(feature = "metal-api")]
            "sched-metal-parity" => metal::parity(),
            #[cfg(not(feature = "metal-api"))]
            "sched-metal-score" | "sched-metal-parity" => metal_missing(cmd),
            other => {
                eprintln!("unknown scheduler subcommand: {other}");
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(feature = "scheduler-api")]
pub fn dispatch(cmd: &str) -> std::process::ExitCode {
    enabled::dispatch(cmd)
}

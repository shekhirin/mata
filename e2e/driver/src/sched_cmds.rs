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
    use std::fs;
    use std::path::PathBuf;
    use std::process::ExitCode;

    use mata_core::{Collection, DeterministicClock, MataError};
    use mata_scheduler::{
        ComputeBackend, CpuBackend, FsrsScheduler, Rating, RwkvCurveScheduler,
        RwkvInstantScheduler, Scheduler, WeightPackage,
    };
    use serde::Deserialize;

    use crate::{emit_err, emit_ok, read_stdin_json};

    fn map_mata_err(err: MataError) -> ExitCode {
        let kind = match &err {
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

    fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
        let clean = s.trim();
        if clean.len() % 2 != 0 {
            return Err("hex string length must be even".to_string());
        }
        let mut out = Vec::with_capacity(clean.len() / 2);
        let bytes = clean.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let chunk = std::str::from_utf8(&bytes[i..i + 2]).map_err(|e| e.to_string())?;
            let val = u8::from_str_radix(chunk, 16).map_err(|e| e.to_string())?;
            out.push(val);
            i += 2;
        }
        Ok(out)
    }

    fn read_weight_bytes(path: Option<&str>, hex: Option<&str>) -> Result<Vec<u8>, String> {
        if let Some(p) = path {
            fs::read(p).map_err(|e| format!("failed to read weight file {p}: {e}"))
        } else if let Some(h) = hex {
            decode_hex(h)
        } else {
            Err("either `weights_path` or `weights_hex` must be provided".to_string())
        }
    }

    fn parse_rating(r: u8) -> Result<Rating, String> {
        match r {
            1 => Ok(Rating::Again),
            2 => Ok(Rating::Hard),
            3 => Ok(Rating::Good),
            4 => Ok(Rating::Easy),
            other => Err(format!("invalid rating {other}, expected 1..=4")),
        }
    }

    #[derive(Deserialize)]
    struct LoadWeightsReq {
        weights_path: Option<String>,
        weights_hex: Option<String>,
    }

    fn cmd_load_weights() -> ExitCode {
        let req: LoadWeightsReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        let bytes = match read_weight_bytes(req.weights_path.as_deref(), req.weights_hex.as_deref())
        {
            Ok(b) => b,
            Err(e) => return emit_err("DriverInput", e),
        };
        match WeightPackage::from_bytes(&bytes) {
            Ok(pkg) => emit_ok(pkg.summary()),
            Err(e) => map_mata_err(e),
        }
    }

    #[derive(Deserialize)]
    struct CpuScoreReq {
        weights_path: Option<String>,
        weights_hex: Option<String>,
        card_ids: Vec<i64>,
        elapsed_days: Vec<f32>,
    }

    fn cmd_cpu_score() -> ExitCode {
        let req: CpuScoreReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        let bytes = match read_weight_bytes(req.weights_path.as_deref(), req.weights_hex.as_deref())
        {
            Ok(b) => b,
            Err(e) => return emit_err("DriverInput", e),
        };
        let pkg = match WeightPackage::from_bytes(&bytes) {
            Ok(p) => p,
            Err(e) => return map_mata_err(e),
        };
        let backend = CpuBackend::new(pkg);
        match backend.score_batch(&req.card_ids, &req.elapsed_days) {
            Ok(scores) => emit_ok(serde_json::json!({
                "backend": backend.name(),
                "scores": scores,
            })),
            Err(e) => map_mata_err(e),
        }
    }

    #[derive(Deserialize)]
    struct InstantRankReq {
        anki_db_path: String,
        sidecar_db_path: String,
        weights_path: Option<String>,
        weights_hex: Option<String>,
        candidate_card_ids: Vec<i64>,
        now_epoch_ms: i64,
        #[serde(default)]
        daily_cap: Option<usize>,
    }

    fn cmd_instant_rank() -> ExitCode {
        let req: InstantRankReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        let clock = DeterministicClock::new(req.now_epoch_ms);
        let col = match Collection::open_files(
            PathBuf::from(&req.anki_db_path).as_path(),
            PathBuf::from(&req.sidecar_db_path).as_path(),
            &clock,
        ) {
            Ok(c) => c,
            Err(e) => return map_mata_err(e),
        };
        let bytes = match read_weight_bytes(req.weights_path.as_deref(), req.weights_hex.as_deref())
        {
            Ok(b) => b,
            Err(e) => return emit_err("DriverInput", e),
        };
        let pkg = match WeightPackage::from_bytes(&bytes) {
            Ok(p) => p,
            Err(e) => return map_mata_err(e),
        };
        let backend = CpuBackend::new(pkg);
        let scheduler = RwkvInstantScheduler::new(&col, &backend);
        match scheduler.rank_due_cards(&req.candidate_card_ids, req.now_epoch_ms) {
            Ok(mut ranked) => {
                if let Some(cap) = req.daily_cap {
                    ranked.truncate(cap);
                }
                emit_ok(serde_json::json!({
                    "mode": scheduler.mode(),
                    "ranked": ranked,
                }))
            }
            Err(e) => map_mata_err(e),
        }
    }

    #[derive(Deserialize)]
    struct CurveScheduleReq {
        anki_db_path: String,
        sidecar_db_path: String,
        weights_path: Option<String>,
        weights_hex: Option<String>,
        card_id: i64,
        rating: u8,
        target_retention: f32,
        now_epoch_ms: i64,
        max_ivl: Option<i64>,
    }

    fn cmd_curve_schedule() -> ExitCode {
        let req: CurveScheduleReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        let rating = match parse_rating(req.rating) {
            Ok(r) => r,
            Err(e) => return emit_err("InvalidInput", e),
        };
        let clock = DeterministicClock::new(req.now_epoch_ms);
        let mut col = match Collection::open_files(
            PathBuf::from(&req.anki_db_path).as_path(),
            PathBuf::from(&req.sidecar_db_path).as_path(),
            &clock,
        ) {
            Ok(c) => c,
            Err(e) => return map_mata_err(e),
        };
        let bytes = match read_weight_bytes(req.weights_path.as_deref(), req.weights_hex.as_deref())
        {
            Ok(b) => b,
            Err(e) => return emit_err("DriverInput", e),
        };
        let pkg = match WeightPackage::from_bytes(&bytes) {
            Ok(p) => p,
            Err(e) => return map_mata_err(e),
        };
        let backend = CpuBackend::new(pkg);
        let scheduler = RwkvCurveScheduler::new(&backend, req.target_retention, req.max_ivl);
        match scheduler.schedule_review(&mut col, req.card_id, rating, req.now_epoch_ms) {
            Ok(outcome) => emit_ok(serde_json::json!({
                "mode": scheduler.mode(),
                "outcome": outcome,
            })),
            Err(e) => map_mata_err(e),
        }
    }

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
                Err(e) => return emit_err("InvalidInput", e),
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

    fn cmd_metal_score() -> ExitCode {
        #[cfg(not(feature = "metal-api"))]
        {
            emit_err(
                "FeatureNotEnabled",
                "sched-metal-score requires `--features metal-api` (crates/mata-metal)",
            )
        }
        #[cfg(feature = "metal-api")]
        {
            // Wired once M2 creates crates/mata-metal.
            emit_err("FeatureNotEnabled", "metal-api not linked")
        }
    }

    fn cmd_metal_parity() -> ExitCode {
        #[cfg(not(feature = "metal-api"))]
        {
            emit_err(
                "FeatureNotEnabled",
                "sched-metal-parity requires `--features metal-api` (crates/mata-metal)",
            )
        }
        #[cfg(feature = "metal-api")]
        {
            emit_err("FeatureNotEnabled", "metal-api not linked")
        }
    }

    pub fn dispatch(cmd: &str) -> ExitCode {
        match cmd {
            "sched-load-weights" => cmd_load_weights(),
            "sched-cpu-score" => cmd_cpu_score(),
            "sched-instant-rank" => cmd_instant_rank(),
            "sched-curve-schedule" => cmd_curve_schedule(),
            "sched-fsrs-schedule" => cmd_fsrs_schedule(),
            "sched-metal-score" => cmd_metal_score(),
            "sched-metal-parity" => cmd_metal_parity(),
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

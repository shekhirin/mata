//! Canonical RWKV recurrence and forgetting-curve math.
//!
//! Every backend must reproduce these exact operations (same order, `f32` accumulation) so
//! that GPU read-outs stay within the documented parity tolerances of the CPU reference.
//!
//! Per layer `l` with input `x` (a `d_model` row vector, `y = x · W`):
//! - time mixing: `g = σ(x·W_k)`, `s_l ← g ⊙ s_l + (1 − g) ⊙ tanh(x·W_v)`, `x ← x + σ(x·W_r) ⊙ s_l`
//! - channel mixing: `x ← x + tanh(x·W_ffn)`
//!
//! `s_l` is a convex blend of `tanh` outputs, so it stays in `[-1, 1]` for any history
//! length. The read-out RMS-normalises `x` and maps the two head logits `(a, b)` to a power
//! forgetting curve `R(t) = (1 + f·t/S)^(−α)` with `S = exp(ln(ANKI_IVL_MAX_DAYS)·tanh(a))`,
//! `α ∈ (DECAY_MIN, DECAY_MAX)` and `f = 0.9^(−1/α) − 1` (so `R(S) = 0.9`, the FSRS definition
//! of stability). `R` is therefore non-increasing in `t` and inside `(0, 1]` by construction.

use mata_core::{MataError, MataResult};
use serde::{Deserialize, Serialize};

use crate::weights::{WeightMatrix, WeightPackage};

/// Input token width: bias, query flag, `ln1p(IL)`, `ln1p(FIL)`, grade one-hot (4),
/// `ln1p(SR)`, `ln1p(AT)`.
pub const FEATURE_COUNT: usize = 10;

/// Bounds of the learnable forgetting-curve decay exponent, taken from FSRS-6's `w[20]` range.
pub const DECAY_MIN: f32 = 0.1;
pub const DECAY_MAX: f32 = 0.8;

/// Retention that defines stability (`R(S) = 0.9`), as in FSRS.
pub const STABILITY_RETENTION: f32 = 0.9;

/// RMS-norm epsilon (PyTorch `LayerNorm` default).
pub const RMS_NORM_EPSILON: f32 = 1e-5;

pub const MS_PER_DAY: i64 = 86_400_000;

/// `ln(ANKI_IVL_MAX_DAYS)`: stabilities span `[1/36500, 36500]` days.
pub fn stability_log_range() -> f32 {
    (crate::ANKI_IVL_MAX_DAYS as f32).ln()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Head {
    Instant,
    Curve,
}

impl Head {
    pub fn matrix(self, weights: &WeightPackage) -> &WeightMatrix {
        match self {
            Head::Instant => weights.head_instant(),
            Head::Curve => weights.head_curve(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Prediction {
    pub stability_days: f32,
    pub decay: f32,
    pub retrievability: f32,
}

impl Prediction {
    /// Days until `R` falls to `retention_target` (inverse of the forgetting curve).
    pub fn interval_days_for(&self, retention_target: f32) -> f32 {
        assert!(retention_target > 0.0);
        assert!(retention_target < 1.0);
        let factor = curve_factor(self.decay);
        self.stability_days / factor * (retention_target.powf(-1.0 / self.decay) - 1.0)
    }
}

/// Recurrent states for a batch of cards, laid out `card-major, layer, d_model`.
#[derive(Debug, Clone, Copy)]
pub enum StateBatch<'a> {
    /// Every card starts from the cold-start (all-zero) state.
    Zero,
    /// Flattened explicit states (`cards * n_layer * d_model` floats).
    Explicit(&'a [f32]),
}

/// One card's recurrent state: `n_layer * d_model` floats in `[-1, 1]`.
#[derive(Debug, Clone, PartialEq)]
pub struct RecurrentState {
    pub values: Vec<f32>,
}

impl RecurrentState {
    pub fn zeros(weights: &WeightPackage) -> Self {
        Self {
            values: vec![0.0; state_len(weights)],
        }
    }
}

pub fn state_len(weights: &WeightPackage) -> usize {
    weights.n_layer() * weights.d_model()
}

/// What happened at one review, as observable from `revlog` alone.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Token {
    /// Read-out token appended (without persisting) when predicting recall.
    Query,
    Review {
        /// Days since the previous review (`IL`), `0` for the first review.
        interval_days: f32,
        /// Days between the first and second review (`FIL`), `0` until known.
        first_interval_days: f32,
        grade: crate::Rating,
        /// Number of earlier reviews of this card (`SR`).
        prior_reviews: u32,
        /// Answer time in seconds (`AT`).
        answer_seconds: f32,
    },
}

impl Token {
    pub fn features(&self) -> [f32; FEATURE_COUNT] {
        let mut f = [0.0_f32; FEATURE_COUNT];
        f[0] = 1.0;
        match *self {
            Token::Query => f[1] = 1.0,
            Token::Review {
                interval_days,
                first_interval_days,
                grade,
                prior_reviews,
                answer_seconds,
            } => {
                assert!(interval_days >= 0.0 && interval_days.is_finite());
                assert!(first_interval_days >= 0.0 && first_interval_days.is_finite());
                assert!(answer_seconds >= 0.0 && answer_seconds.is_finite());
                f[2] = interval_days.ln_1p();
                f[3] = first_interval_days.ln_1p();
                f[3 + grade as usize] = 1.0;
                f[8] = (prior_reviews as f32).ln_1p();
                f[9] = answer_seconds.ln_1p();
            }
        }
        f
    }
}

/// DCT-II basis embedding the `FEATURE_COUNT` token features into `d_model` dimensions
/// (weight-free, so packages need no embedding table). Row-major `[feature][dim]`.
pub fn feature_basis(d_model: usize) -> Vec<f32> {
    let mut basis = Vec::with_capacity(FEATURE_COUNT * d_model);
    for j in 0..FEATURE_COUNT {
        for i in 0..d_model {
            let angle = std::f64::consts::PI * (i as f64 + 0.5) * j as f64 / d_model as f64;
            basis.push(angle.cos() as f32);
        }
    }
    basis
}

pub fn sigmoid(z: f32) -> f32 {
    1.0 / (1.0 + (-z).exp())
}

pub fn curve_factor(decay: f32) -> f32 {
    STABILITY_RETENTION.powf(-1.0 / decay) - 1.0
}

/// `R(t) = (1 + f·t/S)^(−α)`.
pub fn retrievability(stability_days: f32, decay: f32, elapsed_days: f32) -> f32 {
    let base = 1.0 + curve_factor(decay) * elapsed_days / stability_days;
    base.powf(-decay)
}

/// Reusable per-thread buffers so the hot loop performs no heap allocation.
pub struct Scratch {
    x: Vec<f32>,
    r: Vec<f32>,
    k: Vec<f32>,
    v: Vec<f32>,
    low_rank: Vec<f32>,
}

impl Scratch {
    pub fn new(weights: &WeightPackage) -> Self {
        let d = weights.d_model();
        Self {
            x: vec![0.0; d],
            r: vec![0.0; d],
            k: vec![0.0; d],
            v: vec![0.0; d],
            low_rank: vec![0.0; weights.t24_rank().max(1)],
        }
    }
}

/// `out = x · W`, accumulating rows in ascending order.
pub fn matvec(x: &[f32], w: &WeightMatrix, low_rank: &mut [f32], out: &mut [f32]) {
    assert_eq!(x.len(), w.rows());
    assert_eq!(out.len(), w.cols());
    match w {
        WeightMatrix::F32 { cols, data, .. } => {
            for (c, o) in out.iter_mut().enumerate() {
                let mut acc = 0.0_f32;
                for (r, &xr) in x.iter().enumerate() {
                    acc += xr * data[r * cols + c];
                }
                *o = acc;
            }
        }
        WeightMatrix::Int8 {
            cols,
            scale,
            zero_point,
            data,
            ..
        } => {
            let zp = *zero_point as f32;
            for (c, o) in out.iter_mut().enumerate() {
                let mut acc = 0.0_f32;
                for (r, &xr) in x.iter().enumerate() {
                    acc += xr * ((f32::from(data[r * cols + c]) - zp) * scale);
                }
                *o = acc;
            }
        }
        WeightMatrix::T24 {
            cols, rank, a, b, ..
        } => {
            let tmp = &mut low_rank[..*rank];
            for (k, t) in tmp.iter_mut().enumerate() {
                let mut acc = 0.0_f32;
                for (r, &xr) in x.iter().enumerate() {
                    acc += xr * a[r * rank + k];
                }
                *t = acc;
            }
            for (c, o) in out.iter_mut().enumerate() {
                let mut acc = 0.0_f32;
                for (k, &t) in tmp.iter().enumerate() {
                    acc += t * b[k * cols + c];
                }
                *o = acc;
            }
        }
    }
}

/// Advances `state` by one token in place and leaves the final residual stream in `scratch.x`.
pub fn step(
    weights: &WeightPackage,
    basis: &[f32],
    state: &mut [f32],
    token: &Token,
    scratch: &mut Scratch,
) {
    let d = weights.d_model();
    assert_eq!(state.len(), state_len(weights));
    assert_eq!(basis.len(), FEATURE_COUNT * d);

    let features = token.features();
    for (i, xi) in scratch.x.iter_mut().enumerate() {
        let mut acc = 0.0_f32;
        for (j, &fj) in features.iter().enumerate() {
            acc += fj * basis[j * d + i];
        }
        *xi = acc;
    }

    for (l, layer) in weights.layers().iter().enumerate() {
        let s = &mut state[l * d..(l + 1) * d];
        matvec(
            &scratch.x,
            &layer.w_r,
            &mut scratch.low_rank,
            &mut scratch.r,
        );
        matvec(
            &scratch.x,
            &layer.w_k,
            &mut scratch.low_rank,
            &mut scratch.k,
        );
        matvec(
            &scratch.x,
            &layer.w_v,
            &mut scratch.low_rank,
            &mut scratch.v,
        );
        for i in 0..d {
            let gate = sigmoid(scratch.k[i]);
            s[i] = gate * s[i] + (1.0 - gate) * scratch.v[i].tanh();
        }
        for i in 0..d {
            scratch.x[i] += sigmoid(scratch.r[i]) * s[i];
        }
        matvec(
            &scratch.x,
            &layer.w_ffn,
            &mut scratch.low_rank,
            &mut scratch.k,
        );
        for i in 0..d {
            scratch.x[i] += scratch.k[i].tanh();
        }
    }
}

/// Maps the residual stream to forgetting-curve parameters via `head`.
pub fn read_out(
    weights: &WeightPackage,
    head: Head,
    scratch: &mut Scratch,
    elapsed_days: f32,
) -> Prediction {
    let d = weights.d_model();
    let mut mean_square = 0.0_f32;
    for &xi in &scratch.x {
        mean_square += xi * xi;
    }
    mean_square /= d as f32;
    let inv_rms = 1.0 / (mean_square + RMS_NORM_EPSILON).sqrt();
    for xi in scratch.x.iter_mut() {
        *xi *= inv_rms;
    }

    let mut logits = [0.0_f32; 2];
    matvec(
        &scratch.x,
        head.matrix(weights),
        &mut scratch.low_rank,
        &mut logits,
    );
    let stability_days = (stability_log_range() * logits[0].tanh()).exp();
    let decay = DECAY_MIN + (DECAY_MAX - DECAY_MIN) * sigmoid(logits[1]);
    let retrievability = retrievability(stability_days, decay, elapsed_days);

    assert!(stability_days.is_finite() && stability_days > 0.0);
    assert!(decay > 0.0 && decay < 1.0);
    assert!(retrievability.is_finite());
    assert!((0.0..=1.0).contains(&retrievability));
    Prediction {
        stability_days,
        decay,
        retrievability,
    }
}

/// CPU reference for one card's read-out: query forward pass from `state` (not persisted).
pub fn predict_one(
    weights: &WeightPackage,
    basis: &[f32],
    state: &[f32],
    elapsed_days: f32,
    head: Head,
    query_state: &mut [f32],
    scratch: &mut Scratch,
) -> Prediction {
    query_state.copy_from_slice(state);
    step(weights, basis, query_state, &Token::Query, scratch);
    read_out(weights, head, scratch, elapsed_days)
}

/// Envelope persisted in `rwkv_states.state_blob`: magic, version, `n_layer`, `d_model`, then
/// `n_layer * d_model` little-endian `f32`s.
pub const STATE_BLOB_MAGIC: &[u8; 4] = b"MRWS";
pub const STATE_BLOB_VERSION: u32 = 1;
pub const STATE_BLOB_HEADER_BYTES: usize = 16;

pub fn encode_state(weights: &WeightPackage, state: &RecurrentState) -> Vec<u8> {
    assert_eq!(state.values.len(), state_len(weights));
    let mut out = Vec::with_capacity(STATE_BLOB_HEADER_BYTES + state.values.len() * 4);
    out.extend_from_slice(STATE_BLOB_MAGIC);
    out.extend_from_slice(&STATE_BLOB_VERSION.to_le_bytes());
    out.extend_from_slice(&(weights.n_layer() as u32).to_le_bytes());
    out.extend_from_slice(&(weights.d_model() as u32).to_le_bytes());
    for v in &state.values {
        assert!(v.is_finite());
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

pub fn decode_state(weights: &WeightPackage, blob: &[u8]) -> MataResult<RecurrentState> {
    let expected_len = STATE_BLOB_HEADER_BYTES + state_len(weights) * 4;
    if blob.len() != expected_len {
        return Err(MataError::InvalidInput(format!(
            "rwkv state blob is {} bytes, expected {expected_len} for n_layer={} d_model={}",
            blob.len(),
            weights.n_layer(),
            weights.d_model()
        )));
    }
    let word = |offset: usize| {
        u32::from_le_bytes([
            blob[offset],
            blob[offset + 1],
            blob[offset + 2],
            blob[offset + 3],
        ])
    };
    if &blob[0..4] != STATE_BLOB_MAGIC {
        return Err(MataError::InvalidInput(
            "rwkv state blob has invalid magic".to_string(),
        ));
    }
    if word(4) != STATE_BLOB_VERSION {
        return Err(MataError::InvalidInput(format!(
            "unsupported rwkv state blob version {}",
            word(4)
        )));
    }
    if word(8) as usize != weights.n_layer() || word(12) as usize != weights.d_model() {
        return Err(MataError::InvalidInput(
            "rwkv state blob dimensions do not match the weight package".to_string(),
        ));
    }
    let mut values = Vec::with_capacity(state_len(weights));
    for chunk in blob[STATE_BLOB_HEADER_BYTES..].as_chunks::<4>().0 {
        let v = f32::from_le_bytes(*chunk);
        if !v.is_finite() || !(-1.0..=1.0).contains(&v) {
            return Err(MataError::InvalidInput(
                "rwkv state blob contains a value outside [-1, 1]".to_string(),
            ));
        }
        values.push(v);
    }
    Ok(RecurrentState { values })
}

//! The `anki-rwkv` small-model forward pass: a feature MLP, five recurrent RWKV-7 streams
//! (card, deck, note, preset, user) run in the bundle's interleaved layer schedule, and the
//! power-mixture curve head plus the 4-button (instant) head.

use mata_core::{MataError, MataResult};
use serde::{Deserialize, Serialize};

use crate::bundle::{
    ArchitectureSpec, CARD_FEATURES, D_MODEL, HEAD_DIM, HEAD_SIZE, HEADS, ModelBundle, NUM_CURVES,
};
use crate::math::{
    Linear, Norm, dot, lerp, normalize_heads_in_place, relu_in_place, sigmoid_in_place,
    silu_in_place, softmax, softplus,
};
use crate::weights::WeightMap;

/// Stream index of each recurrent module, in `architecture.json` `streams` order.
pub const STREAM_CARD: usize = 0;
pub const STREAM_DECK: usize = 1;
pub const STREAM_NOTE: usize = 2;
pub const STREAM_PRESET: usize = 3;
pub const STREAM_USER: usize = 4;

const MATRIX_LEN: usize = HEADS * HEAD_SIZE * HEAD_SIZE;
const LORA_RANK: usize = 4;
const VALUE_LORA_RANK: usize = 2;

/// Recurrent state of one time mixer: the previous normed input and the per-head
/// `HEAD_SIZE × HEAD_SIZE` WKV matrices.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimeState {
    pub x_shift: Vec<f32>,
    pub matrix: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayerState {
    pub time: TimeState,
    /// Previous normed channel-mixer input; absent for layers without a channel mixer.
    pub channel_shift: Option<Vec<f32>>,
}

/// State of one stream (card, deck, note, preset or user) after its latest review.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModuleState {
    pub layers: Vec<LayerState>,
}

const MODULE_STATE_MAGIC: &[u8; 8] = b"MRWKVMS1";

impl ModuleState {
    /// Compact little-endian encoding persisted in `mata_state.db`.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = MODULE_STATE_MAGIC.to_vec();
        out.push(self.layers.len() as u8);
        for layer in &self.layers {
            out.push(u8::from(layer.channel_shift.is_some()));
            for value in layer
                .time
                .x_shift
                .iter()
                .chain(&layer.time.matrix)
                .chain(layer.channel_shift.iter().flatten())
            {
                out.extend(value.to_le_bytes());
            }
        }
        out
    }

    /// Decodes a state for a stream with `layers` layers, validating sizes and finiteness.
    pub fn decode(bytes: &[u8], layers: usize) -> MataResult<Self> {
        let invalid = |msg: &str| MataError::InvalidInput(format!("RWKV module state: {msg}"));
        let body = bytes
            .strip_prefix(MODULE_STATE_MAGIC)
            .ok_or_else(|| invalid("bad magic"))?;
        let (&count, mut rest) = body.split_first().ok_or_else(|| invalid("truncated"))?;
        if usize::from(count) != layers {
            return Err(invalid("layer count differs from the model"));
        }
        fn take(rest: &mut &[u8], len: usize) -> Option<Vec<f32>> {
            let bytes = rest.get(..len * 4)?;
            *rest = &rest[len * 4..];
            let values: Vec<f32> = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            values.iter().all(|v| v.is_finite()).then_some(values)
        }
        let mut out = Vec::with_capacity(layers);
        for _ in 0..layers {
            let has_channel = take_flag(&mut rest).ok_or_else(|| invalid("bad layer flag"))?;
            let x_shift = take(&mut rest, D_MODEL).ok_or_else(|| invalid("truncated or non-finite"))?;
            let matrix = take(&mut rest, MATRIX_LEN).ok_or_else(|| invalid("truncated or non-finite"))?;
            let channel_shift = if has_channel {
                Some(take(&mut rest, D_MODEL).ok_or_else(|| invalid("truncated or non-finite"))?)
            } else {
                None
            };
            out.push(LayerState {
                time: TimeState { x_shift, matrix },
                channel_shift,
            });
        }
        if !rest.is_empty() {
            return Err(invalid("trailing bytes"));
        }
        Ok(Self { layers: out })
    }
}

fn take_flag(rest: &mut &[u8]) -> Option<bool> {
    let (&flag, tail) = rest.split_first()?;
    *rest = tail;
    match flag {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// The power-mixture forgetting curve produced by one review.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewCurve {
    pub weights: [f32; NUM_CURVES],
    pub scales: [f32; NUM_CURVES],
    pub decays: [f32; NUM_CURVES],
}

impl ReviewCurve {
    /// Recall probability `elapsed_seconds` after the review.
    pub fn predict(&self, elapsed_seconds: f32) -> f32 {
        let elapsed_seconds = elapsed_seconds.max(1.0);
        let raw: f32 = self
            .weights
            .iter()
            .zip(&self.scales)
            .zip(&self.decays)
            .map(|((&w, &s), &d)| {
                w * (-d.clamp(-25.0, 25.0).exp()
                    * (elapsed_seconds / (1e-7 + s.clamp(-25.0, 25.0).exp())).ln_1p())
                .exp()
            })
            .sum();
        let raw = 1e-5 + (1.0 - 2e-5) * raw;
        crate::math::sigmoid((raw / (1.0 - raw)).ln() + 1e-5)
    }
}

/// Outputs of one forward step.
#[derive(Debug, Clone)]
pub struct ReviewHeads {
    /// `1 - P(Again)` from the 4-button head (RWKV-Instant), unclamped.
    pub retrievability: f32,
    pub button_probabilities: [f32; 4],
    pub curve: ReviewCurve,
    /// Next state of each stream, indexed by `STREAM_*`.
    pub next_state: [ModuleState; 5],
}

struct LoraSimple {
    a: Linear,
    b: Linear,
}

impl LoraSimple {
    fn load(weights: &WeightMap, prefix: &str, rank: usize) -> MataResult<Self> {
        Ok(Self {
            a: linear(weights, &format!("{prefix}.A"), D_MODEL, rank, false)?,
            b: linear(weights, &format!("{prefix}.B_and_lamb"), rank, D_MODEL, true)?,
        })
    }

    fn zero(rank: usize) -> Self {
        Self {
            a: Linear::zero(D_MODEL, rank, false),
            b: Linear::zero(rank, D_MODEL, true),
        }
    }

    fn apply_sigmoid(&self, input: &[f32]) -> Vec<f32> {
        let mut out = self.b.apply(&self.a.apply(input));
        sigmoid_in_place(&mut out);
        out
    }

    fn apply_tanh(&self, input: &[f32]) -> Vec<f32> {
        let mut hidden = self.a.apply(input);
        for value in &mut hidden {
            *value = value.tanh();
        }
        self.b.apply(&hidden)
    }
}

fn linear(
    weights: &WeightMap,
    name: &str,
    input: usize,
    output: usize,
    bias: bool,
) -> MataResult<Linear> {
    let weight = &weights.tensor(&format!("{name}.weight"), &[output, input])?.values;
    let bias = if bias {
        Some(weights.tensor(&format!("{name}.bias"), &[output])?.values.clone())
    } else {
        None
    };
    Ok(Linear::from_row_major(input, output, weight, bias))
}

fn named_linear(
    weights: &WeightMap,
    weight: &str,
    bias: &str,
    input: usize,
    output: usize,
) -> MataResult<Linear> {
    let w = &weights.tensor(weight, &[output, input])?.values;
    let b = weights.tensor(bias, &[output])?.values.clone();
    Ok(Linear::from_row_major(input, output, w, Some(b)))
}

fn norm(weights: &WeightMap, name: &str, dim: usize, groups: usize, eps: f32) -> MataResult<Norm> {
    Ok(Norm {
        groups,
        eps,
        weight: weights.tensor(&format!("{name}.weight"), &[dim])?.values.clone(),
        bias: weights.tensor(&format!("{name}.bias"), &[dim])?.values.clone(),
    })
}

struct TimeMixParts {
    r: Vec<f32>,
    k: Vec<f32>,
    v: Vec<f32>,
    w: Vec<f32>,
    a: Vec<f32>,
    k_deformed: Vec<f32>,
    g: Vec<f32>,
    next_v0: Vec<f32>,
}

pub(crate) struct TimeMixer {
    layer_id: usize,
    layer_norm: Norm,
    rkvdag_lerp: Vec<f32>,
    bonus: Vec<f32>,
    w_r: Linear,
    w_k: Linear,
    w_v: Linear,
    w_o: Linear,
    k_scale: Linear,
    v_scale: Linear,
    v_lora: LoraSimple,
    a_lora: LoraSimple,
    d_lora: LoraSimple,
    g_a: Linear,
    g_b: Linear,
    out_norm: Norm,
}

impl TimeMixer {
    fn load(weights: &WeightMap, module: usize, layer: usize) -> MataResult<Self> {
        let p = format!("rwkv_modules.{module}.blocks.{layer}.time_mixer");
        Ok(Self {
            layer_id: layer,
            layer_norm: norm(weights, &format!("{p}.layer_norm"), D_MODEL, 1, 1e-5)?,
            rkvdag_lerp: weights.values(&format!("{p}.rkvdag_lerp"), 8 * D_MODEL)?,
            bonus: weights.values(&format!("{p}.bonus"), D_MODEL)?,
            w_r: linear(weights, &format!("{p}.W_r"), D_MODEL, D_MODEL, false)?,
            w_k: linear(weights, &format!("{p}.W_k"), D_MODEL, D_MODEL, false)?,
            w_v: linear(weights, &format!("{p}.W_v"), D_MODEL, D_MODEL, false)?,
            w_o: linear(weights, &format!("{p}.W_o"), D_MODEL, D_MODEL, false)?,
            k_scale: linear(weights, &format!("{p}.k_scale_linear"), D_MODEL, HEADS, true)?,
            v_scale: linear(weights, &format!("{p}.v_scale_linear"), D_MODEL, HEADS, true)?,
            // Layer 0 produces `v0` directly; its value LoRA was stripped from the export.
            v_lora: if layer == 0 {
                LoraSimple::zero(VALUE_LORA_RANK)
            } else {
                LoraSimple::load(weights, &format!("{p}.v_lora_simple"), VALUE_LORA_RANK)?
            },
            a_lora: LoraSimple::load(weights, &format!("{p}.a_lora_simple"), LORA_RANK)?,
            d_lora: LoraSimple::load(weights, &format!("{p}.d_lora_mlp"), LORA_RANK)?,
            g_a: linear(weights, &format!("{p}.lora_A_g"), D_MODEL, LORA_RANK, false)?,
            g_b: linear(weights, &format!("{p}.lora_B_g"), LORA_RANK, D_MODEL, false)?,
            out_norm: norm(weights, &format!("{p}.out_group_norm"), D_MODEL, HEADS, 64e-5)?,
        })
    }

    fn mix_parts(&self, x: &[f32], x_shift: &[f32], v0: &[f32]) -> TimeMixParts {
        let mix = |id: usize| -> Vec<f32> {
            let lerp_row = &self.rkvdag_lerp[id * D_MODEL..(id + 1) * D_MODEL];
            (0..D_MODEL)
                .map(|c| lerp(x[c], x_shift[c], lerp_row[c]))
                .collect()
        };
        let r = self.w_r.apply(&mix(0));
        let mut k = self.w_k.apply(&mix(1));
        let mut k_scale = self.k_scale.apply(&mix(6));
        sigmoid_in_place(&mut k_scale);
        let mut v_scale = self.v_scale.apply(&mix(7));
        sigmoid_in_place(&mut v_scale);

        let value_mix = mix(2);
        let (v, next_v0) = if self.layer_id == 0 {
            let v = self.w_v.apply(&value_mix);
            (v.clone(), v)
        } else {
            let mut v_lerp = self.v_lora.apply_sigmoid(&value_mix);
            let w_v = self.w_v.apply(&value_mix);
            for c in 0..D_MODEL {
                v_lerp[c] = lerp(w_v[c], v0[c], v_lerp[c]);
            }
            (v_lerp, v0.to_vec())
        };

        let a = self.a_lora.apply_sigmoid(&mix(4));
        let mut g = self.g_a.apply(&mix(5));
        sigmoid_in_place(&mut g);
        let g = self.g_b.apply(&g);

        let mut w = self.d_lora.apply_tanh(&mix(3));
        for value in &mut w {
            let d = -0.5 - softplus(-*value);
            *value = (-d.exp()).exp();
        }

        normalize_heads_in_place(&mut k, HEAD_SIZE);
        for (head, chunk) in k.as_chunks_mut::<HEAD_SIZE>().0.iter_mut().enumerate() {
            for value in chunk {
                *value *= k_scale[head];
            }
        }
        let mut v = v;
        normalize_heads_in_place(&mut v, HEAD_SIZE);
        for (head, chunk) in v.as_chunks_mut::<HEAD_SIZE>().0.iter_mut().enumerate() {
            for value in chunk {
                *value *= v_scale[head];
            }
        }
        let k_deformed = k.clone();
        for c in 0..D_MODEL {
            k[c] *= a[c];
        }
        TimeMixParts {
            r,
            k,
            v,
            w,
            a,
            k_deformed,
            g,
            next_v0,
        }
    }

    fn mix_output(&self, parts: &TimeMixParts, recurrence: &[f32], input: &[f32]) -> Vec<f32> {
        let mut out = self.out_norm.apply(recurrence);
        for head in 0..HEADS {
            let base = head * HEAD_SIZE;
            let mut bonus_scale = 0.0;
            for i in base..base + HEAD_SIZE {
                bonus_scale += parts.r[i] * self.bonus[i] * parts.k[i];
            }
            for i in base..base + HEAD_SIZE {
                out[i] = parts.g[i] * (out[i] + bonus_scale * parts.v[i]);
            }
        }
        let mut out = self.w_o.apply(&out);
        for c in 0..D_MODEL {
            out[c] += input[c];
        }
        out
    }

    fn run(
        &self,
        input: &[f32],
        v0: &[f32],
        state: Option<&TimeState>,
    ) -> (Vec<f32>, Vec<f32>, TimeState) {
        let x = self.layer_norm.apply(input);
        let zero = [0.0_f32; MATRIX_LEN];
        let (x_shift, matrix) = match state {
            Some(state) => (state.x_shift.as_slice(), state.matrix.as_slice()),
            None => (x.as_slice(), &zero[..]),
        };
        let parts = self.mix_parts(&x, x_shift, v0);
        let (recurrence, next_matrix) = single_timestep(&parts, matrix);
        let out = self.mix_output(&parts, &recurrence, input);
        (
            out,
            parts.next_v0.clone(),
            TimeState {
                x_shift: x,
                matrix: next_matrix,
            },
        )
    }
}

/// One WKV-7 recurrence step for every head:
/// `S' = S·diag(w) − (S·k̃) (a ⊙ k̃)ᵀ + v kᵀ`, output `S'·r`.
fn single_timestep(parts: &TimeMixParts, state: &[f32]) -> (Vec<f32>, Vec<f32>) {
    let mut next = vec![0.0_f32; MATRIX_LEN];
    let mut out = vec![0.0_f32; D_MODEL];
    for head in 0..HEADS {
        let hb = head * HEAD_SIZE;
        let mb = head * HEAD_SIZE * HEAD_SIZE;
        let kd = &parts.k_deformed[hb..hb + HEAD_SIZE];
        let mut state_dot_k = [0.0_f32; HEAD_SIZE];
        for (row, value) in state_dot_k.iter_mut().enumerate() {
            let start = mb + row * HEAD_SIZE;
            *value = dot(&state[start..start + HEAD_SIZE], kd);
        }
        for row in 0..HEAD_SIZE {
            for col in 0..HEAD_SIZE {
                let old = state[mb + row * HEAD_SIZE + col];
                next[mb + row * HEAD_SIZE + col] = old * parts.w[hb + col]
                    - state_dot_k[row] * parts.a[hb + col] * kd[col]
                    + parts.v[hb + row] * parts.k[hb + col];
            }
        }
        for row in 0..HEAD_SIZE {
            let start = mb + row * HEAD_SIZE;
            out[hb + row] = dot(&next[start..start + HEAD_SIZE], &parts.r[hb..hb + HEAD_SIZE]);
        }
    }
    (out, next)
}

pub(crate) struct ChannelMixer {
    layer_norm: Norm,
    lerp_k: Vec<f32>,
    w_k: Linear,
    w_v: Linear,
}

impl ChannelMixer {
    fn load(weights: &WeightMap, module: usize, layer: usize, dim: usize) -> MataResult<Self> {
        let p = format!("rwkv_modules.{module}.blocks.{layer}.channel_mixer");
        Ok(Self {
            layer_norm: norm(weights, &format!("{p}.layer_norm"), D_MODEL, 1, 1e-5)?,
            lerp_k: weights.values(&format!("{p}.lerp_k"), D_MODEL)?,
            w_k: linear(weights, &format!("{p}.W_k"), D_MODEL, dim, false)?,
            w_v: linear(weights, &format!("{p}.W_v"), dim, D_MODEL, false)?,
        })
    }

    fn run(&self, input: &[f32], state: Option<&[f32]>) -> (Vec<f32>, Vec<f32>) {
        let x = self.layer_norm.apply(input);
        let x_shift = state.unwrap_or(&x);
        let mixed: Vec<f32> = (0..D_MODEL)
            .map(|c| lerp(x[c], x_shift[c], self.lerp_k[c]))
            .collect();
        let mut k = self.w_k.apply(&mixed);
        for value in &mut k {
            let relu = value.max(0.0);
            *value = relu * relu;
        }
        let mut out = self.w_v.apply(&k);
        for c in 0..D_MODEL {
            out[c] += input[c];
        }
        (out, x)
    }
}

pub(crate) struct Layer {
    time: TimeMixer,
    channel: Option<ChannelMixer>,
}

/// The small-model network of one export bundle.
pub struct SrsModel {
    spec: ArchitectureSpec,
    features_0: Linear,
    features_norm: Norm,
    features_3: Linear,
    modules: [Vec<Layer>; 5],
    prehead_norm: Norm,
    head_w_0: Linear,
    head_w_norm: Norm,
    head_w_4: Linear,
    power_heads: [Linear; 3],
    head_p_0: Linear,
    p_linear: Linear,
}

/// The state each stream reads for one step (`None` = stream has no history yet).
pub type StreamStates<'a> = [Option<&'a ModuleState>; 5];

impl SrsModel {
    pub fn new(bundle: &ModelBundle) -> MataResult<Self> {
        let w = &bundle.weights;
        let spec = bundle.spec.clone();
        let mut modules: [Vec<Layer>; 5] = Default::default();
        for (module, layers) in modules.iter_mut().enumerate() {
            let stream = &spec.streams[module];
            for layer in 0..stream.n_layers {
                layers.push(Layer {
                    time: TimeMixer::load(w, module, layer)?,
                    channel: if stream.has_channel_mixer(layer) {
                        Some(ChannelMixer::load(w, module, layer, stream.channel_mixer_dim)?)
                    } else {
                        None
                    },
                });
            }
            // A layer the spec does not declare must not hide in the weights either.
            if w.has_prefix(&format!("rwkv_modules.{module}.blocks.{}.", stream.n_layers)) {
                return Err(MataError::InvalidInput(format!(
                    "RWKV weights: stream {} has more layers than architecture.json",
                    stream.name
                )));
            }
        }
        Ok(Self {
            features_0: linear(w, "features2card.0", CARD_FEATURES, HEAD_DIM, true)?,
            features_norm: norm(w, "features2card.2", HEAD_DIM, 1, 1e-5)?,
            features_3: linear(w, "features2card.3", HEAD_DIM, D_MODEL, true)?,
            modules,
            prehead_norm: norm(w, "prehead_norm", D_MODEL, 1, 1e-5)?,
            head_w_0: linear(w, "head_w.0", D_MODEL, D_MODEL, true)?,
            head_w_norm: norm(w, "head_w.2", D_MODEL, 1, 1e-5)?,
            head_w_4: linear(w, "head_w.4", D_MODEL, HEAD_DIM, true)?,
            power_heads: [
                named_linear(w, "gru_w_weight", "gru_w_bias", HEAD_DIM, NUM_CURVES)?,
                named_linear(w, "gru_s_weight", "gru_s_bias", HEAD_DIM, NUM_CURVES)?,
                named_linear(w, "gru_d_weight", "gru_d_bias", HEAD_DIM, NUM_CURVES)?,
            ],
            head_p_0: linear(w, "head_p.0", D_MODEL, HEAD_DIM, true)?,
            p_linear: linear(w, "p_linear", HEAD_DIM, 4, true)?,
            spec,
        })
    }

    pub fn spec(&self) -> &ArchitectureSpec {
        &self.spec
    }

    pub fn module_layers(&self) -> [usize; 5] {
        self.spec.module_layers()
    }

    fn feature_mlp(&self, features: &[f32]) -> Vec<f32> {
        let mut features = features.to_vec();
        // Inputs the checkpoint never saw set are forced to zero, as the reference does. The
        // missing note/deck/preset flags (13..16) that leak-free models also zero are always 0
        // in Mata, where every card has all three ids.
        for &index in &self.spec.zero_features {
            features[index] = 0.0;
        }
        let mut x = self.features_0.apply(&features);
        silu_in_place(&mut x);
        let x = self.features_norm.apply(&x);
        let mut x = self.features_3.apply(&x);
        silu_in_place(&mut x);
        x
    }

    /// One forward step from `features` given each stream's previous state.
    pub fn review(&self, features: &[f32], states: StreamStates<'_>) -> MataResult<ReviewHeads> {
        if features.len() != CARD_FEATURES {
            return Err(MataError::InvalidInput(format!(
                "RWKV features: {} values, expected {CARD_FEATURES}",
                features.len()
            )));
        }
        if let Some(index) = features.iter().position(|v| !v.is_finite()) {
            return Err(MataError::InvalidInput(format!(
                "RWKV features: value {index} is not finite"
            )));
        }
        for (module, state) in states.iter().enumerate() {
            if let Some(state) = state
                && state.layers.len() != self.modules[module].len()
            {
                return Err(MataError::InvalidInput(format!(
                    "RWKV state for stream {} has {} layers, model has {}",
                    self.spec.streams[module].name,
                    state.layers.len(),
                    self.modules[module].len()
                )));
            }
        }

        let mut x = self.feature_mlp(features);
        let mut v0: [Vec<f32>; 5] = Default::default();
        let mut next: [Vec<LayerState>; 5] = Default::default();
        for &(module, layer_id) in &self.spec.layer_steps {
            let previous = states[module].map(|s| &s.layers[layer_id]);
            let layer = &self.modules[module][layer_id];
            let (out, value, time_state) =
                layer
                    .time
                    .run(&x, &v0[module], previous.map(|p| &p.time));
            let (out, channel_shift) = match &layer.channel {
                Some(mixer) => {
                    let (out, shift) =
                        mixer.run(&out, previous.and_then(|p| p.channel_shift.as_deref()));
                    (out, Some(shift))
                }
                None => (out, None),
            };
            x = out;
            v0[module] = value;
            next[module].push(LayerState {
                time: time_state,
                channel_shift,
            });
        }

        let x = self.prehead_norm.apply(&x);
        let curve = self.curve_head(&x);
        let button_probabilities = self.button_head(&x);
        Ok(ReviewHeads {
            retrievability: 1.0 - button_probabilities[0],
            button_probabilities,
            curve,
            next_state: next.map(|layers| ModuleState { layers }),
        })
    }

    fn curve_head(&self, x: &[f32]) -> ReviewCurve {
        let mut h = self.head_w_0.apply(x);
        relu_in_place(&mut h);
        let h = self.head_w_norm.apply(&h);
        let h = self.head_w_4.apply(&h);
        let [w, s, d] = &self.power_heads;
        let to3 = |v: Vec<f32>| -> [f32; NUM_CURVES] { std::array::from_fn(|i| v[i]) };
        ReviewCurve {
            weights: to3(softmax(&w.apply(&h))),
            scales: to3(s.apply(&h)),
            decays: to3(d.apply(&h)),
        }
    }

    fn button_head(&self, x: &[f32]) -> [f32; 4] {
        let mut h = self.head_p_0.apply(x);
        relu_in_place(&mut h);
        let p = softmax(&self.p_linear.apply(&h));
        [p[0], p[1], p[2], p[3]]
    }

    /// Flat weights in the order the Metal kernel consumes them (see `mata-metal`).
    pub fn flat_layout(&self) -> FlatModel {
        FlatModel::from_model(self)
    }
}

/// A model flattened into one `f32` buffer plus offsets, for GPU backends. Linear weights
/// are column-major (`[input][output]`), the layout the CPU kernel streams; absent tensors
/// (biases of bias-free layers, stripped channel mixers) have offset [`FlatModel::ABSENT`].
#[derive(Debug, Clone)]
pub struct FlatModel {
    pub values: Vec<f32>,
    /// Interleaved layer schedule as `(module, layer)` pairs.
    pub steps: Vec<(u32, u32)>,
    pub module_layers: [u32; 5],
    /// Offsets of the network-wide tensors, in [`FlatModel::GLOBAL_TENSORS`] order.
    pub global_offsets: Vec<u32>,
    /// One row per entry of `steps`, in [`FlatModel::LAYER_TENSORS`] order.
    pub layer_offsets: Vec<Vec<u32>>,
}

impl FlatModel {
    pub const ABSENT: u32 = u32::MAX;

    pub const GLOBAL_TENSORS: [&'static str; 24] = [
        "features_0.w",
        "features_0.b",
        "features_norm.w",
        "features_norm.b",
        "features_3.w",
        "features_3.b",
        "prehead_norm.w",
        "prehead_norm.b",
        "head_w_0.w",
        "head_w_0.b",
        "head_w_norm.w",
        "head_w_norm.b",
        "head_w_4.w",
        "head_w_4.b",
        "power_w.w",
        "power_w.b",
        "power_s.w",
        "power_s.b",
        "power_d.w",
        "power_d.b",
        "head_p_0.w",
        "head_p_0.b",
        "p_linear.w",
        "p_linear.b",
    ];

    pub const LAYER_TENSORS: [&'static str; 30] = [
        "ln.w",
        "ln.b",
        "lerp",
        "bonus",
        "w_r",
        "w_k",
        "w_v",
        "w_o",
        "k_scale.w",
        "k_scale.b",
        "v_scale.w",
        "v_scale.b",
        "v_lora.a",
        "v_lora.b.w",
        "v_lora.b.b",
        "a_lora.a",
        "a_lora.b.w",
        "a_lora.b.b",
        "d_lora.a",
        "d_lora.b.w",
        "d_lora.b.b",
        "g_a",
        "g_b",
        "out_norm.w",
        "out_norm.b",
        "cm.ln.w",
        "cm.ln.b",
        "cm.lerp",
        "cm.w_k",
        "cm.w_v",
    ];

    fn from_model(model: &SrsModel) -> Self {
        let mut flat = FlatBuilder::default();
        let mut global = Vec::with_capacity(Self::GLOBAL_TENSORS.len());
        flat.linear(&model.features_0, &mut global);
        flat.norm(&model.features_norm, &mut global);
        flat.linear(&model.features_3, &mut global);
        flat.norm(&model.prehead_norm, &mut global);
        flat.linear(&model.head_w_0, &mut global);
        flat.norm(&model.head_w_norm, &mut global);
        flat.linear(&model.head_w_4, &mut global);
        for head in &model.power_heads {
            flat.linear(head, &mut global);
        }
        flat.linear(&model.head_p_0, &mut global);
        flat.linear(&model.p_linear, &mut global);
        assert_eq!(global.len(), Self::GLOBAL_TENSORS.len());

        let mut layer_offsets = Vec::with_capacity(model.spec.layer_steps.len());
        for &(module, layer) in &model.spec.layer_steps {
            let l = &model.modules[module][layer];
            let t = &l.time;
            let mut o = Vec::with_capacity(Self::LAYER_TENSORS.len());
            flat.norm(&t.layer_norm, &mut o);
            o.push(flat.push(&t.rkvdag_lerp));
            o.push(flat.push(&t.bonus));
            for w in [&t.w_r, &t.w_k, &t.w_v, &t.w_o] {
                o.push(flat.push(&w.weight_by_input));
            }
            flat.linear(&t.k_scale, &mut o);
            flat.linear(&t.v_scale, &mut o);
            for lora in [&t.v_lora, &t.a_lora, &t.d_lora] {
                o.push(flat.push(&lora.a.weight_by_input));
                flat.linear(&lora.b, &mut o);
            }
            o.push(flat.push(&t.g_a.weight_by_input));
            o.push(flat.push(&t.g_b.weight_by_input));
            flat.norm(&t.out_norm, &mut o);
            match &l.channel {
                Some(c) => {
                    flat.norm(&c.layer_norm, &mut o);
                    o.push(flat.push(&c.lerp_k));
                    o.push(flat.push(&c.w_k.weight_by_input));
                    o.push(flat.push(&c.w_v.weight_by_input));
                }
                None => o.extend([Self::ABSENT; 5]),
            }
            assert_eq!(o.len(), Self::LAYER_TENSORS.len());
            layer_offsets.push(o);
        }
        Self {
            values: flat.values,
            steps: model
                .spec
                .layer_steps
                .iter()
                .map(|&(m, l)| (m as u32, l as u32))
                .collect(),
            module_layers: model.module_layers().map(|n| n as u32),
            global_offsets: global,
            layer_offsets,
        }
    }
}

#[derive(Default)]
struct FlatBuilder {
    values: Vec<f32>,
}

impl FlatBuilder {
    fn push(&mut self, v: &[f32]) -> u32 {
        let offset = u32::try_from(self.values.len()).unwrap_or(FlatModel::ABSENT);
        assert!(offset != FlatModel::ABSENT, "flat model exceeds u32 offsets");
        self.values.extend_from_slice(v);
        offset
    }

    fn linear(&mut self, l: &Linear, out: &mut Vec<u32>) {
        out.push(self.push(&l.weight_by_input));
        out.push(match &l.bias {
            Some(b) => self.push(b),
            None => FlatModel::ABSENT,
        });
    }

    fn norm(&mut self, n: &Norm, out: &mut Vec<u32>) {
        out.push(self.push(&n.weight));
        out.push(self.push(&n.bias));
    }
}

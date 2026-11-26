//! Deterministic synthetic export bundles in the exact `anki-rwkv` small-model format (same
//! tensor inventory, including the placeholder tensors of stripped parts), for tests and the
//! E2E driver. Weights are random, so predictions carry no learned behaviour.

use std::collections::BTreeMap;

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::bundle::{BUNDLE_FORMAT, BUNDLE_SPEC_VERSION, STREAMS};

/// Files of one synthetic bundle.
#[derive(Debug, Clone)]
pub struct SyntheticBundle {
    pub architecture_json: Vec<u8>,
    pub manifest_json: Vec<u8>,
    pub weights_f32: Vec<u8>,
    pub weights_int8: Vec<u8>,
}

impl SyntheticBundle {
    /// Writes the four bundle files into `dir`.
    pub fn write_to(&self, dir: &std::path::Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        std::fs::write(dir.join("architecture.json"), &self.architecture_json)?;
        std::fs::write(dir.join("manifest.json"), &self.manifest_json)?;
        std::fs::write(dir.join("weights.f32.bin"), &self.weights_f32)?;
        std::fs::write(dir.join("weights.int8.bin"), &self.weights_int8)
    }
}

struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in `[-1, 1)`.
    fn unit(&mut self) -> f32 {
        ((self.next() >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    }
}

/// Per-stream layer counts: the Small family has two card layers, the Tiny family one.
fn module_layers(card_layers: usize) -> [usize; 5] {
    [card_layers, 4, 1, 3, 3]
}

fn stripped_channel_mixers(module: usize, layers: usize) -> Vec<usize> {
    // Channel mixers survive only at (card 0), (deck 0), (deck 3), (note 0).
    (0..layers)
        .filter(|&layer| !matches!((module, layer), (0, 0) | (1, 0) | (1, 3) | (2, 0)))
        .collect()
}

fn layer_steps(card_layers: usize) -> Vec<(usize, usize)> {
    let mut steps = vec![(0, 0), (1, 0), (2, 0), (3, 0), (4, 0)];
    if card_layers == 2 {
        steps.push((0, 1));
    }
    steps.extend([(1, 1), (3, 1), (4, 1), (1, 2), (3, 2), (4, 2), (1, 3)]);
    steps
}

fn architecture(card_layers: usize) -> serde_json::Value {
    let layers = module_layers(card_layers);
    let streams: Vec<_> = STREAMS
        .iter()
        .enumerate()
        .map(|(module, name)| {
            json!({
                "name": name,
                "n_layers": layers[module],
                "n_heads": 4,
                "head_size": 16,
                "channel_mixer_dim": 64,
                "decay_lora": 4,
                "a_lora": 4,
                "v0_mix_amt_lora": 2,
                "gate_lora": 4,
                "channel_mixer_stripped_layers": stripped_channel_mixers(module, layers[module]),
                "value_lora_stripped_layer0": true,
            })
        })
        .collect();
    json!({
        "format": BUNDLE_FORMAT,
        "spec_version": BUNDLE_SPEC_VERSION,
        "architecture": if card_layers == 2 { "w64" } else { "w64-c1" },
        "d_model": 64,
        "card_features": 92,
        "features_fc_dim": 128,
        "head_fc_dim": 128,
        "curve_head": "power_mixture",
        "num_curves": 3,
        "num_points": 128,
        "ahead_residual": false,
        "zero_features": [22],
        "layer_schedule": "interleaved",
        "layer_steps": layer_steps(card_layers),
        "streams": streams,
        "constants": {
            "layer_norm_eps": 1e-5,
            "group_norm_eps": 0.00064,
            "normalize_eps": 1e-12,
            "softplus_threshold": 20.0,
            "prob_clamp": 1e-5,
            "s_point_spread": 18.5,
            "s_max": 22.0,
            "s_min": 0.1,
            "curve_base": 0.9,
            "point_spread": 18.5,
            "max_e": 21.0,
            "point_min": 0.5,
            "power_clamp": 25.0,
            "power_s_eps": 1e-7,
            "min_elapsed_seconds": 1.0
        }
    })
}

#[derive(Clone, Copy)]
enum Init {
    /// Uniform `±scale`.
    Uniform(f32),
    /// `1 ± scale` (norm gains).
    Gain(f32),
    /// Uniform in `[0, 1)` (lerp tables).
    Unit,
    /// Placeholder of a stripped part.
    Zero,
}

fn tensors(card_layers: usize, rng: &mut SplitMix) -> Vec<(String, Vec<usize>, Vec<f32>)> {
    let mut out = Vec::new();
    let mut add = |name: String, shape: Vec<usize>, init: Init, rng: &mut SplitMix| {
        let len: usize = shape.iter().product();
        let values = (0..len)
            .map(|_| match init {
                Init::Uniform(scale) => rng.unit() * scale,
                Init::Gain(scale) => 1.0 + rng.unit() * scale,
                Init::Unit => (rng.unit() + 1.0) * 0.5,
                Init::Zero => 0.0,
            })
            .collect();
        out.push((name, shape, values));
    };
    let lin = |input: usize| Init::Uniform(1.0 / (input as f32).sqrt());
    for (head, scale) in [("w", 0.5), ("s", 0.5), ("d", 0.3)] {
        add(format!("gru_{head}_weight"), vec![3, 128], Init::Uniform(scale / 11.3), rng);
        add(format!("gru_{head}_bias"), vec![3], Init::Uniform(scale), rng);
    }
    add("features2card.0.weight".into(), vec![128, 92], lin(92), rng);
    add("features2card.0.bias".into(), vec![128], Init::Uniform(0.05), rng);
    add("features2card.2.weight".into(), vec![128], Init::Gain(0.1), rng);
    add("features2card.2.bias".into(), vec![128], Init::Uniform(0.05), rng);
    add("features2card.3.weight".into(), vec![64, 128], lin(128), rng);
    add("features2card.3.bias".into(), vec![64], Init::Uniform(0.05), rng);
    for (module, &layers) in module_layers(card_layers).iter().enumerate() {
        let stripped = stripped_channel_mixers(module, layers);
        for layer in 0..layers {
            let t = format!("rwkv_modules.{module}.blocks.{layer}.time_mixer");
            add(format!("{t}.rkvdag_lerp"), vec![8, 1, 1, 64], Init::Unit, rng);
            add(format!("{t}.bonus"), vec![1, 1, 4, 16], Init::Uniform(0.5), rng);
            add(format!("{t}.layer_norm.weight"), vec![64], Init::Gain(0.1), rng);
            add(format!("{t}.layer_norm.bias"), vec![64], Init::Uniform(0.05), rng);
            for w in ["W_r", "W_k", "W_v", "W_o"] {
                add(format!("{t}.{w}.weight"), vec![64, 64], lin(64), rng);
            }
            for s in ["k_scale_linear", "v_scale_linear"] {
                add(format!("{t}.{s}.weight"), vec![4, 64], lin(64), rng);
                add(format!("{t}.{s}.bias"), vec![4], Init::Uniform(0.5), rng);
            }
            let v = format!("{t}.v_lora_simple");
            if layer == 0 {
                add(format!("{v}.A.weight"), vec![1, 1], Init::Zero, rng);
                add(format!("{v}.B_and_lamb.weight"), vec![1, 1], Init::Zero, rng);
                add(format!("{v}.B_and_lamb.bias"), vec![1], Init::Zero, rng);
            } else {
                add(format!("{v}.A.weight"), vec![2, 64], lin(64), rng);
                add(format!("{v}.B_and_lamb.weight"), vec![64, 2], lin(2), rng);
                add(format!("{v}.B_and_lamb.bias"), vec![64], Init::Uniform(0.5), rng);
            }
            for l in ["a_lora_simple", "d_lora_mlp"] {
                add(format!("{t}.{l}.A.weight"), vec![4, 64], lin(64), rng);
                add(format!("{t}.{l}.B_and_lamb.weight"), vec![64, 4], lin(4), rng);
                add(format!("{t}.{l}.B_and_lamb.bias"), vec![64], Init::Uniform(0.5), rng);
            }
            add(format!("{t}.lora_A_g.weight"), vec![4, 64], lin(64), rng);
            add(format!("{t}.lora_B_g.weight"), vec![64, 4], lin(4), rng);
            add(format!("{t}.out_group_norm.weight"), vec![64], Init::Gain(0.1), rng);
            add(format!("{t}.out_group_norm.bias"), vec![64], Init::Uniform(0.05), rng);
            let c = format!("rwkv_modules.{module}.blocks.{layer}.channel_mixer");
            if stripped.contains(&layer) {
                add(format!("{c}.lerp_k"), vec![1, 1, 1], Init::Zero, rng);
                add(format!("{c}.layer_norm.weight"), vec![1], Init::Zero, rng);
                add(format!("{c}.layer_norm.bias"), vec![1], Init::Zero, rng);
                add(format!("{c}.W_k.weight"), vec![1, 1], Init::Zero, rng);
                add(format!("{c}.W_v.weight"), vec![1, 1], Init::Zero, rng);
            } else {
                add(format!("{c}.lerp_k"), vec![1, 1, 64], Init::Unit, rng);
                add(format!("{c}.layer_norm.weight"), vec![64], Init::Gain(0.1), rng);
                add(format!("{c}.layer_norm.bias"), vec![64], Init::Uniform(0.05), rng);
                add(format!("{c}.W_k.weight"), vec![64, 64], lin(64), rng);
                add(format!("{c}.W_v.weight"), vec![64, 64], lin(64), rng);
            }
        }
    }
    add("prehead_norm.weight".into(), vec![64], Init::Gain(0.1), rng);
    add("prehead_norm.bias".into(), vec![64], Init::Uniform(0.05), rng);
    for name in ["head_ahead_logits.0", "ahead_linear", "w_linear"] {
        add(format!("{name}.weight"), vec![1, 1], Init::Zero, rng);
        add(format!("{name}.bias"), vec![1], Init::Zero, rng);
    }
    add("head_w.0.weight".into(), vec![64, 64], lin(64), rng);
    add("head_w.0.bias".into(), vec![64], Init::Uniform(0.05), rng);
    add("head_w.2.weight".into(), vec![64], Init::Gain(0.1), rng);
    add("head_w.2.bias".into(), vec![64], Init::Uniform(0.05), rng);
    add("head_w.4.weight".into(), vec![128, 64], lin(64), rng);
    add("head_w.4.bias".into(), vec![128], Init::Uniform(0.05), rng);
    add("head_p.0.weight".into(), vec![128, 64], lin(64), rng);
    add("head_p.0.bias".into(), vec![128], Init::Uniform(0.05), rng);
    add("p_linear.weight".into(), vec![4, 128], lin(128), rng);
    add("p_linear.bias".into(), vec![4], Init::Uniform(0.5), rng);
    out
}

fn header(out: &mut Vec<u8>, name: &str) {
    out.extend((name.len() as u16).to_le_bytes());
    out.extend(name.as_bytes());
}

fn shape_bytes(out: &mut Vec<u8>, shape: &[usize]) {
    out.push(shape.len() as u8);
    for dim in shape {
        out.extend((*dim as u32).to_le_bytes());
    }
}

fn encode_f32(tensors: &[(String, Vec<usize>, Vec<f32>)]) -> Vec<u8> {
    let mut out = b"ARWKVWEIGHTS1".to_vec();
    out.extend((tensors.len() as u32).to_le_bytes());
    for (name, shape, values) in tensors {
        header(&mut out, name);
        shape_bytes(&mut out, shape);
        for v in values {
            out.extend(v.to_le_bytes());
        }
    }
    out
}

/// Per-row symmetric int8 for rank-2 tensors whose rows are not all zero; raw `f32` otherwise.
fn encode_int8(tensors: &[(String, Vec<usize>, Vec<f32>)]) -> Vec<u8> {
    let mut out = b"ARWKVWEIGHTS8PC1".to_vec();
    out.extend((tensors.len() as u32).to_le_bytes());
    for (name, shape, values) in tensors {
        header(&mut out, name);
        let scales: Option<Vec<f32>> = (shape.len() == 2).then(|| {
            values
                .chunks(shape[1])
                .map(|row| row.iter().fold(0.0_f32, |m, v| m.max(v.abs())) / 127.0)
                .collect()
        });
        match scales.filter(|s| s.iter().all(|s| *s > 0.0)) {
            Some(scales) => {
                out.push(1);
                shape_bytes(&mut out, shape);
                for s in &scales {
                    out.extend(s.to_le_bytes());
                }
                for (index, v) in values.iter().enumerate() {
                    let code = (v / scales[index / shape[1]]).round().clamp(-127.0, 127.0) as i8;
                    out.extend(code.to_le_bytes());
                }
            }
            None => {
                out.push(0);
                shape_bytes(&mut out, shape);
                for v in values {
                    out.extend(v.to_le_bytes());
                }
            }
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// A Small (`card_layers = 2`) or Tiny (`card_layers = 1`) bundle with seeded random weights.
pub fn synthetic_bundle(seed: u64, card_layers: usize) -> SyntheticBundle {
    assert!(matches!(card_layers, 1 | 2), "card_layers must be 1 or 2");
    let mut rng = SplitMix(seed);
    let tensors = tensors(card_layers, &mut rng);
    let parameters: usize = tensors.iter().map(|t| t.2.len()).sum();
    let arch = architecture(card_layers);
    let architecture_json = serde_json::to_vec_pretty(&arch).unwrap_or_default();
    let weights_f32 = encode_f32(&tensors);
    let weights_int8 = encode_int8(&tensors);
    let files: BTreeMap<&str, serde_json::Value> = [
        ("architecture.json", &architecture_json),
        ("weights.f32.bin", &weights_f32),
        ("weights.int8.bin", &weights_int8),
    ]
    .into_iter()
    .map(|(name, bytes)| (name, json!({"bytes": bytes.len(), "sha256": hex(bytes)})))
    .collect();
    let manifest = json!({
        "label": format!("mata-synthetic-{}-seed{seed}", if card_layers == 2 { "small" } else { "tiny" }),
        "parameters": parameters,
        "architecture": arch,
        "files": files,
    });
    SyntheticBundle {
        architecture_json,
        manifest_json: serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
        weights_f32,
        weights_int8,
    }
}

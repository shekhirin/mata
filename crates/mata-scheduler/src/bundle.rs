//! Native loader for `JSchoreels/anki-rwkv` export bundles: a directory holding
//! `architecture.json`, `manifest.json`, `weights.f32.bin` and/or `weights.int8.bin`.
//!
//! Mata runs exactly one model: upstream's Small Instant-Only release (SM98), so it accepts
//! only that architecture (`format = "anki-rwkv small-model export"`, `spec_version = 1`,
//! `d_model = 64`, power-mixture curve head, [`MODULE_LAYERS`] layers per stream). Other
//! layouts (the Tiny family's single card layer, the big "fork" models) are rejected as
//! unsupported rather than carried as untested paths.

use std::fmt;
use std::path::Path;

use mata_core::MataError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::weights::{WeightMap, WeightPrecision};

pub const BUNDLE_FORMAT: &str = "anki-rwkv small-model export";
pub const BUNDLE_SPEC_VERSION: u32 = 1;
/// Largest `architecture.json` / `manifest.json` accepted (released manifests are < 64 KiB).
pub const BUNDLE_JSON_BYTES_MAX: usize = 4 * 1024 * 1024;

/// Fixed dimensions of the small-model engine; the bundle must declare exactly these.
pub(crate) const D_MODEL: usize = 64;
pub(crate) const HEADS: usize = 4;
pub(crate) const HEAD_SIZE: usize = 16;
pub(crate) const HEAD_DIM: usize = 128;
pub(crate) const CARD_FEATURES: usize = 92;
pub(crate) const NUM_CURVES: usize = 3;
pub(crate) const STREAMS: [&str; 5] = ["card_id", "deck_id", "note_id", "preset_id", "user_id"];
/// Layers per stream (in [`STREAMS`] order) of the Small release model, SM98.
pub const MODULE_LAYERS: [usize; 5] = [2, 4, 1, 3, 3];

/// Why a bundle was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BundleErrorKind {
    /// A required file is missing or unreadable.
    MissingFile,
    /// JSON that does not parse or lacks required keys.
    Malformed,
    /// `format` is not the small-model export format.
    UnsupportedFormat,
    /// `spec_version` is newer or older than Mata implements.
    UnsupportedSpecVersion,
    /// A valid export of an architecture Mata does not implement (e.g. the big model).
    UnsupportedArchitecture,
    /// `manifest.json` disagrees with `architecture.json` or a weight file.
    ManifestMismatch,
    /// A file's SHA-256 differs from the manifest.
    ChecksumMismatch,
    /// The weight file's tensors do not match the declared architecture.
    WeightLayout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleError {
    pub kind: BundleErrorKind,
    pub detail: String,
}

impl BundleError {
    fn new(kind: BundleErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RWKV bundle {:?}: {}", self.kind, self.detail)
    }
}

impl std::error::Error for BundleError {}

impl From<BundleError> for MataError {
    fn from(err: BundleError) -> Self {
        MataError::InvalidInput(err.to_string())
    }
}

type BundleResult<T> = Result<T, BundleError>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamSpec {
    pub name: String,
    pub n_layers: usize,
    pub n_heads: usize,
    pub head_size: usize,
    pub channel_mixer_dim: usize,
    pub decay_lora: usize,
    pub a_lora: usize,
    pub v0_mix_amt_lora: usize,
    pub gate_lora: usize,
    pub channel_mixer_stripped_layers: Vec<usize>,
    pub value_lora_stripped_layer0: bool,
}

impl StreamSpec {
    pub fn has_channel_mixer(&self, layer: usize) -> bool {
        !self.channel_mixer_stripped_layers.contains(&layer)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Constants {
    layer_norm_eps: f64,
    group_norm_eps: f64,
    normalize_eps: f64,
    softplus_threshold: f64,
    prob_clamp: f64,
    power_clamp: f64,
    power_s_eps: f64,
    min_elapsed_seconds: f64,
}

/// The parts of `architecture.json` the engine depends on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchitectureSpec {
    pub format: String,
    pub spec_version: u32,
    pub architecture: String,
    pub d_model: usize,
    pub card_features: usize,
    pub features_fc_dim: usize,
    pub head_fc_dim: usize,
    pub curve_head: String,
    pub num_curves: usize,
    pub zero_features: Vec<usize>,
    pub layer_schedule: String,
    pub layer_steps: Vec<(usize, usize)>,
    pub streams: Vec<StreamSpec>,
    constants: Constants,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct FileEntry {
    bytes: u64,
    sha256: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Manifest {
    label: String,
    parameters: usize,
    architecture: serde_json::Value,
    files: std::collections::BTreeMap<String, FileEntry>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn check_eps(name: &str, actual: f64, expected: f64) -> BundleResult<()> {
    if (actual - expected).abs() > expected.abs() * 1e-9 {
        return Err(BundleError::new(
            BundleErrorKind::UnsupportedArchitecture,
            format!("constant {name} = {actual}, engine implements {expected}"),
        ));
    }
    Ok(())
}

impl ArchitectureSpec {
    pub fn parse(json: &[u8]) -> BundleResult<Self> {
        if json.len() > BUNDLE_JSON_BYTES_MAX {
            return Err(BundleError::new(
                BundleErrorKind::Malformed,
                "architecture.json is too large",
            ));
        }
        let value: serde_json::Value = serde_json::from_slice(json).map_err(|e| {
            BundleError::new(BundleErrorKind::Malformed, format!("architecture.json: {e}"))
        })?;
        Self::from_value(value)
    }

    fn from_value(value: serde_json::Value) -> BundleResult<Self> {
        // Check the version gate before the full shape so future formats fail as unsupported
        // rather than as malformed.
        let format = value.get("format").and_then(|v| v.as_str()).unwrap_or("");
        if format != BUNDLE_FORMAT {
            return Err(BundleError::new(
                BundleErrorKind::UnsupportedFormat,
                format!("format {format:?}, expected {BUNDLE_FORMAT:?}"),
            ));
        }
        let version = value.get("spec_version").and_then(|v| v.as_u64());
        if version != Some(u64::from(BUNDLE_SPEC_VERSION)) {
            return Err(BundleError::new(
                BundleErrorKind::UnsupportedSpecVersion,
                format!("spec_version {version:?}, expected {BUNDLE_SPEC_VERSION}"),
            ));
        }
        let spec: Self = serde_json::from_value(value).map_err(|e| {
            BundleError::new(BundleErrorKind::Malformed, format!("architecture.json: {e}"))
        })?;
        spec.validate()?;
        Ok(spec)
    }

    fn validate(&self) -> BundleResult<()> {
        let unsupported = |detail: String| {
            Err(BundleError::new(
                BundleErrorKind::UnsupportedArchitecture,
                detail,
            ))
        };
        if self.curve_head != "power_mixture" || self.num_curves != NUM_CURVES {
            return unsupported(format!(
                "curve head {:?} with {} curves (Mata implements power_mixture with {NUM_CURVES})",
                self.curve_head, self.num_curves
            ));
        }
        if self.d_model != D_MODEL
            || self.card_features != CARD_FEATURES
            || self.features_fc_dim != HEAD_DIM
            || self.head_fc_dim != HEAD_DIM
        {
            return unsupported(format!(
                "dimensions d_model={} card_features={} features_fc_dim={} head_fc_dim={}",
                self.d_model, self.card_features, self.features_fc_dim, self.head_fc_dim
            ));
        }
        let names: Vec<&str> = self.streams.iter().map(|s| s.name.as_str()).collect();
        if names != STREAMS {
            return unsupported(format!("streams {names:?}, expected {STREAMS:?}"));
        }
        let layers: Vec<usize> = self.streams.iter().map(|s| s.n_layers).collect();
        if layers != MODULE_LAYERS {
            return unsupported(format!(
                "layers per stream {layers:?}, Mata runs only the Small model's {MODULE_LAYERS:?}"
            ));
        }
        for stream in &self.streams {
            if stream.n_heads != HEADS
                || stream.head_size != HEAD_SIZE
                || stream.channel_mixer_dim != D_MODEL
                || stream.decay_lora != 4
                || stream.a_lora != 4
                || stream.gate_lora != 4
                || stream.v0_mix_amt_lora != 2
                || !stream.value_lora_stripped_layer0
                || stream.n_layers == 0
            {
                return unsupported(format!("stream {} shape", stream.name));
            }
            if let Some(layer) = stream
                .channel_mixer_stripped_layers
                .iter()
                .find(|&&layer| layer >= stream.n_layers)
            {
                return unsupported(format!(
                    "stream {} strips channel mixer of missing layer {layer}",
                    stream.name
                ));
            }
        }
        // Each layer must run exactly once, and a stream's layers in ascending order: layer
        // 0 produces the value residual (`v0`) later layers of the same stream read.
        let mut next_layer = [0_usize; 5];
        for &(module, layer) in &self.layer_steps {
            if module >= STREAMS.len() || next_layer[module] != layer {
                return unsupported(format!("layer schedule step ({module}, {layer})"));
            }
            next_layer[module] += 1;
        }
        for (module, stream) in self.streams.iter().enumerate() {
            if next_layer[module] != stream.n_layers {
                return unsupported(format!("layer schedule misses layers of {}", stream.name));
            }
        }
        if let Some(index) = self.zero_features.iter().find(|&&i| i >= CARD_FEATURES) {
            return unsupported(format!("zero feature {index} out of range"));
        }
        let c = &self.constants;
        check_eps("layer_norm_eps", c.layer_norm_eps, 1e-5)?;
        check_eps("group_norm_eps", c.group_norm_eps, 64e-5)?;
        check_eps("normalize_eps", c.normalize_eps, 1e-12)?;
        check_eps("softplus_threshold", c.softplus_threshold, 20.0)?;
        check_eps("prob_clamp", c.prob_clamp, 1e-5)?;
        check_eps("power_clamp", c.power_clamp, 25.0)?;
        check_eps("power_s_eps", c.power_s_eps, 1e-7)?;
        check_eps("min_elapsed_seconds", c.min_elapsed_seconds, 1.0)?;
        Ok(())
    }

    pub fn module_layers(&self) -> [usize; 5] {
        std::array::from_fn(|module| self.streams[module].n_layers)
    }
}

/// A validated export bundle at one weight precision.
#[derive(Debug, Clone)]
pub struct ModelBundle {
    pub(crate) spec: ArchitectureSpec,
    pub(crate) weights: WeightMap,
    label: String,
    parameters: usize,
    weights_sha256: String,
}

/// Summary of a loaded bundle, stable for logging and the E2E driver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleSummary {
    pub label: String,
    pub architecture: String,
    pub precision: WeightPrecision,
    pub parameters: usize,
    pub module_layers: [usize; 5],
    /// SHA-256 of the weight file: identifies the model in persisted state.
    pub model_hash: String,
}

impl ModelBundle {
    /// Loads `dir/{architecture.json,manifest.json,weights.<precision>.bin}`.
    pub fn load_dir(dir: &Path, precision: WeightPrecision) -> BundleResult<Self> {
        let read = |name: &str| {
            std::fs::read(dir.join(name)).map_err(|e| {
                BundleError::new(
                    BundleErrorKind::MissingFile,
                    format!("{}: {e}", dir.join(name).display()),
                )
            })
        };
        Self::from_parts(
            &read("architecture.json")?,
            &read("manifest.json")?,
            &read(precision.file_name())?,
        )
    }

    /// Validates and decodes a bundle from file contents. The weight precision is detected
    /// from the weight file's magic and checked against the manifest's entry for it.
    pub fn from_parts(
        architecture_json: &[u8],
        manifest_json: &[u8],
        weight_file: &[u8],
    ) -> BundleResult<Self> {
        let spec = ArchitectureSpec::parse(architecture_json)?;
        if manifest_json.len() > BUNDLE_JSON_BYTES_MAX {
            return Err(BundleError::new(
                BundleErrorKind::Malformed,
                "manifest.json is too large",
            ));
        }
        let manifest: Manifest = serde_json::from_slice(manifest_json).map_err(|e| {
            BundleError::new(BundleErrorKind::Malformed, format!("manifest.json: {e}"))
        })?;
        let manifest_spec = ArchitectureSpec::from_value(manifest.architecture.clone())?;
        if manifest_spec != spec {
            return Err(BundleError::new(
                BundleErrorKind::ManifestMismatch,
                "manifest architecture differs from architecture.json",
            ));
        }

        let weights = WeightMap::parse(weight_file).map_err(|e| {
            BundleError::new(BundleErrorKind::WeightLayout, e.to_string())
        })?;
        let weights_sha256 = sha256_hex(weight_file);
        for (name, bytes) in [
            ("architecture.json", architecture_json),
            (weights.precision.file_name(), weight_file),
        ] {
            let entry = manifest.files.get(name).ok_or_else(|| {
                BundleError::new(
                    BundleErrorKind::ManifestMismatch,
                    format!("manifest lists no {name}"),
                )
            })?;
            if entry.bytes != bytes.len() as u64 {
                return Err(BundleError::new(
                    BundleErrorKind::ChecksumMismatch,
                    format!("{name} is {} bytes, manifest says {}", bytes.len(), entry.bytes),
                ));
            }
            let actual = sha256_hex(bytes);
            if !entry.sha256.eq_ignore_ascii_case(&actual) {
                return Err(BundleError::new(
                    BundleErrorKind::ChecksumMismatch,
                    format!("{name} sha256 {actual}, manifest says {}", entry.sha256),
                ));
            }
        }
        let parameters = weights.parameter_count();
        if parameters != manifest.parameters {
            return Err(BundleError::new(
                BundleErrorKind::ManifestMismatch,
                format!(
                    "weights hold {parameters} parameters, manifest says {}",
                    manifest.parameters
                ),
            ));
        }
        Ok(Self {
            spec,
            weights,
            label: manifest.label,
            parameters,
            weights_sha256,
        })
    }

    pub fn spec(&self) -> &ArchitectureSpec {
        &self.spec
    }

    pub fn precision(&self) -> WeightPrecision {
        self.weights.precision
    }

    pub fn model_hash(&self) -> &str {
        &self.weights_sha256
    }

    pub fn summary(&self) -> BundleSummary {
        BundleSummary {
            label: self.label.clone(),
            architecture: self.spec.architecture.clone(),
            precision: self.weights.precision,
            parameters: self.parameters,
            module_layers: self.spec.module_layers(),
            model_hash: self.weights_sha256.clone(),
        }
    }
}

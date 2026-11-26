use mata_scheduler::model::{self, DECAY_MAX, DECAY_MIN, RMS_NORM_EPSILON, STABILITY_RETENTION};
use mata_scheduler::{
    ComputeBackend, Head, MataError, MataResult, Prediction, StateBatch, WeightMatrix,
    WeightPackage, validate_batch, validate_states,
};

use crate::ffi::{self, Context, Params, Tensor};

const SHADER_SOURCE: &str = include_str!("rwkv.metal");

pub struct MetalBackend {
    weights: WeightPackage,
    context: Context,
    basis_offset: u32,
}

/// Flattened weights in the layout `rwkv.metal` reads.
struct Upload {
    tensors: Vec<Tensor>,
    fbuf: Vec<f32>,
    qbuf: Vec<i8>,
}

fn offset(len: usize) -> MataResult<u32> {
    u32::try_from(len).map_err(|_| MataError::BoundExceeded {
        name: "metal_weight_elements",
        limit: u32::MAX as usize,
    })
}

impl Upload {
    fn push(&mut self, matrix: &WeightMatrix) -> MataResult<()> {
        let tensor = match matrix {
            WeightMatrix::F32 { rows, cols, data } => {
                let offset_a = offset(self.fbuf.len())?;
                self.fbuf.extend_from_slice(data);
                Tensor {
                    kind: ffi::KIND_F32,
                    rows: *rows as u32,
                    cols: *cols as u32,
                    offset_a,
                    ..Tensor::default()
                }
            }
            WeightMatrix::Int8 {
                rows,
                cols,
                scale,
                zero_point,
                data,
            } => {
                let offset_a = offset(self.qbuf.len())?;
                self.qbuf.extend_from_slice(data);
                Tensor {
                    kind: ffi::KIND_INT8,
                    rows: *rows as u32,
                    cols: *cols as u32,
                    offset_a,
                    scale: *scale,
                    // Same i32 -> f32 conversion as the CPU reference.
                    zero_point: *zero_point as f32,
                    ..Tensor::default()
                }
            }
            WeightMatrix::T24 {
                rows,
                cols,
                rank,
                a,
                b,
            } => {
                let offset_a = offset(self.fbuf.len())?;
                self.fbuf.extend_from_slice(a);
                let offset_b = offset(self.fbuf.len())?;
                self.fbuf.extend_from_slice(b);
                Tensor {
                    kind: ffi::KIND_T24,
                    rows: *rows as u32,
                    cols: *cols as u32,
                    rank: *rank as u32,
                    offset_a,
                    offset_b,
                    ..Tensor::default()
                }
            }
        };
        self.tensors.push(tensor);
        Ok(())
    }
}

impl MetalBackend {
    pub fn new(weights: WeightPackage) -> MataResult<Self> {
        let mut upload = Upload {
            tensors: Vec::new(),
            fbuf: Vec::new(),
            qbuf: Vec::new(),
        };
        for layer in weights.layers() {
            upload.push(&layer.w_r)?;
            upload.push(&layer.w_k)?;
            upload.push(&layer.w_v)?;
            upload.push(&layer.w_ffn)?;
        }
        upload.push(weights.head_instant())?;
        upload.push(weights.head_curve())?;
        let basis_offset = offset(upload.fbuf.len())?;
        upload
            .fbuf
            .extend_from_slice(&model::feature_basis(weights.d_model()));
        offset(upload.fbuf.len())?;
        assert_eq!(upload.tensors.len(), weights.n_layer() * 4 + 2);

        let context = Context::create(SHADER_SOURCE, &upload.tensors, &upload.fbuf, &upload.qbuf)
            .map_err(bridge_error)?;
        Ok(Self {
            weights,
            context,
            basis_offset,
        })
    }

    fn params(&self, cards: usize, head: Head, has_states: bool) -> MataResult<Params> {
        let d = self.weights.d_model();
        let rank = self.weights.t24_rank().max(1);
        // Per-thread scratch: state copy, x, r, k, v, low-rank buffer (see rwkv.metal).
        let scratch_stride = model::state_len(&self.weights) + 4 * d + rank;
        Ok(Params {
            cards: offset(cards)?,
            d_model: d as u32,
            n_layer: self.weights.n_layer() as u32,
            head_tensor: (self.weights.n_layer() * 4 + usize::from(head == Head::Curve)) as u32,
            has_states: u32::from(has_states),
            basis_offset: self.basis_offset,
            scratch_stride: offset(scratch_stride)?,
            pad: 0,
            stability_log_range: model::stability_log_range(),
            decay_min: DECAY_MIN,
            decay_max: DECAY_MAX,
            stability_retention: STABILITY_RETENTION,
            rms_epsilon: RMS_NORM_EPSILON,
        })
    }
}

fn bridge_error(err: ffi::BridgeError) -> MataError {
    match err.code {
        ffi::ERR_NO_DEVICE => MataError::NotFound(format!("Metal device: {}", err.message)),
        ffi::ERR_BUFFER_TOO_LARGE => MataError::BoundExceeded {
            name: "metal_buffer_bytes",
            limit: 0,
        },
        code => MataError::InvalidInput(format!("Metal bridge error {code}: {}", err.message)),
    }
}

impl ComputeBackend for MetalBackend {
    fn name(&self) -> &'static str {
        "metal"
    }

    fn weights(&self) -> &WeightPackage {
        &self.weights
    }

    fn predict(
        &self,
        states: StateBatch<'_>,
        elapsed_days: &[f32],
        head: Head,
    ) -> MataResult<Vec<Prediction>> {
        let cards = elapsed_days.len();
        validate_batch(cards, elapsed_days)?;
        validate_states(&self.weights, states, cards)?;
        if cards == 0 {
            return Ok(Vec::new());
        }
        let (state_values, has_states) = match states {
            StateBatch::Zero => (&[][..], false),
            StateBatch::Explicit(values) => (values, true),
        };
        let params = self.params(cards, head, has_states)?;
        let mut out = vec![0.0_f32; cards * 3];
        self.context
            .predict(&params, state_values, elapsed_days, &mut out)
            .map_err(bridge_error)?;

        let mut predictions = Vec::with_capacity(cards);
        for chunk in out.as_chunks::<3>().0 {
            let [stability_days, decay, retrievability] = *chunk;
            // Paired read-back assertions on GPU output.
            assert!(stability_days.is_finite() && stability_days > 0.0);
            assert!(decay > 0.0 && decay < 1.0);
            assert!(retrievability.is_finite());
            assert!((0.0..=1.0).contains(&retrievability));
            predictions.push(Prediction {
                stability_days,
                decay,
                retrievability,
            });
        }
        assert_eq!(predictions.len(), cards);
        Ok(predictions)
    }
}

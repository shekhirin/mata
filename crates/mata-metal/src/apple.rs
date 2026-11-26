use std::collections::BTreeMap;

use mata_scheduler::{
    ComputeBackend, MataError, MataResult, ModelBundle, ModuleState, PROB_CLAMP,
    QueryOutput, QueryRow, ReviewCurve, SrsModel, validate_rows,
};

use crate::ffi::{Context, ERR_BUFFER_TOO_LARGE, ERR_NO_DEVICE, Params};

const SHADER_SOURCE: &str = include_str!("rwkv.metal");
const FEATURES: usize = 92;
const D_MODEL: usize = 64;
/// Floats written per card: R, four button probabilities, 3 weights, 3 scales, 3 decays.
pub(crate) const OUT_STRIDE: usize = 16;
const ABSENT: u32 = u32::MAX;

pub struct MetalBackend {
    model: SrsModel,
    model_hash: String,
    zero_features: Vec<usize>,
    context: Context,
    params: Params,
}

fn bridge_error(code: i32, message: String) -> MataError {
    match code {
        ERR_NO_DEVICE => MataError::NotFound(format!("Metal: {message}")),
        ERR_BUFFER_TOO_LARGE => MataError::BoundExceeded {
            name: "metal_buffer_bytes",
            limit: usize::MAX,
        },
        _ => MataError::InvalidInput(format!("Metal error {code}: {message}")),
    }
}

impl MetalBackend {
    /// Compiles the kernel and uploads `bundle`'s weights once.
    pub fn new(bundle: &ModelBundle) -> MataResult<Self> {
        let model = SrsModel::new(bundle)?;
        let flat = model.flat_layout();
        // Table layout: [n_steps, steps (module, layer)…, global offsets…, layer offsets…].
        let mut tables = vec![flat.steps.len() as u32];
        let steps_at = tables.len() as u32;
        for (module, layer) in &flat.steps {
            tables.extend([*module, *layer]);
        }
        let global_at = tables.len() as u32;
        tables.extend(&flat.global_offsets);
        let layers_at = tables.len() as u32;
        for row in &flat.layer_offsets {
            tables.extend(row);
        }
        let context = Context::create(SHADER_SOURCE, &flat.values, &tables)
            .map_err(|e| bridge_error(e.code, e.message))?;
        Ok(Self {
            zero_features: model.spec().zero_features.clone(),
            model,
            model_hash: bundle.model_hash().to_string(),
            context,
            params: Params {
                cards: 0,
                n_steps: flat.steps.len() as u32,
                steps_at,
                global_at,
                layers_at,
                pad: [0; 3],
            },
        })
    }
}

/// Distinct module states in one flat table; deck, preset and user states are shared by
/// many cards, so each is uploaded once.
#[derive(Default)]
struct StateTable {
    values: Vec<f32>,
    /// First-layer shift bits → earlier holders `(row, stream, offset)`.
    index: BTreeMap<Vec<u32>, Vec<(usize, usize, u32)>>,
}

impl StateTable {
    fn offset_of(&mut self, state: &ModuleState, rows: &[QueryRow], owner: (usize, usize)) -> MataResult<u32> {
        // Key on the first layer's shift; confirm equality with an earlier holder of it.
        let key: Vec<u32> = state.layers[0].time.x_shift.iter().map(|v| v.to_bits()).collect();
        let candidates = self.index.entry(key).or_default();
        for &(row, stream, offset) in candidates.iter() {
            if rows[row].states[stream].as_ref() == Some(state) {
                return Ok(offset);
            }
        }
        let offset = u32::try_from(self.values.len()).map_err(|_| MataError::BoundExceeded {
            name: "metal_state_floats",
            limit: u32::MAX as usize,
        })?;
        for layer in &state.layers {
            self.values.extend(&layer.time.x_shift);
            self.values.extend(&layer.time.matrix);
            match &layer.channel_shift {
                Some(shift) => self.values.extend(shift),
                None => self.values.extend([0.0; D_MODEL]),
            }
        }
        candidates.push((owner.0, owner.1, offset));
        Ok(offset)
    }
}

impl ComputeBackend for MetalBackend {
    fn name(&self) -> &'static str {
        "metal"
    }

    fn model_hash(&self) -> &str {
        &self.model_hash
    }

    fn score(&self, rows: &[QueryRow]) -> MataResult<Vec<QueryOutput>> {
        validate_rows(&self.model, rows)?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut features = Vec::with_capacity(rows.len() * FEATURES);
        let mut index = Vec::with_capacity(rows.len() * 5);
        let mut table = StateTable::default();
        for (row_id, row) in rows.iter().enumerate() {
            let start = features.len();
            features.extend(&row.features);
            for &i in &self.zero_features {
                features[start + i] = 0.0;
            }
            for (stream, state) in row.states.iter().enumerate() {
                index.push(match state {
                    Some(state) => table.offset_of(state, rows, (row_id, stream))?,
                    None => ABSENT,
                });
            }
        }
        let max_bytes = self.context.max_buffer_bytes();
        let largest = [features.len(), table.values.len(), rows.len() * OUT_STRIDE]
            .into_iter()
            .max()
            .unwrap_or(0) as u64
            * 4;
        if largest > max_bytes {
            return Err(MataError::BoundExceeded {
                name: "metal_buffer_bytes",
                limit: usize::try_from(max_bytes).unwrap_or(usize::MAX),
            });
        }
        if table.values.is_empty() {
            table.values.push(0.0);
        }
        let mut out = vec![0.0_f32; rows.len() * OUT_STRIDE];
        let params = Params {
            cards: u32::try_from(rows.len()).map_err(|_| MataError::BoundExceeded {
                name: "score_batch_cards",
                limit: u32::MAX as usize,
            })?,
            ..self.params
        };
        self.context
            .query(&params, &features, &table.values, &index, &mut out)
            .map_err(|e| bridge_error(e.code, e.message))?;
        Ok(rows
            .iter()
            .zip(out.as_chunks::<OUT_STRIDE>().0)
            .map(|(row, o)| QueryOutput {
                card_id: row.card_id,
                retrievability: o[0].clamp(PROB_CLAMP, 1.0 - PROB_CLAMP),
                button_probabilities: [o[1], o[2], o[3], o[4]],
                curve: ReviewCurve {
                    weights: [o[5], o[6], o[7]],
                    scales: [o[8], o[9], o[10]],
                    decays: [o[11], o[12], o[13]],
                },
            })
            .collect())
    }
}

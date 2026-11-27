use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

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
    /// Only the worker that owns the backend scores, one batch at a time.
    resident: RefCell<Resident>,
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
            resident: RefCell::new(Resident::default()),
        })
    }
}

/// Floats one layer occupies in the state buffer: token shift, WKV matrix, channel shift
/// (zeros for layers without a channel mixer). Mirrors `LAYER_STATE` in rwkv.metal.
const LAYER_STATE: usize = D_MODEL + 4 * 16 * 16 + D_MODEL;

/// A resident state: the allocation it mirrors, held so its address cannot be reused by
/// another state while the GPU copy is live, and where that copy sits.
struct Slot {
    /// Never read: holding it is the point (see above).
    _alive: Arc<ModuleState>,
    offset: u32,
    floats: usize,
    epoch: u64,
}

/// Module states resident in the context's state buffer across queries.
///
/// Every card carries its own card and note state, so a batch holds ~40 MB of states on a
/// large collection, yet between two rankings only the answered card's streams change. A
/// query therefore writes just the states it has not seen, keyed by the engine's shared
/// allocation (deck, preset and user states are one `Arc` for every card that reads them);
/// states the batch no longer uses give their space back.
#[derive(Default)]
struct Resident {
    slots: BTreeMap<*const ModuleState, Slot>,
    /// Freed offsets by slot size in floats (one size per stream).
    free: BTreeMap<usize, Vec<u32>>,
    /// High-water mark of the buffer in floats.
    len: usize,
    epoch: u64,
}

impl Resident {
    /// Each row's state offsets (`ABSENT` for streams without history), after writing every
    /// state that is not yet resident.
    fn place(&mut self, context: &Context, rows: &[QueryRow]) -> MataResult<Vec<u32>> {
        self.epoch += 1;
        let epoch = self.epoch;
        let mut missing: Vec<&Arc<ModuleState>> = Vec::new();
        let mut queued: BTreeMap<*const ModuleState, ()> = BTreeMap::new();
        for state in rows.iter().flat_map(|row| row.states.iter().flatten()) {
            let key = Arc::as_ptr(state);
            match self.slots.get_mut(&key) {
                Some(slot) => slot.epoch = epoch,
                None => {
                    if queued.insert(key, ()).is_none() {
                        missing.push(state);
                    }
                }
            }
        }
        // A live slot keeps its allocation alive, so no new state can share its address;
        // once dropped here, a later state at that address is simply not resident.
        let unused: Vec<*const ModuleState> =
            self.slots.iter().filter(|(_, slot)| slot.epoch != epoch).map(|(key, _)| *key).collect();
        for key in unused {
            if let Some(slot) = self.slots.remove(&key) {
                self.free.entry(slot.floats).or_default().push(slot.offset);
            }
        }
        let mut placed = Vec::with_capacity(missing.len());
        for state in missing {
            let floats = state.layers.len() * LAYER_STATE;
            let offset = match self.free.get_mut(&floats).and_then(Vec::pop) {
                Some(offset) => offset,
                None => {
                    let offset = self.len;
                    self.len += floats;
                    // The kernel addresses states with 32-bit offsets.
                    if u32::try_from(self.len).is_err() {
                        return Err(MataError::BoundExceeded {
                            name: "metal_state_floats",
                            limit: u32::MAX as usize,
                        });
                    }
                    offset as u32
                }
            };
            placed.push((state, offset, floats));
        }
        context.reserve_states(self.len).map_err(|e| bridge_error(e.code, e.message))?;
        let mut values = Vec::new();
        for (state, offset, floats) in placed {
            values.clear();
            for layer in &state.layers {
                values.extend(&layer.time.x_shift);
                values.extend(&layer.time.matrix);
                match &layer.channel_shift {
                    Some(shift) => values.extend(shift),
                    None => values.extend([0.0; D_MODEL]),
                }
            }
            assert_eq!(values.len(), floats, "validated state shape");
            context
                .write_states(offset as usize, &values)
                .map_err(|e| bridge_error(e.code, e.message))?;
            self.slots.insert(Arc::as_ptr(state), Slot { _alive: Arc::clone(state), offset, floats, epoch });
        }
        let mut index = Vec::with_capacity(rows.len() * 5);
        for row in rows {
            for state in &row.states {
                index.push(match state {
                    Some(state) => match self.slots.get(&Arc::as_ptr(state)) {
                        Some(slot) => slot.offset,
                        None => unreachable!("every state of the batch was placed"),
                    },
                    None => ABSENT,
                });
            }
        }
        Ok(index)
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
        for row in rows {
            let start = features.len();
            features.extend(&row.features);
            for &i in &self.zero_features {
                features[start + i] = 0.0;
            }
        }
        let max_bytes = self.context.max_buffer_bytes();
        let largest = [features.len(), rows.len() * OUT_STRIDE]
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
        let index = {
            let mut resident = self.resident.borrow_mut();
            match resident.place(&self.context, rows) {
                Ok(index) => index,
                Err(e) => {
                    // A half-written placement cannot be trusted: start over next time.
                    *resident = Resident::default();
                    return Err(e);
                }
            }
        };
        let mut out = vec![0.0_f32; rows.len() * OUT_STRIDE];
        let params = Params {
            cards: u32::try_from(rows.len()).map_err(|_| MataError::BoundExceeded {
                name: "score_batch_cards",
                limit: u32::MAX as usize,
            })?,
            ..self.params
        };
        self.context
            .query(&params, &features, &index, &mut out)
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

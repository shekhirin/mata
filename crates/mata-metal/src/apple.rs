use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use mata_scheduler::{
    ComputeBackend, CpuBackend, MataError, MataResult, ModelBundle, ModuleState, PROB_CLAMP,
    QueryOutput, QueryRow, validate_rows,
};

use crate::ffi::{
    BridgeError, Context, ERR_BUFFER_TOO_LARGE, ERR_NO_DEVICE, ERR_NOT_PERMITTED, Params,
};

const SHADER_SOURCE: &str = include_str!("rwkv.metal");
const FEATURES: usize = 92;
const D_MODEL: usize = 64;
/// Floats written per card: R and the four button probabilities.
pub(crate) const OUT_STRIDE: usize = 5;
const ABSENT: u32 = u32::MAX;

pub struct MetalBackend {
    /// Scores the batches the OS refuses to run on the GPU: iOS rejects every command
    /// buffer a backgrounded app commits, and a ranking that starts in the foreground can
    /// still be dispatched after the user leaves the app. The CPU reference is the
    /// computation the parity tests hold the kernel to, so the answer is the same model's.
    cpu: CpuBackend,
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
        let cpu = CpuBackend::new(bundle)?;
        let model = cpu.model();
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
            cpu,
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
        let unused: Vec<*const ModuleState> = self
            .slots
            .iter()
            .filter(|(_, slot)| slot.epoch != epoch)
            .map(|(key, _)| *key)
            .collect();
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
        context
            .reserve_states(self.len)
            .map_err(|e| bridge_error(e.code, e.message))?;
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
            self.slots.insert(
                Arc::as_ptr(state),
                Slot {
                    _alive: Arc::clone(state),
                    offset,
                    floats,
                    epoch,
                },
            );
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
        self.cpu.model_hash()
    }

    fn score(&self, rows: &[QueryRow]) -> MataResult<Vec<QueryOutput>> {
        self.score_with(rows, |params, features, index, out| {
            self.context.query(params, features, index, out)
        })
    }
}

impl MetalBackend {
    /// `dispatch` runs the kernel; tests substitute it to reproduce OS refusals.
    fn score_with(
        &self,
        rows: &[QueryRow],
        dispatch: impl FnOnce(&Params, &[f32], &[u32], &mut [f32]) -> Result<(), BridgeError>,
    ) -> MataResult<Vec<QueryOutput>> {
        validate_rows(self.cpu.model(), rows)?;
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
        match dispatch(&params, &features, &index, &mut out) {
            Ok(()) => {}
            // Resident states stay valid: they were written by CPU copies, not the GPU.
            Err(e) if e.code == ERR_NOT_PERMITTED => return self.cpu.score(rows),
            Err(e) => return Err(bridge_error(e.code, e.message)),
        }
        Ok(rows
            .iter()
            .zip(out.as_chunks::<OUT_STRIDE>().0)
            .map(|(row, o)| QueryOutput {
                card_id: row.card_id,
                retrievability: o[0].clamp(PROB_CLAMP, 1.0 - PROB_CLAMP),
                button_probabilities: [o[1], o[2], o[3], o[4]],
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use mata_scheduler::synthetic::synthetic_bundle;

    use super::*;

    fn bundle() -> ModelBundle {
        let b = synthetic_bundle(5);
        ModelBundle::from_parts(&b.architecture_json, &b.manifest_json, &b.weights_f32)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    fn rows() -> Vec<QueryRow> {
        (0..4)
            .map(|i| QueryRow {
                card_id: i,
                features: (0..FEATURES)
                    .map(|f| (f as f32 + i as f32) / 100.0)
                    .collect(),
                states: [None, None, None, None, None],
                elapsed_days: None,
                elapsed_seconds: None,
            })
            .collect()
    }

    fn refuse(
        code: i32,
    ) -> impl FnOnce(&Params, &[f32], &[u32], &mut [f32]) -> Result<(), BridgeError> {
        move |_, _, _, _| {
            Err(BridgeError {
                code,
                message: "refused".to_string(),
            })
        }
    }

    #[test]
    fn background_refusal_scores_on_the_cpu() {
        let bundle = bundle();
        let metal = MetalBackend::new(&bundle).unwrap_or_else(|e| panic!("{e}"));
        let cpu = CpuBackend::new(&bundle).unwrap_or_else(|e| panic!("{e}"));
        let rows = rows();
        let refused = metal
            .score_with(&rows, refuse(ERR_NOT_PERMITTED))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(refused, cpu.score(&rows).unwrap_or_else(|e| panic!("{e}")));
        // The next foreground batch runs on the GPU again.
        let gpu = metal.score(&rows).unwrap_or_else(|e| panic!("{e}"));
        assert!(crate::max_abs_diff(&gpu, &refused) <= crate::METAL_CPU_TOLERANCE);
    }

    #[test]
    fn other_dispatch_failures_stay_errors() {
        let metal = MetalBackend::new(&bundle()).unwrap_or_else(|e| panic!("{e}"));
        let err = metal.score_with(&rows(), refuse(5));
        assert!(matches!(err, Err(MataError::InvalidInput(_))), "{err:?}");
    }
}

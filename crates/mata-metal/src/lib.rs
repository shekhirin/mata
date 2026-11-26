#![deny(unsafe_op_in_unsafe_fn)]

//! Apple Metal GPU `ComputeBackend` for `mata-scheduler`.
//!
//! The kernel (`rwkv.metal`) runs the anki-rwkv small model's query forward pass, one
//! thread per card. It is compiled at runtime with `newLibraryWithSource:` (fast math off)
//! and reads the model from `MTLResourceStorageModeShared` buffers uploaded once. On
//! non-Apple targets the crate builds a stub whose constructor reports the device missing.

#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(target_vendor = "apple")]
mod ffi;

#[cfg(target_vendor = "apple")]
pub use apple::MetalBackend;

#[cfg(not(target_vendor = "apple"))]
mod stub;
#[cfg(not(target_vendor = "apple"))]
pub use stub::MetalBackend;

/// Parity tolerance against the CPU backend. GPU `exp`/`log`/`tanh` differ from the CPU in the
/// last bits; measured differences on the release models are below 5e-7.
pub const METAL_CPU_TOLERANCE: f32 = 1e-5;

/// Largest absolute difference between two output sets over R, button probabilities and the
/// curve evaluated at `probe_seconds` (parity check helper).
pub fn max_abs_diff(
    a: &[mata_scheduler::QueryOutput],
    b: &[mata_scheduler::QueryOutput],
    probe_seconds: &[f32],
) -> f32 {
    assert_eq!(a.len(), b.len());
    let mut max = 0.0_f32;
    for (x, y) in a.iter().zip(b) {
        assert_eq!(x.card_id, y.card_id);
        max = max.max((x.retrievability - y.retrievability).abs());
        for (p, q) in x.button_probabilities.iter().zip(&y.button_probabilities) {
            max = max.max((p - q).abs());
        }
        for &t in probe_seconds {
            max = max.max((x.curve.predict(t) - y.curve.predict(t)).abs());
        }
    }
    max
}

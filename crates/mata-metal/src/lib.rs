#![deny(unsafe_op_in_unsafe_fn)]

//! Apple Metal GPU `ComputeBackend` for `mata-scheduler`.
//!
//! The kernel (`rwkv.metal`) is compiled at runtime with `newLibraryWithSource:` (fast math
//! off) and reads weights from `MTLResourceStorageModeShared` buffers uploaded once. On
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

/// Largest absolute `R` difference between two prediction sets (parity check helper).
pub fn max_abs_diff(a: &[mata_scheduler::Prediction], b: &[mata_scheduler::Prediction]) -> f32 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .map(|(x, y)| (x.retrievability - y.retrievability).abs())
        .fold(0.0_f32, f32::max)
}

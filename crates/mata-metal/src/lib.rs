#![deny(unsafe_op_in_unsafe_fn)]

//! Apple Metal GPU compute backend for `mata-scheduler` (stub; M2 implements the Objective-C ARC bridge).

/// Returns whether a Metal GPU compute device is available in this build.
pub fn metal_available() -> bool {
    false
}

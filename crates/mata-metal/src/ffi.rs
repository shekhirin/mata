//! The only `unsafe` in Mata outside generated code: the C ABI to `bridge.m`.
#![allow(unsafe_code)]

use std::ffi::{c_char, c_void};

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Tensor {
    pub kind: u32,
    pub rows: u32,
    pub cols: u32,
    pub rank: u32,
    pub offset_a: u32,
    pub offset_b: u32,
    pub scale: f32,
    pub zero_point: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Params {
    pub cards: u32,
    pub d_model: u32,
    pub n_layer: u32,
    pub head_tensor: u32,
    pub has_states: u32,
    pub basis_offset: u32,
    pub scratch_stride: u32,
    pub pad: u32,
    pub stability_log_range: f32,
    pub decay_min: f32,
    pub decay_max: f32,
    pub stability_retention: f32,
    pub rms_epsilon: f32,
}

pub const KIND_F32: u32 = 0;
pub const KIND_INT8: u32 = 1;
pub const KIND_T24: u32 = 2;

pub const OK: i32 = 0;
pub const ERR_NO_DEVICE: i32 = 1;
pub const ERR_BUFFER_TOO_LARGE: i32 = 6;

const ERR_CAP: usize = 512;

unsafe extern "C" {
    fn mata_metal_create(
        shader_source: *const c_char,
        shader_len: usize,
        tensors: *const Tensor,
        tensor_count: usize,
        fbuf: *const f32,
        fbuf_len: usize,
        qbuf: *const i8,
        qbuf_len: usize,
        out_ctx: *mut *mut c_void,
        err: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn mata_metal_predict(
        ctx: *mut c_void,
        params: *const Params,
        states: *const f32,
        states_len: usize,
        elapsed: *const f32,
        out: *mut f32,
        out_len: usize,
        err: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn mata_metal_destroy(ctx: *mut c_void);
}

/// Owned retained `MataMetalContext`; released exactly once on drop.
pub struct Context {
    raw: *mut c_void,
}

pub struct BridgeError {
    pub code: i32,
    pub message: String,
}

fn message(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

impl Context {
    pub fn create(
        shader: &str,
        tensors: &[Tensor],
        fbuf: &[f32],
        qbuf: &[i8],
    ) -> Result<Self, BridgeError> {
        let mut raw: *mut c_void = std::ptr::null_mut();
        let mut err = [0_u8; ERR_CAP];
        // SAFETY: every pointer/length pair comes from a live slice for the duration of the
        // call; the bridge copies the data into its own buffers and only writes `raw` and at
        // most `ERR_CAP` bytes of `err`.
        let code = unsafe {
            mata_metal_create(
                shader.as_ptr().cast(),
                shader.len(),
                tensors.as_ptr(),
                tensors.len(),
                fbuf.as_ptr(),
                fbuf.len(),
                qbuf.as_ptr(),
                qbuf.len(),
                &mut raw,
                err.as_mut_ptr().cast(),
                ERR_CAP,
            )
        };
        if code != OK {
            assert!(raw.is_null());
            return Err(BridgeError {
                code,
                message: message(&err),
            });
        }
        assert!(!raw.is_null());
        Ok(Self { raw })
    }

    /// Runs the kernel; `states` is empty when `params.has_states == 0`.
    pub fn predict(
        &self,
        params: &Params,
        states: &[f32],
        elapsed: &[f32],
        out: &mut [f32],
    ) -> Result<(), BridgeError> {
        assert_eq!(elapsed.len(), params.cards as usize);
        assert_eq!(out.len(), elapsed.len() * 3);
        if params.has_states == 0 {
            assert!(states.is_empty());
        }
        let mut err = [0_u8; ERR_CAP];
        // SAFETY: `self.raw` is a live context created by `mata_metal_create`; slices are valid
        // for their lengths and `out` is writable for `out.len()` floats. The bridge only reads
        // context state and MTLCommandQueue is thread-safe, so shared access is sound.
        let code = unsafe {
            mata_metal_predict(
                self.raw,
                params,
                states.as_ptr(),
                states.len(),
                elapsed.as_ptr(),
                out.as_mut_ptr(),
                out.len(),
                err.as_mut_ptr().cast(),
                ERR_CAP,
            )
        };
        if code != OK {
            return Err(BridgeError {
                code,
                message: message(&err),
            });
        }
        Ok(())
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: `raw` was retained by `mata_metal_create` and is released only here.
        unsafe { mata_metal_destroy(self.raw) }
    }
}

//! The only `unsafe` in Mata outside generated code: the C ABI to `bridge.m`.
#![allow(unsafe_code)]

use std::ffi::{c_char, c_void};

/// Mirrors `MataMetalParams` (bridge.h) and `Params` (rwkv.metal).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Params {
    pub cards: u32,
    pub n_steps: u32,
    pub steps_at: u32,
    pub global_at: u32,
    pub layers_at: u32,
    pub pad: [u32; 3],
}

pub const OK: i32 = 0;
pub const ERR_NO_DEVICE: i32 = 1;
pub const ERR_BUFFER_TOO_LARGE: i32 = 6;
pub const ERR_NOT_PERMITTED: i32 = 7;

const ERR_CAP: usize = 512;

unsafe extern "C" {
    fn mata_metal_create(
        shader_source: *const c_char,
        shader_len: usize,
        weights: *const f32,
        weights_len: usize,
        tables: *const u32,
        tables_len: usize,
        out_ctx: *mut *mut c_void,
        err: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn mata_metal_query(
        ctx: *mut c_void,
        params: *const Params,
        features: *const f32,
        features_len: usize,
        state_index: *const u32,
        state_index_len: usize,
        out: *mut f32,
        out_len: usize,
        err: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn mata_metal_states_reserve(
        ctx: *mut c_void,
        floats: usize,
        err: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn mata_metal_states_write(
        ctx: *mut c_void,
        offset: usize,
        data: *const f32,
        len: usize,
        err: *mut c_char,
        err_cap: usize,
    ) -> i32;

    fn mata_metal_max_buffer_length(ctx: *mut c_void) -> u64;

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

fn check(code: i32, err: &[u8]) -> Result<(), BridgeError> {
    if code == OK {
        Ok(())
    } else {
        Err(BridgeError {
            code,
            message: message(err),
        })
    }
}

impl Context {
    pub fn create(shader: &str, weights: &[f32], tables: &[u32]) -> Result<Self, BridgeError> {
        let mut raw: *mut c_void = std::ptr::null_mut();
        let mut err = [0_u8; ERR_CAP];
        // SAFETY: every pointer/length pair comes from a live slice for the duration of the
        // call; the bridge copies the data into Metal buffers before returning and writes at
        // most `ERR_CAP` bytes (NUL-terminated) into `err`. `raw` is only written on success.
        let code = unsafe {
            mata_metal_create(
                shader.as_ptr().cast(),
                shader.len(),
                weights.as_ptr(),
                weights.len(),
                tables.as_ptr(),
                tables.len(),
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

    pub fn max_buffer_bytes(&self) -> u64 {
        // SAFETY: `self.raw` is a live context created by `mata_metal_create`.
        unsafe { mata_metal_max_buffer_length(self.raw) }
    }

    /// Grows the resident state buffer to at least `floats` floats, keeping its contents.
    pub fn reserve_states(&self, floats: usize) -> Result<(), BridgeError> {
        let mut err = [0_u8; ERR_CAP];
        // SAFETY: `self.raw` is a live context; the bridge writes at most `ERR_CAP` bytes.
        let code = unsafe {
            mata_metal_states_reserve(self.raw, floats, err.as_mut_ptr().cast(), ERR_CAP)
        };
        check(code, &err)
    }

    /// Writes `data` at `offset` floats into the resident state buffer (bounds-checked).
    pub fn write_states(&self, offset: usize, data: &[f32]) -> Result<(), BridgeError> {
        let mut err = [0_u8; ERR_CAP];
        // SAFETY: `self.raw` is a live context and `data` is valid for `data.len()` floats;
        // the bridge rejects ranges outside the reserved buffer before copying.
        let code = unsafe {
            mata_metal_states_write(
                self.raw,
                offset,
                data.as_ptr(),
                data.len(),
                err.as_mut_ptr().cast(),
                ERR_CAP,
            )
        };
        check(code, &err)
    }

    pub fn query(
        &self,
        params: &Params,
        features: &[f32],
        state_index: &[u32],
        out: &mut [f32],
    ) -> Result<(), BridgeError> {
        let cards = params.cards as usize;
        assert_eq!(features.len(), cards * 92);
        assert_eq!(state_index.len(), cards * 5);
        assert_eq!(out.len(), cards * crate::apple::OUT_STRIDE);
        let mut err = [0_u8; ERR_CAP];
        // SAFETY: `self.raw` is a live context; every slice is valid for its length and `out`
        // is writable for `out.len()` floats. The bridge reads the inputs, runs one blocking
        // dispatch, and copies exactly `out.len()` floats back. The kernel indexes the
        // resident states only at offsets from `state_index`, which `apple.rs` assigns
        // inside the reserved buffer.
        let code = unsafe {
            mata_metal_query(
                self.raw,
                params,
                features.as_ptr(),
                features.len(),
                state_index.as_ptr(),
                state_index.len(),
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

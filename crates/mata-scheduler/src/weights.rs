use mata_core::{MataError, MataResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::WeightFormat;

pub const WEIGHT_PACKAGE_MAGIC: &[u8; 8] = b"ANKIRWKV";
pub const WEIGHT_PACKAGE_VERSION: u32 = 1;
pub const WEIGHT_PACKAGE_HEADER_BYTES: usize = 32;
pub const WEIGHT_PACKAGE_TRAILER_BYTES: usize = 4;
pub const WEIGHT_PACKAGE_MIN_BYTES: usize =
    WEIGHT_PACKAGE_HEADER_BYTES + WEIGHT_PACKAGE_TRAILER_BYTES;
pub const WEIGHT_PACKAGE_BYTES_MAX: usize = 64 * 1024 * 1024;
pub const D_MODEL_MAX: usize = 1024;
pub const N_LAYER_MAX: usize = 32;
pub const T24_RANK_MAX: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WeightSummary {
    pub format: WeightFormat,
    pub d_model: u32,
    pub n_layer: u32,
    pub t24_rank: u32,
    pub tensor_count: usize,
    pub model_hash: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WeightMatrix {
    F32 {
        rows: usize,
        cols: usize,
        data: Vec<f32>,
    },
    Int8 {
        rows: usize,
        cols: usize,
        scale: f32,
        zero_point: i32,
        data: Vec<i8>,
    },
    T24 {
        rows: usize,
        cols: usize,
        rank: usize,
        a: Vec<f32>,
        b: Vec<f32>,
    },
}

impl WeightMatrix {
    pub fn rows(&self) -> usize {
        match self {
            Self::F32 { rows, .. } | Self::Int8 { rows, .. } | Self::T24 { rows, .. } => *rows,
        }
    }

    pub fn cols(&self) -> usize {
        match self {
            Self::F32 { cols, .. } | Self::Int8 { cols, .. } | Self::T24 { cols, .. } => *cols,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LayerWeights {
    pub w_r: WeightMatrix,
    pub w_k: WeightMatrix,
    pub w_v: WeightMatrix,
    pub w_ffn: WeightMatrix,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WeightPackage {
    format: WeightFormat,
    d_model: usize,
    n_layer: usize,
    t24_rank: usize,
    model_hash: String,
    layers: Vec<LayerWeights>,
    head_instant: WeightMatrix,
    head_curve: WeightMatrix,
}

impl WeightPackage {
    pub fn from_bytes(bytes: &[u8]) -> MataResult<Self> {
        if bytes.len() > WEIGHT_PACKAGE_BYTES_MAX {
            return Err(MataError::BoundExceeded {
                name: "weight_package_bytes",
                limit: WEIGHT_PACKAGE_BYTES_MAX,
            });
        }
        if bytes.len() < WEIGHT_PACKAGE_MIN_BYTES {
            return Err(MataError::InvalidInput(format!(
                "weight package too short: {} bytes (minimum {})",
                bytes.len(),
                WEIGHT_PACKAGE_MIN_BYTES
            )));
        }
        if &bytes[0..8] != WEIGHT_PACKAGE_MAGIC {
            return Err(MataError::InvalidInput(
                "invalid weight package magic (expected ANKIRWKV)".to_string(),
            ));
        }

        let version = read_u32_le(bytes, 8)?;
        if version != WEIGHT_PACKAGE_VERSION {
            return Err(MataError::InvalidInput(format!(
                "unsupported weight package version {version} (expected {WEIGHT_PACKAGE_VERSION})"
            )));
        }

        // Verify IEEE CRC-32 before allocating tensor buffers.
        let body_len = bytes.len() - WEIGHT_PACKAGE_TRAILER_BYTES;
        let expected_crc = read_u32_le(bytes, body_len)?;
        let actual_crc = crc32_ieee(&bytes[..body_len]);
        if expected_crc != actual_crc {
            return Err(MataError::InvalidInput(format!(
                "weight package CRC-32 mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            )));
        }

        let format = parse_format(read_u32_le(bytes, 12)?)?;
        let d_model = read_u32_le(bytes, 16)? as usize;
        let n_layer = read_u32_le(bytes, 20)? as usize;
        let t24_rank = read_u32_le(bytes, 24)? as usize;
        let tensor_count = read_u32_le(bytes, 28)? as usize;

        validate_header_dims(d_model, n_layer, t24_rank)?;
        if tensor_count != tensor_count_for(n_layer) {
            return Err(MataError::InvalidInput(format!(
                "tensor_count {tensor_count} does not match n_layer={n_layer} (expected {})",
                tensor_count_for(n_layer)
            )));
        }

        let payload = &bytes[WEIGHT_PACKAGE_HEADER_BYTES..body_len];
        let model_hash = sha256_hex(bytes);
        let package = parse_payload(payload, format, d_model, n_layer, t24_rank, model_hash)?;
        assert_eq!(package.layers.len(), n_layer);
        Ok(package)
    }

    pub fn to_structured_bytes(&self) -> Vec<u8> {
        let tensor_count = tensor_count_for(self.n_layer);
        let mut out = Vec::new();
        out.extend_from_slice(WEIGHT_PACKAGE_MAGIC);
        out.extend_from_slice(&WEIGHT_PACKAGE_VERSION.to_le_bytes());
        let fmt_tag: u32 = match self.format {
            WeightFormat::F32 => 0,
            WeightFormat::Int8 => 1,
            WeightFormat::T24 => 2,
        };
        out.extend_from_slice(&fmt_tag.to_le_bytes());
        out.extend_from_slice(&(self.d_model as u32).to_le_bytes());
        out.extend_from_slice(&(self.n_layer as u32).to_le_bytes());
        out.extend_from_slice(&(self.t24_rank as u32).to_le_bytes());
        out.extend_from_slice(&(tensor_count as u32).to_le_bytes());

        for layer in &self.layers {
            encode_matrix(&layer.w_r, &mut out);
            encode_matrix(&layer.w_k, &mut out);
            encode_matrix(&layer.w_v, &mut out);
            encode_matrix(&layer.w_ffn, &mut out);
        }
        encode_matrix(&self.head_instant, &mut out);
        encode_matrix(&self.head_curve, &mut out);

        let crc = crc32_ieee(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    pub fn summary(&self) -> WeightSummary {
        WeightSummary {
            format: self.format,
            d_model: self.d_model as u32,
            n_layer: self.n_layer as u32,
            t24_rank: self.t24_rank as u32,
            tensor_count: tensor_count_for(self.n_layer),
            model_hash: self.model_hash.clone(),
        }
    }

    pub fn format(&self) -> WeightFormat {
        self.format
    }

    pub fn d_model(&self) -> usize {
        self.d_model
    }

    pub fn n_layer(&self) -> usize {
        self.n_layer
    }

    pub fn t24_rank(&self) -> usize {
        self.t24_rank
    }

    pub fn model_hash(&self) -> &str {
        &self.model_hash
    }

    pub fn layers(&self) -> &[LayerWeights] {
        &self.layers
    }

    pub fn head_instant(&self) -> &WeightMatrix {
        &self.head_instant
    }

    pub fn head_curve(&self) -> &WeightMatrix {
        &self.head_curve
    }
}

/// Four `d_model x d_model` tensors per layer (receptance, key, value, channel-mix) followed
/// by the `RWKV-Instant` and `RWKV-Curve` heads (`d_model x 2` each).
fn tensor_count_for(n_layer: usize) -> usize {
    n_layer * 4 + 2
}

pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320_u32 & mask);
        }
    }
    !crc
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for &b in digest.as_slice() {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn validate_header_dims(d_model: usize, n_layer: usize, t24_rank: usize) -> MataResult<()> {
    if d_model == 0 || d_model > D_MODEL_MAX {
        return Err(MataError::InvalidInput(format!(
            "d_model {d_model} out of valid range 1..={D_MODEL_MAX}"
        )));
    }
    if n_layer == 0 || n_layer > N_LAYER_MAX {
        return Err(MataError::InvalidInput(format!(
            "n_layer {n_layer} out of valid range 1..={N_LAYER_MAX}"
        )));
    }
    if t24_rank > T24_RANK_MAX {
        return Err(MataError::InvalidInput(format!(
            "t24_rank {t24_rank} exceeds limit {T24_RANK_MAX}"
        )));
    }
    Ok(())
}

fn parse_format(fmt_tag: u32) -> MataResult<WeightFormat> {
    match fmt_tag {
        0 => Ok(WeightFormat::F32),
        1 => Ok(WeightFormat::Int8),
        2 => Ok(WeightFormat::T24),
        other => Err(MataError::InvalidInput(format!(
            "unknown weight format tag {other}"
        ))),
    }
}

fn parse_payload(
    payload: &[u8],
    format: WeightFormat,
    d_model: usize,
    n_layer: usize,
    t24_rank: usize,
    model_hash: String,
) -> MataResult<WeightPackage> {
    if format == WeightFormat::T24 && t24_rank == 0 {
        return Err(MataError::InvalidInput(
            "t24_rank must be >= 1 for T24 weights".to_string(),
        ));
    }

    let mut cursor = 0usize;
    let mut layers = Vec::with_capacity(n_layer);
    for _ in 0..n_layer {
        let w_r = decode_matrix(payload, &mut cursor, format, d_model, d_model)?;
        let w_k = decode_matrix(payload, &mut cursor, format, d_model, d_model)?;
        let w_v = decode_matrix(payload, &mut cursor, format, d_model, d_model)?;
        let w_ffn = decode_matrix(payload, &mut cursor, format, d_model, d_model)?;
        layers.push(LayerWeights {
            w_r,
            w_k,
            w_v,
            w_ffn,
        });
    }

    let head_instant = decode_matrix(payload, &mut cursor, format, d_model, 2)?;
    let head_curve = decode_matrix(payload, &mut cursor, format, d_model, 2)?;

    if cursor != payload.len() {
        return Err(MataError::InvalidInput(format!(
            "trailing bytes in weight payload: consumed {cursor} of {} bytes",
            payload.len()
        )));
    }

    Ok(WeightPackage {
        format,
        d_model,
        n_layer,
        t24_rank,
        model_hash,
        layers,
        head_instant,
        head_curve,
    })
}

fn decode_matrix(
    payload: &[u8],
    cursor: &mut usize,
    format: WeightFormat,
    expected_rows: usize,
    expected_cols: usize,
) -> MataResult<WeightMatrix> {
    let rows = read_u32_le(payload, *cursor)? as usize;
    let cols = read_u32_le(payload, *cursor + 4)? as usize;
    *cursor += 8;

    if rows != expected_rows || cols != expected_cols {
        return Err(MataError::InvalidInput(format!(
            "tensor shape mismatch: got ({rows}, {cols}), expected ({expected_rows}, {expected_cols})"
        )));
    }

    let elem_count = rows
        .checked_mul(cols)
        .ok_or_else(|| MataError::InvalidInput("tensor element count overflow".to_string()))?;

    match format {
        WeightFormat::F32 => {
            let data = read_f32_vec(payload, cursor, elem_count)?;
            Ok(WeightMatrix::F32 { rows, cols, data })
        }
        WeightFormat::Int8 => {
            let scale = read_f32_le(payload, *cursor)?;
            let zero_point = read_i32_le(payload, *cursor + 4)?;
            *cursor += 8;
            if !scale.is_finite() || scale <= 0.0 {
                return Err(MataError::InvalidInput(format!(
                    "invalid Int8 scale {scale} (must be finite and > 0)"
                )));
            }
            let bytes = take_slice(payload, cursor, elem_count)?;
            let data: Vec<i8> = bytes.iter().map(|&b| b as i8).collect();
            Ok(WeightMatrix::Int8 {
                rows,
                cols,
                scale,
                zero_point,
                data,
            })
        }
        WeightFormat::T24 => {
            let rank = read_u32_le(payload, *cursor)? as usize;
            *cursor += 4;
            if rank == 0 || rank > rows.min(cols) || rank > T24_RANK_MAX {
                return Err(MataError::InvalidInput(format!(
                    "invalid T24 rank {rank} for shape ({rows}, {cols})"
                )));
            }
            let a = read_f32_vec(payload, cursor, rows * rank)?;
            let b = read_f32_vec(payload, cursor, rank * cols)?;
            Ok(WeightMatrix::T24 {
                rows,
                cols,
                rank,
                a,
                b,
            })
        }
    }
}

fn encode_matrix(mat: &WeightMatrix, out: &mut Vec<u8>) {
    match mat {
        WeightMatrix::F32 { rows, cols, data } => {
            out.extend_from_slice(&(*rows as u32).to_le_bytes());
            out.extend_from_slice(&(*cols as u32).to_le_bytes());
            for &v in data {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        WeightMatrix::Int8 {
            rows,
            cols,
            scale,
            zero_point,
            data,
        } => {
            out.extend_from_slice(&(*rows as u32).to_le_bytes());
            out.extend_from_slice(&(*cols as u32).to_le_bytes());
            out.extend_from_slice(&scale.to_le_bytes());
            out.extend_from_slice(&zero_point.to_le_bytes());
            for &q in data {
                out.push(q as u8);
            }
        }
        WeightMatrix::T24 {
            rows,
            cols,
            rank,
            a,
            b,
        } => {
            out.extend_from_slice(&(*rows as u32).to_le_bytes());
            out.extend_from_slice(&(*cols as u32).to_le_bytes());
            out.extend_from_slice(&(*rank as u32).to_le_bytes());
            for &v in a {
                out.extend_from_slice(&v.to_le_bytes());
            }
            for &v in b {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
}

fn read_u32_le(bytes: &[u8], offset: usize) -> MataResult<u32> {
    let end = offset.checked_add(4).ok_or_else(|| {
        MataError::InvalidInput("unexpected integer overflow in weight offset".to_string())
    })?;
    let slice = bytes.get(offset..end).ok_or_else(|| {
        MataError::InvalidInput(format!(
            "truncated weight package at offset {offset} (need 4 bytes, len={})",
            bytes.len()
        ))
    })?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_i32_le(bytes: &[u8], offset: usize) -> MataResult<i32> {
    Ok(read_u32_le(bytes, offset)? as i32)
}

fn read_f32_le(bytes: &[u8], offset: usize) -> MataResult<f32> {
    Ok(f32::from_bits(read_u32_le(bytes, offset)?))
}

fn take_slice<'a>(bytes: &'a [u8], cursor: &mut usize, len: usize) -> MataResult<&'a [u8]> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| MataError::InvalidInput("weight payload offset overflow".to_string()))?;
    let slice = bytes.get(*cursor..end).ok_or_else(|| {
        MataError::InvalidInput(format!(
            "truncated weight payload: needed {len} bytes at offset {}, len={}",
            *cursor,
            bytes.len()
        ))
    })?;
    *cursor = end;
    Ok(slice)
}

fn read_f32_vec(bytes: &[u8], cursor: &mut usize, count: usize) -> MataResult<Vec<f32>> {
    let byte_len = count
        .checked_mul(4)
        .ok_or_else(|| MataError::InvalidInput("f32 byte length overflow".to_string()))?;
    let raw = take_slice(bytes, cursor, byte_len)?;
    let mut out = Vec::with_capacity(count);
    for chunk in raw.as_chunks::<4>().0 {
        let val = f32::from_le_bytes(*chunk);
        if !val.is_finite() {
            return Err(MataError::InvalidInput(
                "weight package contains non-finite float (NaN or Inf)".to_string(),
            ));
        }
        out.push(val);
    }
    Ok(out)
}

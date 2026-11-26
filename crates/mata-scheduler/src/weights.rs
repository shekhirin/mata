//! Parser for `anki-rwkv` export weight files (`weights.f32.bin`, `weights.int8.bin`).
//!
//! Layout (little-endian): magic, `u32` tensor count, then per tensor a `u16`-length UTF-8
//! name, (int8 only) a `u8` encoding, a `u8` rank, `rank` × `u32` dims, and the values.
//! Encoding 0 is raw `f32`; encoding 1 (rank 2 only) is one positive `f32` scale per row
//! followed by `i8` codes in `[-127, 127]`, decoded as `code * scale`.

use std::collections::BTreeMap;

use mata_core::{MataError, MataResult};
use serde::{Deserialize, Serialize};

const MAGIC_F32: &[u8] = b"ARWKVWEIGHTS1";
const MAGIC_INT8: &[u8] = b"ARWKVWEIGHTS8PC1";

/// Largest weight file Mata accepts. The biggest released export (the big model) is ~13 MiB;
/// 64 MiB leaves room for future sizes while bounding allocation from untrusted input.
pub const WEIGHT_FILE_BYTES_MAX: usize = 64 * 1024 * 1024;

/// Storage precision of an export weight file. Both decode to the same `f32` math.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum WeightPrecision {
    F32,
    Int8,
}

impl WeightPrecision {
    /// File name of this precision inside an export bundle directory.
    pub fn file_name(self) -> &'static str {
        match self {
            WeightPrecision::F32 => "weights.f32.bin",
            WeightPrecision::Int8 => "weights.int8.bin",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Tensor {
    pub(crate) shape: Vec<usize>,
    pub(crate) values: Vec<f32>,
}

/// Every named tensor of one weight file, decoded to `f32`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WeightMap {
    pub(crate) precision: WeightPrecision,
    pub(crate) tensors: BTreeMap<String, Tensor>,
}

fn invalid(msg: impl Into<String>) -> MataError {
    MataError::InvalidInput(format!("RWKV weights: {}", msg.into()))
}

struct Cursor<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    fn bytes(&mut self, len: usize) -> MataResult<&'a [u8]> {
        let end = self
            .offset
            .checked_add(len)
            .ok_or_else(|| invalid("offset overflow"))?;
        let bytes = self
            .data
            .get(self.offset..end)
            .ok_or_else(|| invalid(format!("file ended early at byte {}", self.offset)))?;
        self.offset = end;
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> MataResult<[u8; N]> {
        let mut out = [0; N];
        out.copy_from_slice(self.bytes(N)?);
        Ok(out)
    }

    fn u8(&mut self) -> MataResult<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> MataResult<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> MataResult<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn f32(&mut self) -> MataResult<f32> {
        Ok(f32::from_le_bytes(self.array()?))
    }
}

impl WeightMap {
    pub(crate) fn parse(data: &[u8]) -> MataResult<Self> {
        if data.len() > WEIGHT_FILE_BYTES_MAX {
            return Err(MataError::BoundExceeded {
                name: "rwkv_weight_file_bytes",
                limit: WEIGHT_FILE_BYTES_MAX,
            });
        }
        let precision = if data.starts_with(MAGIC_INT8) {
            WeightPrecision::Int8
        } else if data.starts_with(MAGIC_F32) {
            WeightPrecision::F32
        } else {
            return Err(invalid("unknown file magic"));
        };
        let mut cursor = Cursor { data, offset: 0 };
        cursor.bytes(match precision {
            WeightPrecision::F32 => MAGIC_F32.len(),
            WeightPrecision::Int8 => MAGIC_INT8.len(),
        })?;

        let count = cursor.u32()? as usize;
        let mut tensors = BTreeMap::new();
        for _ in 0..count {
            let name_len = usize::from(cursor.u16()?);
            let name = std::str::from_utf8(cursor.bytes(name_len)?)
                .map_err(|_| invalid("tensor name is not UTF-8"))?
                .to_string();
            let encoding = match precision {
                WeightPrecision::F32 => 0,
                WeightPrecision::Int8 => cursor.u8()?,
            };
            let rank = usize::from(cursor.u8()?);
            let mut shape = Vec::with_capacity(rank);
            let mut len = 1_usize;
            for _ in 0..rank {
                let dim = cursor.u32()? as usize;
                len = len
                    .checked_mul(dim)
                    .ok_or_else(|| invalid(format!("tensor {name} is too large")))?;
                shape.push(dim);
            }
            // Every value takes at least one byte, so a length beyond the remaining input is
            // malformed; checking first keeps allocation bounded by the file size.
            if len > data.len() - cursor.offset {
                return Err(invalid(format!("tensor {name} exceeds the file")));
            }
            let values = match encoding {
                0 => (0..len).map(|_| cursor.f32()).collect::<MataResult<Vec<_>>>()?,
                1 if rank == 2 && shape[0] > 0 && shape[1] > 0 => {
                    let scales = (0..shape[0])
                        .map(|_| cursor.f32())
                        .collect::<MataResult<Vec<_>>>()?;
                    if let Some(row) = scales.iter().position(|s| !s.is_finite() || *s <= 0.0) {
                        return Err(invalid(format!("tensor {name} row {row} has invalid scale")));
                    }
                    let codes = cursor.bytes(len)?;
                    let mut values = Vec::with_capacity(len);
                    for (index, &byte) in codes.iter().enumerate() {
                        let code = i8::from_le_bytes([byte]);
                        if code == i8::MIN {
                            return Err(invalid(format!("tensor {name} has code -128")));
                        }
                        values.push(f32::from(code) * scales[index / shape[1]]);
                    }
                    values
                }
                other => {
                    return Err(invalid(format!(
                        "tensor {name} has unsupported encoding {other}"
                    )));
                }
            };
            if let Some(index) = values.iter().position(|v| !v.is_finite()) {
                return Err(invalid(format!("tensor {name} value {index} is not finite")));
            }
            if tensors.insert(name.clone(), Tensor { shape, values }).is_some() {
                return Err(invalid(format!("duplicate tensor {name}")));
            }
        }
        if cursor.offset != data.len() {
            return Err(invalid("trailing bytes after the last tensor"));
        }
        Ok(Self { precision, tensors })
    }

    pub(crate) fn parameter_count(&self) -> usize {
        self.tensors.values().map(|t| t.values.len()).sum()
    }

    pub(crate) fn tensor(&self, name: &str, shape: &[usize]) -> MataResult<&Tensor> {
        let tensor = self
            .tensors
            .get(name)
            .ok_or_else(|| invalid(format!("missing tensor {name}")))?;
        if tensor.shape != shape {
            return Err(invalid(format!(
                "tensor {name} has shape {:?}, expected {shape:?}",
                tensor.shape
            )));
        }
        Ok(tensor)
    }

    /// A tensor whose shape the reference does not pin (lerp tables, bonus), checked by length.
    pub(crate) fn values(&self, name: &str, len: usize) -> MataResult<Vec<f32>> {
        let tensor = self
            .tensors
            .get(name)
            .ok_or_else(|| invalid(format!("missing tensor {name}")))?;
        if tensor.values.len() != len {
            return Err(invalid(format!(
                "tensor {name} has {} values, expected {len}",
                tensor.values.len()
            )));
        }
        Ok(tensor.values.clone())
    }

    pub(crate) fn has_prefix(&self, prefix: &str) -> bool {
        self.tensors
            .range(prefix.to_string()..)
            .next()
            .is_some_and(|(name, _)| name.starts_with(prefix))
    }
}

#[cfg(test)]
pub(crate) mod encode {
    //! Writers for the export format, used to build small synthetic bundles in tests.
    use super::*;

    pub(crate) fn f32_file(tensors: &BTreeMap<String, Tensor>) -> Vec<u8> {
        let mut out = MAGIC_F32.to_vec();
        out.extend((tensors.len() as u32).to_le_bytes());
        for (name, tensor) in tensors {
            out.extend((name.len() as u16).to_le_bytes());
            out.extend(name.as_bytes());
            out.push(tensor.shape.len() as u8);
            for dim in &tensor.shape {
                out.extend((*dim as u32).to_le_bytes());
            }
            for value in &tensor.values {
                out.extend(value.to_le_bytes());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unknown_magic_and_trailing_bytes() {
        assert!(WeightMap::parse(b"ANKIRWKV\x01\0\0\0").is_err());
        let mut tensors = BTreeMap::new();
        tensors.insert(
            "x".to_string(),
            Tensor {
                shape: vec![2],
                values: vec![1.0, 2.0],
            },
        );
        let mut file = encode::f32_file(&tensors);
        let parsed = WeightMap::parse(&file).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(parsed.parameter_count(), 2);
        file.push(0);
        assert!(WeightMap::parse(&file).is_err());
    }

    #[test]
    fn decodes_int8_rows_with_scales() {
        let mut file = MAGIC_INT8.to_vec();
        file.extend(1u32.to_le_bytes());
        file.extend(1u16.to_le_bytes());
        file.push(b'w');
        file.push(1); // encoding
        file.push(2); // rank
        file.extend(2u32.to_le_bytes());
        file.extend(2u32.to_le_bytes());
        file.extend(0.5f32.to_le_bytes());
        file.extend(0.25f32.to_le_bytes());
        file.extend([2u8, 254u8, 4u8, 0u8]); // 2, -2, 4, 0
        let parsed = WeightMap::parse(&file).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(parsed.precision, WeightPrecision::Int8);
        assert_eq!(parsed.tensors["w"].values, vec![1.0, -1.0, 1.0, 0.0]);
        let last = file.len() - 1;
        file[last] = 0x80; // -128 is reserved
        assert!(WeightMap::parse(&file).is_err());
    }
}

//! Scalar kernels whose rounding matches the reference `anki-rwkv` engine.
//!
//! The reference runs its single-review path through aarch64 NEON kernels built from fused
//! multiply-adds in a fixed lane order. Mata reproduces that order with `f32::mul_add`, which
//! is correctly rounded on every target, so on Apple Silicon the CPU forward pass is
//! bit-identical to the reference and elsewhere it differs only by summation order.

/// Dot product in the reference's NEON order: sixteen FMA lanes (four 4-lane accumulators),
/// lane-wise `(acc0 + acc1) + (acc2 + acc3)`, further 4-lane FMA blocks, a pairwise horizontal
/// add, then a sequential scalar tail.
pub(crate) fn dot(left: &[f32], right: &[f32]) -> f32 {
    assert_eq!(left.len(), right.len(), "dot operands differ in length");
    let len = left.len();
    let mut acc = [[0.0_f32; 4]; 4];
    let mut offset = 0;
    while offset + 16 <= len {
        for (block, lanes) in acc.iter_mut().enumerate() {
            for (lane, value) in lanes.iter_mut().enumerate() {
                let index = offset + 4 * block + lane;
                *value = left[index].mul_add(right[index], *value);
            }
        }
        offset += 16;
    }
    let mut lanes = [0.0_f32; 4];
    for (lane, value) in lanes.iter_mut().enumerate() {
        *value = (acc[0][lane] + acc[1][lane]) + (acc[2][lane] + acc[3][lane]);
    }
    while offset + 4 <= len {
        for (lane, value) in lanes.iter_mut().enumerate() {
            let index = offset + lane;
            *value = left[index].mul_add(right[index], *value);
        }
        offset += 4;
    }
    let mut sum = (lanes[0] + lanes[1]) + (lanes[2] + lanes[3]);
    while offset < len {
        sum += left[offset] * right[offset];
        offset += 1;
    }
    sum
}

/// Dense affine layer stored column-major (`weight_by_input[column * output + row]`), the
/// layout the reference kernels stream over.
#[derive(Debug, Clone)]
pub(crate) struct Linear {
    pub(crate) input: usize,
    pub(crate) output: usize,
    pub(crate) weight_by_input: Vec<f32>,
    pub(crate) bias: Option<Vec<f32>>,
}

impl Linear {
    /// Builds a layer from a row-major `[output, input]` PyTorch weight.
    pub(crate) fn from_row_major(
        input: usize,
        output: usize,
        weight: &[f32],
        bias: Option<Vec<f32>>,
    ) -> Self {
        assert_eq!(weight.len(), input * output, "linear weight size mismatch");
        if let Some(bias) = &bias {
            assert_eq!(bias.len(), output, "linear bias size mismatch");
        }
        let mut weight_by_input = vec![0.0; weight.len()];
        for row in 0..output {
            for column in 0..input {
                weight_by_input[column * output + row] = weight[row * input + column];
            }
        }
        Self {
            input,
            output,
            weight_by_input,
            bias,
        }
    }

    pub(crate) fn zero(input: usize, output: usize, bias: bool) -> Self {
        Self {
            input,
            output,
            weight_by_input: vec![0.0; input * output],
            bias: bias.then(|| vec![0.0; output]),
        }
    }

    pub(crate) fn apply(&self, input: &[f32]) -> Vec<f32> {
        let mut out = vec![0.0; self.output];
        self.apply_into(input, &mut out);
        out
    }

    /// Each output starts from its bias and accumulates ascending input columns, skipping
    /// zero inputs. Outputs inside whole 4-lane tiles use FMA; the remainder uses a separate
    /// multiply and add, exactly like the reference NEON microkernel's scalar tail.
    pub(crate) fn apply_into(&self, input: &[f32], out: &mut [f32]) {
        assert_eq!(input.len(), self.input, "linear input length mismatch");
        assert_eq!(out.len(), self.output, "linear output length mismatch");
        match &self.bias {
            Some(bias) => out.copy_from_slice(bias),
            None => out.fill(0.0),
        }
        let fused = self.output - self.output % 4;
        for (column, &scale) in input.iter().enumerate() {
            if scale == 0.0 {
                continue;
            }
            let weights = &self.weight_by_input[column * self.output..(column + 1) * self.output];
            for (value, &weight) in out[..fused].iter_mut().zip(&weights[..fused]) {
                *value = weight.mul_add(scale, *value);
            }
            for (value, &weight) in out[fused..].iter_mut().zip(&weights[fused..]) {
                *value += weight * scale;
            }
        }
    }
}

/// Layer norm (`groups == 1`) or group norm over equal contiguous groups.
#[derive(Debug, Clone)]
pub(crate) struct Norm {
    pub(crate) groups: usize,
    pub(crate) eps: f32,
    pub(crate) weight: Vec<f32>,
    pub(crate) bias: Vec<f32>,
}

impl Norm {
    pub(crate) fn dim(&self) -> usize {
        self.weight.len()
    }

    pub(crate) fn apply(&self, input: &[f32]) -> Vec<f32> {
        let dim = self.dim();
        assert_eq!(input.len(), dim, "norm input length mismatch");
        let group_size = dim / self.groups;
        let mut out = vec![0.0; dim];
        for group in 0..self.groups {
            let start = group * group_size;
            let end = start + group_size;
            let values = &input[start..end];
            let mean = values.iter().sum::<f32>() / group_size as f32;
            let variance = values
                .iter()
                .map(|value| {
                    let diff = value - mean;
                    diff * diff
                })
                .sum::<f32>()
                / group_size as f32;
            let scale = (variance + self.eps).sqrt().recip();
            for index in start..end {
                out[index] = (input[index] - mean) * scale * self.weight[index] + self.bias[index];
            }
        }
        out
    }
}

pub(crate) fn sigmoid(value: f32) -> f32 {
    if value >= 0.0 {
        1.0 / (1.0 + (-value).exp())
    } else {
        let exp = value.exp();
        exp / (1.0 + exp)
    }
}

pub(crate) fn sigmoid_in_place(values: &mut [f32]) {
    for value in values {
        *value = sigmoid(*value);
    }
}

pub(crate) fn silu_in_place(values: &mut [f32]) {
    for value in values {
        *value *= sigmoid(*value);
    }
}

pub(crate) fn relu_in_place(values: &mut [f32]) {
    for value in values {
        *value = value.max(0.0);
    }
}

/// PyTorch's default softplus (`threshold = 20`).
pub(crate) fn softplus(value: f32) -> f32 {
    if value > 20.0 {
        value
    } else if value < -20.0 {
        value.exp()
    } else {
        value.exp().ln_1p()
    }
}

pub(crate) fn softmax(input: &[f32]) -> Vec<f32> {
    let max = input.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut out: Vec<f32> = input.iter().map(|value| (value - max).exp()).collect();
    let sum = out.iter().sum::<f32>();
    for value in &mut out {
        *value /= sum;
    }
    out
}

pub(crate) fn lerp(start: f32, end: f32, weight: f32) -> f32 {
    start + weight * (end - start)
}

/// L2-normalises each `head_size` slice (PyTorch `F.normalize`, eps `1e-12`).
pub(crate) fn normalize_heads_in_place(values: &mut [f32], head_size: usize) {
    for head in values.chunks_exact_mut(head_size) {
        let norm = head
            .iter()
            .map(|value| value * value)
            .sum::<f32>()
            .sqrt()
            .max(1e-12);
        for value in head {
            *value /= norm;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_matches_naive_sum_closely() {
        let left: Vec<f32> = (0..37).map(|i| (i as f32 * 0.37).sin()).collect();
        let right: Vec<f32> = (0..37).map(|i| (i as f32 * 0.11).cos()).collect();
        let naive: f64 = left
            .iter()
            .zip(&right)
            .map(|(a, b)| f64::from(*a) * f64::from(*b))
            .sum();
        assert!((f64::from(dot(&left, &right)) - naive).abs() < 1e-5);
    }

    #[test]
    fn linear_transposes_row_major_weights() {
        // [[1, 2], [3, 4], [5, 6]] maps (input=2) -> (output=3).
        let layer =
            Linear::from_row_major(2, 3, &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], Some(vec![0.5; 3]));
        assert_eq!(layer.apply(&[1.0, -1.0]), vec![-0.5, -0.5, -0.5]);
        assert_eq!(layer.apply(&[2.0, 0.0]), vec![2.5, 6.5, 10.5]);
    }

    #[test]
    fn softmax_sums_to_one() {
        let out = softmax(&[1.0, 2.0, 3.0, 4.0]);
        assert!((out.iter().sum::<f32>() - 1.0).abs() < 1e-6);
        assert!(out.windows(2).all(|w| w[0] < w[1]));
    }
}

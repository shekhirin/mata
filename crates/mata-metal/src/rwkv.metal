// RWKV read-out kernel: one thread per card runs the query forward pass from the card's
// recurrent state and evaluates the forgetting curve. Mirrors `mata_scheduler::model`
// operation-for-operation (same loop order, f32 accumulation); compiled with fast math off.
#include <metal_stdlib>
using namespace metal;

constant uint FEATURE_COUNT = 10;
constant uint KIND_F32 = 0;
constant uint KIND_INT8 = 1;
constant uint KIND_T24 = 2;

struct Tensor {
    uint kind;
    uint rows;
    uint cols;
    uint rank;
    uint offset_a;
    uint offset_b;
    float scale;
    float zero_point;
};

struct Params {
    uint cards;
    uint d_model;
    uint n_layer;
    uint head_tensor;
    uint has_states;
    uint basis_offset;
    uint scratch_stride;
    uint _pad;
    float stability_log_range;
    float decay_min;
    float decay_max;
    float stability_retention;
    float rms_epsilon;
};

static float sigmoid_f(float z) {
    return 1.0f / (1.0f + exp(-z));
}

static void matvec(device const float *x,
                   constant Tensor &t,
                   device const float *fbuf,
                   device const char *qbuf,
                   device float *low_rank,
                   device float *out) {
    if (t.kind == KIND_F32) {
        for (uint c = 0; c < t.cols; c++) {
            float acc = 0.0f;
            for (uint r = 0; r < t.rows; r++) {
                acc += x[r] * fbuf[t.offset_a + r * t.cols + c];
            }
            out[c] = acc;
        }
    } else if (t.kind == KIND_INT8) {
        for (uint c = 0; c < t.cols; c++) {
            float acc = 0.0f;
            for (uint r = 0; r < t.rows; r++) {
                float q = float(qbuf[t.offset_a + r * t.cols + c]);
                acc += x[r] * ((q - t.zero_point) * t.scale);
            }
            out[c] = acc;
        }
    } else {
        for (uint k = 0; k < t.rank; k++) {
            float acc = 0.0f;
            for (uint r = 0; r < t.rows; r++) {
                acc += x[r] * fbuf[t.offset_a + r * t.rank + k];
            }
            low_rank[k] = acc;
        }
        for (uint c = 0; c < t.cols; c++) {
            float acc = 0.0f;
            for (uint k = 0; k < t.rank; k++) {
                acc += low_rank[k] * fbuf[t.offset_b + k * t.cols + c];
            }
            out[c] = acc;
        }
    }
}

kernel void rwkv_predict(constant Params &p [[buffer(0)]],
                         constant Tensor *tensors [[buffer(1)]],
                         device const float *fbuf [[buffer(2)]],
                         device const char *qbuf [[buffer(3)]],
                         device const float *states [[buffer(4)]],
                         device const float *elapsed [[buffer(5)]],
                         device float *scratch [[buffer(6)]],
                         device float *out [[buffer(7)]],
                         uint gid [[thread_position_in_grid]]) {
    if (gid >= p.cards) {
        return;
    }
    uint d = p.d_model;
    uint state_len = p.n_layer * d;
    device float *s = scratch + gid * p.scratch_stride;
    device float *x = s + state_len;
    device float *rr = x + d;
    device float *kk = rr + d;
    device float *vv = kk + d;
    device float *low_rank = vv + d;

    for (uint i = 0; i < state_len; i++) {
        s[i] = p.has_states != 0 ? states[gid * state_len + i] : 0.0f;
    }

    // Query token: bias and query flag set, all review features zero.
    float features[FEATURE_COUNT] = {1.0f, 1.0f, 0.0f, 0.0f, 0.0f, 0.0f, 0.0f, 0.0f, 0.0f, 0.0f};
    for (uint i = 0; i < d; i++) {
        float acc = 0.0f;
        for (uint j = 0; j < FEATURE_COUNT; j++) {
            acc += features[j] * fbuf[p.basis_offset + j * d + i];
        }
        x[i] = acc;
    }

    for (uint l = 0; l < p.n_layer; l++) {
        device float *sl = s + l * d;
        matvec(x, tensors[l * 4 + 0], fbuf, qbuf, low_rank, rr);
        matvec(x, tensors[l * 4 + 1], fbuf, qbuf, low_rank, kk);
        matvec(x, tensors[l * 4 + 2], fbuf, qbuf, low_rank, vv);
        for (uint i = 0; i < d; i++) {
            float gate = sigmoid_f(kk[i]);
            sl[i] = gate * sl[i] + (1.0f - gate) * tanh(vv[i]);
        }
        for (uint i = 0; i < d; i++) {
            x[i] += sigmoid_f(rr[i]) * sl[i];
        }
        matvec(x, tensors[l * 4 + 3], fbuf, qbuf, low_rank, kk);
        for (uint i = 0; i < d; i++) {
            x[i] += tanh(kk[i]);
        }
    }

    float mean_square = 0.0f;
    for (uint i = 0; i < d; i++) {
        mean_square += x[i] * x[i];
    }
    mean_square /= float(d);
    float inv_rms = 1.0f / sqrt(mean_square + p.rms_epsilon);
    for (uint i = 0; i < d; i++) {
        x[i] *= inv_rms;
    }

    matvec(x, tensors[p.head_tensor], fbuf, qbuf, low_rank, rr);
    float stability = exp(p.stability_log_range * tanh(rr[0]));
    float decay = p.decay_min + (p.decay_max - p.decay_min) * sigmoid_f(rr[1]);
    float factor = pow(p.stability_retention, -1.0f / decay) - 1.0f;
    float base = 1.0f + factor * elapsed[gid] / stability;
    float retrievability = pow(base, -decay);

    out[gid * 3 + 0] = stability;
    out[gid * 3 + 1] = decay;
    out[gid * 3 + 2] = retrievability;
}

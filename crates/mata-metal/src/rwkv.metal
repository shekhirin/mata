// Query forward pass of the anki-rwkv small model, one thread per card.
//
// Mirrors mata-scheduler's CPU path (model.rs): feature MLP, the interleaved RWKV-7 layer
// schedule over five streams, prehead norm, power-mixture curve head and 4-button head.
// Queries never persist state, so each recurrence row of S' is formed and dotted with r on
// the fly. Compiled with fast math off; transcendental functions use metal::precise.
#include <metal_stdlib>
using namespace metal;

constant uint D = 64;
constant uint HEADS = 4;
constant uint HS = 16;
constant uint HD = 128;
constant uint NF = 92;
constant uint CURVES = 3;
constant uint ABSENT = 0xffffffffu;
constant uint LAYER_STATE = 64 + 1024 + 64;
constant uint OUT_STRIDE = 16;

struct Params {
    uint cards;
    uint n_steps;
    uint steps_at;
    uint global_at;
    uint layers_at;
    uint pad0;
    uint pad1;
    uint pad2;
};

// Global offsets (FlatModel::GLOBAL_TENSORS order).
enum {
    G_F0_W, G_F0_B, G_FN_W, G_FN_B, G_F3_W, G_F3_B, G_PRE_W, G_PRE_B,
    G_HW0_W, G_HW0_B, G_HWN_W, G_HWN_B, G_HW4_W, G_HW4_B,
    G_PW_W, G_PW_B, G_PS_W, G_PS_B, G_PD_W, G_PD_B,
    G_HP0_W, G_HP0_B, G_PL_W, G_PL_B
};

// Layer offsets (FlatModel::LAYER_TENSORS order).
enum {
    L_LN_W, L_LN_B, L_LERP, L_BONUS, L_WR, L_WK, L_WV, L_WO,
    L_KS_W, L_KS_B, L_VS_W, L_VS_B,
    L_VL_A, L_VL_BW, L_VL_BB, L_AL_A, L_AL_BW, L_AL_BB, L_DL_A, L_DL_BW, L_DL_BB,
    L_GA, L_GB, L_ON_W, L_ON_B,
    L_CM_LN_W, L_CM_LN_B, L_CM_LERP, L_CM_WK, L_CM_WV,
    L_COUNT
};

static float sigm(float x) {
    if (x >= 0.0f) {
        return 1.0f / (1.0f + precise::exp(-x));
    }
    float e = precise::exp(x);
    return e / (1.0f + e);
}

static float log1p_(float x) {
    // log(1 + x) loses all precision for tiny x; the series keeps relative accuracy.
    if (fabs(x) < 1e-4f) {
        return x - 0.5f * x * x + x * x * x / 3.0f;
    }
    return precise::log(1.0f + x);
}

static float softplus(float x) {
    if (x > 20.0f) return x;
    if (x < -20.0f) return precise::exp(x);
    return log1p_(precise::exp(x));
}

// out = W·in + b, column-major W ([in][out]); FMA within whole 4-lane tiles like the CPU.
static void linear(device const float *w, uint w_at, uint b_at, thread const float *in, uint n_in,
                   thread float *out, uint n_out) {
    for (uint o = 0; o < n_out; o++) {
        out[o] = b_at == ABSENT ? 0.0f : w[b_at + o];
    }
    uint fused = n_out - n_out % 4;
    for (uint c = 0; c < n_in; c++) {
        float s = in[c];
        if (s == 0.0f) continue;
        device const float *col = w + w_at + c * n_out;
        for (uint o = 0; o < fused; o++) out[o] = fma(col[o], s, out[o]);
        for (uint o = fused; o < n_out; o++) out[o] += col[o] * s;
    }
}

static void norm(device const float *w, uint g_at, uint b_at, thread const float *in,
                 thread float *out, uint dim, uint groups, float eps) {
    uint size = dim / groups;
    for (uint g = 0; g < groups; g++) {
        uint s = g * size;
        float mean = 0.0f;
        for (uint i = 0; i < size; i++) mean += in[s + i];
        mean /= float(size);
        float var = 0.0f;
        for (uint i = 0; i < size; i++) {
            float d = in[s + i] - mean;
            var += d * d;
        }
        var /= float(size);
        float scale = 1.0f / precise::sqrt(var + eps);
        for (uint i = s; i < s + size; i++) {
            out[i] = (in[i] - mean) * scale * w[g_at + i] + w[b_at + i];
        }
    }
}

static void normalize_heads(thread float *v) {
    for (uint h = 0; h < HEADS; h++) {
        float n = 0.0f;
        for (uint i = 0; i < HS; i++) n += v[h * HS + i] * v[h * HS + i];
        n = max(precise::sqrt(n), 1e-12f);
        for (uint i = 0; i < HS; i++) v[h * HS + i] /= n;
    }
}

static void lerp_mix(thread const float *x, thread const float *xs, device const float *w, uint at,
                     thread float *out) {
    for (uint c = 0; c < D; c++) out[c] = x[c] + w[at + c] * (xs[c] - x[c]);
}

kernel void rwkv_query(
    constant Params &p [[buffer(0)]],
    device const float *w [[buffer(1)]],
    device const uint *t [[buffer(2)]],
    device const float *features [[buffer(3)]],
    device const float *states [[buffer(4)]],
    device const uint *state_index [[buffer(5)]],
    device float *out [[buffer(6)]],
    uint card [[thread_position_in_grid]])
{
    if (card >= p.cards) return;
    device const uint *g = t + p.global_at;

    // Feature MLP: silu(F0·f) → layer norm → silu(F3·…).
    float f[NF];
    for (uint i = 0; i < NF; i++) f[i] = features[card * NF + i];
    float h1[HD];
    float h2[HD];
    linear(w, g[G_F0_W], g[G_F0_B], f, NF, h1, HD);
    for (uint i = 0; i < HD; i++) h1[i] *= sigm(h1[i]);
    norm(w, g[G_FN_W], g[G_FN_B], h1, h2, HD, 1, 1e-5f);
    float x[D];
    linear(w, g[G_F3_W], g[G_F3_B], h2, HD, x, D);
    for (uint i = 0; i < D; i++) x[i] *= sigm(x[i]);

    float v0[5][D];
    float xn[D], mix[D], r[D], k[D], v[D], wd[D], a[D], gate[D], kd[D], tmp[D], y[D];
    float lo[4];
    for (uint s = 0; s < p.n_steps; s++) {
        uint module = t[p.steps_at + 2 * s];
        uint layer = t[p.steps_at + 2 * s + 1];
        device const uint *L = t + p.layers_at + s * L_COUNT;
        uint state_at = state_index[card * 5 + module];
        bool has_state = state_at != ABSENT;
        device const float *st = states + (has_state ? state_at + layer * LAYER_STATE : 0);

        // ---- time mixer ----
        norm(w, L[L_LN_W], L[L_LN_B], x, xn, D, 1, 1e-5f);
        float xs[D];
        for (uint c = 0; c < D; c++) xs[c] = has_state ? st[c] : xn[c];
        lerp_mix(xn, xs, w, L[L_LERP] + 0 * D, mix);
        linear(w, L[L_WR], ABSENT, mix, D, r, D);
        lerp_mix(xn, xs, w, L[L_LERP] + 1 * D, mix);
        linear(w, L[L_WK], ABSENT, mix, D, k, D);
        float ks[HEADS], vs[HEADS];
        lerp_mix(xn, xs, w, L[L_LERP] + 6 * D, mix);
        linear(w, L[L_KS_W], L[L_KS_B], mix, D, ks, HEADS);
        lerp_mix(xn, xs, w, L[L_LERP] + 7 * D, mix);
        linear(w, L[L_VS_W], L[L_VS_B], mix, D, vs, HEADS);
        for (uint h = 0; h < HEADS; h++) {
            ks[h] = sigm(ks[h]);
            vs[h] = sigm(vs[h]);
        }
        lerp_mix(xn, xs, w, L[L_LERP] + 2 * D, mix);
        linear(w, L[L_WV], ABSENT, mix, D, v, D);
        if (layer == 0) {
            for (uint c = 0; c < D; c++) v0[module][c] = v[c];
        } else {
            linear(w, L[L_VL_A], ABSENT, mix, D, lo, 2);
            linear(w, L[L_VL_BW], L[L_VL_BB], lo, 2, tmp, D);
            for (uint c = 0; c < D; c++) {
                float m = sigm(tmp[c]);
                v[c] = v[c] + m * (v0[module][c] - v[c]);
            }
        }
        lerp_mix(xn, xs, w, L[L_LERP] + 4 * D, mix);
        linear(w, L[L_AL_A], ABSENT, mix, D, lo, 4);
        linear(w, L[L_AL_BW], L[L_AL_BB], lo, 4, a, D);
        for (uint c = 0; c < D; c++) a[c] = sigm(a[c]);
        lerp_mix(xn, xs, w, L[L_LERP] + 5 * D, mix);
        linear(w, L[L_GA], ABSENT, mix, D, lo, 4);
        for (uint i = 0; i < 4; i++) lo[i] = sigm(lo[i]);
        linear(w, L[L_GB], ABSENT, lo, 4, gate, D);
        lerp_mix(xn, xs, w, L[L_LERP] + 3 * D, mix);
        linear(w, L[L_DL_A], ABSENT, mix, D, lo, 4);
        for (uint i = 0; i < 4; i++) lo[i] = precise::tanh(lo[i]);
        linear(w, L[L_DL_BW], L[L_DL_BB], lo, 4, wd, D);
        for (uint c = 0; c < D; c++) {
            float d = -0.5f - softplus(-wd[c]);
            wd[c] = precise::exp(-precise::exp(d));
        }
        normalize_heads(k);
        normalize_heads(v);
        for (uint c = 0; c < D; c++) {
            k[c] *= ks[c / HS];
            v[c] *= vs[c / HS];
            kd[c] = k[c];
            k[c] *= a[c];
        }

        // WKV-7 recurrence row by row: S'[row] = S[row]⊙w − (S[row]·k̃)(a⊙k̃) + v[row]k; y = S'·r.
        for (uint h = 0; h < HEADS; h++) {
            uint hb = h * HS;
            for (uint row = 0; row < HS; row++) {
                float sdk = 0.0f;
                if (has_state) {
                    device const float *srow = st + D + h * HS * HS + row * HS;
                    for (uint c = 0; c < HS; c++) sdk = fma(srow[c], kd[hb + c], sdk);
                }
                float acc = 0.0f;
                for (uint c = 0; c < HS; c++) {
                    float old = has_state ? st[D + h * HS * HS + row * HS + c] : 0.0f;
                    float nxt = old * wd[hb + c] - sdk * a[hb + c] * kd[hb + c] + v[hb + row] * k[hb + c];
                    acc = fma(nxt, r[hb + c], acc);
                }
                y[hb + row] = acc;
            }
        }
        norm(w, L[L_ON_W], L[L_ON_B], y, tmp, D, HEADS, 64e-5f);
        for (uint h = 0; h < HEADS; h++) {
            float bonus = 0.0f;
            for (uint i = h * HS; i < (h + 1) * HS; i++) bonus += r[i] * w[L[L_BONUS] + i] * k[i];
            for (uint i = h * HS; i < (h + 1) * HS; i++) tmp[i] = gate[i] * (tmp[i] + bonus * v[i]);
        }
        linear(w, L[L_WO], ABSENT, tmp, D, y, D);
        for (uint c = 0; c < D; c++) x[c] += y[c];

        // ---- channel mixer ----
        if (L[L_CM_WK] != ABSENT) {
            norm(w, L[L_CM_LN_W], L[L_CM_LN_B], x, xn, D, 1, 1e-5f);
            for (uint c = 0; c < D; c++) {
                float shift = has_state ? st[D + HEADS * HS * HS + c] : xn[c];
                mix[c] = xn[c] + w[L[L_CM_LERP] + c] * (shift - xn[c]);
            }
            linear(w, L[L_CM_WK], ABSENT, mix, D, tmp, D);
            for (uint c = 0; c < D; c++) {
                float rl = max(tmp[c], 0.0f);
                tmp[c] = rl * rl;
            }
            linear(w, L[L_CM_WV], ABSENT, tmp, D, y, D);
            for (uint c = 0; c < D; c++) x[c] += y[c];
        }
    }

    // Heads.
    norm(w, g[G_PRE_W], g[G_PRE_B], x, xn, D, 1, 1e-5f);
    linear(w, g[G_HW0_W], g[G_HW0_B], xn, D, tmp, D);
    for (uint c = 0; c < D; c++) tmp[c] = max(tmp[c], 0.0f);
    norm(w, g[G_HWN_W], g[G_HWN_B], tmp, y, D, 1, 1e-5f);
    linear(w, g[G_HW4_W], g[G_HW4_B], y, D, h1, HD);
    float cw[CURVES], cs[CURVES], cd[CURVES];
    linear(w, g[G_PW_W], g[G_PW_B], h1, HD, cw, CURVES);
    linear(w, g[G_PS_W], g[G_PS_B], h1, HD, cs, CURVES);
    linear(w, g[G_PD_W], g[G_PD_B], h1, HD, cd, CURVES);
    float m = max(cw[0], max(cw[1], cw[2]));
    float sum = 0.0f;
    for (uint i = 0; i < CURVES; i++) {
        cw[i] = precise::exp(cw[i] - m);
        sum += cw[i];
    }
    for (uint i = 0; i < CURVES; i++) cw[i] /= sum;

    linear(w, g[G_HP0_W], g[G_HP0_B], xn, D, h2, HD);
    for (uint i = 0; i < HD; i++) h2[i] = max(h2[i], 0.0f);
    float pl[4];
    linear(w, g[G_PL_W], g[G_PL_B], h2, HD, pl, 4);
    float pm = max(max(pl[0], pl[1]), max(pl[2], pl[3]));
    float ps = 0.0f;
    for (uint i = 0; i < 4; i++) {
        pl[i] = precise::exp(pl[i] - pm);
        ps += pl[i];
    }
    device float *o = out + card * OUT_STRIDE;
    o[0] = 1.0f - pl[0] / ps;
    for (uint i = 0; i < 4; i++) o[1 + i] = pl[i] / ps;
    for (uint i = 0; i < CURVES; i++) {
        o[5 + i] = cw[i];
        o[8 + i] = cs[i];
        o[11 + i] = cd[i];
    }
}

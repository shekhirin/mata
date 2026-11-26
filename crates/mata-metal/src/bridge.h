// C ABI between Rust (`src/ffi.rs`) and the Objective-C ARC Metal bridge (`src/bridge.m`).
#ifndef MATA_METAL_BRIDGE_H
#define MATA_METAL_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

typedef struct MataMetalTensor {
    uint32_t kind;
    uint32_t rows;
    uint32_t cols;
    uint32_t rank;
    uint32_t offset_a;
    uint32_t offset_b;
    float scale;
    float zero_point;
} MataMetalTensor;

typedef struct MataMetalParams {
    uint32_t cards;
    uint32_t d_model;
    uint32_t n_layer;
    uint32_t head_tensor;
    uint32_t has_states;
    uint32_t basis_offset;
    uint32_t scratch_stride;
    uint32_t pad;
    float stability_log_range;
    float decay_min;
    float decay_max;
    float stability_retention;
    float rms_epsilon;
} MataMetalParams;

// Return codes.
#define MATA_METAL_OK 0
#define MATA_METAL_ERR_NO_DEVICE 1
#define MATA_METAL_ERR_COMPILE 2
#define MATA_METAL_ERR_BUFFER 3
#define MATA_METAL_ERR_UPLOAD_MISMATCH 4
#define MATA_METAL_ERR_DISPATCH 5
#define MATA_METAL_ERR_BUFFER_TOO_LARGE 6

// Compiles `shader_source` at runtime and uploads weights into shared-storage buffers.
// On success stores a retained context in `*out_ctx`; error text goes to `err` (NUL-terminated).
int32_t mata_metal_create(const char *shader_source, size_t shader_len,
                          const MataMetalTensor *tensors, size_t tensor_count,
                          const float *fbuf, size_t fbuf_len,
                          const int8_t *qbuf, size_t qbuf_len,
                          void **out_ctx, char *err, size_t err_cap);

// Runs `rwkv_predict` for `params->cards` cards; writes 3 floats per card into `out`.
// `states` may be NULL when `params->has_states == 0`.
int32_t mata_metal_predict(void *ctx, const MataMetalParams *params,
                           const float *states, size_t states_len,
                           const float *elapsed, float *out, size_t out_len,
                           char *err, size_t err_cap);

void mata_metal_destroy(void *ctx);

#endif

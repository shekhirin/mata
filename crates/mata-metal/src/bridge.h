// C ABI between Rust (`src/ffi.rs`) and the Objective-C ARC Metal bridge (`src/bridge.m`).
#ifndef MATA_METAL_BRIDGE_H
#define MATA_METAL_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

// Mirrors `Params` in rwkv.metal.
typedef struct MataMetalParams {
    uint32_t cards;
    uint32_t n_steps;
    uint32_t steps_at;
    uint32_t global_at;
    uint32_t layers_at;
    uint32_t pad0;
    uint32_t pad1;
    uint32_t pad2;
} MataMetalParams;

#define MATA_METAL_OK 0
#define MATA_METAL_ERR_NO_DEVICE 1
#define MATA_METAL_ERR_COMPILE 2
#define MATA_METAL_ERR_BUFFER 3
#define MATA_METAL_ERR_UPLOAD_MISMATCH 4
#define MATA_METAL_ERR_DISPATCH 5
#define MATA_METAL_ERR_BUFFER_TOO_LARGE 6
// The OS refused the dispatch (iOS forbids GPU work from a backgrounded app).
#define MATA_METAL_ERR_NOT_PERMITTED 7

// Compiles `shader_source` (fast math off) and uploads the flat weights and offset tables
// into shared-storage buffers, verifying each upload by read-back. On success stores a
// retained context in `*out_ctx`; error text goes to `err` (NUL-terminated).
int32_t mata_metal_create(const char *shader_source, size_t shader_len,
                          const float *weights, size_t weights_len,
                          const uint32_t *tables, size_t tables_len,
                          void **out_ctx, char *err, size_t err_cap);

// Grows the context's persistent state buffer to hold at least `floats` floats, keeping
// its contents. Module states stay resident there across queries.
int32_t mata_metal_states_reserve(void *ctx, size_t floats, char *err, size_t err_cap);

// Copies `len` floats to `offset` (in floats) of the state buffer and reads them back
// (paired upload assertion). Fails if the range exceeds the reserved capacity.
int32_t mata_metal_states_write(void *ctx, size_t offset, const float *data, size_t len,
                                char *err, size_t err_cap);

// Runs `rwkv_query` for `params->cards` cards over the resident state buffer and copies
// `out_len` floats into `out`.
int32_t mata_metal_query(void *ctx, const MataMetalParams *params,
                         const float *features, size_t features_len,
                         const uint32_t *state_index, size_t state_index_len,
                         float *out, size_t out_len, char *err, size_t err_cap);

// Largest single buffer the device accepts, in bytes.
uint64_t mata_metal_max_buffer_length(void *ctx);

void mata_metal_destroy(void *ctx);

#endif

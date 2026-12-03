// Objective-C ARC bridge: owns the Metal device, queue, pipeline and shared weight buffers.
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <string.h>

#include "bridge.h"

@interface MataMetalContext : NSObject
@property(nonatomic, strong) id<MTLDevice> device;
@property(nonatomic, strong) id<MTLCommandQueue> queue;
@property(nonatomic, strong) id<MTLComputePipelineState> pipeline;
@property(nonatomic, strong) id<MTLBuffer> weights;
@property(nonatomic, strong) id<MTLBuffer> tables;
// Resident module states (`mata_metal_states_*`); nil until the first reserve.
@property(nonatomic, strong) id<MTLBuffer> states;
@end

@implementation MataMetalContext
@end

static void write_error(char *err, size_t err_cap, NSString *message) {
    if (err == NULL || err_cap == 0) {
        return;
    }
    const char *utf8 = message.UTF8String;
    if (utf8 == NULL) {
        utf8 = "unknown Metal error";
    }
    strlcpy(err, utf8, err_cap);
}

// Uploads `bytes` into a new shared buffer and reads it back (paired upload assertion).
// Metal rejects zero-length buffers, so empty inputs get a 4-byte placeholder.
static id<MTLBuffer> upload_verified(id<MTLDevice> device, const void *bytes, size_t len, int32_t *rc) {
    size_t alloc_len = len == 0 ? 4 : len;
    if (alloc_len > device.maxBufferLength) {
        *rc = MATA_METAL_ERR_BUFFER_TOO_LARGE;
        return nil;
    }
    id<MTLBuffer> buffer = [device newBufferWithLength:alloc_len options:MTLResourceStorageModeShared];
    if (buffer == nil) {
        *rc = MATA_METAL_ERR_BUFFER;
        return nil;
    }
    if (len > 0) {
        memcpy(buffer.contents, bytes, len);
        if (memcmp(buffer.contents, bytes, len) != 0) {
            *rc = MATA_METAL_ERR_UPLOAD_MISMATCH;
            return nil;
        }
    }
    *rc = MATA_METAL_OK;
    return buffer;
}

int32_t mata_metal_create(const char *shader_source, size_t shader_len,
                          const float *weights, size_t weights_len,
                          const uint32_t *tables, size_t tables_len,
                          void **out_ctx, char *err, size_t err_cap) {
    @autoreleasepool {
        *out_ctx = NULL;
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        if (device == nil) {
            write_error(err, err_cap, @"no Metal device available");
            return MATA_METAL_ERR_NO_DEVICE;
        }
        NSString *source = [[NSString alloc] initWithBytes:shader_source
                                                    length:shader_len
                                                  encoding:NSUTF8StringEncoding];
        MTLCompileOptions *options = [[MTLCompileOptions alloc] init];
        // IEEE-conformant math keeps GPU results within the CPU parity tolerances.
        options.fastMathEnabled = NO;
        NSError *error = nil;
        id<MTLLibrary> library = [device newLibraryWithSource:source options:options error:&error];
        if (library == nil) {
            write_error(err, err_cap, error.localizedDescription);
            return MATA_METAL_ERR_COMPILE;
        }
        id<MTLFunction> function = [library newFunctionWithName:@"rwkv_query"];
        if (function == nil) {
            write_error(err, err_cap, @"kernel rwkv_query not found");
            return MATA_METAL_ERR_COMPILE;
        }
        id<MTLComputePipelineState> pipeline = [device newComputePipelineStateWithFunction:function error:&error];
        if (pipeline == nil) {
            write_error(err, err_cap, error.localizedDescription);
            return MATA_METAL_ERR_COMPILE;
        }
        MataMetalContext *ctx = [[MataMetalContext alloc] init];
        ctx.device = device;
        ctx.queue = [device newCommandQueue];
        ctx.pipeline = pipeline;
        if (ctx.queue == nil) {
            write_error(err, err_cap, @"failed to create command queue");
            return MATA_METAL_ERR_BUFFER;
        }
        int32_t rc = MATA_METAL_OK;
        ctx.weights = upload_verified(device, weights, weights_len * sizeof(float), &rc);
        if (rc != MATA_METAL_OK) {
            write_error(err, err_cap, @"weight upload failed");
            return rc;
        }
        ctx.tables = upload_verified(device, tables, tables_len * sizeof(uint32_t), &rc);
        if (rc != MATA_METAL_OK) {
            write_error(err, err_cap, @"offset table upload failed");
            return rc;
        }
        *out_ctx = (__bridge_retained void *)ctx;
        return MATA_METAL_OK;
    }
}

int32_t mata_metal_states_reserve(void *raw_ctx, size_t floats, char *err, size_t err_cap) {
    @autoreleasepool {
        MataMetalContext *ctx = (__bridge MataMetalContext *)raw_ctx;
        size_t have = ctx.states == nil ? 0 : ctx.states.length / sizeof(float);
        if (floats <= have) {
            return MATA_METAL_OK;
        }
        if (floats > ctx.device.maxBufferLength / sizeof(float)) {
            write_error(err, err_cap, @"resident states exceed the device maxBufferLength");
            return MATA_METAL_ERR_BUFFER_TOO_LARGE;
        }
        id<MTLBuffer> grown = [ctx.device newBufferWithLength:floats * sizeof(float)
                                                      options:MTLResourceStorageModeShared];
        if (grown == nil) {
            write_error(err, err_cap, @"failed to allocate the state buffer");
            return MATA_METAL_ERR_BUFFER;
        }
        if (have > 0) {
            memcpy(grown.contents, ctx.states.contents, have * sizeof(float));
        }
        ctx.states = grown;
        return MATA_METAL_OK;
    }
}

int32_t mata_metal_states_write(void *raw_ctx, size_t offset, const float *data, size_t len,
                                char *err, size_t err_cap) {
    MataMetalContext *ctx = (__bridge MataMetalContext *)raw_ctx;
    size_t have = ctx.states == nil ? 0 : ctx.states.length / sizeof(float);
    if (offset > have || len > have - offset) {
        write_error(err, err_cap, @"state write outside the reserved buffer");
        return MATA_METAL_ERR_BUFFER;
    }
    // Queries wait for completion, so the GPU never reads the buffer while it is written.
    float *dst = (float *)ctx.states.contents + offset;
    memcpy(dst, data, len * sizeof(float));
    if (memcmp(dst, data, len * sizeof(float)) != 0) {
        write_error(err, err_cap, @"state upload read-back mismatch");
        return MATA_METAL_ERR_UPLOAD_MISMATCH;
    }
    return MATA_METAL_OK;
}

uint64_t mata_metal_max_buffer_length(void *raw_ctx) {
    MataMetalContext *ctx = (__bridge MataMetalContext *)raw_ctx;
    return (uint64_t)ctx.device.maxBufferLength;
}

int32_t mata_metal_query(void *raw_ctx, const MataMetalParams *params,
                         const float *features, size_t features_len,
                         const uint32_t *state_index, size_t state_index_len,
                         float *out, size_t out_len, char *err, size_t err_cap) {
    @autoreleasepool {
        MataMetalContext *ctx = (__bridge MataMetalContext *)raw_ctx;
        id<MTLDevice> device = ctx.device;
        if (params->cards == 0) {
            return MATA_METAL_OK;
        }
        int32_t rc = MATA_METAL_OK;
        id<MTLBuffer> features_buf = upload_verified(device, features, features_len * sizeof(float), &rc);
        if (rc != MATA_METAL_OK) {
            write_error(err, err_cap, @"feature upload failed");
            return rc;
        }
        // Metal rejects binding nil; a batch whose cards all lack state never reads it.
        id<MTLBuffer> states_buf = ctx.states;
        if (states_buf == nil) {
            states_buf = [device newBufferWithLength:sizeof(float) options:MTLResourceStorageModeShared];
            if (states_buf == nil) {
                write_error(err, err_cap, @"failed to allocate the state buffer");
                return MATA_METAL_ERR_BUFFER;
            }
        }
        id<MTLBuffer> index_buf = upload_verified(device, state_index, state_index_len * sizeof(uint32_t), &rc);
        if (rc != MATA_METAL_OK) {
            write_error(err, err_cap, @"state index upload failed");
            return rc;
        }
        size_t out_bytes = out_len * sizeof(float);
        if (out_bytes > device.maxBufferLength) {
            write_error(err, err_cap, @"batch exceeds the device maxBufferLength");
            return MATA_METAL_ERR_BUFFER_TOO_LARGE;
        }
        id<MTLBuffer> out_buf = [device newBufferWithLength:out_bytes options:MTLResourceStorageModeShared];
        if (out_buf == nil) {
            write_error(err, err_cap, @"failed to allocate the output buffer");
            return MATA_METAL_ERR_BUFFER;
        }
        id<MTLCommandBuffer> command = [ctx.queue commandBuffer];
        id<MTLComputeCommandEncoder> encoder = [command computeCommandEncoder];
        [encoder setComputePipelineState:ctx.pipeline];
        [encoder setBytes:params length:sizeof(MataMetalParams) atIndex:0];
        [encoder setBuffer:ctx.weights offset:0 atIndex:1];
        [encoder setBuffer:ctx.tables offset:0 atIndex:2];
        [encoder setBuffer:features_buf offset:0 atIndex:3];
        [encoder setBuffer:states_buf offset:0 atIndex:4];
        [encoder setBuffer:index_buf offset:0 atIndex:5];
        [encoder setBuffer:out_buf offset:0 atIndex:6];
        NSUInteger width = ctx.pipeline.threadExecutionWidth;
        [encoder dispatchThreads:MTLSizeMake(params->cards, 1, 1) threadsPerThreadgroup:MTLSizeMake(width, 1, 1)];
        [encoder endEncoding];
        [command commit];
        [command waitUntilCompleted];
        if (command.status != MTLCommandBufferStatusCompleted) {
            NSString *message = command.error.localizedDescription ?: @"command buffer did not complete";
            write_error(err, err_cap, message);
            NSError *error = command.error;
            if ([error.domain isEqualToString:MTLCommandBufferErrorDomain] &&
                error.code == MTLCommandBufferErrorNotPermitted) {
                return MATA_METAL_ERR_NOT_PERMITTED;
            }
            return MATA_METAL_ERR_DISPATCH;
        }
        memcpy(out, out_buf.contents, out_bytes);
        return MATA_METAL_OK;
    }
}

void mata_metal_destroy(void *raw_ctx) {
    @autoreleasepool {
        MataMetalContext *ctx = (__bridge_transfer MataMetalContext *)raw_ctx;
        (void)ctx;
    }
}

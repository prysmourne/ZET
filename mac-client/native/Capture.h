#pragma once
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef struct { uint64_t captured, encoded, timed, encode_us; } NuvCaptureStats;

// Enumeration and selection run on a worker. Both return owned values.
char *nuv_capture_sources(bool devices);
void *nuv_capture_select(uint32_t display, uint32_t window, int32_t pid, bool device, const char *identity, char **error);
void nuv_capture_choice_size(void *choice, uint32_t *width, uint32_t *height);
bool nuv_capture_probe_encoder(uint32_t width, uint32_t height, uint32_t fps, uint32_t bitrate, bool hevc);
bool nuv_capture_thumbnail(void *choice, unsigned width, unsigned height, uint8_t *rgb, size_t size);
void nuv_capture_choice_drop(void *choice);
void nuv_capture_string_drop(char *string);

// The native owner takes context on every outcome. drop_context is called once
// after the final encoder callback. No borrowed frame pointers escape a callback.
typedef struct { const uint8_t *data; size_t size; } NuvParameterSet;
typedef bool (*NuvCaptureFrame)(void *ctx, const uint8_t *nals, size_t size,
    const NuvParameterSet *sets, size_t set_count,
    uint64_t capture_age_us, uint64_t encoded_age_us);
// Free slots for encoded frames downstream. A capture that finds none is skipped
// before encoding, so the reference chain stays intact without a new keyframe.
typedef size_t (*NuvCaptureRoom)(void *ctx);
typedef void (*NuvCaptureError)(void *ctx, const char *reason);
typedef void (*NuvCaptureDrop)(void *ctx);
typedef bool (*NuvCaptureFit)(void *ctx, uint32_t width, uint32_t height, uint32_t par_n, uint32_t par_d,
                             uint32_t *out_width, uint32_t *out_height);
void *nuv_capture_start(void *choice, unsigned width, unsigned height, unsigned fps, unsigned bitrate, bool hevc,
    void *ctx, NuvCaptureFit fit, NuvCaptureFrame frame, NuvCaptureRoom room, NuvCaptureError failure,
    NuvCaptureDrop drop_context, char **error);
void nuv_capture_keyframe(void *capture);
void nuv_capture_bitrate(void *capture, unsigned bps);
bool nuv_capture_geometry(void *capture, uint32_t *width, uint32_t *height);
void nuv_capture_dimensions(void *capture, uint32_t *width, uint32_t *height);
void nuv_capture_stats(void *capture, NuvCaptureStats *out);
void nuv_capture_stop(void *capture);

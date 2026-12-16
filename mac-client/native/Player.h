#pragma once

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

// Cumulative dispositions of frames that VideoToolbox successfully decoded.
typedef struct {
    uint64_t stale_timestamp, replaced_before_draw, drawable_unavailable, not_presented;
} NuvPresentationDrops;

// Only originals contribute to decoded, presented, dropped and present_us.
typedef struct {
    uint64_t computed, compute_us, presented, skipped;
    uint32_t state, width, height;
    int32_t error;
} NuvGenerationStats;

typedef struct {
    uint64_t decoded, presented, dropped, decode_us, present_us;
    uint32_t width, height;
    NuvPresentationDrops presentation_drops;
    uint32_t metalfx_state, output_width, output_height;
    uint64_t render_revision, render_gpu_us, render_gpu_frames;
    NuvGenerationStats generation;
} NuvPlayerStats;

typedef struct {
    NuvPlayerStats video;
    uint64_t drawable_wait_us, drawable_wait_count;
    uint64_t ready_to_commit_us, commit_to_present_us;
    uint64_t gpu_end_to_present_us, gpu_end_to_present_count;
} NuvPlayerTimedStats;

enum { NuvGenOff, NuvGenActive, NuvGenWaiting, NuvGenBypass, NuvGenUnavailable };
enum { NuvFXOff, NuvFXActive, NuvFXNoUpscale, NuvFXUnavailable, NuvFXWaiting, NuvFXResizing };

// The callback borrows both strings until return. Enqueue the event without
// synchronously calling the player. Events may arrive on different threads.
// Input events carry the grant in effect when the native view accepted them.
typedef void (*NuvPlayerEvent)(void *context, int kind, const char *message, const char *grant);
enum { NuvClosed = 1, NuvError, NuvInput, NuvKeyframe, NuvInputNotice };

// The host name is a UTF-8 string borrowed until create returns.
void *nuv_player_create(void *context, NuvPlayerEvent event, bool show_on_first_frame,
                        const char *host_name, bool hevc);
bool nuv_player_supports_hevc(void);
bool nuv_player_supports_metalfx(void);
bool nuv_player_supports_frame_generation(void);
void nuv_player_set_frame_generation(void *player, bool enabled);
void nuv_player_set_metalfx(void *player, bool enabled);
void nuv_player_set_vsync(void *player, bool enabled);
// Optional complete parameter sets. Call on the same thread as submit.
void nuv_player_prepare(void *player, const uint8_t *bytes, size_t size);
// Supply complete, ordered AVC or HEVC access units with four-byte big-endian NAL lengths.
// The serial producer retains the bytes through this call.
// 0 accepted, 1 needs a random-access picture, -1 fatal error.
int nuv_player_submit(void *player, const uint8_t *bytes, size_t size, uint32_t rtp_timestamp);
void nuv_player_set_control(void *player, const char *grant);
// UTF-8 bytes borrowed for the call. NULL removes the diagnostic strip.
void nuv_player_set_debug_info(void *player, const uint8_t *text, size_t length);
void nuv_player_stats(void *player, NuvPlayerStats *out);
void nuv_player_timed_stats(void *player, NuvPlayerTimedStats *out);
// The owner excludes concurrent API calls. No event uses context after return.
void nuv_player_destroy(void *player);

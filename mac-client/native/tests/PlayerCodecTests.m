// Exercise hardware decode, live changes of scaler/viewport and decoder reconfiguration.
#import "../Player.h"
#import <AppKit/AppKit.h>
#import <QuartzCore/CAMetalLayer.h>
#import <VideoToolbox/VideoToolbox.h>

#define CHECK(expr) do { if (!(expr)) { fprintf(stderr, "line %d: %s\n", __LINE__, #expr); exit(1); } } while (0)

static NSData *keyframe(bool hevc, int width, int height) {
    VTCompressionSessionRef encoder = NULL;
    CHECK(!VTCompressionSessionCreate(NULL, width, height, hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264,
                                      NULL, NULL, NULL, NULL, NULL, &encoder));
    CHECK(!VTSessionSetProperty(encoder, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse));
    CVPixelBufferRef frame = NULL;
    CHECK(!CVPixelBufferCreate(NULL, (size_t)width, (size_t)height, kCVPixelFormatType_32BGRA, NULL, &frame));
    CHECK(!CVPixelBufferLockBaseAddress(frame, 0));
    for (int y = 0; y < height; y++) {
        uint32_t *row = (uint32_t *)((uint8_t *)CVPixelBufferGetBaseAddress(frame) + (size_t)y*CVPixelBufferGetBytesPerRow(frame));
        for (int x = 0; x < width; x++)
            row[x] = y < height/2 ? (x < width/2 ? 0xffff0000u : 0xff00ff00u)
                                  : (x < width/2 ? 0xff0000ffu : 0xffffffffu);
    }
    CVPixelBufferUnlockBaseAddress(frame, 0);
    __block NSData *picture = nil;
    CHECK(!VTCompressionSessionEncodeFrameWithOutputHandler(encoder, frame, CMTimeMake(0,60), CMTimeMake(1,60), NULL, NULL,
        ^(OSStatus status, VTEncodeInfoFlags __unused flags, CMSampleBufferRef sample) {
            CHECK(!status && sample);
            NSMutableData *data = [NSMutableData data];
            CMVideoFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
            size_t count = 1;
            for (size_t i = 0; i < count; i++) {
                const uint8_t *bytes = NULL; size_t length = 0;
                OSStatus got = hevc
                    ? CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(format, i, &bytes, &length, &count, NULL)
                    : CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, i, &bytes, &length, &count, NULL);
                CHECK(!got && length <= UINT32_MAX);
                uint32_t prefix = CFSwapInt32HostToBig((uint32_t)length);
                [data appendBytes:&prefix length:sizeof(prefix)];
                [data appendBytes:bytes length:length];
            }
            CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
            size_t offset = data.length, length = CMBlockBufferGetDataLength(block);
            data.length = offset + length;
            CHECK(!CMBlockBufferCopyDataBytes(block, 0, length, (uint8_t *)data.mutableBytes + offset));
            picture = data;
        }));
    CHECK(!VTCompressionSessionCompleteFrames(encoder, kCMTimeInvalid));
    VTCompressionSessionInvalidate(encoder);
    CFRelease(encoder);
    CVPixelBufferRelease(frame);
    CHECK(picture.length);
    return picture;
}

static void event(void * __unused ctx, int kind, const char *message, const char * __unused grant) {
    if (kind == NuvError) { fprintf(stderr, "player: %s\n", message); exit(2); }
}

static NuvPlayerStats presentAtRate(void *player, NSData *picture, uint32_t *timestamp,
                                    uint32_t state, uint32_t width, uint32_t height, uint32_t ticks) {
    NuvPlayerStats stats;
    nuv_player_stats(player, &stats);
    uint64_t presented = stats.presented, timed = stats.render_gpu_frames;
    for (int i = 0; i < 90; i++) {
        *timestamp += ticks;
        CHECK(nuv_player_submit(player, picture.bytes, picture.length, *timestamp) == 0);
        NSDate *end = [NSDate dateWithTimeIntervalSinceNow:1.0/30];
        while (end.timeIntervalSinceNow > 0) {
            NSEvent *e = [NSApp nextEventMatchingMask:NSEventMaskAny untilDate:end inMode:NSDefaultRunLoopMode dequeue:YES];
            if (e) [NSApp sendEvent:e];
            [NSApp updateWindows];
        }
        nuv_player_stats(player, &stats);
        if (stats.presented > presented && stats.render_gpu_frames > timed && stats.metalfx_state == state &&
            stats.output_width == width && stats.output_height == height) return stats;
    }
    fprintf(stderr, "expected mode %u at %ux%u; got %u at %ux%u, decoded %llu, presented %llu, GPU frames %llu\n",
            state, width, height, stats.metalfx_state, stats.output_width, stats.output_height,
            stats.decoded, stats.presented, stats.render_gpu_frames);
    exit(3);
}

static NuvPlayerStats present(void *player, NSData *picture, uint32_t *timestamp,
                              uint32_t state, uint32_t width, uint32_t height) {
    return presentAtRate(player, picture, timestamp, state, width, height, 3000);
}

static void runCodec(bool hevc) {
    NSString *name = hevc ? @"HEVC player test" : @"AVC player test";
    void *player = nuv_player_create(NULL, event, false, name.UTF8String, hevc);
    CHECK(player);
    NuvPlayerTimedStats timing;
    nuv_player_timed_stats(player, &timing);
    CHECK(timing.drawable_wait_count == 0 && timing.drawable_wait_us == 0);
    CHECK(timing.ready_to_commit_us == 0 && timing.commit_to_present_us == 0);
    NSWindow *window = nil;
    for (NSWindow *w in NSApp.windows) if ([w.title isEqualToString:name]) window = w;
    CHECK(window);
    CAMetalLayer *layer = (CAMetalLayer *)window.contentView.subviews.firstObject.layer;
    CGFloat scale = window.backingScaleFactor;
    [window setContentSize:NSMakeSize(800/scale, 800/scale)];
    NSData *video = keyframe(hevc, 640, 360);
    uint32_t ts = 0;
    if (hevc) {
        const uint8_t shortHeader[] = {0,0,0,1,38};
        const uint8_t noTemporalID[] = {0,0,0,2,38,0};
        const uint8_t noParameters[] = {0,0,0,3,38,1,0x80};
        CHECK(nuv_player_submit(player, shortHeader, sizeof(shortHeader), ts) == 1);
        CHECK(nuv_player_submit(player, noTemporalID, sizeof(noTemporalID), ts) == 1);
        CHECK(nuv_player_submit(player, noParameters, sizeof(noParameters), ts) == 1);
    }
    NuvPlayerStats stats = present(player, video, &ts, NuvFXOff, 800, 450);
    CHECK(stats.width == 640 && stats.height == 360 && stats.render_gpu_us > 0);
    nuv_player_timed_stats(player, &timing);
    CHECK(timing.drawable_wait_count >= timing.video.render_gpu_frames && timing.drawable_wait_us > 0);
    CHECK(timing.commit_to_present_us > 0 && timing.ready_to_commit_us > 0);
    CHECK(timing.gpu_end_to_present_count <= timing.video.presented);
    CHECK(timing.ready_to_commit_us + timing.commit_to_present_us <=
          timing.video.present_us + timing.video.presented * 2);
    nuv_player_set_metalfx(player, true);
    nuv_player_set_vsync(player, false);
    bool fx = nuv_player_supports_metalfx();
    stats = present(player, video, &ts, fx ? NuvFXActive : NuvFXUnavailable, 800, 450);
    uint64_t active = stats.render_revision;
    CHECK(!layer.displaySyncEnabled);
    CHECK(!layer.presentsWithTransaction);
    CHECK(active == present(player, video, &ts, fx ? NuvFXActive : NuvFXUnavailable, 800, 450).render_revision);
    NSData *smaller = keyframe(hevc, 320, 180);
    stats = present(player, smaller, &ts, fx ? NuvFXActive : NuvFXUnavailable, 800, 450);
    CHECK(stats.render_revision > active && stats.width == 320);
    [window.delegate windowWillStartLiveResize:[NSNotification notificationWithName:NSWindowWillStartLiveResizeNotification object:window]];
    present(player, video, &ts, fx ? NuvFXResizing : NuvFXUnavailable, 800, 450);
    [NSNotificationCenter.defaultCenter postNotificationName:NSWindowWillEnterFullScreenNotification object:window];
    [window.delegate windowDidEndLiveResize:[NSNotification notificationWithName:NSWindowDidEndLiveResizeNotification object:window]];
    [window setContentSize:NSMakeSize(824/scale, 800/scale)];
    present(player, video, &ts, fx ? NuvFXResizing : NuvFXUnavailable, 824, 464);
    [NSNotificationCenter.defaultCenter postNotificationName:NSWindowDidEnterFullScreenNotification object:window];
    present(player, video, &ts, fx ? NuvFXActive : NuvFXUnavailable, 824, 464);
    [NSNotificationCenter.defaultCenter postNotificationName:NSWindowWillExitFullScreenNotification object:window];
    [window setContentSize:NSMakeSize(800/scale, 800/scale)];
    present(player, video, &ts, fx ? NuvFXResizing : NuvFXUnavailable, 800, 450);
    [window.delegate windowDidFailToExitFullScreen:window];
    present(player, video, &ts, fx ? NuvFXActive : NuvFXUnavailable, 800, 450);
    // Equal aspects exercise the direct-to-drawable path when its texture usage supports it.
    [window setContentSize:NSMakeSize(800/scale, 450/scale)];
    nuv_player_set_vsync(player, true);
    present(player, video, &ts, fx ? NuvFXActive : NuvFXUnavailable, 800, 450);
    CHECK(layer.displaySyncEnabled);
    CHECK(layer.presentsWithTransaction);
    [window setContentSize:NSMakeSize(640/scale, 360/scale)];
    present(player, video, &ts, fx ? NuvFXNoUpscale : NuvFXUnavailable, 640, 360);
    [window setContentSize:NSMakeSize(480/scale, 360/scale)];
    present(player, video, &ts, fx ? NuvFXNoUpscale : NuvFXUnavailable, 480, 270);
    // New format and aspect midstream with the same VideoToolbox owner.
    NSData *replacement = keyframe(hevc, 320, 240);
    stats = present(player, replacement, &ts, fx ? NuvFXActive : NuvFXUnavailable, 480, 360);
    CHECK(stats.width == 320 && stats.height == 240);
    nuv_player_set_metalfx(player, false);
    present(player, replacement, &ts, NuvFXOff, 480, 360);
    nuv_player_set_frame_generation(player, true);
    if (nuv_player_supports_frame_generation()) {
        // A live toggle must not need a new connection, and both effects can
        // run independently even as the decoder renegotiates its resolution.
        for (int i = 0; i < 150; i++) {
            stats = present(player, replacement, &ts, NuvFXOff, 480, 360);
            if (stats.generation.presented > 0) break;
        }
        CHECK(stats.generation.presented > 0 && stats.generation.state == NuvGenActive);
        CHECK(stats.generation.width == 320 && stats.generation.height == 240);
        uint64_t beforeResize = stats.generation.presented;
        nuv_player_set_metalfx(player, true);
        [window setContentSize:NSMakeSize(800/scale, 450/scale)];
        for (int i = 0; i < 150; i++) {
            stats = present(player, video, &ts, fx ? NuvFXActive : NuvFXUnavailable, 800, 450);
            if (stats.generation.width == 640 && stats.generation.presented > beforeResize + 1) break;
        }
        CHECK(stats.generation.width == 640 && stats.generation.height == 360 && !stats.generation.error);
        CHECK(stats.generation.state == NuvGenActive && stats.generation.presented > beforeResize + 1);
        CHECK(layer.maximumDrawableCount == 3);
        CHECK(!layer.presentsWithTransaction);
        // A 240 FPS source cannot benefit from interpolation on this display.
        for (int i = 0; i < 4; i++) {
            stats = presentAtRate(player, video, &ts, fx ? NuvFXActive : NuvFXUnavailable, 800, 450, 375);
        }
        CHECK(stats.generation.state == NuvGenBypass && layer.maximumDrawableCount == 2);
        nuv_player_set_frame_generation(player, false);
        stats = present(player, video, &ts, fx ? NuvFXActive : NuvFXUnavailable, 800, 450);
        CHECK(stats.generation.state == NuvGenOff && layer.maximumDrawableCount == 2);
        CHECK(layer.presentsWithTransaction);
    } else {
        stats = present(player, replacement, &ts, NuvFXOff, 480, 360);
        CHECK(stats.generation.state == NuvGenUnavailable);
    }
    nuv_player_destroy(player);
    printf("%s hardware decode, reconfiguration, letterbox, live scaler, native-size and downscale passed.\n",
           hevc ? "H.265" : "H.264");
}

int main(void) { @autoreleasepool {
    [NSApplication sharedApplication];
    [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
    [NSApp finishLaunching];
    runCodec(false);
    if (nuv_player_supports_hevc()) runCodec(true);
    else puts("H.265 skipped: hardware decoder unavailable.");
    return 0;
} }

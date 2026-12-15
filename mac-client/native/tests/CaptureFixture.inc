// Compiled only in the QA binary. Exercise the production hardware encoder
// without opening a screen capture session or reading any application pixels.
void *nuv_capture_test_choice(uint32_t width, uint32_t height) {
    NuvCaptureChoice *choice = [NuvCaptureChoice new];
    choice.size = CGSizeMake(width, height);
    choice.synthetic = YES;
    return (__bridge_retained void *)choice;
}
void *nuv_capture_test_camera(void) {
    NuvCaptureChoice *choice = [NuvCaptureChoice new];
    choice.camera = ZetCameraFixture();
    CMVideoDimensions size = choice.camera.dimensions;
    choice.size = CGSizeMake(size.width, size.height);
    return (__bridge_retained void *)choice;
}

// Simulate a screen that stops changing while the consumer is backpressured.
void nuv_capture_test_pause(void *handle) {
    NuvCapture *host = (__bridge NuvCapture *)handle;
    dispatch_sync(host.queue,^{
        dispatch_source_cancel(host.fixtureTimer);
        host.fixtureTimer = nil;
    });
}

unsigned nuv_capture_test_camera_rate(unsigned source, unsigned target) {
    CMTime next = kCMTimeInvalid, interval = CMTimeMake(1, (int32_t)target);
    unsigned accepted = 0;
    for (unsigned i = 0; i < source; i++)
        if (cameraFrameDue(CMTimeMake(i, (int32_t)source), interval, &next)) accepted++;
    return accepted;
}

enum { tileSide = 512 };

// Tile once before the timed run. The two planes contain edges, gradients and
// fine detail. Adjacent horizontal bands pan at different speeds.
static NSData *motionTexture(size_t width) {
    size_t pitch = width + tileSide;
    NSMutableData *texture = [NSMutableData dataWithLength:pitch * tileSide * 2];
    uint8_t *luma = texture.mutableBytes, *chroma = luma + pitch * tileSide;
    uint32_t noise = 1;
    for (size_t y = 0; y < tileSide; y++) {
        for (size_t x = 0; x < tileSide; x++) {
            noise = noise * 1664525u + 1013904223u;
            size_t brick = (x + 24 * (y / 32)) % 64;
            unsigned shade = ((x / 5 + y / 3) & 31) + ((x / 21 ^ y / 13) & 7) * 11;
            luma[x] = brick < 2 || y % 32 < 2 ? 38 : 65 + shade + (noise >> 28);
            chroma[x] = (x & 1) ? 80 + ((x / 36 + y / 11) & 7) * 13
                                : 85 + ((y / 9 ^ x / 48) & 7) * 12;
        }
        for (size_t x = tileSide; x < pitch; x += tileSide) {
            size_t count = MIN((size_t)tileSide, pitch - x);
            memcpy(luma + x, luma, count);
            memcpy(chroma + x, chroma, count);
        }
        luma += pitch;
        chroma += pitch;
    }
    return texture;
}

static void panTexture(CVPixelBufferRef pixel, NSData *texture, uint64_t tick) {
    size_t width = CVPixelBufferGetWidth(pixel), pitch = width + tileSide;
    const uint8_t *plane = texture.bytes;
    for (size_t i = 0; i < 2; i++) {
        uint8_t *dst = CVPixelBufferGetBaseAddressOfPlane(pixel, i);
        size_t stride = CVPixelBufferGetBytesPerRowOfPlane(pixel, i);
        size_t height = CVPixelBufferGetHeightOfPlane(pixel, i);
        for (size_t row = 0; row < height; row++) {
            size_t band = (row << i) / 96;
            size_t x = (2 * tick * (2 + band % 7)) % tileSide;
            size_t y = (row + (tick * (1 + band % 3) >> i)) % tileSide;
            memcpy(dst + row * stride, plane + y * pitch + x, width);
        }
        plane += pitch * tileSide;
    }
}

static BOOL startFixture(NuvCapture *p, unsigned fps) {
    NSDictionary *attributes = @{
        (__bridge id)kCVPixelBufferPixelFormatTypeKey:@(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
        (__bridge id)kCVPixelBufferWidthKey:@(p.width), (__bridge id)kCVPixelBufferHeightKey:@(p.height),
        (__bridge id)kCVPixelBufferIOSurfacePropertiesKey:@{}
    };
    CVPixelBufferPoolRef pool = NULL;
    if (CVPixelBufferPoolCreate(NULL,NULL,(__bridge CFDictionaryRef)attributes,&pool)) return NO;
    NSData *texture = getenv("ZET_QA_MOTION_SIZE") ? motionTexture(p.width) : nil;
    __block int64_t tick = 0;
    __weak NuvCapture *owner = p;
    dispatch_source_t timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER,0,0,p.queue);
    dispatch_source_set_timer(timer,DISPATCH_TIME_NOW,NSEC_PER_SEC/fps,NSEC_PER_MSEC);
    dispatch_source_set_event_handler(timer,^{
        NuvCapture *host = owner;
        if (!host || atomic_load(&host->closed)) return;
        CVPixelBufferRef pixel = NULL;
        if (CVPixelBufferPoolCreatePixelBuffer(NULL,pool,&pixel)) return;
        if (CVPixelBufferLockBaseAddress(pixel,0) == kCVReturnSuccess) {
            if (texture) {
                panTexture(pixel, texture, (uint64_t)tick);
            } else {
                size_t w=CVPixelBufferGetWidth(pixel), h=CVPixelBufferGetHeight(pixel);
                size_t stride=CVPixelBufferGetBytesPerRowOfPlane(pixel,0);
                uint8_t *y=CVPixelBufferGetBaseAddressOfPlane(pixel,0);
                size_t band=MIN(w,(size_t)32), offset=(size_t)(tick*9)%(w-band+1);
                memset(y,44,stride*h);
                for (size_t row=0;row<h;row++) memset(y+row*stride+offset,218,band);
                memset(CVPixelBufferGetBaseAddressOfPlane(pixel,1),128,
                    CVPixelBufferGetBytesPerRowOfPlane(pixel,1)*CVPixelBufferGetHeightOfPlane(pixel,1));
            }
            CVPixelBufferUnlockBaseAddress(pixel,0);
            [host consumeImage:pixel time:CMTimeMake(tick++,(int32_t)fps)];
        }
        CVPixelBufferRelease(pixel);
    });
    dispatch_source_set_cancel_handler(timer,^{ CVPixelBufferPoolRelease(pool); });
    p.fixtureTimer = timer;
    dispatch_resume(timer);
    return YES;
}

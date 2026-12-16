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

// Match the exact encoded slice across both transports. Measuring every 1/2 s
// after warmup keeps the optional readback separate from latency benchmarks.
// Shared only in the explicitly enabled single-stream synthetic QA process.
static NSData *referenceSlice, *referenceTexture;
static uint64_t sampleTick, quality[5];
static size_t referenceWidth;

static const uint8_t *firstSlice(const uint8_t *bytes, size_t size, BOOL hevc, size_t *length) {
    while (size >= 4) {
        uint32_t n;
        memcpy(&n,bytes,4);
        n = CFSwapInt32BigToHost(n);
        bytes += 4;
        size -= 4;
        if (!n || n > size) break;
        unsigned kind = hevc ? (bytes[0] >> 1) & 63 : bytes[0] & 31;
        if (hevc ? kind <= 31 : kind >= 1 && kind <= 5) { *length = n; return bytes; }
        bytes += n;
        size -= n;
    }
    return NULL;
}

static void rememberPicture(const uint8_t *bytes, size_t size, BOOL hevc, CMTime pts, uint32_t fps) {
    int64_t tick = CMTimeConvertScale(pts,(int32_t)fps,kCMTimeRoundingMethod_Default).value;
    if (tick < (int64_t)fps * 4) return;
    size_t n = 0;
    const uint8_t *nal = firstSlice(bytes,size,hevc,&n);
    if (!nal) return;
    @synchronized([NuvCapture class]) {
        // An encoder under pressure can drop every exact half-second tick.
        // Match the first actual output in each half-second interval.
        if (sampleTick && sampleTick * 2 / fps == (uint64_t)tick * 2 / fps) return;
        sampleTick = (uint64_t)tick;
        referenceSlice = [NSData dataWithBytes:nal length:n];
    }
}

uint64_t nuv_quality_match(const uint8_t *bytes, size_t size, BOOL hevc) {
    size_t n = 0;
    const uint8_t *nal = firstSlice(bytes,size,hevc,&n);
    @synchronized([NuvCapture class]) {
        if (!nal || referenceSlice.length != n || memcmp(nal,referenceSlice.bytes,n)) return 0;
        referenceSlice = nil;
        return sampleTick;
    }
}

void nuv_quality_measure(CVPixelBufferRef pixel, uint64_t tick) {
    NSData *texture;
    size_t width = CVPixelBufferGetWidth(pixel);
    @synchronized([NuvCapture class]) {
        if (width != referenceWidth || !referenceTexture) return;
        texture = referenceTexture;
    }
    if (CVPixelBufferGetPixelFormatType(pixel) != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
        CVPixelBufferLockBaseAddress(pixel,kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) return;
    uint64_t counts[] = {1,0,0,0,0};
    size_t pitch = width+tileSide;
    const uint8_t *plane = texture.bytes;
    for (size_t i = 0; i < 2; i++) {
        const uint8_t *decoded = CVPixelBufferGetBaseAddressOfPlane(pixel,i);
        size_t stride = CVPixelBufferGetBytesPerRowOfPlane(pixel,i);
        const size_t height = CVPixelBufferGetHeightOfPlane(pixel,i);
        uint64_t squared = 0;
        for (size_t row = 0; row < height; row++) {
            size_t band = (row << i)/96;
            size_t x = (2 * tick * (2 + band % 7)) % tileSide;
            size_t y = (row + (tick * (1 + band % 3) >> i)) % tileSide;
            const uint8_t *ref = plane + y*pitch + x;
            for (size_t col = 0; col < width; col++) {
                int delta = (int)decoded[col] - (int)ref[col];
                squared += (uint64_t)(delta*delta);
            }
            decoded += stride;
        }
        counts[1+i*2] = width*height;
        counts[2+i*2] = squared;
        plane += pitch*tileSide;
    }
    CVPixelBufferUnlockBaseAddress(pixel,kCVPixelBufferLock_ReadOnly);
    @synchronized([NuvCapture class]) {
        for (size_t i = 0; i < 5; i++) quality[i] += counts[i];
    }
}

void nuv_quality_read(uint64_t *totals) {
    @synchronized([NuvCapture class]) { memcpy(totals,quality,sizeof(quality)); }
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
    if (texture && getenv("ZET_QA_MEASURE_PSNR")) {
        @synchronized([NuvCapture class]) {
            referenceTexture = texture;
            referenceWidth = p.width;
        }
    }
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

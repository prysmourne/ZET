#import "../FrameGeneration.h"
#import "../Player.h"

#define CHECK(expr) do { if (!(expr)) { fprintf(stderr, "line %d: %s\n", __LINE__, #expr); exit(1); } } while (0)

// A textured bright rectangle moving to the right by 12 input pixels.
static id source(size_t w, size_t h, size_t shift) {
    CVPixelBufferRef px = NULL;
    NSDictionary *spec = @{(__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey:@{}};
    CHECK(!CVPixelBufferCreate(NULL, w, h, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                               (__bridge CFDictionaryRef)spec, &px));
    CHECK(!CVPixelBufferLockBaseAddress(px, 0));
    uint8_t *base = CVPixelBufferGetBaseAddressOfPlane(px, 0);
    size_t stride = CVPixelBufferGetBytesPerRowOfPlane(px, 0);
    for (size_t y = 0; y < h; y++) {
        for (size_t x = 0; x < w; x++) {
            size_t u = x - shift;
            BOOL inside = u >= w/4 && u < w/4 + 144 && y >= h/4 && y < 3*h/4;
            base[y*stride+x] = (uint8_t)((inside ? 196 : 30) + ((u*17 ^ (y*23)) & 31));
        }
    }
    memset(CVPixelBufferGetBaseAddressOfPlane(px, 1), 128, CVPixelBufferGetBytesPerRowOfPlane(px, 1)*h/2);
    CVPixelBufferUnlockBaseAddress(px, 0);
    return CFBridgingRelease(px);
}

static double center(id image, size_t sourceWidth) {
    CVPixelBufferRef px = (__bridge CVPixelBufferRef)image;
    CHECK(!CVPixelBufferLockBaseAddress(px, kCVPixelBufferLock_ReadOnly));
    size_t w = CVPixelBufferGetWidth(px), h = CVPixelBufferGetHeight(px);
    uint8_t *base = CVPixelBufferGetBaseAddressOfPlane(px, 0);
    size_t stride = CVPixelBufferGetBytesPerRowOfPlane(px, 0);
    double sum = 0, count = 0;
    for (size_t y = h/2 - 60; y < h/2 + 60; y++) {
        for (size_t x = 0; x < w; x++) {
            if (base[y*stride+x] > 120) { sum += (double)x + 0.5; count++; }
        }
    }
    CVPixelBufferUnlockBaseAddress(px, kCVPixelBufferLock_ReadOnly);
    CHECK(count > 0);
    return sum/count * (double)sourceWidth/(double)w;
}

static void checkMotion(size_t w, size_t h) {
    NuvFrameGenerator *gen = [[NuvFrameGenerator alloc] initWithWidth:w height:h];
    CHECK(!gen.error && gen.width*gen.height <= 1280*720);
    id a = source(w, h, 0), b = source(w, h, 12), c = source(w, h, 24);
    id first = [gen midpointFrom:a to:b ticks:3000];
    id second = [gen midpointFrom:b to:c ticks:3001];
    CHECK(first && second && first != second && !gen.error);
    double start = (double)(w/4) + 72;
    CHECK(fabs(center(a, w) - start) < 0.1);
    CHECK(fabs(center(b, w) - start - 12) < 0.1);
    CHECK(fabs(center(first, w) - start - 6) < 2);
    CHECK(fabs(center(second, w) - start - 18) < 2);
    printf("%zux%zu via %zux%zu: midpoint motion and unmodified originals passed.\n",
           w, h, gen.width, gen.height);
}

int main(void) { @autoreleasepool {
    if (!nuv_player_supports_frame_generation()) {
        puts("Frame generation skipped: unsupported OS or device.");
        return 0;
    }
    checkMotion(1280, 720);
    checkMotion(1286, 722);
    checkMotion(1920, 1080);
    return 0;
} }

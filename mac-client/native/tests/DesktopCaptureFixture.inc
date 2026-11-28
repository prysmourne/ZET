// A desktop in Quartz points with displays left of and above the main display.
// Pixel readback verifies the actual Metal/Core Image output and thumbnail path.
static id fixturePixels(unsigned w, unsigned h, unsigned channel) {
    CVPixelBufferRef image = NULL;
    NSDictionary *attrs = @{(__bridge id)kCVPixelBufferIOSurfacePropertiesKey:@{}};
    if (CVPixelBufferCreate(NULL, w, h, kCVPixelFormatType_32BGRA, (__bridge CFDictionaryRef)attrs, &image)) return nil;
    __attribute__((objc_precise_lifetime)) id owned = CFBridgingRelease(image);
    if (CVPixelBufferLockBaseAddress(image,0)) return nil;
    for (size_t y=0; y<h; y++) {
        uint8_t *row = (uint8_t *)CVPixelBufferGetBaseAddress(image) + y*CVPixelBufferGetBytesPerRow(image);
        for (size_t x=0; x<w; x++) {
            memset(row + 4*x, 0, 3);
            row[4*x+channel] = y<h/2 ? 220 : 130;
            row[4*x+3] = 255;
        }
    }
    CVPixelBufferUnlockBaseAddress(image,0);
    return owned;
}
static BOOL fixtureColor(const uint8_t *pixels, size_t stride, unsigned x, unsigned y, int r, int g, int b) {
    const uint8_t *p = pixels + y*stride + 4*x;
    return abs(p[2]-r)<=3 && abs(p[1]-g)<=3 && abs(p[0]-b)<=3;
}

static BOOL fixtureMatchesMap(CVPixelBufferRef pixel, BOOL leftBlank) {
    if (!pixel || CVPixelBufferLockBaseAddress(pixel,kCVPixelBufferLock_ReadOnly)) return false;
    const uint8_t *p = CVPixelBufferGetBaseAddress(pixel);
    size_t s = CVPixelBufferGetBytesPerRow(pixel);
    BOOL ok = fixtureColor(p,s,210,181,220,0,0) && fixtureColor(p,s,210,301,130,0,0) &&
        fixtureColor(p,s,18,211,0,leftBlank ? 0 : 220,0) && fixtureColor(p,s,18,307,0,leftBlank ? 0 : 130,0) &&
        fixtureColor(p,s,189,11,0,0,220) && fixtureColor(p,s,189,144,0,0,130) &&
        fixtureColor(p,s,20,21,0,0,0) && fixtureColor(p,s,380,21,0,0,0) &&
        fixtureColor(p,s,20,174,0,0,0);
    CVPixelBufferUnlockBaseAddress(pixel,kCVPixelBufferLock_ReadOnly);
    return ok;
}

bool ZetTestDesktopComposite(void) {
    const CGRect bounds[] = {CGRectMake(0,0,120,80), CGRectMake(-80,20,80,60), CGRectMake(0,-80,80,80)};
    const CGFloat density[] = {2,1,1.5};
    NSMutableArray *tiles = [NSMutableArray array];
    for (int i=0; i<3; ++i) {
        ZetDisplayTile *tile = [ZetDisplayTile new]; tile.bounds = bounds[i]; tile.scale = density[i];
        [tiles addObject:tile];
    }
    ZetDesktopLayout *layout = [[ZetDesktopLayout alloc] initWithTiles:tiles];
    if (!CGRectEqualToRect(layout.bounds, CGRectMake(-80,-80,200,160)) ||
        !CGSizeEqualToSize(layout.pixelSize, CGSizeMake(400,320))) return false;
    __attribute__((objc_precise_lifetime)) id image = [layout previewWidth:400 height:320
        fetch:^id(SCContentFilter * __unused filter, unsigned width, unsigned height) {
        if (width==240 && height==160) return fixturePixels(width,height,2);
        if (width==80 && height==60) return fixturePixels(width,height,1);
        if (width==120 && height==120) return fixturePixels(width,height,0);
        return nil;
    }];
    if (!fixtureMatchesMap((__bridge CVPixelBufferRef)image, NO)) return false;

    dispatch_queue_t queue = dispatch_queue_create("zet.qa.desktop", DISPATCH_QUEUE_SERIAL);
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    __block BOOL ok = YES, leftBlank = NO;
    ZetDesktopStream *feed = [[ZetDesktopStream alloc] initWithLayout:layout width:400 height:320 fps:60
        queue:queue frame:^(CVPixelBufferRef frame, CMTime __unused time) {
            ok = fixtureMatchesMap(frame, leftBlank); dispatch_semaphore_signal(ready);
        } failure:^(NSString * __unused error) { ok = NO; dispatch_semaphore_signal(ready); }];
    if (!feed) return false;
    dispatch_sync(queue, ^{
        [feed updateTile:0 image:(__bridge CVPixelBufferRef)fixturePixels(240,160,2)];
        [feed updateTile:1 image:(__bridge CVPixelBufferRef)fixturePixels(80,60,1)];
        [feed updateTile:2 image:(__bridge CVPixelBufferRef)fixturePixels(120,120,0)];
    });
    BOOL first = !dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 3*NSEC_PER_SEC)) && ok;
    if (first) dispatch_sync(queue, ^{ leftBlank = YES; [feed updateTile:1 image:NULL]; });
    BOOL cleared = first && !dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 3*NSEC_PER_SEC)) && ok;
    dispatch_sync(queue, ^{ [feed stop]; });
    return cleared;
}

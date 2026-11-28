// A private, generated camera sample exercises the normal camera subscriber,
// thumbnail and VideoToolbox paths without opening any physical device.
@interface ZetFixtureCamera : ZetCamera
@property(nonatomic, strong) dispatch_source_t timer;
@end
@implementation ZetFixtureCamera
- (CMVideoDimensions)dimensions { return (CMVideoDimensions){1280,720}; }
- (BOOL)openWidth:(unsigned)width height:(unsigned)height fps:(unsigned)fps error:(NSString **)reason {
    CVPixelBufferRef pixel = NULL;
    NSDictionary *attrs = @{(__bridge id)kCVPixelBufferIOSurfacePropertiesKey:@{}};
    // A differently sized input also tests the encoder's pixel-transfer path.
    if (CVPixelBufferCreate(NULL, 640, 360, kCVPixelFormatType_32BGRA, (__bridge CFDictionaryRef)attrs, &pixel)) return NO;
    CVPixelBufferLockBaseAddress(pixel, 0);
    size_t stride = CVPixelBufferGetBytesPerRow(pixel);
    for (size_t y = 0; y < 360; ++y) {
        uint8_t *row = (uint8_t *)CVPixelBufferGetBaseAddress(pixel) + y * stride;
        for (size_t x = 0; x < 640; ++x) {
            row[4*x] = 193; row[4*x+1] = 77; row[4*x+2] = 36; row[4*x+3] = 255;
        }
    }
    CVPixelBufferUnlockBaseAddress(pixel, 0);
    CMVideoFormatDescriptionRef format = NULL;
    if (CMVideoFormatDescriptionCreateForImageBuffer(NULL, pixel, &format)) { CVPixelBufferRelease(pixel); return NO; }
    __block int64_t tick = 0;
    __weak ZetFixtureCamera *owner = self;
    dispatch_source_t timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, self.frameQueue);
    dispatch_source_set_timer(timer, DISPATCH_TIME_NOW, NSEC_PER_SEC/fps, NSEC_PER_MSEC);
    dispatch_source_set_event_handler(timer, ^{
        CMSampleTimingInfo timing = {CMTimeMake(1,(int32_t)fps), CMTimeMake(tick++,(int32_t)fps), kCMTimeInvalid};
        CMSampleBufferRef sample = NULL;
        if (!CMSampleBufferCreateReadyWithImageBuffer(NULL, pixel, format, &timing, &sample)) {
            [owner deliverSample:sample]; CFRelease(sample);
        }
    });
    dispatch_source_set_cancel_handler(timer, ^{ CFRelease(format); CVPixelBufferRelease(pixel); });
    _timer = timer;
    dispatch_resume(timer);
    return YES;
}
- (void)closeSession { dispatch_source_cancel(_timer); _timer = nil; }
@end
ZetCamera *ZetCameraFixture(void) { return [ZetFixtureCamera new]; }

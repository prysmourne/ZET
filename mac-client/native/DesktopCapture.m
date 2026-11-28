#import "DesktopCapture.h"
#import "NativeError.h"
#import <AppKit/AppKit.h>
#import <CoreImage/CoreImage.h>
#import <Metal/Metal.h>
#import <QuartzCore/CABase.h>

@interface ZetDisplayTile : NSObject
@property(nonatomic) CGDirectDisplayID display;
@property(nonatomic, strong) id identity;
@property(nonatomic) CGRect bounds;
@property(nonatomic) CGFloat scale, rotation;
@property(nonatomic, strong) SCContentFilter *filter;
@end
@implementation ZetDisplayTile
@end

static CGFloat backingScale(CGDirectDisplayID display) {
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display);
    if (!mode) return 0;
    size_t width = CGDisplayModeGetWidth(mode);
    CGFloat scale = width ? (CGFloat)CGDisplayModeGetPixelWidth(mode) / width : 0;
    CGDisplayModeRelease(mode);
    return scale;
}

@interface ZetDesktopLayout ()
@property(nonatomic, copy) NSArray<ZetDisplayTile *> *tiles;
@property(nonatomic) CGRect bounds;
@property(nonatomic) CGSize pixelSize;
@property(nonatomic, strong) CIContext *renderer;
- (instancetype)initWithTiles:(NSArray<ZetDisplayTile *> *)tiles;
@end

@implementation ZetDesktopLayout
+ (instancetype)withDisplays:(NSArray<SCDisplay *> *)displays {
    NSMutableArray *tiles = [NSMutableArray array];
    for (SCDisplay *screen in displays) {
        CGDirectDisplayID display = screen.displayID;
        if (!CGDisplayIsActive(display) || CGDisplayMirrorsDisplay(display) != kCGNullDirectDisplay) continue;
        ZetDisplayTile *tile = [ZetDisplayTile new];
        tile.display = display;
        tile.identity = CFBridgingRelease(CGDisplayCreateUUIDFromDisplayID(display));
        tile.bounds = CGDisplayBounds(display);
        tile.scale = backingScale(display);
        tile.rotation = CGDisplayRotation(display);
        tile.filter = [[SCContentFilter alloc] initWithDisplay:screen excludingWindows:@[]];
        if (CGRectIsEmpty(tile.bounds) || tile.scale <= 0 || !tile.filter || !tile.identity) return nil;
        [tiles addObject:tile];
    }
    ZetDesktopLayout *layout = [[self alloc] initWithTiles:tiles];
    return [layout isCurrent] ? layout : nil;
}
- (instancetype)initWithTiles:(NSArray<ZetDisplayTile *> *)tiles {
    if (!(self = [super init]) || tiles.count == 0) return nil;
    _tiles = [tiles copy];
    _bounds = CGRectNull;
    CGFloat scale = 0;
    for (ZetDisplayTile *tile in _tiles) {
        _bounds = CGRectUnion(_bounds, tile.bounds);
        scale = MAX(scale, tile.scale);
    }
    // All tiles occupy their macOS point-space positions. A uniform raster density
    // preserves the layout and the sharpest display's pixels up to the negotiated size.
    _pixelSize = CGSizeMake(round(_bounds.size.width * scale), round(_bounds.size.height * scale));
    if (_pixelSize.width < 2 || _pixelSize.height < 2 ||
        _pixelSize.width > UINT32_MAX || _pixelSize.height > UINT32_MAX) return nil;
    if (_tiles.count > 1) {
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        if (!device) return nil;
        _renderer = [CIContext contextWithMTLDevice:device options:@{kCIContextCacheIntermediates:@NO}];
        if (!_renderer) return nil;
    }
    return self;
}
- (CGDirectDisplayID)singleDisplay { return _tiles.count == 1 ? _tiles.firstObject.display : 0; }
- (SCContentFilter *)singleFilter { return _tiles.count == 1 ? _tiles.firstObject.filter : nil; }
- (BOOL)isCurrent {
    uint32_t capacity = 0, count = 0;
    if (CGGetActiveDisplayList(0, NULL, &capacity) != kCGErrorSuccess || !capacity) return NO;
    NSMutableData *data = [NSMutableData dataWithLength:capacity * sizeof(CGDirectDisplayID)];
    CGDirectDisplayID *ids = data.mutableBytes;
    if (CGGetActiveDisplayList(capacity, ids, &count) != kCGErrorSuccess || count > capacity) return NO;
    NSUInteger distinct = 0;
    for (uint32_t i = 0; i < count; i++) {
        if (CGDisplayMirrorsDisplay(ids[i]) == kCGNullDirectDisplay) distinct++;
    }
    if (distinct != _tiles.count) return NO;
    for (ZetDisplayTile *tile in _tiles) {
        if (!CGDisplayIsActive(tile.display) || CGDisplayMirrorsDisplay(tile.display) != kCGNullDirectDisplay ||
            !CGRectEqualToRect(CGDisplayBounds(tile.display), tile.bounds) ||
            CGDisplayRotation(tile.display) != tile.rotation || backingScale(tile.display) != tile.scale) return NO;
        id identity = CFBridgingRelease(CGDisplayCreateUUIDFromDisplayID(tile.display));
        if (![tile.identity isEqual:identity]) return NO;
    }
    return YES;
}
@end

// Core Image uses bottom-left origins. Round shared edges once in output pixels
// so side-by-side monitors do not gain cracks, even at nonintegral preview scale.
static CGRect destination(CGRect tile, CGRect desktop, CGSize output) {
    CGFloat sx = output.width / desktop.size.width, sy = output.height / desktop.size.height;
    CGFloat x0 = round((CGRectGetMinX(tile) - CGRectGetMinX(desktop)) * sx);
    CGFloat x1 = round((CGRectGetMaxX(tile) - CGRectGetMinX(desktop)) * sx);
    CGFloat y0 = round((CGRectGetMaxY(desktop) - CGRectGetMaxY(tile)) * sy);
    CGFloat y1 = round((CGRectGetMaxY(desktop) - CGRectGetMinY(tile)) * sy);
    return CGRectMake(x0, y0, x1 - x0, y1 - y0);
}

@interface ZetDesktopCanvas : NSObject
- (instancetype)initWithLayout:(ZetDesktopLayout *)layout width:(unsigned)w height:(unsigned)h;
- (CGSize)captureSize:(NSUInteger)index;
- (void)update:(NSUInteger)index image:(CVPixelBufferRef)image;
- (id)render:(CVReturn *)status;
@end

@implementation ZetDesktopCanvas {
    ZetDesktopLayout *_layout;
    NSMutableArray *_images;
    NSArray<NSValue *> *_placements;
    CVPixelBufferPoolRef _pool;
    NSDictionary *_poolLimit;
    CGColorSpaceRef _space;
    CIImage *_black;
    CGRect _extent;
}
- (instancetype)initWithLayout:(ZetDesktopLayout *)layout width:(unsigned)w height:(unsigned)h {
    if (!(self = [super init])) return nil;
    _layout = layout;
    _extent = CGRectMake(0, 0, w, h);
    _images = [NSMutableArray array];
    NSMutableArray *placements = [NSMutableArray array];
    for (ZetDisplayTile *tile in layout.tiles) {
        [placements addObject:[NSValue valueWithRect:destination(tile.bounds, layout.bounds, _extent.size)]];
        [_images addObject:NSNull.null];
    }
    _placements = [placements copy];
    _space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    _black = [[CIImage imageWithColor:CIColor.blackColor] imageByCroppingToRect:_extent];
    NSDictionary *attrs = @{(__bridge id)kCVPixelBufferPixelFormatTypeKey:@(kCVPixelFormatType_32BGRA),
                            (__bridge id)kCVPixelBufferWidthKey:@(w), (__bridge id)kCVPixelBufferHeightKey:@(h),
                            (__bridge id)kCVPixelBufferMetalCompatibilityKey:@YES,
                            (__bridge id)kCVPixelBufferIOSurfacePropertiesKey:@{}};
    _poolLimit = @{(__bridge id)kCVPixelBufferPoolAllocationThresholdKey:@3};
    if (!_space || CVPixelBufferPoolCreate(NULL, NULL, (__bridge CFDictionaryRef)attrs, &_pool)) return nil;
    return self;
}
- (void)dealloc {
    if (_pool) CVPixelBufferPoolRelease(_pool);
    if (_space) CGColorSpaceRelease(_space);
}
- (CGSize)captureSize:(NSUInteger)i {
    CGRect rect = [_placements[i] rectValue];
    ZetDisplayTile *tile = _layout.tiles[i];
    return CGSizeMake(MAX(1, MIN(rect.size.width, round(tile.bounds.size.width * tile.scale))),
                      MAX(1, MIN(rect.size.height, round(tile.bounds.size.height * tile.scale))));
}
- (void)update:(NSUInteger)i image:(CVPixelBufferRef)pixel {
    CGRect rect = [_placements[i] rectValue];
    if (!pixel || CGRectIsEmpty(rect)) { _images[i] = NSNull.null; return; }
    CIImage *image = [CIImage imageWithCVPixelBuffer:pixel];
    CGSize size = image.extent.size;
    CGAffineTransform place = CGAffineTransformMake(rect.size.width/size.width, 0, 0,
        rect.size.height/size.height, rect.origin.x, rect.origin.y);
    _images[i] = [[[image imageByClampingToExtent] imageByApplyingTransform:place] imageByCroppingToRect:rect];
}
- (id)render:(CVReturn *)status {
    // Two buffers may still be in the hardware encoder when this frame is composed.
    CVPixelBufferRef output = NULL;
    *status = CVPixelBufferPoolCreatePixelBufferWithAuxAttributes(NULL, _pool, (__bridge CFDictionaryRef)_poolLimit, &output);
    if (*status) return nil;
    CIImage *scene = _black;
    for (id image in _images) {
        if (image != NSNull.null) scene = [image imageByCompositingOverImage:scene];
    }
    [_layout.renderer render:scene toCVPixelBuffer:output bounds:_extent colorSpace:_space];
    return CFBridgingRelease(output);
}
@end

@implementation ZetDesktopLayout (Preview)
- (id)previewWidth:(unsigned)w height:(unsigned)h
             fetch:(id (^)(SCContentFilter *, unsigned, unsigned))fetch {
    ZetDesktopCanvas *canvas = [[ZetDesktopCanvas alloc] initWithLayout:self width:w height:h];
    if (!canvas) return nil;
    // Each one-shot ScreenCaptureKit request has an independent completion/timeout.
    // Keep mutations of the canvas on this worker after those requests complete.
    NSMutableArray *pixels = [NSMutableArray arrayWithCapacity:_tiles.count];
    for (NSUInteger i=0; i<_tiles.count; i++) [pixels addObject:NSNull.null];
    dispatch_apply(_tiles.count, dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^(size_t i) {
        @autoreleasepool {
            CGSize size = [canvas captureSize:i];
            id image = fetch(self->_tiles[i].filter, (unsigned)size.width, (unsigned)size.height);
            if (image) { @synchronized(pixels) { pixels[i] = image; } }
        }
    });
    for (NSUInteger i=0; i<pixels.count; i++) {
        if (pixels[i] == NSNull.null) return nil;
        [canvas update:i image:(__bridge CVPixelBufferRef)pixels[i]];
    }
    CVReturn status;
    return [canvas render:&status];
}
@end

@implementation ZetDesktopStream {
    ZetDesktopLayout *_layout;
    ZetDesktopCanvas *_canvas;
    NSArray<SCStream *> *_streams;
    NSMutableIndexSet *_seen;
    dispatch_queue_t _queue;
    dispatch_source_t _timer;
    void (^_frame)(CVPixelBufferRef, CMTime);
    void (^_failure)(NSString *);
    unsigned _fps;
    BOOL _scheduled, _stopped;
    CFTimeInterval _nextFrame;
}
- (instancetype)initWithLayout:(ZetDesktopLayout *)layout width:(unsigned)w height:(unsigned)h
                           fps:(unsigned)fps queue:(dispatch_queue_t)queue
                         frame:(void (^)(CVPixelBufferRef, CMTime))frame failure:(void (^)(NSString *))failure {
    if (!(self = [super init])) return nil;
    _layout = layout;
    _canvas = [[ZetDesktopCanvas alloc] initWithLayout:layout width:w height:h];
    if (!_canvas) return nil;
    _queue = queue;
    _frame = [frame copy]; _failure = [failure copy];
    _fps = fps;
    _seen = [NSMutableIndexSet indexSet];
    // A one-shot timer, re-armed for each frame.
    _timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, queue);
    __weak ZetDesktopStream *weakSelf = self;
    dispatch_source_set_event_handler(_timer, ^{ [weakSelf renderFrame]; });
    dispatch_source_set_timer(_timer, DISPATCH_TIME_FOREVER, DISPATCH_TIME_FOREVER, 0);
    dispatch_resume(_timer);
    return self;
}
- (BOOL)start:(NSString **)reason {
    NSMutableArray *streams = [NSMutableArray array];
    for (NSUInteger i=0; i<_layout.tiles.count; i++) {
        SCStreamConfiguration *config = [SCStreamConfiguration new];
        CGSize size = [_canvas captureSize:i];
        config.width = (size_t)size.width; config.height = (size_t)size.height;
        config.pixelFormat = kCVPixelFormatType_32BGRA; config.colorSpaceName = kCGColorSpaceSRGB;
        config.minimumFrameInterval = CMTimeMake(1, (int32_t)_fps);
        config.queueDepth = 3; config.showsCursor = YES; config.scalesToFit = YES;
        if (@available(macOS 14.0,*)) config.preservesAspectRatio = NO;
        [streams addObject:[[SCStream alloc] initWithFilter:_layout.tiles[i].filter configuration:config delegate:self]];
    }
    _streams = [streams copy];
    for (SCStream *stream in _streams) {
        NSError *error = nil;
        if (![stream addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:_queue error:&error]) {
            *reason = ZetErrorMessage(@"Could not capture a desktop display.", error); return NO;
        }
    }
    dispatch_group_t ready = dispatch_group_create();
    __block NSError *startup = nil;
    for (SCStream *stream in _streams) {
        dispatch_group_enter(ready);
        [stream startCaptureWithCompletionHandler:^(NSError *error) {
            if (error) { @synchronized(self) { if (!startup) startup = error; } }
            dispatch_group_leave(ready);
        }];
    }
    if (dispatch_group_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 10*NSEC_PER_SEC))) {
        *reason = @"Timed out starting desktop capture."; return NO;
    }
    if (startup) { *reason = ZetErrorMessage(@"Could not start desktop capture.", startup); return NO; }
    return YES;
}
- (void)stop {
    _stopped = YES;
    dispatch_source_cancel(_timer);
    for (SCStream *stream in _streams) {
        [stream removeStreamOutput:self type:SCStreamOutputTypeScreen error:nil];
        [stream stopCaptureWithCompletionHandler:nil];
    }
    _streams = nil; _canvas = nil;
}
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    dispatch_async(_queue, ^{
        if (!self->_stopped) self->_failure(ZetErrorMessage(@"Desktop capture stopped.", error));
    });
}
- (void)scheduleFrame {
    if (_scheduled || _seen.count != _layout.tiles.count) return;
    _scheduled = YES;
    int64_t wait = (int64_t)(MAX(0, _nextFrame - CACurrentMediaTime()) * NSEC_PER_SEC);
    dispatch_source_set_timer(_timer, dispatch_time(DISPATCH_TIME_NOW, wait), DISPATCH_TIME_FOREVER, NSEC_PER_MSEC);
}
- (void)renderFrame {
    _scheduled = NO;
    if (_stopped) return;
    // Advance by whole frame periods. After a stall longer than a frame, restart from now.
    CFTimeInterval now = CACurrentMediaTime(), period = 1. / _fps;
    _nextFrame = _nextFrame + period < now ? now + period : _nextFrame + period;
    CVReturn status;
    __attribute__((objc_precise_lifetime)) id image = [_canvas render:&status];
    if (image) _frame((__bridge CVPixelBufferRef)image, CMClockGetTime(CMClockGetHostTimeClock()));
    else if (status == kCVReturnWouldExceedAllocationThreshold) [self scheduleFrame];
    else _failure([NSString stringWithFormat:@"Could not allocate desktop video frame (%d).", (int)status]);
}
- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type {
    if (_stopped || type != SCStreamOutputTypeScreen || !CMSampleBufferIsValid(sample)) return;
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    NSDictionary *info = attachments && CFArrayGetCount(attachments) ? (__bridge NSDictionary *)CFArrayGetValueAtIndex(attachments,0) : nil;
    NSNumber *status = info[SCStreamFrameInfoStatus];
    if (!status || status.integerValue == SCFrameStatusIdle) return;
    NSUInteger i = [_streams indexOfObjectIdenticalTo:stream];
    if (i == NSNotFound) return;
    CVPixelBufferRef pixel = NULL;
    if (status.integerValue == SCFrameStatusComplete || status.integerValue == SCFrameStatusStarted) {
        pixel = CMSampleBufferGetImageBuffer(sample);
        if (!pixel) return;
    }
    [self updateTile:i image:pixel];
}
- (void)updateTile:(NSUInteger)i image:(CVPixelBufferRef)pixel {
    // Blank or suspended sources clear their previous image. Static displays
    // keep their latest image while a different display is updating.
    [_canvas update:i image:pixel];
    [_seen addIndex:i];
    [self scheduleFrame];
}
@end

#ifdef NUVION_CAPTURE_TEST
#import "tests/DesktopCaptureFixture.inc"
#endif

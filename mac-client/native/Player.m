#import "Player.h"
#import "FrameGeneration.h"
#import "NativeError.h"
#import "GameInput.h"
#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Metal/Metal.h>
#import <MetalFX/MetalFX.h>
#import <QuartzCore/CAMetalLayer.h>
#import <QuartzCore/CABase.h>
#import <QuartzCore/CATransaction.h>
#import <VideoToolbox/VideoToolbox.h>
#include <stdatomic.h>
#ifdef NUVION_CAPTURE_TEST
extern uint64_t nuv_quality_match(const uint8_t *, size_t, BOOL);
extern void nuv_quality_measure(CVPixelBufferRef, uint64_t);
extern void zet_qa_presented(uint32_t, double);
#endif

// A sibling of the Metal surface, so even a click through the text uses the
// same video coordinates and first responder as a click on the picture.
@interface NuvDebugBar : NSView
-(void)setText:(NSString *)text;
@end

@implementation NuvDebugBar {
    NSTextField *_label;
    NSString *_text;
}
-(instancetype)initWithFrame:(NSRect)frame {
    self = [super initWithFrame:frame];
    if (self) {
        self.wantsLayer = YES;
        self.layer.backgroundColor = [NSColor colorWithSRGBRed:0.063 green:0.078 blue:0.098 alpha:0.94].CGColor;
        self.accessibilityElement = YES;
        self.accessibilityRole = NSAccessibilityStaticTextRole;
        self.accessibilityLabel = @"Stream diagnostics";
        _label = [NSTextField wrappingLabelWithString:@""];
        _label.font = [NSFont fontWithName:@"LiniyaMono-Regular" size:13]
            ?: [NSFont monospacedSystemFontOfSize:13 weight:NSFontWeightRegular];
        _label.textColor = [NSColor colorWithSRGBRed:0.90 green:0.93 blue:0.95 alpha:1];
        _label.accessibilityElement = NO;
        _label.translatesAutoresizingMaskIntoConstraints = NO;
        [self addSubview:_label];
        [NSLayoutConstraint activateConstraints:@[
            [_label.leadingAnchor constraintEqualToAnchor:self.leadingAnchor constant:10],
            [_label.trailingAnchor constraintEqualToAnchor:self.trailingAnchor constant:-10],
            [_label.topAnchor constraintEqualToAnchor:self.topAnchor constant:5],
            [_label.bottomAnchor constraintEqualToAnchor:self.bottomAnchor constant:-5],
        ]];
    }
    return self;
}
-(NSView *)hitTest:(NSPoint)point { return nil; }
-(id)accessibilityValue { return _text; }
-(void)wrapMetrics {
    NSRange status = [_text rangeOfString:@"\n"];
    if (status.location == NSNotFound) {
        _label.stringValue = _text;
        return;
    }
    // Use the cell's actual text area, including AppKit's internal padding.
    NSRect bounds = NSMakeRect(0, 0, MAX(0., NSWidth(self.bounds) - 20.), 100.);
    CGFloat width = NSWidth([_label.cell titleRectForBounds:bounds]);
    NSDictionary *font = @{NSFontAttributeName:_label.font};
    NSString *gap = @"  ·  ";
    CGFloat gapWidth = ceil([gap sizeWithAttributes:font].width);
    NSMutableString *lines = [NSMutableString stringWithCapacity:_text.length];
    CGFloat used = 0;
    NSString *metrics = [_text substringToIndex:status.location];
    for (NSString *field in [metrics componentsSeparatedByString:gap]) {
        CGFloat advance = ceil([field sizeWithAttributes:font].width);
        if (lines.length) {
            if (used + gapWidth + advance > width) {
                [lines appendString:@"\n"];
                used = 0;
            } else {
                [lines appendString:gap];
                used += gapWidth;
            }
        }
        // An oversized value gets a line of its own and can still word-wrap.
        [lines appendString:field];
        used += advance;
    }
    [lines appendString:[_text substringFromIndex:status.location]];
    _label.stringValue = lines;
}
-(void)setText:(NSString *)text {
    _text = text;
    [self wrapMetrics];
}
-(void)setFrameSize:(NSSize)size {
    CGFloat oldWidth = NSWidth(self.bounds);
    [super setFrameSize:size];
    if (_text && oldWidth != NSWidth(self.bounds)) [self wrapMetrics];
}
@end

@interface NuvPlayer : NSObject <NSWindowDelegate, NuvGameInputSink> {
@public
    NuvPlayerStats stats;
    uint64_t drawableWaitUs, drawableWaitCount;
    uint64_t readyToCommitUs, commitToPresentUs, gpuEndToPresentUs, gpuEndToPresentCount;
    // Used only by the serial producer, including decoder reconfiguration.
    VTDecompressionSessionRef decoder;
    CMVideoFormatDescriptionRef format;
    BOOL hevc;
    NSData *vps, *sps, *pps;
    atomic_bool needsKeyframe, decoderInvalid;
    dispatch_semaphore_t decodeSlots;
}
@property(nonatomic) void *context;
@property(nonatomic) NuvPlayerEvent event;
@property(nonatomic, copy) NSString *inputGrant; // main thread only
@property(nonatomic, strong) NSWindow *window;
@property(nonatomic, strong) CAMetalLayer *metal;
@property(nonatomic, strong) id<MTLCommandQueue> commands;
@property(nonatomic, strong) id<MTLRenderPipelineState> pipeline;
-(BOOL)open:(BOOL)showOnFirstFrame hostName:(NSString *)hostName;
-(void)emit:(int)kind text:(NSString *)text;
-(void)receive:(CVPixelBufferRef)image submitted:(double)submitted timestamp:(uint32_t)timestamp;
-(void)fail:(NSString *)reason;
-(void)setGrant:(NSString *)grant;
-(void)setDebugText:(NSString *)text;
-(void)setMetalFX:(BOOL)enabled;
-(void)setVsync:(BOOL)enabled;
-(void)setFrameGeneration:(BOOL)enabled;
-(void)stop;
@end

// Decode into IOSurface-backed NV12. The GPU samples the two planes in place.
static NSString *const shaderSource =
    @"#include <metal_stdlib>\nusing namespace metal;\n"
    "struct Vertex { float4 pos [[position]]; float2 uv; };\n"
    "vertex Vertex screenVertex(uint i [[vertex_id]]) {\n"
    "  float2 xy = float2(i == 1 ? 3 : -1, i == 2 ? 3 : -1);\n"
    "  return {float4(xy,0,1), float2((xy.x+1)*0.5, (1-xy.y)*0.5)}; }\n"
    "fragment float4 screenColor(Vertex v [[stage_in]], texture2d<float> yp [[texture(0)]],\n"
    " texture2d<float> uvp [[texture(1)]], constant float4 &c [[buffer(0)]],\n"
    " constant float4 &region [[buffer(1)]]) {\n"
    " constexpr sampler s(coord::normalized, address::clamp_to_edge, filter::linear);\n"
    " float2 p = region.xy + v.uv * region.zw;\n"
    " float y = (yp.sample(s,p).r * 255.0 - 16.0) / 219.0;\n"
    " float2 uv = (uvp.sample(s,p).rg * 255.0 - 128.0) / 224.0;\n"
    " return float4(y+c.x*uv.y, y-c.y*uv.x-c.z*uv.y, y+c.w*uv.x, 1); }\n"
    "fragment float4 screenRGB(Vertex v [[stage_in]], texture2d<float> rgb [[texture(0)]]) {\n"
    " constexpr sampler s(coord::normalized, address::clamp_to_edge, filter::nearest);\n"
    " return rgb.sample(s, v.uv); }";

static id<MTLRenderPipelineState> videoPipeline(id<MTLDevice> device, id<MTLLibrary> library,
                                                 NSString *fragment, NSError **error) {
    MTLRenderPipelineDescriptor *descriptor = [MTLRenderPipelineDescriptor new];
    descriptor.vertexFunction = [library newFunctionWithName:@"screenVertex"];
    descriptor.fragmentFunction = [library newFunctionWithName:fragment];
    descriptor.colorAttachments[0].pixelFormat = MTLPixelFormatBGRA8Unorm;
    return [device newRenderPipelineStateWithDescriptor:descriptor error:error];
}

static id<MTLTexture> scalerTexture(id<MTLDevice> device, NSUInteger width, NSUInteger height,
                                    MTLTextureUsage usage) {
    MTLTextureDescriptor *texture = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
        width:width height:height mipmapped:NO];
    texture.storageMode = MTLStorageModePrivate;
    texture.usage = usage;
    return [device newTextureWithDescriptor:texture];
}

static id<MTLRenderCommandEncoder> videoPass(id<MTLCommandBuffer> command, id<MTLTexture> target, CGRect box) {
    MTLRenderPassDescriptor *pass = [MTLRenderPassDescriptor renderPassDescriptor];
    MTLRenderPassColorAttachmentDescriptor *color = pass.colorAttachments[0];
    color.texture = target;
    color.loadAction = box.size.width == (double)target.width && box.size.height == (double)target.height
        ? MTLLoadActionDontCare : MTLLoadActionClear;
    color.clearColor = MTLClearColorMake(0,0,0,1);
    color.storeAction = MTLStoreActionStore;
    id<MTLRenderCommandEncoder> encoder = [command renderCommandEncoderWithDescriptor:pass];
    [encoder setViewport:(MTLViewport){box.origin.x, box.origin.y, box.size.width, box.size.height, 0, 1}];
    return encoder;
}

@implementation NuvPlayer {
    NuvSurface *_surface;
    NuvDebugBar *_debugBar;
    CVMetalTextureCacheRef _cache;
    dispatch_queue_t _drawQueue;
    // One bounded job per player. Only the worker touches the VT session.
    dispatch_queue_t _generationQueue;
    dispatch_group_t _generationJob;
    NuvFrameGenerator *_generator;
    NSUInteger _generationEpoch;
    size_t _generationWidth, _generationHeight;
    NSInteger _refreshRate;
    // Draw queue only. Retain one original, never a generated picture.
    id _previous;
    uint32_t _previousTimestamp;
    double _previousArrival;
    NSUInteger _previousEpoch;
    BOOL _previousEligible, _pairedDrawables;
    id<MTLLibrary> _shaders;
    BOOL _supportsFX, _enableFX, _liveResize, _fullScreenTransition;
    NSUInteger _renderInputWidth, _renderInputHeight;
    // Draw queue only. The input and output textures are reused in GPU queue order.
    // A scaler whose output fills the drawable writes straight into it.
    MTLFXSpatialScalerDescriptor *_fxConfig;
    id<MTLFXSpatialScaler> _fx;
    BOOL _fxFills, _fxDirect;
    id<MTLRenderPipelineState> _showRGB;
    // A single outstanding draw job; while it waits for a drawable, decoded
    // frames replace this one slot. No unbounded queue of surface references.
    id _latest;
    double _latestStart, _latestArrival;
    BOOL _renderQueued, _stopped, _fatal, _timestampValid, _showOnFirstFrame;
    uint32_t _latestTimestamp;
}
-(void)emit:(int)kind text:(NSString *)text {
    @synchronized(self) {
        if (!_stopped && _event) _event(_context, kind, text.UTF8String ?: "",
                                      kind == NuvInput ? _inputGrant.UTF8String : NULL);
    }
}
-(void)fail:(NSString *)reason {
    @synchronized(self) {
        if (_fatal) return;
        _fatal = YES;
        [self emit:NuvError text:reason];
    }
}
-(void)showWindow {
    // A host approval may arrive while the launcher is in the background.
    if (@available(macOS 14.0, *)) [NSApp activate];
    else [NSApp activateIgnoringOtherApps:YES];
    [_window makeKeyAndOrderFront:nil];
    [_surface adjustPixels];
}
-(BOOL)open:(BOOL)showOnFirstFrame hostName:(NSString *)hostName {
    id<MTLDevice> device = MTLCreateSystemDefaultDevice();
    if (!device) { [self fail:@"No Metal device is available."]; return NO; }
    NSError *error = nil;
    _shaders = [device newLibraryWithSource:shaderSource options:nil error:&error];
    if (!_shaders) { [self fail:ZetErrorMessage(@"Could not compile the Metal shaders.", error)]; return NO; }
    _pipeline = videoPipeline(device, _shaders, @"screenColor", &error);
    _supportsFX = [MTLFXSpatialScalerDescriptor supportsDevice:device];
    _commands = [device newCommandQueue];
    if (!_pipeline || !_commands || CVMetalTextureCacheCreate(NULL, NULL, device, NULL, &_cache)) {
        [self fail:ZetErrorMessage(@"Could not create a Metal render surface.", error)];
        return NO;
    }
    _drawQueue = dispatch_queue_create("io.nuvion.game.present", DISPATCH_QUEUE_SERIAL);
    _generationQueue = dispatch_queue_create("io.nuvion.game.interpolate", DISPATCH_QUEUE_SERIAL);
    _generationJob = dispatch_group_create();
    atomic_init(&needsKeyframe, true);
    atomic_init(&decoderInvalid, false);
    decodeSlots = dispatch_semaphore_create(3);
    _metal = [CAMetalLayer layer];
    _metal.device = device;
    _metal.pixelFormat = MTLPixelFormatBGRA8Unorm;
    _metal.maximumDrawableCount = 2;
    _metal.framebufferOnly = !_supportsFX;
    CGColorSpaceRef color = CGColorSpaceCreateWithName(kCGColorSpaceITUR_709);
    _metal.colorspace = color;
    CGColorSpaceRelease(color);
    NSRect rect = NSMakeRect(0, 0, 960, 540);
#ifdef NUVION_CAPTURE_TEST
    NSDictionary *env = NSProcessInfo.processInfo.environment;
    NSInteger qaWidth = [env[@"ZET_QA_VIEW_WIDTH"] integerValue], qaHeight = [env[@"ZET_QA_VIEW_HEIGHT"] integerValue];
    CGFloat scale = NSScreen.mainScreen.backingScaleFactor;
    if (env[@"NUVION_QA_DIR"] && qaWidth > 0 && qaHeight > 0 && scale > 0)
        rect.size = NSMakeSize((CGFloat)qaWidth / scale, (CGFloat)qaHeight / scale);
#endif
    NSView *content = [[NSView alloc] initWithFrame:rect];
    content.wantsLayer = YES;
    _surface = [[NuvSurface alloc] initWithFrame:rect];
    _surface.inputSink = self;
    _surface.layer = _metal;
    _surface.wantsLayer = YES;
    _surface.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    [content addSubview:_surface];
    _window = [[NSWindow alloc] initWithContentRect:rect styleMask:NSWindowStyleMaskTitled |
               NSWindowStyleMaskClosable | NSWindowStyleMaskResizable | NSWindowStyleMaskMiniaturizable
               backing:NSBackingStoreBuffered defer:NO];
    _window.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
    _window.contentView = content;
    _window.title = hostName;
    _window.tabbingMode = NSWindowTabbingModeDisallowed;
    _window.collectionBehavior = NSWindowCollectionBehaviorFullScreenPrimary;
    _window.releasedWhenClosed = NO;
    _window.acceptsMouseMovedEvents = YES;
    _window.delegate = self;
    [self updateRefreshRate];
    [_surface installInput];
    [_window center];
    [_window makeFirstResponder:_surface];
    _showOnFirstFrame = showOnFirstFrame;
    if (!showOnFirstFrame) [self showWindow];
    return YES;
}
-(void)inputNotice:(NSString *)message { [self emit:NuvInputNotice text:message]; }
-(CGSize)inputVideoSize {
    @synchronized(self) { return CGSizeMake(stats.width, stats.height); }
}
-(void)sendInputEvent:(NSDictionary *)input {
    NSData *json = [NSJSONSerialization dataWithJSONObject:input options:0 error:nil];
    [self emit:NuvInput text:[[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding]];
}
-(void)setGrant:(NSString *)grant {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (self.inputGrant == grant || [self.inputGrant isEqualToString:grant]) return;
        self->_surface.granted = NO;
        self.inputGrant = grant;
        self->_surface.granted = grant != nil;
    });
}
-(void)setDebugText:(NSString *)text {
    NSView *content = _window.contentView;
    if (!text || !content) {
        [_debugBar removeFromSuperview];
        _debugBar = nil;
        return;
    }
    if (!_debugBar) {
        _debugBar = [[NuvDebugBar alloc] initWithFrame:NSZeroRect];
        _debugBar.translatesAutoresizingMaskIntoConstraints = NO;
        [content addSubview:_debugBar];
        [NSLayoutConstraint activateConstraints:@[
            [_debugBar.topAnchor constraintEqualToAnchor:content.safeAreaLayoutGuide.topAnchor],
            [_debugBar.leadingAnchor constraintEqualToAnchor:content.leadingAnchor],
            [_debugBar.trailingAnchor constraintEqualToAnchor:content.trailingAnchor],
        ]];
    }
    [_debugBar setText:text];
}
-(void)setMetalFX:(BOOL)enabled {
    @synchronized(self) {
        if (_enableFX == enabled) return;
        _enableFX = enabled;
        stats.render_revision++;
        stats.metalfx_state = !enabled ? NuvFXOff : _supportsFX ? NuvFXWaiting : NuvFXUnavailable;
    }
    if (!enabled) dispatch_async(_drawQueue, ^{
        @synchronized(self) {
            if (self->_enableFX) return;
        }
        self->_fx = nil;
        self->_fxConfig = nil;
    });
}
-(void)updateRefreshRate {
    NSInteger hz = (_window.screen ?: NSScreen.mainScreen).maximumFramesPerSecond;
    @synchronized(self) { _refreshRate = hz > 0 ? hz : 60; }
}
-(void)windowDidChangeScreen:(NSNotification *)note { [self updateRefreshRate]; }
-(void)setFrameGeneration:(BOOL)enabled {
    @synchronized(self) {
        NuvGenerationStats *fg = &stats.generation;
        if ((fg->state != NuvGenOff) == enabled) return;
        _generationEpoch++;
        stats.render_revision++;
        fg->state = !enabled ? NuvGenOff : nuv_player_supports_frame_generation() ? NuvGenWaiting : NuvGenUnavailable;
        fg->width = fg->height = 0;
        fg->error = 0;
        _generationWidth = _generationHeight = 0;
        if (!enabled) {
            dispatch_async(_drawQueue, ^{ self->_previous = nil; });
            dispatch_async(_generationQueue, ^{ self->_generator = nil; });
        }
    }
}
-(void)setVsync:(BOOL)enabled {
    dispatch_async(dispatch_get_main_queue(), ^{ self.metal.displaySyncEnabled = enabled; });
}
// The drawable is nil unless the output covers it exactly.
-(id<MTLFXSpatialScaler>)scalerForWidth:(NSUInteger)w height:(NSUInteger)h
                            outputWidth:(NSUInteger)outW height:(NSUInteger)outH
                               drawable:(id<MTLTexture>)drawable {
    if (_fxConfig.inputWidth == w && _fxConfig.inputHeight == h &&
        _fxConfig.outputWidth == outW && _fxConfig.outputHeight == outH && _fxFills == (drawable != nil)) return _fx;
    _fx = nil;
    _fxFills = drawable != nil;
    _fxConfig = [MTLFXSpatialScalerDescriptor new];
    _fxConfig.inputWidth = w; _fxConfig.inputHeight = h;
    _fxConfig.outputWidth = outW; _fxConfig.outputHeight = outH;
    _fxConfig.colorTextureFormat = MTLPixelFormatBGRA8Unorm;
    _fxConfig.outputTextureFormat = MTLPixelFormatBGRA8Unorm;
    // The NV12 matrix gives display-referred RGB, before Core Animation color matching.
    _fxConfig.colorProcessingMode = MTLFXSpatialScalerColorProcessingModePerceptual;
    id<MTLDevice> device = _metal.device;
    if (!_showRGB) _showRGB = videoPipeline(device, _shaders, @"screenRGB", NULL);
    if (!_showRGB) return nil;
    id<MTLFXSpatialScaler> scaler = [_fxConfig newSpatialScalerWithDevice:device];
    if (!scaler) return nil;
    scaler.colorTexture = scalerTexture(device, w, h, scaler.colorTextureUsage | MTLTextureUsageRenderTarget);
    _fxDirect = drawable && (drawable.usage & scaler.outputTextureUsage) == scaler.outputTextureUsage;
    if (!_fxDirect)
        scaler.outputTexture = scalerTexture(device, outW, outH, scaler.outputTextureUsage | MTLTextureUsageShaderRead);
    if (!scaler.colorTexture || (!_fxDirect && !scaler.outputTexture)) return nil;
    scaler.inputContentWidth = w;
    scaler.inputContentHeight = h;
    _fx = scaler;
    return scaler;
}
-(void)windowDidResignKey:(NSNotification *)note { [_surface releaseInput]; }
-(void)windowWillStartLiveResize:(NSNotification *)note { @synchronized(self) { _liveResize = YES; } }
-(void)windowDidEndLiveResize:(NSNotification *)note { @synchronized(self) { _liveResize = NO; } }
-(void)setFullScreenTransition:(BOOL)active { @synchronized(self) { _fullScreenTransition = active; } }
-(void)windowWillEnterFullScreen:(NSNotification *)note { [self setFullScreenTransition:YES]; }
-(void)windowWillExitFullScreen:(NSNotification *)note { [self setFullScreenTransition:YES]; }
-(void)windowDidEnterFullScreen:(NSNotification *)note { [self setFullScreenTransition:NO]; }
-(void)windowDidExitFullScreen:(NSNotification *)note { [self setFullScreenTransition:NO]; }
-(void)windowDidFailToEnterFullScreen:(NSWindow *)window { [self setFullScreenTransition:NO]; }
-(void)windowDidFailToExitFullScreen:(NSWindow *)window { [self setFullScreenTransition:NO]; }
-(void)windowWillClose:(NSNotification *)note {
    [_surface removeInput];
    [self emit:NuvClosed text:@""];
}
-(void)stop {
    @synchronized(self) { _stopped = YES; _event = NULL; _latest = nil; }
    if (decoder) {
        VTDecompressionSessionWaitForAsynchronousFrames(decoder);
        VTDecompressionSessionInvalidate(decoder);
        CFRelease(decoder); decoder = NULL;
    }
    if (format) { CFRelease(format); format = NULL; }
    // May be called by the main thread itself or by a transport executor.
    void (^close)(void) = ^{
        [self->_surface removeInput];
        self.window.delegate = nil;
        [self.window close];
        self.window = nil;
    };
    if (NSThread.isMainThread) close(); else dispatch_async(dispatch_get_main_queue(), close);
}
-(void)dealloc {
    if (_cache) CFRelease(_cache);
}
-(void)receive:(CVPixelBufferRef)image submitted:(double)submitted timestamp:(uint32_t)timestamp {
    double decodedAt = CACurrentMediaTime();
    CGSize display = CVImageBufferGetDisplaySize(image);
    BOOL reveal;
    @synchronized(self) {
        if (_stopped || _fatal) return;
        stats.decoded++;
        stats.decode_us += (uint64_t)(fmax(0,decodedAt - submitted) * 1e6);
        // Async decode callbacks may be out of order; never replace a newer
        // displayed or waiting picture by an older one, including at RTP wrap.
        if (_timestampValid && (uint32_t)(timestamp - _latestTimestamp) >= 0x80000000u) {
            stats.dropped++;
            stats.presentation_drops.stale_timestamp++;
            return;
        }
        _timestampValid = YES;
        _latestTimestamp = timestamp;
        stats.width = (uint32_t)llround(display.width);
        stats.height = (uint32_t)llround(display.height);
        if (_latest) {
            stats.dropped++;
            stats.presentation_drops.replaced_before_draw++;
        }
        _latest = (__bridge id)image;
        _latestStart = submitted;
        _latestArrival = decodedAt;
        if (_renderQueued) return;
        _renderQueued = YES;
        reveal = _showOnFirstFrame;
        _showOnFirstFrame = NO;
    }
    if (reveal) {
        dispatch_async(dispatch_get_main_queue(), ^{
            @synchronized(self) {
                if (self->_stopped || self->_fatal) return;
                [self showWindow];
            }
            [self scheduleDraw];
        });
    } else [self scheduleDraw];
}
-(void)scheduleDraw {
    dispatch_async(_drawQueue, ^{
        while ([self drawLatest]) { }
    });
}
-(id<CAMetalDrawable>)nextDrawable {
    double waiting = CACurrentMediaTime();
    id<CAMetalDrawable> drawable = [_metal nextDrawable];
    double waited = CACurrentMediaTime() - waiting;
    @synchronized(self) {
        // Include timeouts. The layer may wait before it returns nil.
        drawableWaitUs += (uint64_t)llround(waited * 1e6);
        drawableWaitCount++;
    }
    return drawable;
}
-(id)midpointFor:(id)image timestamp:(uint32_t)timestamp arrival:(double)arrival
            hold:(double *)hold {
    NSUInteger epoch;
    NSInteger refresh;
    CVPixelBufferRef current = (__bridge CVPixelBufferRef)image;
    size_t width = CVPixelBufferGetWidth(current), height = CVPixelBufferGetHeight(current);
    @synchronized(self) {
        if (stats.generation.state == NuvGenOff) return nil;
        if (stats.generation.state == NuvGenUnavailable &&
            (!_generationWidth || (_generationWidth == width && _generationHeight == height))) return nil;
        epoch = _generationEpoch;
        refresh = _refreshRate;
    }
    id previous = _previous;
    uint32_t ticks = timestamp - _previousTimestamp;
    double gap = arrival - _previousArrival;
    BOOL continuous = previous && _previousEpoch == epoch && gap > 0 && gap < 0.1;
    _previous = image;
    _previousTimestamp = timestamp;
    _previousArrival = arrival;
    _previousEpoch = epoch;
    CVPixelBufferRef prior = (__bridge CVPixelBufferRef)previous;
    if (!continuous || width != CVPixelBufferGetWidth(prior) || height != CVPixelBufferGetHeight(prior) ||
        !CGRectEqualToRect(CVImageBufferGetCleanRect(current), CVImageBufferGetCleanRect(prior))) {
        _previousEligible = NO;
        return nil;
    }
    // Allow capture jitter around half the display rate. Don't turn a long
    // stall or an already fast stream into a queue of synthetic pictures.
    double half = (double)ticks / 180000.;
    BOOL eligible = half >= 0.9 / (double)refresh && half <= 1./40.;
    BOOL wasEligible = _previousEligible;
    _previousEligible = eligible;
    double deadline = arrival + half * 0.75;
    BOOL warm;
    @synchronized(self) {
        if (epoch != _generationEpoch || _stopped) return nil;
        // An isolated late frame must not load a model or change buffering.
        // Require two successive intervals to switch either way.
        if (!eligible) {
            if (!wasEligible) stats.generation.state = NuvGenBypass;
            return nil;
        }
        if (!wasEligible && stats.generation.state != NuvGenActive) return nil;
        if (CACurrentMediaTime() >= deadline ||
            dispatch_group_wait(_generationJob, DISPATCH_TIME_NOW)) {
            stats.generation.skipped++;
            return nil;
        }
        warm = _generationWidth == width && _generationHeight == height;
        if (!warm) {
            _generationWidth = width;
            _generationHeight = height;
            stats.generation.state = NuvGenWaiting;
            stats.generation.error = 0;
        }
    }
    __block id middle = nil;
    dispatch_group_async(_generationJob, _generationQueue, ^{
        @autoreleasepool {
            @synchronized(self) {
                if (epoch != self->_generationEpoch || self->_stopped) return;
            }
            if (!warm) {
                self->_generator = nil;
                self->_generator = [[NuvFrameGenerator alloc] initWithWidth:width height:height];
            }
            NuvFrameGenerator *gen = self->_generator;
            double begin = CACurrentMediaTime();
            middle = [gen midpointFrom:previous to:image ticks:ticks];
            uint64_t elapsed = (uint64_t)llround((CACurrentMediaTime() - begin)*1e6);
            @synchronized(self) {
                if (epoch != self->_generationEpoch || self->_stopped) return;
                NuvGenerationStats *fg = &self->stats.generation;
                fg->width = (uint32_t)gen.width;
                fg->height = (uint32_t)gen.height;
                fg->error = gen.error;
                fg->state = middle ? NuvGenActive : NuvGenUnavailable;
                if (middle) {
                    fg->computed++;
                    fg->compute_us += elapsed;
                }
            }
        }
    });
    // Model loading may take seconds. Never wait for startup, and abandon a
    // late result before it can displace an original or accumulate latency.
    double budget = deadline - CACurrentMediaTime();
    BOOL missed = !warm || budget <= 0 ||
        dispatch_group_wait(_generationJob, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(budget * 1e9)));
    @synchronized(self) {
        if (epoch != _generationEpoch || _stopped) return nil;
        if (missed || _latest) { stats.generation.skipped++; return nil; }
    }
    // Anchor the original to the actual presentation of the midpoint.
    // Leave room for RTP jitter near a single display refresh interval.
    *hold = half * 0.9;
    return middle;
}
-(BOOL)drawLatest {
    @autoreleasepool {
        BOOL pairs, originalOnly;
        @synchronized(self) {
            if (!_latest || _stopped || _fatal) { _renderQueued = NO; return NO; }
            pairs = stats.generation.state == NuvGenActive;
            originalOnly = stats.generation.state == NuvGenOff;
        }
        // Only the serial draw queue changes the presentation mode. A frame
        // pair needs the command buffer's minimum-duration presentation API.
        BOOL transaction = originalOnly && _metal.displaySyncEnabled;
        if (_metal.presentsWithTransaction != transaction || _pairedDrawables != pairs) {
            // The draw queue has no run loop to commit implicit layer changes.
            [CATransaction begin];
            _metal.presentsWithTransaction = transaction;
            // A pair needs a third drawable alongside the visible picture.
            if (_pairedDrawables != pairs) {
                _metal.maximumDrawableCount = pairs ? 3 : 2;
                _pairedDrawables = pairs;
            }
            [CATransaction commit];
        }
        id<CAMetalDrawable> drawable = [self nextDrawable];
        id image;
        double start, arrival;
        uint32_t timestamp;
        BOOL enableFX, resizing, generate;
        @synchronized(self) {
            image = _latest; start = _latestStart; _latest = nil;
            timestamp = _latestTimestamp;
            arrival = _latestArrival;
            enableFX = _enableFX; resizing = _liveResize || _fullScreenTransition;
            generate = !transaction && stats.generation.state != NuvGenOff && !resizing;
            if (!image || _stopped) { _renderQueued = NO; return NO; }
        }
        double hold = 0;
        if (drawable && generate) {
            id middle = [self midpointFor:image timestamp:timestamp arrival:arrival hold:&hold];
            if (middle && [self render:middle original:image drawable:drawable timestamp:timestamp start:start ready:arrival hold:0
                               metalFX:enableFX resizing:resizing]) {
                drawable = nil;
                drawable = [self nextDrawable];
            } else hold = 0;
        }
        @synchronized(self) {
            if (_stopped || _fatal) { _renderQueued = NO; return NO; }
            if (!drawable) {
                stats.dropped++;
                stats.presentation_drops.drawable_unavailable++;
                return YES;
            }
        }
        [self render:image original:image drawable:drawable timestamp:timestamp start:start ready:arrival hold:hold
            metalFX:enableFX resizing:resizing];
        return YES;
    }
}
-(BOOL)render:(id)image original:(id)original drawable:(id<CAMetalDrawable>)drawable
        timestamp:(uint32_t)timestamp start:(double)start ready:(double)ready hold:(double)hold metalFX:(BOOL)enableFX resizing:(BOOL)resizing {
    BOOL generated = image != original;
    CVPixelBufferRef buffer = (__bridge CVPixelBufferRef)image;
    CVPixelBufferRef reference = (__bridge CVPixelBufferRef)original;
    CVMetalTextureRef planeY = NULL, planeUV = NULL;
    CVReturn yStatus = CVMetalTextureCacheCreateTextureFromImage(NULL, _cache, buffer, NULL, MTLPixelFormatR8Unorm,
        CVPixelBufferGetWidthOfPlane(buffer, 0), CVPixelBufferGetHeightOfPlane(buffer, 0), 0, &planeY);
    CVReturn uvStatus = CVMetalTextureCacheCreateTextureFromImage(NULL, _cache, buffer, NULL, MTLPixelFormatRG8Unorm,
        CVPixelBufferGetWidthOfPlane(buffer, 1), CVPixelBufferGetHeightOfPlane(buffer, 1), 1, &planeUV);
    if (yStatus || uvStatus) {
        if (planeY) CFRelease(planeY);
        if (planeUV) CFRelease(planeUV);
        if (generated) {
            @synchronized(self) {
                if (stats.generation.state != NuvGenOff) {
                    stats.generation.state = NuvGenUnavailable;
                    stats.generation.error = yStatus ?: uvStatus;
                    stats.generation.skipped++;
                }
            }
        } else [self fail:@"Could not map the video frame to Metal textures."];
        return NO;
    }
    id yView = CFBridgingRelease(planeY), uvView = CFBridgingRelease(planeUV);
    CGSize display = CVImageBufferGetDisplaySize(reference);
    CGRect clean = CVImageBufferGetCleanRect(reference);
    NSUInteger viewW = drawable.texture.width, viewH = drawable.texture.height;
    CGSize fit = NuvVideoRect(CGSizeMake(viewW, viewH), display).size;
    NSUInteger outW = (NSUInteger)MAX(1, llround(fit.width)), outH = (NSUInteger)MAX(1, llround(fit.height));
    CGRect box = CGRectMake((viewW-outW)/2, (viewH-outH)/2, outW, outH);
    NSUInteger srcW = (NSUInteger)MAX(1, llround(clean.size.width));
    NSUInteger srcH = (NSUInteger)MAX(1, llround(clean.size.height));
    id<MTLFXSpatialScaler> scaler = nil;
    uint32_t fxState = NuvFXOff;
    if (enableFX) {
        if (!_supportsFX) fxState = NuvFXUnavailable;
        else if (outW < srcW || outH < srcH || (outW == srcW && outH == srcH))
            fxState = NuvFXNoUpscale;
        // Allocate full-size MetalFX textures once the drag or full-screen
        // animation has settled on its final backing-pixel dimensions.
        else if (resizing) fxState = NuvFXResizing;
        else {
            BOOL fills = outW == viewW && outH == viewH;
            scaler = [self scalerForWidth:srcW height:srcH outputWidth:outW height:outH
                                 drawable:fills ? drawable.texture : nil];
            fxState = scaler ? NuvFXActive : NuvFXUnavailable;
        }
    }
    if (_fxConfig && !scaler && fxState != NuvFXUnavailable) {
        _fx = nil; _fxConfig = nil;
    }
    // Resizing or disabling MetalFX can release the current scaler while
    // its last GPU command still uses its private scratch and textures.
    NSArray *resources = scaler ? @[image, yView, uvView, scaler] : @[image, yView, uvView];
    id<MTLCommandBuffer> command = [_commands commandBuffer];
    id<MTLRenderCommandEncoder> enc = scaler
        ? videoPass(command, scaler.colorTexture, CGRectMake(0, 0, srcW, srcH))
        : videoPass(command, drawable.texture, box);
    if (!enc) { [self fail:@"Could not start the Metal render pass."]; return NO; }
    [enc setRenderPipelineState:_pipeline];
    [enc setFragmentTexture:CVMetalTextureGetTexture(planeY) atIndex:0];
    [enc setFragmentTexture:CVMetalTextureGetTexture(planeUV) atIndex:1];
    CFTypeRef matrix = CVBufferCopyAttachment(reference, kCVImageBufferYCbCrMatrixKey, NULL);
    BOOL sd = matrix ? CFEqual(matrix, kCVImageBufferYCbCrMatrix_ITU_R_601_4) : display.height < 720;
    BOOL bt2020 = matrix && CFEqual(matrix, kCVImageBufferYCbCrMatrix_ITU_R_2020);
    if (matrix) CFRelease(matrix);
    float kr = sd ? 0.299f : bt2020 ? 0.2627f : 0.2126f;
    float kb = sd ? 0.114f : bt2020 ? 0.0593f : 0.0722f;
    float kg = 1 - kr - kb;
    float color[] = {2*(1-kr), 2*kb*(1-kb)/kg, 2*kr*(1-kr)/kg, 2*(1-kb)};
    [enc setFragmentBytes:color length:sizeof(color) atIndex:0];
    // Both images use the same normalized source rectangle. The midpoint
    // samples its smaller planes directly, without rebuilding the scaler.
    double w = CVPixelBufferGetWidth(reference), h = CVPixelBufferGetHeight(reference);
    float region[] = {(float)(clean.origin.x/w), (float)(clean.origin.y/h),
                      (float)(clean.size.width/w), (float)(clean.size.height/h)};
    [enc setFragmentBytes:region length:sizeof(region) atIndex:1];
    [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
    [enc endEncoding];
    if (scaler) {
        if (_fxDirect) scaler.outputTexture = drawable.texture;
        [scaler encodeToCommandBuffer:command];
        if (!_fxDirect) {
            // Place the upscaled image at 1:1 pixels and clear the letterbox margins.
            enc = videoPass(command, drawable.texture, box);
            if (!enc) { [self fail:@"Could not display the MetalFX output."]; return NO; }
            [enc setRenderPipelineState:_showRGB];
            [enc setFragmentTexture:scaler.outputTexture atIndex:0];
            [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            [enc endEncoding];
        }
    }
    uint64_t revision = 0;
    @synchronized(self) {
        if (_enableFX == enableFX) {
            if (stats.metalfx_state != fxState || stats.output_width != outW || stats.output_height != outH ||
                _renderInputWidth != srcW || _renderInputHeight != srcH) stats.render_revision++;
            stats.metalfx_state = fxState;
            stats.output_width = (uint32_t)outW;
            stats.output_height = (uint32_t)outH;
            _renderInputWidth = srcW; _renderInputHeight = srcH;
            revision = stats.render_revision;
        }
    }
    // GPU completion and presentation callbacks may run in either order.
    // Only pair times from the same original, under the stats lock.
    __block double gpuEnd = 0;
    [command addCompletedHandler:^(id<MTLCommandBuffer> cb) {
        (void)resources.count;
        if (cb.status == MTLCommandBufferStatusError) {
            [self fail:ZetErrorMessage(@"Metal could not render the frame.", cb.error)];
        } else if (cb.GPUStartTime > 0 && cb.GPUEndTime >= cb.GPUStartTime) {
            @synchronized(self) {
                gpuEnd = cb.GPUEndTime;
                if (self->stats.render_revision == revision) {
                    self->stats.render_gpu_frames++;
                    self->stats.render_gpu_us += (uint64_t)llround((cb.GPUEndTime-cb.GPUStartTime)*1e6);
                }
            }
        }
    }];
    double commit = CACurrentMediaTime();
    [drawable addPresentedHandler:^(id<MTLDrawable> frame) {
        double when = frame.presentedTime;
#ifdef NUVION_CAPTURE_TEST
        if (!generated && when > 0) zet_qa_presented(timestamp,CACurrentMediaTime() - when);
#endif
        @synchronized(self) {
            if (generated) {
                if (when > 0) self->stats.generation.presented++;
                else self->stats.generation.skipped++;
            } else if (when > 0) {
                self->stats.presented++;
                self->readyToCommitUs += (uint64_t)llround((commit-ready)*1e6);
                self->commitToPresentUs += (uint64_t)llround(fmax(0,when-commit)*1e6);
                if (gpuEnd > 0 && when >= gpuEnd) {
                    self->gpuEndToPresentUs += (uint64_t)llround((when-gpuEnd)*1e6);
                    self->gpuEndToPresentCount++;
                }
                self->stats.present_us += (uint64_t)(fmax(0,when-start)*1e6);
            } else {
                self->stats.dropped++;
                self->stats.presentation_drops.not_presented++;
            }
        }
    }];
    if (_metal.presentsWithTransaction) {
        // With V-Sync, submit the surface in this Core Animation transaction.
        // Wait only for scheduling, never GPU completion or a display callback.
        [CATransaction begin];
        [command commit];
        [command waitUntilScheduled];
        [drawable present];
        [CATransaction commit];
    } else {
        if (hold > 0) [command presentDrawable:drawable afterMinimumDuration:hold];
        else [command presentDrawable:drawable];
        [command commit];
    }
    // Release cached plane textures of decoder buffers no longer in use.
    CVMetalTextureCacheFlush(_cache, 0);
    return YES;
}
@end

// The RTP assembler writes the four-byte lengths VideoToolbox consumes.
// A prefix can be unaligned after the previous NAL.
static uint32_t nalLength(const uint8_t *prefix) {
    uint32_t length;
    memcpy(&length, prefix, sizeof(length));
    return CFSwapInt32BigToHost(length);
}

static uint8_t nalType(BOOL hevc, const uint8_t *nal) {
    return hevc ? (nal[0] >> 1) & 63 : nal[0] & 31;
}

// VPS (HEVC only), SPS and PPS occupy slots 0, 1 and 2.
static int parameterSlot(BOOL hevc, uint8_t type) {
    if (hevc) return type >= 32 && type <= 34 ? type - 32 : -1;
    return type == 7 || type == 8 ? type - 6 : -1;
}

static void forgetDecoder(NuvPlayer *p) {
    if (p->decoder) {
        VTDecompressionSessionWaitForAsynchronousFrames(p->decoder);
        VTDecompressionSessionInvalidate(p->decoder);
        CFRelease(p->decoder);
        p->decoder = NULL;
    }
    if (p->format) { CFRelease(p->format); p->format = NULL; }
}

static int configure(NuvPlayer *p, BOOL required) {
    if (!p->sps || !p->pps || (p->hevc && !p->vps)) return 1;
    const uint8_t *parameters[] = {p->vps.bytes, p->sps.bytes, p->pps.bytes};
    size_t lengths[] = {p->vps.length, p->sps.length, p->pps.length};
    OSStatus result = p->hevc
        ? CMVideoFormatDescriptionCreateFromHEVCParameterSets(NULL, 3, parameters, lengths, 4, NULL, &p->format)
        : CMVideoFormatDescriptionCreateFromH264ParameterSets(NULL, 2, parameters+1, lengths+1, 4, &p->format);
    if (result) return 1;
    NSDictionary *spec = @{(__bridge NSString *)kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder:@YES};
    NSDictionary *output = @{(__bridge NSString *)kCVPixelBufferPixelFormatTypeKey:@(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
                             (__bridge NSString *)kCVPixelBufferMetalCompatibilityKey:@YES,
                             (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey:@{}};
    result = VTDecompressionSessionCreate(NULL, p->format, (__bridge CFDictionaryRef)spec,
                                          (__bridge CFDictionaryRef)output, NULL, &p->decoder);
    CFTypeRef hardware = NULL;
    if (!result) result = VTSessionCopyProperty(p->decoder, kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder, NULL, &hardware);
    BOOL supported = !result && hardware && CFEqual(hardware, kCFBooleanTrue);
    if (hardware) CFRelease(hardware);
    if (!supported) {
        if (required) [p fail:[NSString stringWithFormat:@"The %@ hardware decoder is unavailable (VideoToolbox %d).",
                 p->hevc ? @"H.265" : @"H.264", (int)result]];
        forgetDecoder(p);
        return -1;
    }
    result = VTSessionSetProperty(p->decoder, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
    if (result) {
        if (required) [p fail:[NSString stringWithFormat:@"Could not configure the VideoToolbox decoder (%d).", (int)result]];
        forgetDecoder(p);
        return -1;
    }
    return 0;
}

bool nuv_player_supports_hevc(void) {
    return VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC);
}

bool nuv_player_supports_metalfx(void) {
    @autoreleasepool {
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        return device && [MTLFXSpatialScalerDescriptor supportsDevice:device];
    }
}

void *nuv_player_create(void *context, NuvPlayerEvent event, bool show_on_first_frame,
                        const char *host_name, bool hevc) {
    @autoreleasepool {
        NuvPlayer *p = [NuvPlayer new];
        p->hevc = hevc;
        p.context = context;
        p.event = event;
        __block BOOL result = NO;
        NSString *name = [NSString stringWithUTF8String:host_name];
        void (^open)(void) = ^{ result = [p open:show_on_first_frame hostName:name]; };
        if (NSThread.isMainThread) open(); else dispatch_sync(dispatch_get_main_queue(), open);
        return result ? (__bridge_retained void *)p : NULL;
    }
}

static int submitVideo(void *handle, const uint8_t *bytes, size_t size, uint32_t rtp_timestamp, BOOL prepare) {
    @autoreleasepool {
        NuvPlayer *p = (__bridge NuvPlayer *)handle;
        if (prepare && p->decoder) return 0;
        if (!bytes || !size || size > UINT32_MAX) return 1;
        const uint8_t *end = bytes + size;
        size_t total = size;
        BOOL vcl = NO, randomAccess = NO;
        NSData *sets[] = {p->vps, p->sps, p->pps};
        for (const uint8_t *pos = bytes; pos < end;) {
            if (end - pos < 4) return 1;
            size_t len = nalLength(pos);
            const uint8_t *nal = pos + 4;
            if (!len || len > (size_t)(end - nal)) return 1;
            if (p->hevc && (len < 2 || (nal[0] & 0x80) || !(nal[1] & 7))) return 1;
            uint8_t type = nalType(p->hevc, nal);
            int slot = parameterSlot(p->hevc, type);
            if (slot >= 0) {
                total -= len + 4;
                NSData *old = sets[slot];
                if (old.length != len || memcmp(old.bytes, nal, len))
                    sets[slot] = [NSData dataWithBytes:nal length:len];
            } else {
                vcl |= p->hevc ? type <= 31 : type >= 1 && type <= 5;
                randomAccess |= p->hevc ? type >= 16 && type <= 21 : type == 5;
            }
            pos = nal + len;
        }
        if (prepare && total) return 0;
        BOOL change = p->vps != sets[0] || p->sps != sets[1] || p->pps != sets[2];
        if (atomic_exchange(&p->decoderInvalid, false) || change) {
            forgetDecoder(p);
            p->vps = sets[0]; p->sps = sets[1]; p->pps = sets[2];
            atomic_store(&p->needsKeyframe,true);
        }
        if (!vcl) {
            // Z1 can deliver complete parameter sets ahead of the first IDR.
            // Stay on the decode thread and retry on the real frame if needed.
            if (prepare) configure(p, NO);
            return 0;
        }
        if (atomic_load(&p->needsKeyframe) && !randomAccess) {
            @synchronized(p) { p->stats.dropped++; }
            return 1;
        }
        if (!p->decoder) {
            int status = configure(p, YES);
            if (status) return status;
        }
        CMBlockBufferRef block = NULL;
        CMSampleBufferRef sample = NULL;
        OSStatus result = CMBlockBufferCreateWithMemoryBlock(NULL, NULL, total, NULL, NULL, 0, total, kCMBlockBufferAssureMemoryNowFlag, &block);
        char *dst = NULL;
        if (!result) result = CMBlockBufferGetDataPointer(block,0,NULL,NULL,&dst);
        if (!result && dst) {
            if (total == size) {
                memcpy(dst, bytes, size);
            } else {
                // Parameter sets go in the format descriptor. All lengths
                // were validated above before changing the decoder state.
                for (const uint8_t *pos = bytes; pos < end;) {
                    size_t span = 4 + (size_t)nalLength(pos);
                    if (parameterSlot(p->hevc, nalType(p->hevc, pos+4)) < 0) {
                        memcpy(dst, pos, span);
                        dst += span;
                    }
                    pos += span;
                }
            }
            CMSampleTimingInfo timing = {kCMTimeInvalid, CMTimeMake(rtp_timestamp,90000), kCMTimeInvalid};
            result = CMSampleBufferCreateReady(NULL, block, p->format, 1, 1, &timing, 1, &total, &sample);
        }
        if (block) CFRelease(block);
        if (!sample) {
            [p fail:[NSString stringWithFormat:@"Could not prepare the video frame (%d).", (int)result]];
            return -1;
        }
        // Allow a burst to drain without invalidating a whole group of P
        // pictures. Bound outstanding decodes to three and backpressure to one
        // 60 Hz frame. A stalled decoder must resume on an independent frame.
        if (dispatch_semaphore_wait(p->decodeSlots, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC/60))) {
            CFRelease(sample);
            atomic_store(&p->needsKeyframe, true);
            @synchronized(p) { p->stats.dropped++; }
            return 1;
        }
        if (randomAccess) atomic_store(&p->needsKeyframe, false);
#ifdef NUVION_CAPTURE_TEST
        uint64_t qualityTick = getenv("ZET_QA_MEASURE_PSNR") ? nuv_quality_match(bytes,size,p->hevc) : 0;
#endif
        double submitted = CACurrentMediaTime();
        result = VTDecompressionSessionDecodeFrameWithOutputHandler(p->decoder, sample,
            kVTDecodeFrame_EnableAsynchronousDecompression, NULL,
            ^(OSStatus status, VTDecodeInfoFlags flags, CVImageBufferRef image, CMTime __unused pts, CMTime __unused duration) {
                @autoreleasepool {
                    if (status || (!image && !(flags & kVTDecodeInfo_FrameDropped))) {
                        if (status == kVTInvalidSessionErr || status == kVTVideoDecoderMalfunctionErr)
                            atomic_store(&p->decoderInvalid, true);
                        @synchronized(p) { p->stats.dropped++; }
                        if (!atomic_exchange(&p->needsKeyframe,true)) [p emit:NuvKeyframe text:@""];
                    } else if (flags & kVTDecodeInfo_FrameDropped) {
                        // A frame the decoder chose not to output does not break the reference chain.
                        @synchronized(p) { p->stats.dropped++; }
                    } else {
                        [p receive:image submitted:submitted timestamp:rtp_timestamp];
#ifdef NUVION_CAPTURE_TEST
                        if (qualityTick) nuv_quality_measure(image,qualityTick);
#endif
                    }
                    dispatch_semaphore_signal(p->decodeSlots);
                }
            });
        CFRelease(sample);
        if (result) {
            dispatch_semaphore_signal(p->decodeSlots);
            atomic_store(&p->needsKeyframe,true);
            @synchronized(p) { p->stats.dropped++; }
            if (result == kVTInvalidSessionErr || result == kVTVideoDecoderMalfunctionErr) forgetDecoder(p);
            return 1;
        }
        return 0;
    }
}
void nuv_player_prepare(void *handle, const uint8_t *bytes, size_t size) {
    submitVideo(handle, bytes, size, 0, YES);
}
int nuv_player_submit(void *handle, const uint8_t *bytes, size_t size, uint32_t rtp_timestamp) {
    return submitVideo(handle, bytes, size, rtp_timestamp, NO);
}
void nuv_player_set_metalfx(void *handle, bool enabled) {
    @autoreleasepool {
        [(__bridge NuvPlayer *)handle setMetalFX:enabled];
    }
}
void nuv_player_set_frame_generation(void *handle, bool enabled) {
    @autoreleasepool {
        [(__bridge NuvPlayer *)handle setFrameGeneration:enabled];
    }
}
void nuv_player_set_vsync(void *handle, bool enabled) {
    @autoreleasepool {
        [(__bridge NuvPlayer *)handle setVsync:enabled];
    }
}
void nuv_player_set_control(void *handle, const char *grant) {
    @autoreleasepool {
        NSString *identifier = grant ? [NSString stringWithUTF8String:grant] : nil;
        [(__bridge NuvPlayer *)handle setGrant:identifier];
    }
}
void nuv_player_set_debug_info(void *handle, const uint8_t *text, size_t length) {
    @autoreleasepool {
        NuvPlayer *p = (__bridge NuvPlayer *)handle;
        NSString *value = text ? [[NSString alloc] initWithBytes:text length:length encoding:NSUTF8StringEncoding] : nil;
        dispatch_async(dispatch_get_main_queue(), ^{ [p setDebugText:value]; });
    }
}
void nuv_player_stats(void *handle, NuvPlayerStats *out) {
    NuvPlayer *p = (__bridge NuvPlayer *)handle;
    @synchronized(p) { *out = p->stats; }
}
void nuv_player_timed_stats(void *handle, NuvPlayerTimedStats *out) {
    NuvPlayer *p = (__bridge NuvPlayer *)handle;
    @synchronized(p) {
        *out = (NuvPlayerTimedStats){p->stats, p->drawableWaitUs, p->drawableWaitCount,
            p->readyToCommitUs, p->commitToPresentUs, p->gpuEndToPresentUs, p->gpuEndToPresentCount};
    }
}
void nuv_player_destroy(void *handle) {
    @autoreleasepool {
        NuvPlayer *p = (__bridge_transfer NuvPlayer *)handle;
        [p stop];
    }
}

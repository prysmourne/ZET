#import "Capture.h"
#import "Camera.h"
#import "DesktopCapture.h"
#import "NativeError.h"
#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <QuartzCore/CABase.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>
#import <stdatomic.h>

#ifdef NUVION_CAPTURE_TEST
static void rememberPicture(const uint8_t *bytes, size_t size, BOOL hevc, CMTime pts, uint32_t fps);
#endif

static void errorText(char **out, NSString *reason) { *out = strdup(reason.UTF8String); }
static NSString *const entireDesktop = @"entire-screen";
static NSString *const layoutChanged = @"The display layout changed. Select Entire Screen again.";
void nuv_capture_string_drop(char *text) { free(text); }

// A timeout leaves the completion block in charge of its own captured state.
static SCShareableContent *shareable(NSString **reason) {
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    __block SCShareableContent *result;
    __block NSError *error;
    [SCShareableContent getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:YES
        completionHandler:^(SCShareableContent *content, NSError *e) {
            result = content; error = e; dispatch_semaphore_signal(ready);
        }];
    if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 30 * NSEC_PER_SEC))) {
        *reason = @"Timed out waiting for the display list. Check Zet's screen recording permission in System Settings.";
        return nil;
    }
    if (!result) *reason = ZetErrorMessage(@"Could not list displays. Check Zet's screen recording permission in System Settings.", error);
    return result;
}
static NSString *displayIdentity(CGDirectDisplayID display) {
    CFUUIDRef id = CGDisplayCreateUUIDFromDisplayID(display);
    if (!id) return @"";
    NSString *value = CFBridgingRelease(CFUUIDCreateString(NULL, id));
    CFRelease(id);
    return value;
}
static char *jsonReply(NSDictionary *reply) {
    NSData *json = [NSJSONSerialization dataWithJSONObject:reply options:0 error:nil];
    return strdup([[[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding] UTF8String]);
}
char *nuv_capture_sources(bool devices) {
    @autoreleasepool {
        if (devices) return jsonReply(@{@"sources":ZetVideoDevices()});
        NSString *reason;
        SCShareableContent *content = shareable(&reason);
        NSMutableArray *choices = [NSMutableArray array];
        if (content.displays.count) [choices addObject:@{@"label":@"Entire Screen", @"identity":entireDesktop}];
        for (SCDisplay *d in content.displays) {
            NSString *name = [NSString stringWithFormat:@"Display %u · %zu × %zu",
                d.displayID, (size_t)d.width, (size_t)d.height];
            NSString *identity = displayIdentity(d.displayID);
            if (identity.length) [choices addObject:@{@"label": name, @"display": @(d.displayID),
                @"window": @0, @"pid": @0, @"identity": identity}];
        }
        for (SCWindow *w in content.windows) {
            SCRunningApplication *owner = w.owningApplication;
            if (!owner || !w.title.length || w.windowLayer != 0 || owner.processID == getpid()) continue;
            NSString *name = [NSString stringWithFormat:@"%@ · %@", owner.applicationName, w.title];
            [choices addObject:@{@"label":name, @"display":@0, @"window":@(w.windowID),
                @"pid":@(owner.processID), @"identity":owner.bundleIdentifier ?: @""}];
        }
        NSDictionary *out = content ? @{@"sources":choices} : @{@"error":reason};
        return jsonReply(out);
    }
}
@interface NuvCaptureChoice : NSObject
@property(nonatomic, strong) SCContentFilter *filter;
@property(nonatomic, strong) ZetDesktopLayout *desktop;
@property(nonatomic, strong) ZetCamera *camera;
@property(nonatomic) CGDirectDisplayID display;
@property(nonatomic) CGWindowID window;
@property(nonatomic) pid_t windowOwner;
@property(nonatomic) CGSize size;
#ifdef NUVION_CAPTURE_TEST
@property(nonatomic) BOOL synthetic;
#endif
@end
@implementation NuvCaptureChoice
@end
void *nuv_capture_select(uint32_t display, uint32_t window, int32_t pid, bool device, const char *identity, char **error) {
    @autoreleasepool {
        NSString *reason;
        NuvCaptureChoice *choice = [NuvCaptureChoice new];
        NSString *expected = [NSString stringWithUTF8String:identity];
        if (device) {
            choice.camera = [ZetCamera selectDevice:expected error:&reason];
            if (!choice.camera) { errorText(error, reason); return NULL; }
            CMVideoDimensions size = choice.camera.dimensions;
            choice.size = CGSizeMake(size.width, size.height);
            return (__bridge_retained void *)choice;
        }
        SCShareableContent *content = shareable(&reason);
        if (!content) { errorText(error, reason); return NULL; }
        if (!display && !window && [expected isEqual:entireDesktop]) {
            choice.desktop = [ZetDesktopLayout withDisplays:content.displays];
            if (!choice.desktop) { errorText(error, layoutChanged); return NULL; }
            choice.filter = choice.desktop.singleFilter;
            choice.display = choice.desktop.singleDisplay;
            choice.size = choice.desktop.bounds.size;
            return (__bridge_retained void *)choice;
        } else if (display) {
            for (SCDisplay *d in content.displays) {
                if (d.displayID != display || ![displayIdentity(display) isEqual:expected]) continue;
                choice.display = display;
                choice.size = CGDisplayBounds(display).size;
                choice.filter = [[SCContentFilter alloc] initWithDisplay:d excludingWindows:@[]];
                break;
            }
        } else {
            for (SCWindow *w in content.windows) {
                if (w.windowID != window || w.owningApplication.processID != pid ||
                    ![(w.owningApplication.bundleIdentifier ?: @"") isEqual:expected]) continue;
                choice.window = window; choice.windowOwner = pid;
                choice.size = w.frame.size;
                choice.filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:w];
                break;
            }
        }
        if (!choice.filter || choice.size.width < 2 || choice.size.height < 2) {
            errorText(error, @"The selected source changed. Open the source list again."); return NULL;
        }
        return (__bridge_retained void *)choice;
    }
}
// macOS 13 lacks SCContentFilter.pointPixelScale. For an independent window
// use the display containing the largest part of it, including external Retina displays.
static CGDirectDisplayID displayForWindow(CGRect rect) {
    uint32_t capacity = 0, count = 0;
    if (CGGetDisplaysWithRect(rect, 0, NULL, &capacity) != kCGErrorSuccess || !capacity) return 0;
    NSMutableData *ids = [NSMutableData dataWithLength:capacity * sizeof(CGDirectDisplayID)];
    CGDirectDisplayID *displays = ids.mutableBytes;
    if (CGGetDisplaysWithRect(rect, capacity, displays, &count) != kCGErrorSuccess) return 0;
    double largest = 0;
    CGDirectDisplayID display = 0;
    for (uint32_t i = 0; i < MIN(count, capacity); i++) {
        CGSize intersection = CGRectIntersection(rect, CGDisplayBounds(displays[i])).size;
        double area = intersection.width * intersection.height;
        if (area > largest) { largest = area; display = displays[i]; }
    }
    return display;
}
void nuv_capture_choice_size(void *handle,uint32_t *w,uint32_t *h) {
    @autoreleasepool {
        NuvCaptureChoice *choice=(__bridge NuvCaptureChoice *)handle;
        if (choice.camera) { *w=(uint32_t)choice.size.width; *h=(uint32_t)choice.size.height; return; }
#ifdef NUVION_CAPTURE_TEST
        if (choice.synthetic) { *w=(uint32_t)choice.size.width; *h=(uint32_t)choice.size.height; return; }
#endif
        *w = *h = 0;
        if (choice.desktop) {
            if ([choice.desktop isCurrent]) {
                *w = (uint32_t)choice.desktop.pixelSize.width;
                *h = (uint32_t)choice.desktop.pixelSize.height;
            }
            return;
        }
        CGDirectDisplayID display = choice.display;
        CGRect rect;
        if (display) {
            if (!CGDisplayIsActive(display)) return;
            rect = CGDisplayBounds(display);
        } else {
            NSArray *windows = CFBridgingRelease(CGWindowListCopyWindowInfo(kCGWindowListOptionIncludingWindow, choice.window));
            NSDictionary *window = windows.firstObject;
            if ([window[(__bridge id)kCGWindowOwnerPID] intValue] != choice.windowOwner ||
                !CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)window[(__bridge id)kCGWindowBounds], &rect)) return;
        }
        double scale;
        if (@available(macOS 14.0,*)) {
            scale = choice.filter.pointPixelScale;
        } else {
            if (!display) display = displayForWindow(rect);
            if (!display) return;
            CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display);
            if (!mode) return;
            scale = (double)CGDisplayModeGetPixelWidth(mode) / CGDisplayModeGetWidth(mode);
            CGDisplayModeRelease(mode);
        }
        double width = round(rect.size.width * scale), height = round(rect.size.height * scale);
        if (width >= 2 && width <= UINT32_MAX && height >= 2 && height <= UINT32_MAX) {
            *w = (uint32_t)width; *h = (uint32_t)height;
        }
    }
}
void nuv_capture_choice_drop(void *choice) { CFRelease(choice); }

// Completion may arrive after a timeout. Only the Objective-C holder crosses
// that boundary; the caller's RGB buffer is written on its own worker thread.
@interface ZetPreviewFrame : NSObject <SCStreamOutput>
@property(atomic, strong) id pixel;
@property(nonatomic, strong) dispatch_semaphore_t ready;
@end
@implementation ZetPreviewFrame
-(void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type {
    if (type != SCStreamOutputTypeScreen || self.pixel || !CMSampleBufferIsValid(sample)) return;
    CFArrayRef rows = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    NSDictionary *info = rows && CFArrayGetCount(rows) ? (__bridge NSDictionary *)CFArrayGetValueAtIndex(rows, 0) : nil;
    NSNumber *status = info[SCStreamFrameInfoStatus];
    if (!status || (status.integerValue != SCFrameStatusComplete && status.integerValue != SCFrameStatusStarted)) return;
    CVPixelBufferRef frame = CMSampleBufferGetImageBuffer(sample);
    if (frame) {
        self.pixel = (__bridge id)frame;
        dispatch_semaphore_signal(self.ready);
    }
}
@end

static id screenPreview(SCContentFilter *filter, unsigned width, unsigned height) {
    SCStreamConfiguration *config = [SCStreamConfiguration new];
    config.width = width; config.height = height;
    config.pixelFormat = kCVPixelFormatType_32BGRA;
    config.colorSpaceName = kCGColorSpaceSRGB;
    config.showsCursor = NO;
    config.scalesToFit = YES;
    ZetPreviewFrame *output = [ZetPreviewFrame new];
    output.ready = dispatch_semaphore_create(0);
    SCStream *stream = nil;
    if (@available(macOS 14.0, *)) {
        config.ignoreShadowsSingleWindow = YES;
        config.preservesAspectRatio = YES;
        [SCScreenshotManager captureSampleBufferWithFilter:filter configuration:config
            completionHandler:^(CMSampleBufferRef sample, NSError *error) {
                if (sample && !error) output.pixel = (__bridge id)CMSampleBufferGetImageBuffer(sample);
                dispatch_semaphore_signal(output.ready);
            }];
    } else {
        config.minimumFrameInterval = CMTimeMake(1, 1);
        stream = [[SCStream alloc] initWithFilter:filter configuration:config delegate:nil];
        dispatch_queue_t queue = dispatch_queue_create("zet.preview", DISPATCH_QUEUE_SERIAL);
        if (![stream addStreamOutput:output type:SCStreamOutputTypeScreen sampleHandlerQueue:queue error:nil]) return nil;
        [stream startCaptureWithCompletionHandler:^(NSError *error) {
            if (error) dispatch_semaphore_signal(output.ready);
        }];
    }
    BOOL completed = dispatch_semaphore_wait(output.ready, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC)) == 0;
    if (stream) {
        [stream removeStreamOutput:output type:SCStreamOutputTypeScreen error:nil];
        [stream stopCaptureWithCompletionHandler:nil];
    }
    return completed ? output.pixel : nil;
}

bool nuv_capture_thumbnail(void *handle, unsigned width, unsigned height, uint8_t *rgb, size_t size) {
    @autoreleasepool {
        NuvCaptureChoice *choice = (__bridge NuvCaptureChoice *)handle;
        if (size != (size_t)width * height * 3) return false;
        __attribute__((objc_precise_lifetime)) id owner;
        if (choice.camera) owner = [choice.camera previewWithWidth:width height:height];
        else if (choice.filter) owner = screenPreview(choice.filter, width, height);
        else if (choice.desktop) {
            owner = [choice.desktop previewWidth:width height:height fetch:^id(SCContentFilter *filter, unsigned w, unsigned h) {
                return screenPreview(filter, w, h);
            }];
        }
        CVPixelBufferRef pixel = (__bridge CVPixelBufferRef)owner;
        if (!pixel || CVPixelBufferGetPixelFormatType(pixel) != kCVPixelFormatType_32BGRA ||
                CVPixelBufferGetWidth(pixel) != width || CVPixelBufferGetHeight(pixel) != height ||
                CVPixelBufferLockBaseAddress(pixel, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) return false;
        const uint8_t *base = CVPixelBufferGetBaseAddress(pixel);
        size_t stride = CVPixelBufferGetBytesPerRow(pixel);
        if (base) {
            for (unsigned y = 0; y < height; y++) {
                const uint8_t *src = base + y * stride;
                for (unsigned x = 0; x < width; x++, src += 4) {
                    *rgb++ = src[2]; *rgb++ = src[1]; *rgb++ = src[0];
                }
            }
        }
        CVPixelBufferUnlockBaseAddress(pixel, kCVPixelBufferLock_ReadOnly);
        return base != NULL;
    }
}

@interface NuvCapture : NSObject <SCStreamDelegate, SCStreamOutput> {
    // Only the serial capture queue touches the most recent screen surface.
    id _lastScreen;
    CMTime _screenPTS;
    BOOL _refreshScheduled, _waitingForRoom;
@public
    void *context;
    NuvCaptureFrame frame;
    NuvCaptureRoom room;
    NuvCaptureError failure;
    NuvCaptureDrop dropContext;
    VTCompressionSessionRef encoder;
    atomic_bool closed, active, forceIDR, recovering;
    atomic_uint inFlight;
    atomic_uint_least64_t captured, encoded, encodeUs;
}
@property(nonatomic, strong) NuvCaptureChoice *choice;
@property(nonatomic, strong) SCStream *stream;
@property(nonatomic, strong) ZetDesktopStream *desktopStream;
@property(nonatomic, strong) id layoutObserver;
@property(nonatomic, strong) id cameraTap;
@property(nonatomic, strong) dispatch_queue_t queue;
@property(nonatomic) uint32_t width, height, fps;
@property(nonatomic) BOOL hevc;
#ifdef NUVION_CAPTURE_TEST
@property(nonatomic, strong) dispatch_source_t fixtureTimer;
#endif
-(void)consumeImage:(CVImageBufferRef)image time:(CMTime)time;
-(void)scheduleRefresh;
@end

@implementation NuvCapture
-(instancetype)init {
    if ((self = [super init])) {
        atomic_init(&closed,false); atomic_init(&active,false);
        atomic_init(&forceIDR,true); atomic_init(&recovering,true);
        atomic_init(&inFlight,0); atomic_init(&captured,0); atomic_init(&encoded,0); atomic_init(&encodeUs,0);
        _queue = dispatch_queue_create("io.nuvion.capture", DISPATCH_QUEUE_SERIAL);
    }
    return self;
}
-(void)dealloc {
    if (_layoutObserver) [NSNotificationCenter.defaultCenter removeObserver:_layoutObserver];
    if (encoder) { VTCompressionSessionInvalidate(encoder); CFRelease(encoder); }
    if (dropContext) dropContext(context);
}
-(void)fail:(NSString *)reason {
    atomic_store(&active,false);
    if (!atomic_exchange(&closed,true)) failure(context,reason.UTF8String);
}
-(void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    [self fail:ZetErrorMessage(@"Screen capture stopped.", error)];
}
-(void)encodedSample:(CMSampleBufferRef)sample started:(double)start {
    double encodedAt = CACurrentMediaTime();
    if (atomic_load(&closed)) return;
    CMFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
    if (!format || !block) { [self fail:@"VideoToolbox returned an empty frame."]; return; }
    CFArrayRef attach = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    CFBooleanRef notSync = attach && CFArrayGetCount(attach)
        ? CFDictionaryGetValue(CFArrayGetValueAtIndex(attach,0), kCMSampleAttachmentKey_NotSync) : NULL;
    BOOL key = !notSync || !CFBooleanGetValue(notSync);
    if (!key && atomic_load(&recovering)) return;
    NuvParameterSet common[3];
    NuvParameterSet *sets = common;
    size_t count = 0;
    __attribute__((objc_precise_lifetime)) NSMutableData *extra = nil;
    if (key) {
        int prefix = 0;
        // VT's Main/Baseline encoders normally use VPS/SPS/PPS or SPS/PPS.
        // Preserve every parameter set returned by the format description on each sync frame.
        OSStatus (*getSet)(CMFormatDescriptionRef,size_t,const uint8_t **,size_t *,size_t *,int *) =
            self.hevc ? CMVideoFormatDescriptionGetHEVCParameterSetAtIndex : CMVideoFormatDescriptionGetH264ParameterSetAtIndex;
        OSStatus status = getSet(format,0,&sets[0].data,&sets[0].size,&count,&prefix);
        if (!status && count > sizeof(common)/sizeof(common[0])) {
            extra = [NSMutableData dataWithLength:count * sizeof(*sets)];
            sets = extra.mutableBytes;
            sets[0] = common[0];
        }
        for (size_t i = 1; !status && i < count; i++)
            status = getSet(format,i,&sets[i].data,&sets[i].size,NULL,NULL);
        if (status || !count || prefix != 4) {
            [self fail:@"VideoToolbox did not supply usable video parameter sets."]; return;
        }
    }
    size_t size = CMBlockBufferGetDataLength(block), contiguous = 0;
    char *data = NULL;
    __attribute__((objc_precise_lifetime)) NSMutableData *copy = nil;
    if (CMBlockBufferGetDataPointer(block,0,&contiguous,NULL,&data) || contiguous != size) {
        copy = [NSMutableData dataWithLength:size];
        data = copy.mutableBytes;
        if (CMBlockBufferCopyDataBytes(block,0,size,data)) { [self fail:@"Could not read the video frame."]; return; }
    }
#ifdef NUVION_CAPTURE_TEST
    if (_choice.synthetic && getenv("ZET_QA_MEASURE_PSNR"))
        rememberPicture((const uint8_t *)data,size,_hevc,CMSampleBufferGetPresentationTimeStamp(sample),_fps);
#endif
    double now = CACurrentMediaTime();
    uint64_t us = (uint64_t)(fmax(0,now-start)*1e6);
    atomic_fetch_add(&encoded,1); atomic_fetch_add(&encodeUs,us);
    BOOL ok = frame(context,(const uint8_t *)data,size,sets,count,us,(uint64_t)((now-encodedAt)*1e6));
    if (!ok) { atomic_store(&recovering,true); atomic_store(&forceIDR,true); }
    else if (key) atomic_store(&recovering,false);
}
-(void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type {
    if (atomic_load(&closed) || type != SCStreamOutputTypeScreen) return;
    CFArrayRef items = CMSampleBufferGetSampleAttachmentsArray(sample,false);
    NSDictionary *info = items && CFArrayGetCount(items) ? (__bridge NSDictionary *)CFArrayGetValueAtIndex(items,0) : nil;
    NSNumber *status = info[SCStreamFrameInfoStatus];
    if (!status || (status.integerValue != SCFrameStatusComplete && status.integerValue != SCFrameStatusStarted)) {
        if (status.integerValue != SCFrameStatusIdle) {
            atomic_store(&active,false);
            _lastScreen = nil;
        }
        return;
    }
    CVImageBufferRef image = CMSampleBufferGetImageBuffer(sample);
    if (image) [self consumeImage:image time:CMSampleBufferGetPresentationTimeStamp(sample)];
}
-(void)consumeImage:(CVImageBufferRef)image time:(CMTime)time {
    atomic_store(&active,true);
    atomic_fetch_add(&captured,1);
    if (!_choice.camera && !_desktopStream) {
        // A newly delivered sample can have been captured just before an idle replay.
        if (_lastScreen && CMTimeCompare(time,_screenPTS) <= 0)
            time = CMTimeAdd(_screenPTS,CMTimeMake(1,NSEC_PER_SEC));
        _lastScreen = (__bridge id)image;
        _screenPTS = time;
    }
    [self encodeImage:image time:time];
}
-(BOOL)hasRoom {
    // Each pending encoder callback still needs one slot in the output queue.
    unsigned busy = atomic_load(&inFlight);
    return busy < 2 && room(context) > busy;
}
-(void)scheduleRefresh {
    // ScreenCaptureKit need not send another image after the desktop goes idle.
    // Let a fresh sample win for one frame period, then repair on demand only.
    if (_refreshScheduled || (!_lastScreen && !_desktopStream)) return;
    _refreshScheduled = YES;
    __weak NuvCapture *owner = self;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW,NSEC_PER_SEC/_fps),_queue,^{
        NuvCapture *host = owner;
        if (!host || atomic_load(&host->closed)) return;
        host->_refreshScheduled = NO;
        if (!atomic_load(&host->active) || (!host->_waitingForRoom && !atomic_load(&host->forceIDR))) return;
        if (![host hasRoom]) { [host scheduleRefresh]; return; }
        if (host->_desktopStream) {
            // Recompose the current tiles, including any newly blanked displays.
            [host->_desktopStream scheduleFrame];
        } else if (host->_lastScreen) {
            if (!host->_waitingForRoom)
                host->_screenPTS = CMTimeAdd(host->_screenPTS,CMTimeMake(1,(int32_t)host.fps));
            [host encodeImage:(__bridge CVImageBufferRef)host->_lastScreen time:host->_screenPTS];
        }
    });
}
-(void)encodeImage:(CVImageBufferRef)image time:(CMTime)time {
    if (![self hasRoom]) {
        _waitingForRoom = YES;
        [self scheduleRefresh];
        return;
    }
    _waitingForRoom = NO;
    double start = CACurrentMediaTime();
    BOOL key = atomic_exchange(&forceIDR,false);
    NSDictionary *props = key ? @{(__bridge id)kVTEncodeFrameOptionKey_ForceKeyFrame:@YES} : nil;
    atomic_fetch_add(&inFlight,1);
    OSStatus result = VTCompressionSessionEncodeFrameWithOutputHandler(encoder,image,
        time,kCMTimeInvalid,(__bridge CFDictionaryRef)props,NULL,
        ^(OSStatus err, VTEncodeInfoFlags flags, CMSampleBufferRef output) {
            if (err) [self fail:[NSString stringWithFormat:@"Video encoding failed (%d).",(int)err]];
            else if (output && !(flags & kVTEncodeInfo_FrameDropped)) [self encodedSample:output started:start];
            else if (key) atomic_store(&self->forceIDR,true);
            atomic_fetch_sub(&self->inFlight,1);
        });
    if (result) {
        atomic_fetch_sub(&inFlight,1);
        [self fail:[NSString stringWithFormat:@"VideoToolbox rejected the frame (%d).",(int)result]];
    }
}
@end

// Cap any one-second window at 1.5x the average bitrate. Not every encoder
// supports the limit; like the speed priority, it is optional.
static void limitDataRate(VTCompressionSessionRef encoder, unsigned bitrate) {
    NSArray *limit = @[@((uint64_t)bitrate * 3 / 16), @1];
    VTSessionSetProperty(encoder, kVTCompressionPropertyKey_DataRateLimits, (__bridge CFArrayRef)limit);
}

static NSString *prepareEncoder(NuvCapture *p, unsigned fps, unsigned bitrate) {
    NSDictionary *enc = @{(__bridge id)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder:@YES,
        (__bridge id)kVTVideoEncoderSpecification_EnableLowLatencyRateControl:@YES};
    OSStatus result = VTCompressionSessionCreate(NULL,p.width,p.height,p.hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264,
        (__bridge CFDictionaryRef)enc,NULL,NULL,NULL,NULL,&p->encoder);
    if (result && p.hevc) {
        // Some hardware supports real-time Main encoding without Apple's dedicated low-latency rate controller.
        enc = @{(__bridge id)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder:@YES};
        result = VTCompressionSessionCreate(NULL,p.width,p.height,kCMVideoCodecType_HEVC,
            (__bridge CFDictionaryRef)enc,NULL,NULL,NULL,NULL,&p->encoder);
    }
    NSDictionary *properties = @{(__bridge id)kVTCompressionPropertyKey_RealTime:@YES,
        (__bridge id)kVTCompressionPropertyKey_AllowFrameReordering:@NO,
        (__bridge id)kVTCompressionPropertyKey_ProfileLevel:(__bridge id)(p.hevc ? kVTProfileLevel_HEVC_Main_AutoLevel : kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel),
        (__bridge id)kVTCompressionPropertyKey_AverageBitRate:@(bitrate),
        (__bridge id)kVTCompressionPropertyKey_ExpectedFrameRate:@(fps),
        (__bridge id)kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration:@30};
    if (!result) result = VTSessionSetProperties(p->encoder,(__bridge CFDictionaryRef)properties);
    if (!result) {
        limitDataRate(p->encoder, bitrate);
        if (@available(macOS 13.0, *))
            VTSessionSetProperty(p->encoder, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, kCFBooleanTrue);
    }
    if (!result && p.choice.camera) {
        NSDictionary *square = @{(__bridge id)kCVImageBufferPixelAspectRatioHorizontalSpacingKey:@1,
                                 (__bridge id)kCVImageBufferPixelAspectRatioVerticalSpacingKey:@1};
        result = VTSessionSetProperty(p->encoder, kVTCompressionPropertyKey_PixelTransferProperties,
            (__bridge CFDictionaryRef)@{(__bridge id)kVTPixelTransferPropertyKey_ScalingMode:(__bridge id)kVTScalingMode_Letterbox,
                                        (__bridge id)kVTPixelTransferPropertyKey_DestinationPixelAspectRatio:square});
    }
    if (!result) result = VTCompressionSessionPrepareToEncodeFrames(p->encoder);
    return result ? [NSString stringWithFormat:@"Could not start the %@ hardware encoder (%d).", p.hevc ? @"H.265" : @"H.264", (int)result] : nil;
}

// On some Macs even Create, the capability query and Prepare succeed for an
// unsupported raster. Only a completed encode answers whether it can be used.
bool nuv_capture_probe_encoder(uint32_t width, uint32_t height, uint32_t fps, uint32_t bitrate, bool hevc) {
    @autoreleasepool {
        __attribute__((objc_precise_lifetime)) NuvCapture *probe = [NuvCapture new];
        probe.width = width; probe.height = height; probe.hevc = hevc;
        if (prepareEncoder(probe, fps, bitrate)) return false;
        CVPixelBufferRef image = NULL;
        NSDictionary *attrs = @{(__bridge id)kCVPixelBufferIOSurfacePropertiesKey:@{}};
        if (CVPixelBufferCreate(NULL, width, height, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                                (__bridge CFDictionaryRef)attrs, &image)) return false;
        __block BOOL emitted = NO;
        OSStatus status = VTCompressionSessionEncodeFrameWithOutputHandler(probe->encoder, image,
            kCMTimeZero, CMTimeMake(1, (int32_t)fps), NULL, NULL,
            ^(OSStatus err, VTEncodeInfoFlags flags, CMSampleBufferRef output) {
                emitted = !err && !(flags & kVTEncodeInfo_FrameDropped) && output && CMSampleBufferGetTotalSampleSize(output);
            });
        CVPixelBufferRelease(image);
        if (!status) status = VTCompressionSessionCompleteFrames(probe->encoder, kCMTimeInvalid);
        return !status && emitted;
    }
}

static BOOL cameraFrameDue(CMTime pts, CMTime interval, CMTime *next) {
    if (CMTIME_IS_VALID(*next)) {
        if (CMTimeCompare(CMTimeAdd(pts, CMTimeMake(1, 1000)), *next) < 0) return NO;
        // Keep the output cadence independent of the card's fixed frame rate.
        // Restarting at each accepted sample would turn 60 -> 50 into 60 -> 30.
        *next = CMTimeAdd(*next, interval);
        if (CMTimeCompare(*next, pts) > 0) return YES;
    }
    *next = CMTimeAdd(pts, interval);
    return YES;
}

static BOOL startCamera(NuvCapture *p, unsigned modeWidth, unsigned modeHeight, unsigned fps,
                        unsigned bitrate, NuvCaptureFit fit, NSString **reason) {
    ZetCamera *camera = p.choice.camera;
    p.queue = camera.frameQueue;
    __weak NuvCapture *owner = p;
    __block CMTime next = kCMTimeInvalid;
    __block id previousFormat = nil;
    __block size_t previousWidth = 0, previousHeight = 0;
    __block uint32_t pn = 1, pd = 1;
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    __block BOOL waiting = YES;
    __block NSString *startupError = nil;
    // Both callbacks run on frameQueue. Signal only after the real device format is known.
    void (^complete)(NSString *) = ^(NSString *error) {
        if (waiting) {
            waiting = NO; startupError = error; dispatch_semaphore_signal(ready);
        }
    };
    CMTime interval = CMTimeMake(1, (int32_t)fps);
    p.cameraTap = [camera attachWidth:modeWidth height:modeHeight fps:fps sample:^(CMSampleBufferRef sample) {
        NuvCapture *host = owner;
        if (!host || atomic_load(&host->closed)) return;
        CVPixelBufferRef image = CMSampleBufferGetImageBuffer(sample);
        size_t w = CVPixelBufferGetWidth(image), h = CVPixelBufferGetHeight(image);
        CMFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
        BOOL changed = previousWidth != w || previousHeight != h;
        if (previousFormat != (__bridge id)format) {
            NSDictionary *par = format ? (__bridge NSDictionary *)CMFormatDescriptionGetExtension(
                format, kCMFormatDescriptionExtension_PixelAspectRatio) : nil;
            uint32_t n = [par[(__bridge id)kCMFormatDescriptionKey_PixelAspectRatioHorizontalSpacing] unsignedIntValue] ?: 1;
            uint32_t d = [par[(__bridge id)kCMFormatDescriptionKey_PixelAspectRatioVerticalSpacing] unsignedIntValue] ?: 1;
            changed |= n != pn || d != pd;
            pn = n; pd = d; previousFormat = (__bridge id)format;
        }
        if (changed) {
            uint32_t outW, outH;
            NSString *error = nil;
            if (w > UINT32_MAX || h > UINT32_MAX || !fit(host->context, (uint32_t)w, (uint32_t)h, pn, pd, &outW, &outH)) {
                error = @"The camera returned an invalid frame size.";
            } else if (waiting) {
                host.width = outW; host.height = outH;
                error = prepareEncoder(host, fps, bitrate);
            } else if (outW != host.width || outH != host.height) {
                error = @"The camera changed resolution. Reconnect to use its new video format.";
            }
            complete(error);
            if (error) { [host fail:error]; return; }
            previousWidth = w; previousHeight = h;
        }
        CMTime pts = CMSampleBufferGetPresentationTimeStamp(sample);
        if (!CMTIME_IS_NUMERIC(pts)) pts = CMClockGetTime(CMClockGetHostTimeClock());
        if (cameraFrameDue(pts, interval, &next)) [host consumeImage:image time:pts];
    } failure:^(NSString *message) { complete(message); [owner fail:message]; } error:reason];
    if (!p.cameraTap) return NO;
    if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC))) {
        *reason = @"The selected camera did not supply a video frame."; return NO;
    }
    if (startupError) { *reason = startupError; return NO; }
    return YES;
}

#ifdef NUVION_CAPTURE_TEST
#import "tests/CaptureFixture.inc"
#endif

void *nuv_capture_start(void *selection, unsigned width, unsigned height, unsigned fps, unsigned bitrate, bool hevc,
    void *ctx, NuvCaptureFit fit, NuvCaptureFrame frame, NuvCaptureRoom room, NuvCaptureError failure,
    NuvCaptureDrop drop, char **error) {
    @autoreleasepool {
        NuvCapture *p = [NuvCapture new]; p->context=ctx; p->frame=frame; p->room=room; p->failure=failure; p->dropContext=drop;
        NuvCaptureChoice *choice = (__bridge NuvCaptureChoice *)selection;
        p.choice = choice;
        p.width=width; p.height=height; p.fps=fps; p.hevc=hevc;
        NSString *reason = nil;
        if (choice.camera) {
            if (!startCamera(p, width, height, fps, bitrate, fit, &reason)) {
                errorText(error, reason);
                if (p.cameraTap) nuv_capture_stop((__bridge_retained void *)p);
                return NULL;
            }
            return (__bridge_retained void *)p;
        }
        reason = prepareEncoder(p, fps, bitrate);
        if (reason) { errorText(error, reason); return NULL; }
#ifdef NUVION_CAPTURE_TEST
        if (choice.synthetic) {
            if (!startFixture(p,fps)) { errorText(error,@"Could not create synthetic pixel pool"); return NULL; }
            return (__bridge_retained void *)p;
        }
#endif
        if (choice.desktop) {
            __weak NuvCapture *owner = p;
            p.layoutObserver = [NSNotificationCenter.defaultCenter addObserverForName:NSApplicationDidChangeScreenParametersNotification
                object:nil queue:nil usingBlock:^(NSNotification * __unused note) {
                    if (![choice.desktop isCurrent]) [owner fail:layoutChanged];
                }];
            if (![choice.desktop isCurrent]) { errorText(error, layoutChanged); return NULL; }
            if (!choice.filter) {
                p.desktopStream = [[ZetDesktopStream alloc] initWithLayout:choice.desktop width:width height:height
                    fps:fps queue:p.queue frame:^(CVPixelBufferRef image, CMTime time) {
                        NuvCapture *host = owner;
                        if (host && !atomic_load(&host->closed)) [host consumeImage:image time:time];
                    } failure:^(NSString *message) { [owner fail:message]; }];
                if (!p.desktopStream || ![p.desktopStream start:&reason]) {
                    errorText(error, reason ?: @"Could not initialize the desktop compositor.");
                    nuv_capture_stop((__bridge_retained void *)p); return NULL;
                }
                return (__bridge_retained void *)p;
            }
        }
        SCStreamConfiguration *config = [SCStreamConfiguration new];
        config.width=p.width; config.height=p.height; config.queueDepth=6; config.showsCursor=YES;
        config.scalesToFit = NO;
        if (@available(macOS 14.0,*)) config.ignoreShadowsSingleWindow = YES;
        config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        config.minimumFrameInterval = CMTimeMake(1,fps);
        p.stream = [[SCStream alloc] initWithFilter:choice.filter configuration:config delegate:p];
        NSError *addError;
        if (![p.stream addStreamOutput:p type:SCStreamOutputTypeScreen sampleHandlerQueue:p.queue error:&addError]) {
            errorText(error,ZetErrorMessage(@"Could not attach the screen capture output.", addError)); p.stream=nil; return NULL;
        }
        dispatch_semaphore_t ready = dispatch_semaphore_create(0);
        __block NSError *startError;
        [p.stream startCaptureWithCompletionHandler:^(NSError *e){ startError=e; dispatch_semaphore_signal(ready); }];
        BOOL timedOut = dispatch_semaphore_wait(ready,dispatch_time(DISPATCH_TIME_NOW,10*NSEC_PER_SEC)) != 0;
        if (timedOut || startError) {
            errorText(error,timedOut ? @"Timed out starting screen capture." : ZetErrorMessage(@"Could not start screen capture.", startError));
            nuv_capture_stop((__bridge_retained void *)p); return NULL;
        }
        return (__bridge_retained void *)p;
    }
}
void nuv_capture_stop(void *handle) {
    @autoreleasepool {
        NuvCapture *p = CFBridgingRelease(handle);
        atomic_store(&p->closed,true); atomic_store(&p->active,false);
        if (p.cameraTap) {
            // AVFoundation's stopRunning may block and must run outside its sample queue.
            dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
                [p.choice.camera detach:p.cameraTap];
            });
        }
        dispatch_async(p.queue,^{
#ifdef NUVION_CAPTURE_TEST
            if (p.fixtureTimer) { dispatch_source_cancel(p.fixtureTimer); p.fixtureTimer=nil; }
#endif
            [p.stream removeStreamOutput:p type:SCStreamOutputTypeScreen error:nil];
            [p.stream stopCaptureWithCompletionHandler:nil];
            p.stream=nil;
            [p.desktopStream stop];
            p.desktopStream=nil;
            if (p->encoder) VTCompressionSessionInvalidate(p->encoder);
        });
    }
}
void nuv_capture_keyframe(void *handle) {
    NuvCapture *p=(__bridge NuvCapture *)handle; atomic_store(&p->forceIDR,true);
    if (!p.choice.camera) dispatch_async(p.queue,^{
        if (!atomic_load(&p->closed) && atomic_load(&p->forceIDR)) [p scheduleRefresh];
    });
}
void nuv_capture_bitrate(void *handle,unsigned bps) {
    NuvCapture *p=(__bridge NuvCapture *)handle;
    dispatch_async(p.queue,^{
        if (!atomic_load(&p->closed)) {
            OSStatus e = VTSessionSetProperty(p->encoder,kVTCompressionPropertyKey_AverageBitRate,(__bridge CFTypeRef)@(bps));
            if (e) [p fail:[NSString stringWithFormat:@"Could not set the video bitrate (%d).",(int)e]];
            else limitDataRate(p->encoder, bps);
        }
    });
}
bool nuv_capture_geometry(void *handle,uint32_t *w,uint32_t *h) {
    NuvCapture *p = (__bridge NuvCapture *)handle;
    CGDirectDisplayID id = p.choice.display;
    if (!id || !atomic_load(&p->active) || atomic_load(&p->closed) ||
        !CGDisplayIsActive(id) || CGMainDisplayID()!=id) return false;
    CGSize size = CGDisplayBounds(id).size;
    if (!CGSizeEqualToSize(size,p.choice.size)) return false;
    *w=(uint32_t)size.width; *h=(uint32_t)size.height; return true;
}
void nuv_capture_dimensions(void *handle,uint32_t *w,uint32_t *h) {
    NuvCapture *p = (__bridge NuvCapture *)handle; *w=p.width; *h=p.height;
}
void nuv_capture_stats(void *handle,NuvCaptureStats *out) {
    NuvCapture *p=(__bridge NuvCapture *)handle;
    out->captured=atomic_load(&p->captured); out->encoded=atomic_load(&p->encoded);
    out->timed=out->encoded; out->encode_us=atomic_load(&p->encodeUs);
}

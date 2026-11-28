#import "Camera.h"
#import "NativeError.h"
#import <VideoToolbox/VideoToolbox.h>

static BOOL hasVideo(AVCaptureDevice *device) {
    return device.connected && ([device hasMediaType:AVMediaTypeVideo] || [device hasMediaType:AVMediaTypeMuxed]);
}

NSArray<NSDictionary *> *ZetVideoDevices(void) {
    NSArray *types;
    if (@available(macOS 14.0, *)) {
        types = @[AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureDeviceTypeExternal,
                  AVCaptureDeviceTypeContinuityCamera];
    } else {
        // macOS 13 uses the former name for USB capture devices and Continuity Camera.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
        types = @[AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureDeviceTypeExternalUnknown];
#pragma clang diagnostic pop
    }
    AVCaptureDeviceDiscoverySession *discovery = [AVCaptureDeviceDiscoverySession
        discoverySessionWithDeviceTypes:types mediaType:nil position:AVCaptureDevicePositionUnspecified];
    NSMutableArray *devices = [NSMutableArray array];
    for (AVCaptureDevice *device in discovery.devices) {
        if (hasVideo(device)) [devices addObject:@{@"label": device.localizedName, @"identity": device.uniqueID,
                                                  @"device": @YES}];
    }
    return devices;
}

@interface ZetCameraTap : NSObject
@property(nonatomic, copy) ZetCameraSample sample;
@property(nonatomic, copy) ZetCameraFailure failure;
@end
@implementation ZetCameraTap
@end

// Prefer the requested dimensions. Among equal resolutions choose the nearest supported rate.
static AVCaptureDeviceFormat *chooseFormat(AVCaptureDevice *device, unsigned width, unsigned height,
                                           unsigned fps, CMTime *duration) {
    AVCaptureDeviceFormat *best = nil;
    double bestSize = INFINITY, bestRate = INFINITY;
    for (AVCaptureDeviceFormat *format in device.formats) {
        if (CMFormatDescriptionGetMediaType(format.formatDescription) != kCMMediaType_Video) continue;
        CMVideoDimensions size = CMVideoFormatDescriptionGetDimensions(format.formatDescription);
        if (size.width < 2 || size.height < 2) continue;
        double sizeError = fabs((double)size.width - width) + fabs((double)size.height - height);
        for (AVFrameRateRange *range in format.videoSupportedFrameRateRanges) {
            CMTime interval = CMTimeMake(1, (int32_t)fps);
            interval = CMTimeMaximum(range.minFrameDuration, CMTimeMinimum(range.maxFrameDuration, interval));
            double rateError = fabs(fps - 1.0 / CMTimeGetSeconds(interval));
            if (sizeError < bestSize || (sizeError == bestSize && rateError < bestRate)) {
                best = format; bestSize = sizeError; bestRate = rateError; *duration = interval;
            }
        }
    }
    return best;
}

@interface ZetCamera () <AVCaptureVideoDataOutputSampleBufferDelegate>
- (void)deliverSample:(CMSampleBufferRef)sample;
@end
@implementation ZetCamera {
    AVCaptureDevice *_device;
    AVCaptureSession *_session;
    AVCaptureVideoDataOutput *_output;
    NSArray *_observers;
    // Only frameQueue accesses these. Changing subscriptions never allocates in the frame callback.
    NSMutableArray<ZetCameraTap *> *_taps;
    AVCaptureVideoDataOutput *_frameOutput;
    unsigned _configuredWidth, _configuredHeight, _configuredRate;
}
- (instancetype)init {
    if ((self = [super init])) {
        _frameQueue = dispatch_queue_create("zet.camera.frames", DISPATCH_QUEUE_SERIAL);
        _taps = [NSMutableArray array];
    }
    return self;
}
+ (instancetype)selectDevice:(NSString *)identity error:(NSString **)reason {
    AVCaptureDevice *device = [AVCaptureDevice deviceWithUniqueID:identity];
    if (!hasVideo(device)) { *reason = @"The selected video device is disconnected."; return nil; }
    AVAuthorizationStatus permission = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo];
    if (permission == AVAuthorizationStatusNotDetermined) {
        dispatch_semaphore_t ready = dispatch_semaphore_create(0);
        [AVCaptureDevice requestAccessForMediaType:AVMediaTypeVideo completionHandler:^(__unused BOOL granted) {
            dispatch_semaphore_signal(ready);
        }];
        if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 60 * NSEC_PER_SEC))) {
            *reason = @"Camera permission is still pending. Choose the device again after responding to macOS.";
            return nil;
        }
        permission = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo];
    }
    if (permission != AVAuthorizationStatusAuthorized) {
        *reason = @"Allow Zet to use the camera in System Settings → Privacy & Security → Camera.";
        return nil;
    }
    AVCaptureDeviceFormat *format = device.activeFormat;
    if (!format) { *reason = @"The selected device has no usable video format."; return nil; }
    ZetCamera *camera = [self new];
    camera->_device = device;
    camera->_dimensions = CMVideoFormatDescriptionGetDimensions(format.formatDescription);
    return camera;
}

- (void)captureOutput:(AVCaptureOutput *)output didOutputSampleBuffer:(CMSampleBufferRef)sample
       fromConnection:(AVCaptureConnection *)connection {
    if (output == _frameOutput) [self deliverSample:sample];
}
- (void)deliverSample:(CMSampleBufferRef)sample {
    if (!CMSampleBufferDataIsReady(sample) || !CMSampleBufferGetImageBuffer(sample)) return;
    for (ZetCameraTap *tap in _taps) tap.sample(sample);
}

- (void)closeSession {
    for (id token in _observers) [NSNotificationCenter.defaultCenter removeObserver:token];
    _observers = nil;
    [_output setSampleBufferDelegate:nil queue:NULL];
    dispatch_sync(_frameQueue, ^{ self->_frameOutput = nil; });
    [_session stopRunning];
    _session = nil; _output = nil;
}
- (BOOL)setFormatOn:(AVCaptureSession *)session width:(unsigned)width height:(unsigned)height
                fps:(unsigned)fps error:(NSString **)reason {
    CMTime duration = kCMTimeInvalid;
    NSError *error = nil;
    AVCaptureDeviceFormat *format = chooseFormat(_device, width, height, fps, &duration);
    [session beginConfiguration];
    if (!format || ![_device lockForConfiguration:&error]) {
        [session commitConfiguration];
        *reason = ZetErrorMessage(@"The selected device cannot supply this format.", error); return NO;
    }
    _device.activeFormat = format;
    _device.activeVideoMinFrameDuration = duration;
    _device.activeVideoMaxFrameDuration = duration;
    [_device unlockForConfiguration];
    [session commitConfiguration];
    _configuredWidth = width; _configuredHeight = height; _configuredRate = fps;
    return YES;
}

- (BOOL)openWidth:(unsigned)width height:(unsigned)height fps:(unsigned)fps error:(NSString **)reason {
    if (!hasVideo(_device) || [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo] != AVAuthorizationStatusAuthorized) {
        *reason = @"The selected camera is disconnected or permission was revoked."; return NO;
    }
    NSError *error = nil;
    AVCaptureDeviceInput *input = [AVCaptureDeviceInput deviceInputWithDevice:_device error:&error];
    AVCaptureSession *session = [AVCaptureSession new];
    if (!input || ![session canAddInput:input]) {
        *reason = ZetErrorMessage(@"Could not open the selected video input.", error); return NO;
    }
    [session addInput:input];
    AVCaptureVideoDataOutput *output = [AVCaptureVideoDataOutput new];
    if (![session canAddOutput:output]) { *reason = @"This device has no usable video output."; return NO; }
    [session addOutput:output];
    if (![self setFormatOn:session width:width height:height fps:fps error:reason]) return NO;
    for (NSNumber *type in @[@(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
                              @(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange), @(kCVPixelFormatType_32BGRA)]) {
        if ([output.availableVideoCVPixelFormatTypes containsObject:type]) {
            output.videoSettings = @{(__bridge id)kCVPixelBufferPixelFormatTypeKey: type};
            break;
        }
    }
    output.alwaysDiscardsLateVideoFrames = YES;
    _session = session; _output = output;
    dispatch_sync(_frameQueue, ^{ self->_frameOutput = output; });
    [output setSampleBufferDelegate:self queue:_frameQueue];
    __weak ZetCamera *owner = self;
    void (^failed)(NSNotification *) = ^(NSNotification *note) {
        ZetCamera *camera = owner;
        if (!camera) return;
        NSString *message = ZetErrorMessage(@"The video device stopped supplying frames.", note.userInfo[AVCaptureSessionErrorKey]);
        dispatch_async(camera.frameQueue, ^{
            if (camera->_frameOutput == output)
                for (ZetCameraTap *tap in camera->_taps) tap.failure(message);
        });
    };
    NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
    _observers = @[[center addObserverForName:AVCaptureSessionRuntimeErrorNotification object:session queue:nil usingBlock:failed],
                   [center addObserverForName:AVCaptureDeviceWasDisconnectedNotification object:_device queue:nil usingBlock:failed]];
    [session startRunning];
    if (session.running) return YES;
    [self closeSession];
    *reason = @"The video device could not start. Check its connection and camera permission.";
    return NO;
}

- (id)attachWidth:(unsigned)width height:(unsigned)height fps:(unsigned)fps
           sample:(ZetCameraSample)sample failure:(ZetCameraFailure)failure error:(NSString **)reason {
    @synchronized (self) {
        ZetCameraTap *tap = [ZetCameraTap new];
        tap.sample = sample; tap.failure = failure;
        __block BOOL first;
        dispatch_sync(_frameQueue, ^{ first = self->_taps.count == 0; });
        BOOL ok = YES;
        if (first) {
            ok = [self openWidth:width height:height fps:fps ?: 60 error:reason];
        } else if (_session && fps && (_configuredWidth != width || _configuredHeight != height || _configuredRate != fps)) {
            // A one-shot preview can already be using the device when the viewer arrives.
            ok = [self setFormatOn:_session width:width height:height fps:fps error:reason];
        }
        if (!ok) return nil;
        // Discard already queued samples from a preview's preceding capture mode.
        dispatch_sync(_frameQueue, ^{ [self->_taps addObject:tap]; });
        return tap;
    }
}
- (void)detach:(id)tap {
    @synchronized (self) {
        __block BOOL empty;
        dispatch_sync(_frameQueue, ^{
            [self->_taps removeObjectIdenticalTo:tap];
            empty = self->_taps.count == 0;
        });
        if (empty) [self closeSession];
    }
}

- (id)previewWithWidth:(unsigned)width height:(unsigned)height {
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    __block id image = nil;
    NSString *reason;
    // Request only one frame. An overlapping viewer shares the running device graph.
    id tap = [self attachWidth:(unsigned)self.dimensions.width height:(unsigned)self.dimensions.height fps:0
        sample:^(CMSampleBufferRef s) {
            if (!image) {
                image = (__bridge id)CMSampleBufferGetImageBuffer(s);
                dispatch_semaphore_signal(ready);
            }
        } failure:^(__unused NSString *message) { dispatch_semaphore_signal(ready); } error:&reason];
    if (!tap) return nil;
    dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC));
    [self detach:tap]; // Synchronizes the last callback before reading image.
    if (!image) return nil;
    CVPixelBufferRef dest = NULL;
    VTPixelTransferSessionRef transfer = NULL;
    NSDictionary *attrs = @{(__bridge id)kCVPixelBufferIOSurfacePropertiesKey:@{}};
    if (CVPixelBufferCreate(NULL, width, height, kCVPixelFormatType_32BGRA, (__bridge CFDictionaryRef)attrs, &dest)) return nil;
    OSStatus err = VTPixelTransferSessionCreate(NULL, &transfer);
    if (!err) {
        VTSessionSetProperty(transfer, kVTPixelTransferPropertyKey_ScalingMode, kVTScalingMode_Letterbox);
        err = VTPixelTransferSessionTransferImage(transfer, (__bridge CVPixelBufferRef)image, dest);
        VTPixelTransferSessionInvalidate(transfer);
        CFRelease(transfer);
    }
    id result = CFBridgingRelease(dest);
    return err ? nil : result;
}
@end
#ifdef NUVION_CAPTURE_TEST
#import "tests/CameraFixture.inc"
#endif

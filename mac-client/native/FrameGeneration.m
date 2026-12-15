#import "FrameGeneration.h"
#import "Player.h"
#import <VideoToolbox/VideoToolbox.h>

bool nuv_player_supports_frame_generation(void) {
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 260000
    if (@available(macOS 26.0, *)) return VTLowLatencyFrameInterpolationConfiguration.isSupported;
#endif
    return false;
}

#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 260000
static CVReturn makePool(CVPixelBufferPoolRef *pool, NSDictionary *requirements, size_t width, size_t height) {
    NSMutableDictionary *spec = [requirements mutableCopy];
    spec[(__bridge NSString *)kCVPixelBufferPixelFormatTypeKey] = @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
    spec[(__bridge NSString *)kCVPixelBufferWidthKey] = @(width);
    spec[(__bridge NSString *)kCVPixelBufferHeightKey] = @(height);
    spec[(__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey] = @{};
    spec[(__bridge NSString *)kCVPixelBufferMetalCompatibilityKey] = @YES;
    return CVPixelBufferPoolCreate(NULL, NULL, (__bridge CFDictionaryRef)spec, pool);
}
#endif

@implementation NuvFrameGenerator {
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 260000
    VTFrameProcessor *_processor API_AVAILABLE(macos(26.0));
    VTPixelTransferSessionRef _transfer;
    CVPixelBufferPoolRef _input, _output;
    id _lastOriginal, _lastScaled;
#endif
}
-(instancetype)initWithWidth:(size_t)width height:(size_t)height {
    self = [super init];
    if (!self) return nil;
    _width = width;
    _height = height;
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 260000
    if (@available(macOS 26.0, *)) {
        // VideoProcessing -12910 on M4 caps the padded model output at 921600
        // pixels. Even 1286x722 (67% scale) exceeds it. Only resize the ML
        // inputs. The player samples their midpoint in the original geometry.
        const size_t budget = 1280 * 720;
        if (((width + 15) / 16) * ((height + 15) / 16) > budget / 256) {
            double scale = sqrt((double)budget / ((double)width * (double)height));
            _width = MAX(16, (size_t)round((double)width * scale / 16) * 16);
            _height = MAX(16, (size_t)round((double)height * scale / 16) * 16);
            _height = MIN(_height, budget / _width / 16 * 16);
            _error = VTPixelTransferSessionCreate(NULL, &_transfer);
            if (_error) return self;
        }
        VTLowLatencyFrameInterpolationConfiguration *config = [[VTLowLatencyFrameInterpolationConfiguration alloc]
            initWithFrameWidth:(NSInteger)_width frameHeight:(NSInteger)_height numberOfInterpolatedFrames:1];
        if (!config) { _error = kVTParameterErr; return self; }
        _processor = [VTFrameProcessor new];
        NSError *error = nil;
        // A session can report success and still return a model setup error.
        if (![_processor startSessionWithConfiguration:config error:&error] || error) {
            _error = error ? (int32_t)error.code : VTFrameProcessorInitializationFailed;
            return self;
        }
        if (_transfer) _error = makePool(&_input, config.sourcePixelBufferAttributes, _width, _height);
        if (!_error) _error = makePool(&_output, config.destinationPixelBufferAttributes, _width, _height);
        return self;
    }
#endif
    _error = kVTPropertyNotSupportedErr;
    return self;
}
-(void)dealloc {
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 260000
    if (@available(macOS 26.0, *)) [_processor endSession];
    if (_input) CFRelease(_input);
    if (_output) CFRelease(_output);
    if (_transfer) {
        VTPixelTransferSessionInvalidate(_transfer);
        CFRelease(_transfer);
    }
#endif
}
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 260000
-(id)inputFor:(id)image {
    if (!_transfer) return image;
    if (_lastOriginal == image) return _lastScaled;
    CVPixelBufferRef scaled = NULL;
    _error = CVPixelBufferPoolCreatePixelBuffer(NULL, _input, &scaled);
    if (_error) return nil;
    id result = CFBridgingRelease(scaled);
    _error = VTPixelTransferSessionTransferImage(_transfer, (__bridge CVPixelBufferRef)image, scaled);
    if (_error) return nil;
    _lastOriginal = image;
    _lastScaled = result;
    return result;
}
#endif
-(id)midpointFrom:(id)previous to:(id)current ticks:(uint32_t)ticks {
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 260000
    if (@available(macOS 26.0, *)) {
        if (_error) return nil;
        id a = [self inputFor:previous];
        if (!a) return nil;
        id b = [self inputFor:current];
        if (!b) return nil;
        CVPixelBufferRef buffer = NULL;
        _error = CVPixelBufferPoolCreatePixelBuffer(NULL, _output, &buffer);
        if (_error) return nil;
        id result = CFBridgingRelease(buffer);
        // Relative timestamps preserve the exact midpoint across a 90 kHz RTP wrap.
        VTFrameProcessorFrame *first = [[VTFrameProcessorFrame alloc] initWithBuffer:(__bridge CVPixelBufferRef)a
            presentationTimeStamp:kCMTimeZero];
        VTFrameProcessorFrame *last = [[VTFrameProcessorFrame alloc] initWithBuffer:(__bridge CVPixelBufferRef)b
            presentationTimeStamp:CMTimeMake(ticks, 90000)];
        VTFrameProcessorFrame *middle = [[VTFrameProcessorFrame alloc] initWithBuffer:buffer
            presentationTimeStamp:CMTimeMake(ticks, 180000)];
        if (!first || !last || !middle) { _error = kVTParameterErr; return nil; }
        VTLowLatencyFrameInterpolationParameters *params = [[VTLowLatencyFrameInterpolationParameters alloc]
            initWithSourceFrame:last previousFrame:first interpolationPhase:@[@0.5f] destinationFrames:@[middle]];
        NSError *error = nil;
        if (!params || ![_processor processWithParameters:params error:&error]) {
            _error = error ? (int32_t)error.code : kVTParameterErr;
            return nil;
        }
        return result;
    }
#endif
    return nil;
}
@end

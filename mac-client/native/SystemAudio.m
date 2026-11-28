#import "SystemAudio.h"
#import "NativeError.h"
#import <AVFoundation/AVFoundation.h>
#import <CoreMedia/CoreMedia.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <os/lock.h>

enum { packetSamples = 480 * 2, ringSamples = 6 * packetSamples };
typedef struct {
    int16_t data[ringSamples];
    size_t head, count;
} StereoRing;

// A slow network or speaker resumes with recent audio instead of replaying a backlog.
static void append(StereoRing *r, const int16_t *data, size_t count) {
    if (count > ringSamples) { data += count - ringSamples; count = ringSamples; }
    size_t tail = (r->head + r->count) % ringSamples;
    size_t n = MIN(count, ringSamples - tail);
    memcpy(r->data + tail, data, n * sizeof(*data));
    memcpy(r->data, data + n, (count - n) * sizeof(*data));
    if (r->count + count > ringSamples) {
        r->head = (tail + count) % ringSamples;
        r->count = ringSamples;
    } else r->count += count;
}

static size_t take(StereoRing *r, int16_t *data, size_t count) {
    count = MIN(count, r->count);
    size_t n = MIN(count, ringSamples - r->head);
    memcpy(data, r->data + r->head, n * sizeof(*data));
    memcpy(data + n, r->data, (count - n) * sizeof(*data));
    r->head = (r->head + count) % ringSamples;
    r->count -= count;
    return count;
}

static AVAudioFormat *pcmFormat(void) {
    return [[AVAudioFormat alloc] initWithCommonFormat:AVAudioPCMFormatInt16
        sampleRate:48000 channels:2 interleaved:YES];
}
static void report(char *out, size_t size, NSString *reason) {
    strlcpy(out, reason.UTF8String ?: "System audio device failed.", size);
}

@interface ZetSystemAudio : NSObject <SCStreamDelegate, SCStreamOutput> {
    NSCondition *_condition;
    StereoRing _pcm;
    NSString *_failure;
    SCStream *_stream;
    id _sourceDescription;
    AVAudioConverter *_converter;
    AVAudioPCMBuffer *_input, *_output;
}
- (BOOL)start:(NSString **)reason;
- (int)read:(int16_t *)data error:(NSString **)reason;
- (void)stop;
@end

@implementation ZetSystemAudio
- (instancetype)init {
    if ((self = [super init])) _condition = [NSCondition new];
    return self;
}
- (BOOL)start:(NSString **)reason {
    dispatch_semaphore_t listed = dispatch_semaphore_create(0);
    __block SCDisplay *display;
    __block NSError *listError;
    [SCShareableContent getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:YES
        completionHandler:^(SCShareableContent *content, NSError *error) {
            display = content.displays.firstObject;
            listError = error;
            dispatch_semaphore_signal(listed);
        }];
    if (dispatch_semaphore_wait(listed, dispatch_time(DISPATCH_TIME_NOW, 8 * NSEC_PER_SEC))) {
        *reason = @"macOS timed out opening system audio. Check Screen & System Audio Recording permission.";
        return NO;
    }
    if (!display) {
        *reason = listError ? ZetErrorMessage(@"Could not list displays for system audio capture. Check Zet's screen recording permission in System Settings.", listError)
                            : @"No display is available for system audio capture.";
        return NO;
    }
    SCStreamConfiguration *config = [SCStreamConfiguration new];
    config.capturesAudio = YES;
    config.excludesCurrentProcessAudio = YES;
    config.sampleRate = 48000;
    config.channelCount = 2;
    config.width = 16; config.height = 16;
    config.minimumFrameInterval = CMTimeMake(1, 1);
    SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
    SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:config delegate:self];
    dispatch_queue_t queue = dispatch_queue_create("io.zet.system-audio", DISPATCH_QUEUE_SERIAL);
    NSError *error;
    if (![stream addStreamOutput:self type:SCStreamOutputTypeAudio sampleHandlerQueue:queue error:&error]) {
        *reason = ZetErrorMessage(@"ScreenCaptureKit could not attach its audio output.", error);
        return NO;
    }
    _stream = stream;
    dispatch_semaphore_t started = dispatch_semaphore_create(0);
    __block NSError *startError;
    __block BOOL abandoned = NO;
    [stream startCaptureWithCompletionHandler:^(NSError *e) {
        @synchronized (stream) {
            startError = e;
            if (abandoned && !e) [stream stopCaptureWithCompletionHandler:nil];
        }
        dispatch_semaphore_signal(started);
    }];
    if (dispatch_semaphore_wait(started, dispatch_time(DISPATCH_TIME_NOW, 8 * NSEC_PER_SEC))) {
        @synchronized (stream) { abandoned = YES; }
        [self stop];
        *reason = @"Timed out starting macOS system audio capture.";
        return NO;
    }
    if (startError) { [self stop]; *reason = ZetErrorMessage(@"Could not start system audio capture.", startError); return NO; }
    return YES;
}

- (void)fail:(NSString *)reason {
    [_condition lock];
    _failure = reason;
    [_condition signal];
    [_condition unlock];
}
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    [self fail:ZetErrorMessage(@"System audio capture stopped.", error)];
}
- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type {
    (void)stream;
    if (type == SCStreamOutputTypeAudio) [self consumeSample:sample];
}
- (void)consumeSample:(CMSampleBufferRef)sample {
    if (!CMSampleBufferDataIsReady(sample)) return;
    CMItemCount count = CMSampleBufferGetNumSamples(sample);
    if (count == 0) return;
    CMFormatDescriptionRef desc = CMSampleBufferGetFormatDescription(sample);
    const AudioStreamBasicDescription *asbd = desc ? CMAudioFormatDescriptionGetStreamBasicDescription(desc) : NULL;
    if (!asbd || asbd->mFormatID != kAudioFormatLinearPCM || asbd->mChannelsPerFrame != 2 ||
        asbd->mSampleRate != 48000 || count < 0 || count > INT32_MAX) {
        [self fail:@"ScreenCaptureKit did not provide 48 kHz stereo PCM."];
        return;
    }
    AVAudioFrameCount frames = (AVAudioFrameCount)count;
    if (!_sourceDescription || !CMFormatDescriptionEqual((__bridge CMFormatDescriptionRef)_sourceDescription, desc)) {
        _sourceDescription = (__bridge id)desc;
        AVAudioFormat *format = [[AVAudioFormat alloc] initWithCMAudioFormatDescription:desc];
        _converter = [[AVAudioConverter alloc] initFromFormat:format toFormat:pcmFormat()];
        _input = nil; _output = nil;
    }
    if (!_converter) { [self fail:@"Could not convert system audio to stereo PCM."]; return; }
    if (!_input || _input.frameCapacity < frames) {
        _input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:_converter.inputFormat frameCapacity:frames];
        _output = [[AVAudioPCMBuffer alloc] initWithPCMFormat:_converter.outputFormat frameCapacity:frames];
    }
    if (!_input || !_output) { [self fail:@"Could not allocate system audio buffers."]; return; }
    _input.frameLength = frames;
    if (CMSampleBufferCopyPCMDataIntoAudioBufferList(sample, 0, (int32_t)frames, _input.mutableAudioBufferList) != noErr) {
        [self fail:@"Could not read the ScreenCaptureKit audio sample."];
        return;
    }
    NSError *error;
    if (![_converter convertToBuffer:_output fromBuffer:_input error:&error]) {
        [self fail:ZetErrorMessage(@"Could not convert the system audio sample.", error)];
        return;
    }
    [_condition lock];
    append(&_pcm, _output.audioBufferList->mBuffers[0].mData, (size_t)_output.frameLength * 2);
    [_condition signal];
    [_condition unlock];
}
- (int)read:(int16_t *)data error:(NSString **)reason {
    [_condition lock];
    if (_pcm.count < packetSamples && !_failure) {
        NSDate *until = [NSDate dateWithTimeIntervalSinceNow:0.020];
        while (_pcm.count < packetSamples && !_failure && [_condition waitUntilDate:until]) {}
    }
    int result = 0;
    if (_failure) { *reason = _failure; result = -1; }
    else if (_pcm.count >= packetSamples) { take(&_pcm, data, packetSamples); result = 1; }
    [_condition unlock];
    return result;
}
- (void)stop {
    SCStream *stream = _stream;
    _stream = nil;
    if (stream) {
        [stream removeStreamOutput:self type:SCStreamOutputTypeAudio error:NULL];
        [stream stopCaptureWithCompletionHandler:nil];
    }
}
@end

// The render block owns its ring independently of the AVAudioEngine, has no
// Objective-C messaging, and supplies silence rather than blocking the HAL.
@interface ZetSpeakerRing : NSObject {
    @public os_unfair_lock lock;
    @public StereoRing pcm;
}
@end
@implementation ZetSpeakerRing
@end

@interface ZetSpeaker : NSObject
@property(nonatomic, strong) AVAudioEngine *engine;
@property(nonatomic, strong) ZetSpeakerRing *ring;
@end
@implementation ZetSpeaker
@end

void *zet_audio_capture_open(char *error, size_t size) {
    @autoreleasepool {
        ZetSystemAudio *capture = [ZetSystemAudio new];
        NSString *reason;
        if (![capture start:&reason]) { report(error, size, reason); return NULL; }
        return (__bridge_retained void *)capture;
    }
}
int zet_audio_capture_read(void *capture, int16_t *samples, char *error, size_t size) {
    @autoreleasepool {
        NSString *reason;
        int result = [(__bridge ZetSystemAudio *)capture read:samples error:&reason];
        if (result < 0) report(error, size, reason);
        return result;
    }
}
void zet_audio_capture_close(void *capture) {
    @autoreleasepool { ZetSystemAudio *audio = CFBridgingRelease(capture); [audio stop]; }
}
void *zet_speaker_open(char *error, size_t size) {
    @autoreleasepool {
        ZetSpeaker *speaker = [ZetSpeaker new];
        AVAudioEngine *engine = [AVAudioEngine new];
        AVAudioFormat *deviceFormat = [engine.outputNode outputFormatForBus:0];
        if (!deviceFormat.channelCount || deviceFormat.sampleRate <= 0.0) {
            report(error, size, @"No default macOS audio output device.");
            return NULL;
        }
        ZetSpeakerRing *ring = [ZetSpeakerRing new];
        AVAudioSourceNode *node = [[AVAudioSourceNode alloc] initWithFormat:pcmFormat()
            renderBlock:^OSStatus(BOOL *silent, const AudioTimeStamp *time, AVAudioFrameCount frames, AudioBufferList *out) {
                (void)time;
                int16_t *dest = out->mBuffers[0].mData;
                size_t want = (size_t)frames * 2, read = 0;
                if (os_unfair_lock_trylock(&ring->lock)) {
                    read = take(&ring->pcm, dest, want);
                    os_unfair_lock_unlock(&ring->lock);
                }
                memset(dest + read, 0, (want - read) * sizeof(*dest));
                *silent = read == 0;
                return noErr;
            }];
        [engine attachNode:node];
        AVAudioFormat *mix = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:48000 channels:2];
        [engine connect:node to:engine.mainMixerNode format:mix];
        NSError *reason;
        if (![engine startAndReturnError:&reason]) { report(error, size, ZetErrorMessage(@"Could not start audio playback.", reason)); return NULL; }
        speaker.engine = engine;
        speaker.ring = ring;
        return (__bridge_retained void *)speaker;
    }
}
int zet_speaker_write(void *handle, const int16_t *samples, char *error, size_t size) {
    @autoreleasepool {
        ZetSpeaker *speaker = (__bridge ZetSpeaker *)handle;
        ZetSpeakerRing *ring = speaker.ring;
        if (!speaker.engine.running) {
            // An output route change can stop the engine. Discard the old route's audio.
            os_unfair_lock_lock(&ring->lock);
            ring->pcm.count = 0;
            os_unfair_lock_unlock(&ring->lock);
            NSError *reason;
            if (![speaker.engine startAndReturnError:&reason]) { report(error, size, ZetErrorMessage(@"Could not resume audio playback.", reason)); return 0; }
        }
        os_unfair_lock_lock(&ring->lock);
        append(&ring->pcm, samples, packetSamples);
        os_unfair_lock_unlock(&ring->lock);
        return 1;
    }
}
void zet_speaker_close(void *handle) {
    @autoreleasepool { ZetSpeaker *speaker = CFBridgingRelease(handle); [speaker.engine stop]; }
}

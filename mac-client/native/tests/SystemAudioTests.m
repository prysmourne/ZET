#import "../SystemAudio.m"
#include <assert.h>

static void deliver(ZetSystemAudio *capture, AVAudioFrameCount frames, float value) {
    AVAudioFormat *format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:48000 channels:2];
    AVAudioPCMBuffer *pcm = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:frames];
    pcm.frameLength = frames;
    for (size_t i = 0; i < frames; i++) {
        pcm.floatChannelData[0][i] = value;
        pcm.floatChannelData[1][i] = -value;
    }
    CMSampleBufferRef sample;
    assert(CMAudioSampleBufferCreateWithPacketDescriptions(NULL, NULL, false, NULL, NULL,
        format.formatDescription, frames, kCMTimeZero, NULL, &sample) == noErr);
    assert(CMSampleBufferSetDataBufferFromAudioBufferList(sample, NULL, NULL, 0, pcm.audioBufferList) == noErr);
    assert(CMSampleBufferSetDataReady(sample) == noErr);
    [capture consumeSample:sample];
    CFRelease(sample);
}

static void stereo(const int16_t *data, size_t frames, int16_t left) {
    for (size_t i = 0; i < frames; i++) {
        assert(abs(data[2*i] - left) <= 2);
        assert(abs(data[2*i+1] + left) <= 2);
    }
}

int main(int argc, const char **argv) {
    @autoreleasepool {
        NSString *message = @"Could not start audio playback.";
        NSError *cause = [NSError errorWithDomain:NSOSStatusErrorDomain code:-50
            userInfo:@{NSLocalizedDescriptionKey: @"System-supplied text"}];
        assert([ZetErrorMessage(message, cause) isEqualToString:@"Could not start audio playback. [NSOSStatusErrorDomain -50]"]);
        assert([ZetErrorMessage(message, nil) isEqualToString:message]);
        ZetSystemAudio *capture = [ZetSystemAudio new];
        int16_t pcm[packetSamples] = {0};
        NSString *error;
        // CoreMedia delivers variable-sized, planar float buffers. A timeout
        // between callbacks must preserve the first half of the stereo packet.
        deliver(capture, 240, 0.25f);
        assert([capture read:pcm error:&error] == 0);
        deliver(capture, 720, 0.5f);
        assert([capture read:pcm error:&error] == 1);
        stereo(pcm, 240, 8192);
        stereo(pcm + 480, 240, 16384);
        assert([capture read:pcm error:&error] == 1);
        stereo(pcm, 480, 16384);
        for (int i=0; i<8; i++) deliver(capture, 480, (float)(i+1)/16);
        for (int i=2; i<8; i++) {
            assert([capture read:pcm error:&error] == 1);
            stereo(pcm, 480, (int16_t)((i+1)*2048));
        }
        assert([capture read:pcm error:&error] == 0);
        puts("macOS stereo conversion, split packets and bounded backlog passed");
        if (argc > 1 && !strcmp(argv[1], "--speaker")) {
            char reason[512] = {0};
            void *speaker = zet_speaker_open(reason, sizeof(reason));
            if (!speaker) { fprintf(stderr, "%s\n", reason); return 1; }
            memset(pcm, 0, sizeof(pcm));
            for (int i=0; i<10; i++) {
                assert(zet_speaker_write(speaker, pcm, reason, sizeof(reason)));
                [NSThread sleepForTimeInterval:0.010];
            }
            ZetSpeakerRing *ring = ((__bridge ZetSpeaker *)speaker).ring;
            NSDate *until = [NSDate dateWithTimeIntervalSinceNow:1.0];
            size_t pending;
            do {
                [NSThread sleepForTimeInterval:0.010];
                os_unfair_lock_lock(&ring->lock);
                pending = ring->pcm.count;
                os_unfair_lock_unlock(&ring->lock);
            } while (pending && until.timeIntervalSinceNow > 0);
            assert(!pending);
            zet_speaker_close(speaker);
            puts("macOS default audio output opened and rendered silence");
        }
    }
    return 0;
}

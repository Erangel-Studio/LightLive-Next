#import <Foundation/Foundation.h>
#import <AppKit/AppKit.h>
#import <AVFoundation/AVFoundation.h>
#import <AudioToolbox/AudioToolbox.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <CoreMedia/CoreMedia.h>
#import <os/lock.h>
#import <pthread.h>
#include <stdint.h>
#include <math.h>
#include <time.h>

typedef void (*LLPCMCallback)(uintptr_t, const int16_t *, size_t);
typedef void (*LLEndCallback)(uintptr_t);
typedef void (*LLAppCallback)(uintptr_t, uint32_t, const char *);

enum { LL_FRAME = 480, LL_RING = 8 * LL_FRAME, LL_REFERENCE_FRAMES = 8 };

static void ll_error(char *dst, size_t cap, NSString *message) {
    if (!dst || !cap) return;
    const char *s = message.UTF8String ?: "audio operation failed";
    snprintf(dst, cap, "%s", s);
}

int ll_mac_mic_permission(void) {
    // AVAuthorizationStatus values are queried directly, without prompting.
    return (int)[AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
}

int ll_mac_request_mic_permission(void) {
    int state = ll_mac_mic_permission();
    if (state != AVAuthorizationStatusNotDetermined) return state;
    // Do not block the main run loop. Desktop IPC runs this on a worker.
    if (pthread_main_np()) return state;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(BOOL granted) {
        (void)granted;
        dispatch_semaphore_signal(done);
    }];
    dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 30LL * NSEC_PER_SEC));
    return ll_mac_mic_permission();
}

static BOOL ll_set_device(AVAudioIONode *node, uint32_t device, char *error, size_t cap) {
    if (device == 0) return YES;
    AudioUnit unit = node.audioUnit;
    AudioDeviceID id = (AudioDeviceID)device;
    OSStatus status = unit ? AudioUnitSetProperty(unit, kAudioOutputUnitProperty_CurrentDevice,
        kAudioUnitScope_Global, 0, &id, sizeof(id)) : -1;
    if (status != noErr) {
        ll_error(error, cap, [NSString stringWithFormat:@"CoreAudio device open: %d", (int)status]);
        return NO;
    }
    return YES;
}

@interface LLFramer : NSObject {
    int16_t _pending[LL_FRAME];
    size_t _used;
}
@property(nonatomic) LLPCMCallback pcm;
@property(nonatomic) uintptr_t token;
@property(nonatomic,strong) AVAudioConverter *converter;
@property(nonatomic,strong) AVAudioFormat *sourceFormat;
- (void)appendFloat:(const float *)data count:(size_t)count;
- (void)appendInt16:(const int16_t *)data count:(size_t)count;
- (void)appendAudioBuffer:(AVAudioPCMBuffer *)buffer;
@end

@implementation LLFramer
- (void)appendFloat:(const float *)data count:(size_t)count {
    if (!data) return;
    for (size_t i = 0; i < count; ++i) {
        float v = isfinite(data[i]) ? data[i] : 0;
        _pending[_used++] = (int16_t)lrintf(fmaxf(-1, fminf(1, v)) * 32767);
        if (_used == LL_FRAME) {
            LLPCMCallback callback = self.pcm; if (callback) callback(self.token, _pending, LL_FRAME);
            _used = 0;
        }
    }
}
- (void)appendInt16:(const int16_t *)data count:(size_t)count {
    if (!data) return;
    while (count) {
        size_t n = MIN(count, LL_FRAME - _used);
        memcpy(_pending + _used, data, n * sizeof(int16_t));
        _used += n;
        data += n;
        count -= n;
        if (_used == LL_FRAME) {
            LLPCMCallback callback = self.pcm;
            if (callback) callback(self.token, _pending, LL_FRAME);
            _used = 0;
        }
    }
}
- (void)appendAudioBuffer:(AVAudioPCMBuffer *)buffer {
    if (!buffer || buffer.frameLength == 0 || !buffer.format.channelCount || buffer.format.sampleRate <= 0) return;
    AVAudioFormat *format = buffer.format;
    if (!self.converter || ![self.sourceFormat isEqual:format]) {
        AVAudioFormat *target = [[AVAudioFormat alloc] initWithCommonFormat:AVAudioPCMFormatFloat32
            sampleRate:48000 channels:1 interleaved:NO];
        self.converter = [[AVAudioConverter alloc] initFromFormat:format toFormat:target];
        self.sourceFormat = format;
        _used = 0;
    }
    if (!self.converter) return;
    AVAudioFrameCount size = (AVAudioFrameCount)ceil((double)buffer.frameLength * 48000 / format.sampleRate) + 32;
    AVAudioPCMBuffer *target = [[AVAudioPCMBuffer alloc] initWithPCMFormat:self.converter.outputFormat frameCapacity:size];
    __block BOOL supplied = NO;
    NSError *err = nil;
    AVAudioConverterOutputStatus status = [self.converter convertToBuffer:target error:&err
        withInputFromBlock:^AVAudioBuffer *(AVAudioPacketCount count, AVAudioConverterInputStatus *outStatus) {
            (void)count;
            if (supplied) { *outStatus = AVAudioConverterInputStatus_NoDataNow; return nil; }
            supplied = YES;
            *outStatus = AVAudioConverterInputStatus_HaveData;
            return buffer;
        }];
    if (status != AVAudioConverterOutputStatus_Error && target.frameLength && target.floatChannelData)
        [self appendFloat:target.floatChannelData[0] count:target.frameLength];
}
@end

@interface LLMic : NSObject
@property(nonatomic,strong) AVAudioEngine *engine;
@end
@implementation LLMic
@end

void *ll_mac_mic_start(uint32_t device, uintptr_t token, LLPCMCallback callback, char *error, size_t cap) {
    @autoreleasepool {
        if (ll_mac_mic_permission() != AVAuthorizationStatusAuthorized) {
            ll_error(error, cap, @"Microphone permission not granted");
            return NULL;
        }
        @try {
            LLMic *mic = [LLMic new];
            mic.engine = [AVAudioEngine new];
            AVAudioInputNode *input = mic.engine.inputNode;
            if (!ll_set_device(input, device, error, cap)) return NULL;
            AVAudioFormat *format = [input outputFormatForBus:0];
            if (!format.channelCount || format.sampleRate <= 0) {
                ll_error(error, cap, @"Microphone is unavailable"); return NULL;
            }
            LLFramer *framer = [LLFramer new];
            framer.token = token; framer.pcm = callback;
            [input installTapOnBus:0 bufferSize:480 format:format block:^(AVAudioPCMBuffer *buffer, AVAudioTime *when) {
                (void)when;
                @autoreleasepool { [framer appendAudioBuffer:buffer]; }
            }];
            NSError *err = nil;
            [mic.engine prepare];
            if (![mic.engine startAndReturnError:&err]) {
                [input removeTapOnBus:0];
                ll_error(error, cap, err.localizedDescription ?: @"Microphone start failed");
                return NULL;
            }
            return (__bridge_retained void *)mic;
        } @catch (NSException *exception) {
            ll_error(error, cap, exception.reason ?: @"Microphone start exception");
            return NULL;
        }
    }
}

void ll_mac_mic_stop(void *handle) {
    if (!handle) return;
    @autoreleasepool {
        LLMic *mic = (__bridge_transfer LLMic *)handle;
        [mic.engine stop];
        [mic.engine.inputNode removeTapOnBus:0];
    }
}

@interface LLSpeaker : NSObject {
@public
    os_unfair_lock _lock;
    float _ring[LL_RING];
    size_t _readIndex, _count;
    BOOL _referenceEnabled;
    // Only the source render callback writes the partial frame. Completed frames
    // are published under a separate try-lock; never wait on the audio thread.
    int16_t _referencePartial[LL_FRAME];
    size_t _referenceUsed;
    os_unfair_lock _referenceLock;
    int16_t _referenceFrames[LL_REFERENCE_FRAMES][LL_FRAME];
    uint64_t _referenceTimes[LL_REFERENCE_FRAMES];
    size_t _referenceRead, _referenceCount;
}
@property(nonatomic,strong) AVAudioEngine *engine;
@end
@implementation LLSpeaker
@end

// Source-render timestamp, not acoustic output timestamp. It is measured when
// the final mixed PCM leaves our source node, before downstream OS/hardware I/O.
static void ll_record_render_reference(LLSpeaker *speaker, const float *samples, size_t count) {
    if (!speaker || !speaker->_referenceEnabled) return;
    for (size_t i = 0; i < count; ++i) {
        // Every source sample is exact i16 / 32768 or zero. Conversion restores
        // the original PCM and includes underrun/lock-contention silence.
        speaker->_referencePartial[speaker->_referenceUsed++] = (int16_t)(samples[i] * 32768.0f);
        if (speaker->_referenceUsed != LL_FRAME) continue;
        speaker->_referenceUsed = 0;
        if (!os_unfair_lock_trylock(&speaker->_referenceLock)) continue;
        if (speaker->_referenceCount == LL_REFERENCE_FRAMES) {
            speaker->_referenceRead = (speaker->_referenceRead + 1) % LL_REFERENCE_FRAMES;
            speaker->_referenceCount--;
        }
        size_t index = (speaker->_referenceRead + speaker->_referenceCount) % LL_REFERENCE_FRAMES;
        memcpy(speaker->_referenceFrames[index], speaker->_referencePartial, sizeof(speaker->_referencePartial));
        speaker->_referenceTimes[index] = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
        speaker->_referenceCount++;
        os_unfair_lock_unlock(&speaker->_referenceLock);
    }
}

void *ll_mac_spk_start(uint32_t device, int referenceEnabled, char *error, size_t cap) {
    @autoreleasepool {
        @try {
            LLSpeaker *speaker = [LLSpeaker new];
            speaker->_lock = OS_UNFAIR_LOCK_INIT;
            speaker->_referenceLock = OS_UNFAIR_LOCK_INIT;
            speaker->_referenceEnabled = referenceEnabled != 0;
            speaker.engine = [AVAudioEngine new];
            if (!ll_set_device(speaker.engine.outputNode, device, error, cap)) return NULL;
            AVAudioFormat *format = [[AVAudioFormat alloc] initWithCommonFormat:AVAudioPCMFormatFloat32
                sampleRate:48000 channels:1 interleaved:NO];
            // Engine strongly owns the source node. Weak reference avoids an engine/block cycle.
            __weak LLSpeaker *weakSpeaker = speaker;
            AVAudioSourceNode *source = [[AVAudioSourceNode alloc] initWithFormat:format
                renderBlock:^OSStatus(BOOL *isSilence, const AudioTimeStamp *timestamp, AVAudioFrameCount frameCount, AudioBufferList *outputData) {
                    (void)timestamp;
                    LLSpeaker *spk = weakSpeaker;
                    if (!outputData || !outputData->mNumberBuffers) return noErr;
                    AudioBuffer *out = &outputData->mBuffers[0];
                    float *samples = (float *)out->mData;
                    size_t n = MIN((size_t)frameCount, out->mDataByteSize / sizeof(float));
                    if (!samples) return noErr;
                    memset(samples, 0, n * sizeof(float));
                    if (!spk || !os_unfair_lock_trylock(&spk->_lock)) {
                        *isSilence = YES;
                        // The source actually rendered zeros; do not report the
                        // originally queued PCM as played on an underrun.
                        ll_record_render_reference(spk, samples, n);
                        return noErr;
                    }
                    size_t available = MIN(n, spk->_count);
                    for (size_t i = 0; i < available; ++i) {
                        samples[i] = spk->_ring[spk->_readIndex];
                        spk->_readIndex = (spk->_readIndex + 1) % LL_RING;
                    }
                    spk->_count -= available;
                    os_unfair_lock_unlock(&spk->_lock);
                    *isSilence = available == 0;
                    ll_record_render_reference(spk, samples, n);
                    return noErr;
                }];
            [speaker.engine attachNode:source];
            [speaker.engine connect:source to:speaker.engine.mainMixerNode format:format];
            [speaker.engine prepare];
            NSError *err = nil;
            if (![speaker.engine startAndReturnError:&err]) {
                ll_error(error, cap, err.localizedDescription ?: @"Speaker start failed");
                return NULL;
            }
            return (__bridge_retained void *)speaker;
        } @catch (NSException *exception) {
            ll_error(error, cap, exception.reason ?: @"Speaker start exception");
            return NULL;
        }
    }
}

void ll_mac_spk_push(void *handle, const int16_t *samples, size_t count) {
    if (!handle || !samples || count != LL_FRAME) return;
    LLSpeaker *speaker = (__bridge LLSpeaker *)handle;
    os_unfair_lock_lock(&speaker->_lock);
    // Keep at most 80ms backlog; skip oldest values when consumer falls behind.
    if (speaker->_count + count > LL_RING) {
        size_t overflow = speaker->_count + count - LL_RING;
        speaker->_readIndex = (speaker->_readIndex + overflow) % LL_RING;
        speaker->_count -= overflow;
    }
    size_t writeIndex = (speaker->_readIndex + speaker->_count) % LL_RING;
    for (size_t i = 0; i < count; ++i)
        speaker->_ring[(writeIndex + i) % LL_RING] = samples[i] / 32768.0f;
    speaker->_count += count;
    os_unfair_lock_unlock(&speaker->_lock);
}
// Called only by the playout worker. Returns at most one frame with the age
// of its source-render timestamp, without touching the actual audio queue.
int ll_mac_spk_pop_reference(void *handle, int16_t *samples, size_t count, uint64_t *ageNs) {
    if (!handle || !samples || count != LL_FRAME || !ageNs) return 0;
    LLSpeaker *speaker = (__bridge LLSpeaker *)handle;
    if (!speaker->_referenceEnabled) return 0;
    os_unfair_lock_lock(&speaker->_referenceLock);
    if (!speaker->_referenceCount) {
        os_unfair_lock_unlock(&speaker->_referenceLock);
        return 0;
    }
    size_t index = speaker->_referenceRead;
    uint64_t timestamp = speaker->_referenceTimes[index];
    memcpy(samples, speaker->_referenceFrames[index], sizeof(speaker->_referenceFrames[index]));
    speaker->_referenceRead = (index + 1) % LL_REFERENCE_FRAMES;
    speaker->_referenceCount--;
    os_unfair_lock_unlock(&speaker->_referenceLock);
    uint64_t now = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    *ageNs = now >= timestamp ? now - timestamp : 0;
    return 1;
}

void ll_mac_spk_stop(void *handle) {
    if (!handle) return;
    @autoreleasepool {
        LLSpeaker *speaker = (__bridge_transfer LLSpeaker *)handle;
        [speaker.engine stop];
    }
}

void ll_mac_running_apps(uintptr_t token, LLAppCallback cb) {
    if (!cb) return;
    @autoreleasepool {
        pid_t selfPid = NSProcessInfo.processInfo.processIdentifier;
        for (NSRunningApplication *app in NSWorkspace.sharedWorkspace.runningApplications) {
            if (app.processIdentifier <= 0 || app.processIdentifier == selfPid ||
                app.activationPolicy != NSApplicationActivationPolicyRegular || app.terminated) continue;
            const char *name = app.localizedName.UTF8String;
            if (name) cb(token, (uint32_t)app.processIdentifier, name);
        }
    }
}

API_AVAILABLE(macos(15.2))
@interface LLShare : NSObject <SCStreamOutput, SCStreamDelegate>
@property(nonatomic,strong) SCStream *stream;
@property(nonatomic,strong) LLFramer *framer;
@property(nonatomic,strong) dispatch_queue_t queue;
@property(nonatomic,strong) dispatch_source_t livenessTimer;
@property(nonatomic) LLEndCallback end;
@property(nonatomic) uintptr_t token;
@property(atomic) BOOL stopped;
@end

@implementation LLShare
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream; (void)error;
    BOOL notify = !self.stopped;
    self.stopped = YES;
    if (self.livenessTimer) dispatch_source_cancel(self.livenessTimer);
    if (notify && self.end) self.end(self.token);
}
- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer ofType:(SCStreamOutputType)type {
    (void)stream;
    if (self.stopped || type != SCStreamOutputTypeAudio || !CMSampleBufferIsValid(sampleBuffer) ||
        !CMSampleBufferDataIsReady(sampleBuffer)) return;
    @autoreleasepool {
        const AudioStreamBasicDescription *asbd = CMAudioFormatDescriptionGetStreamBasicDescription(CMSampleBufferGetFormatDescription(sampleBuffer));
        if (!asbd || asbd->mFormatID != kAudioFormatLinearPCM ||
            asbd->mSampleRate != 48000 || asbd->mChannelsPerFrame != 1) return;
        AudioBufferList list;
        CMBlockBufferRef retainedBlock = NULL;
        OSStatus status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(sampleBuffer, NULL,
            &list, sizeof(list), NULL, NULL, kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, &retainedBlock);
        if (status == noErr && list.mNumberBuffers == 1 && list.mBuffers[0].mData) {
            AudioBuffer b = list.mBuffers[0];
            if ((asbd->mFormatFlags & kAudioFormatFlagIsFloat) && asbd->mBitsPerChannel == 32)
                [self.framer appendFloat:b.mData count:b.mDataByteSize/sizeof(float)];
            else if ((asbd->mFormatFlags & kAudioFormatFlagIsSignedInteger) && asbd->mBitsPerChannel == 16)
                [self.framer appendInt16:b.mData count:b.mDataByteSize/sizeof(int16_t)];
        }
        if (retainedBlock) CFRelease(retainedBlock);
    }
}
@end

void *ll_mac_share_start(uint32_t pid, uintptr_t token, LLPCMCallback pcm, LLEndCallback end, char *error, size_t cap) {
    if (@available(macOS 15.2, *)) {
        @autoreleasepool {
            if (!pid || pid == (uint32_t)NSProcessInfo.processInfo.processIdentifier) {
                ll_error(error, cap, @"Choose another application for share audio");
                return NULL;
            }
            if (pthread_main_np()) {
                ll_error(error, cap, @"Share audio start must run on a worker thread");
                return NULL;
            }
            __block SCShareableContent *content = nil;
            __block NSError *operationError = nil;
            dispatch_semaphore_t contentReady = dispatch_semaphore_create(0);
            [SCShareableContent getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:NO completionHandler:^(SCShareableContent *result, NSError *err) {
                content = result; operationError = err; dispatch_semaphore_signal(contentReady);
            }];
            if (dispatch_semaphore_wait(contentReady, dispatch_time(DISPATCH_TIME_NOW, 15LL*NSEC_PER_SEC))) {
                ll_error(error, cap, @"Timed out querying shareable applications"); return NULL;
            }
            SCRunningApplication *selected = nil;
            for (SCRunningApplication *app in content.applications)
                if (app.processID == (pid_t)pid) { selected = app; break; }
            if (!selected || !content.displays.count) {
                ll_error(error, cap, operationError.localizedDescription ?: @"Selected app unavailable or screen/audio permission not granted");
                return NULL;
            }
            SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:content.displays.firstObject
                includingApplications:@[selected] exceptingWindows:@[]];
            SCStreamConfiguration *configuration = [SCStreamConfiguration new];
            configuration.width = 2; configuration.height = 2;
            configuration.minimumFrameInterval = CMTimeMake(1, 1);
            configuration.capturesAudio = YES;
            configuration.excludesCurrentProcessAudio = YES;
            configuration.sampleRate = 48000;
            configuration.channelCount = 1;
            LLShare *share = [LLShare new];
            share.framer = [LLFramer new]; share.framer.token = token; share.framer.pcm = pcm;
            share.end = end; share.token = token;
            share.queue = dispatch_queue_create("studio.erangel.lightlive.share-audio", DISPATCH_QUEUE_SERIAL);
            share.stream = [[SCStream alloc] initWithFilter:filter configuration:configuration delegate:share];
            NSError *err = nil;
            if (![share.stream addStreamOutput:share type:SCStreamOutputTypeAudio sampleHandlerQueue:share.queue error:&err]) {
                ll_error(error, cap, err.localizedDescription ?: @"Cannot add audio capture stream"); return NULL;
            }
            dispatch_semaphore_t started = dispatch_semaphore_create(0);
            operationError = nil;
            [share.stream startCaptureWithCompletionHandler:^(NSError *err) {
                operationError = err;
                if (share.stopped && !err) [share.stream stopCaptureWithCompletionHandler:nil];
                dispatch_semaphore_signal(started);
            }];
            if (dispatch_semaphore_wait(started, dispatch_time(DISPATCH_TIME_NOW, 15LL*NSEC_PER_SEC))) {
                share.stopped = YES;
                [share.stream stopCaptureWithCompletionHandler:nil];
                ll_error(error, cap, @"Timed out starting app audio"); return NULL;
            }
            if (operationError) {
                share.stopped = YES;
                ll_error(error, cap, operationError.localizedDescription); return NULL;
            }
            // App identity is retained so PID reuse cannot turn this stream into
            // capture of an unrelated process. Exit closes the stream and reports loss.
            NSRunningApplication *running = [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
            if (!running || running.terminated) {
                share.stopped = YES;
                [share.stream stopCaptureWithCompletionHandler:nil];
                ll_error(error, cap, @"Selected application exited during capture startup");
                return NULL;
            }
            __weak LLShare *weakShare = share;
            share.livenessTimer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, share.queue);
            dispatch_source_set_timer(share.livenessTimer, dispatch_time(DISPATCH_TIME_NOW, 250 * NSEC_PER_MSEC),
                250 * NSEC_PER_MSEC, 50 * NSEC_PER_MSEC);
            dispatch_source_set_event_handler(share.livenessTimer, ^{
                LLShare *active = weakShare;
                if (!active || active.stopped || !running.terminated) return;
                active.stopped = YES;
                dispatch_source_cancel(active.livenessTimer);
                [active.stream stopCaptureWithCompletionHandler:nil];
                if (active.end) active.end(active.token);
            });
            dispatch_resume(share.livenessTimer);
            return (__bridge_retained void *)share;
        }
    }
    ll_error(error, cap, @"Single-app audio requires macOS 15.2 or newer");
    return NULL;
}

void ll_mac_share_stop(void *handle) {
    if (!handle) return;
    if (@available(macOS 15.2, *)) {
        @autoreleasepool {
            LLShare *share = (__bridge_transfer LLShare *)handle;
            share.stopped = YES;
            if (share.livenessTimer) dispatch_source_cancel(share.livenessTimer);
            // Keep stream/output alive until the asynchronous stop completes.
            [share.stream stopCaptureWithCompletionHandler:^(NSError *error) {
                (void)error;
                NSError *ignored = nil;
                [share.stream removeStreamOutput:share type:SCStreamOutputTypeAudio error:&ignored];
                share.stream = nil;
            }];
        }
    }
}

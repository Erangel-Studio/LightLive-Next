#import <Foundation/Foundation.h>
#import <AppKit/AppKit.h>
#import <AVFoundation/AVFoundation.h>
#import <AudioToolbox/AudioToolbox.h>
#import <CoreAudio/HostTime.h>
#include <stdatomic.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <CoreMedia/CoreMedia.h>
#import <os/lock.h>
#import <pthread.h>
#include <stdint.h>
#include <math.h>
#include <time.h>

typedef void (*LLPCMCallback)(uintptr_t, const int16_t *, size_t);
typedef void (*LLTimedPCMCallback)(uintptr_t, const int16_t *, size_t, int64_t);
typedef void (*LLEndCallback)(uintptr_t);
typedef void (*LLAppCallback)(uintptr_t, uint32_t, const char *);

enum { LL_FRAME = 480, LL_RING = 16 * LL_FRAME, LL_REFERENCE_FRAMES = 16,
       LL_RING_NORMAL_LIMIT = 8 * LL_FRAME,
       LL_PLAYOUT_TARGET = 3 * LL_FRAME, LL_PLAYOUT_LOW = 2 * LL_FRAME,
       LL_PLAYOUT_HIGH = 5 * LL_FRAME };

// Both native callback timestamps live on the CoreAudio host clock. Return a
// signed age to Rust so future render timestamps are not clamped to now.
static uint64_t ll_host_now_ns(void) {
    return AudioConvertHostTimeToNanos(AudioGetCurrentHostTime());
}
static int64_t ll_host_age_ns(uint64_t timestamp) {
    uint64_t now = ll_host_now_ns();
    if (now >= timestamp) return (int64_t)MIN(now - timestamp, (uint64_t)INT64_MAX);
    return -(int64_t)MIN(timestamp - now, (uint64_t)INT64_MAX);
}
static uint64_t ll_samples_ns(uint64_t samples) {
    return (samples / 48000) * NSEC_PER_SEC + (samples % 48000) * NSEC_PER_SEC / 48000;
}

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
    uint64_t _captureAnchorNs, _captureSamples;
    BOOL _captureTimelineValid;
}
@property(nonatomic) LLPCMCallback pcm;
@property(nonatomic) LLTimedPCMCallback timedPcm;
@property(nonatomic) uintptr_t token;
@property(nonatomic,strong) AVAudioConverter *converter;
@property(nonatomic,strong) AVAudioFormat *sourceFormat;
- (void)appendFloat:(const float *)data count:(size_t)count;
- (void)appendInt16:(const int16_t *)data count:(size_t)count;
- (void)appendAudioBuffer:(AVAudioPCMBuffer *)buffer atTime:(AVAudioTime *)when;
@end

@implementation LLFramer
- (void)appendFloat:(const float *)data count:(size_t)count {
    if (!data) return;
    for (size_t i = 0; i < count; ++i) {
        float v = isfinite(data[i]) ? data[i] : 0;
        _pending[_used++] = (int16_t)lrintf(fmaxf(-1, fminf(1, v)) * 32767);
        if (self.timedPcm) _captureSamples++;
        if (_used == LL_FRAME) {
            if (self.timedPcm) {
                uint64_t endNs = _captureAnchorNs + ll_samples_ns(_captureSamples);
                self.timedPcm(self.token, _pending, LL_FRAME, ll_host_age_ns(endNs));
            } else if (self.pcm) {
                self.pcm(self.token, _pending, LL_FRAME);
            }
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
- (void)appendAudioBuffer:(AVAudioPCMBuffer *)buffer atTime:(AVAudioTime *)when {
    if (!buffer || buffer.frameLength == 0 || !buffer.format.channelCount || buffer.format.sampleRate <= 0) return;
    AVAudioFormat *format = buffer.format;
    if (!self.converter || ![self.sourceFormat isEqual:format]) {
        AVAudioFormat *target = [[AVAudioFormat alloc] initWithCommonFormat:AVAudioPCMFormatFloat32
            sampleRate:48000 channels:1 interleaved:NO];
        self.converter = [[AVAudioConverter alloc] initFromFormat:format toFormat:target];
        self.sourceFormat = format;
        _used = 0;
        _captureTimelineValid = NO;
    }
    if (!self.converter) return;
    if (self.timedPcm) {
        uint64_t now = ll_host_now_ns();
        uint64_t duration = (uint64_t)((double)buffer.frameLength * NSEC_PER_SEC / format.sampleRate);
        uint64_t start = when.hostTimeValid ? AudioConvertHostTimeToNanos(when.hostTime)
            : (now > duration ? now - duration : 0);
        uint64_t expected = _captureAnchorNs + ll_samples_ns(_captureSamples);
        uint64_t gap = start > expected ? start - expected : expected - start;
        // A persistent converter may retain a few samples; don't re-anchor on
        // small differences. Reset on a genuine device/timeline discontinuity.
        if (!_captureTimelineValid || gap > 50 * NSEC_PER_MSEC) {
            _captureAnchorNs = start;
            _captureSamples = 0;
            _captureTimelineValid = YES;
            _used = 0;
        }
    }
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

void *ll_mac_mic_start(uint32_t device, uintptr_t token, LLTimedPCMCallback callback, char *error, size_t cap) {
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
            framer.token = token; framer.timedPcm = callback;
            [input installTapOnBus:0 bufferSize:480 format:format block:^(AVAudioPCMBuffer *buffer, AVAudioTime *when) {
                @autoreleasepool { [framer appendAudioBuffer:buffer atTime:when]; }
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
    size_t _readIndex, _count, _playoutQuantum;
    BOOL _playoutPrimed, _playoutStarted;
    double _playoutPhase;
    // Counters are readable without blocking the RT render callback.
    atomic_uint_fast64_t _underrunSamples, _overflowSamples, _referenceDrops;
    BOOL _referenceEnabled;
    // Only the source render callback writes the partial frame. Completed frames
    // are published under a separate try-lock; never wait on the audio thread.
    int16_t _referencePartial[LL_FRAME];
    size_t _referenceUsed;
    uint64_t _referenceNextNs;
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
static void ll_record_render_reference(LLSpeaker *speaker, const float *samples, size_t count,
                                       uint64_t hostStartNs) {
    if (!speaker || !speaker->_referenceEnabled) return;
    uint64_t previous = speaker->_referenceNextNs;
    uint64_t gap = previous > hostStartNs ? previous - hostStartNs : hostStartNs - previous;
    if (previous && gap > 20 * NSEC_PER_MSEC) {
        if (speaker->_referenceUsed)
            atomic_fetch_add_explicit(&speaker->_referenceDrops, 1, memory_order_relaxed);
        speaker->_referenceUsed = 0;
    }
    speaker->_referenceNextNs = hostStartNs + ll_samples_ns(count);
    for (size_t i = 0; i < count; ++i) {
        // Convert the actually rendered (possibly clock-corrected) sample,
        // including underrun/lock-contention silence, to reference PCM.
        speaker->_referencePartial[speaker->_referenceUsed++] =
            (int16_t)lrintf(fmaxf(-32768.0f, fminf(32767.0f, samples[i] * 32768.0f)));
        if (speaker->_referenceUsed != LL_FRAME) continue;
        speaker->_referenceUsed = 0;
        if (!os_unfair_lock_trylock(&speaker->_referenceLock)) {
            atomic_fetch_add_explicit(&speaker->_referenceDrops, 1, memory_order_relaxed);
            continue;
        }
        if (speaker->_referenceCount == LL_REFERENCE_FRAMES) {
            atomic_fetch_add_explicit(&speaker->_referenceDrops, 1, memory_order_relaxed);
            speaker->_referenceRead = (speaker->_referenceRead + 1) % LL_REFERENCE_FRAMES;
            speaker->_referenceCount--;
        }
        size_t index = (speaker->_referenceRead + speaker->_referenceCount) % LL_REFERENCE_FRAMES;
        memcpy(speaker->_referenceFrames[index], speaker->_referencePartial, sizeof(speaker->_referencePartial));
        speaker->_referenceTimes[index] = hostStartNs + ll_samples_ns(i + 1);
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
            atomic_init(&speaker->_underrunSamples, 0);
            atomic_init(&speaker->_overflowSamples, 0);
            atomic_init(&speaker->_referenceDrops, 0);
            speaker.engine = [AVAudioEngine new];
            if (!ll_set_device(speaker.engine.outputNode, device, error, cap)) return NULL;
            AVAudioFormat *format = [[AVAudioFormat alloc] initWithCommonFormat:AVAudioPCMFormatFloat32
                sampleRate:48000 channels:1 interleaved:NO];
            // Engine strongly owns the source node. Weak reference avoids an engine/block cycle.
            __weak LLSpeaker *weakSpeaker = speaker;
            AVAudioSourceNode *source = [[AVAudioSourceNode alloc] initWithFormat:format
                renderBlock:^OSStatus(BOOL *isSilence, const AudioTimeStamp *timestamp, AVAudioFrameCount frameCount, AudioBufferList *outputData) {
                    uint64_t hostStartNs = (timestamp && (timestamp->mFlags & kAudioTimeStampHostTimeValid))
                        ? AudioConvertHostTimeToNanos(timestamp->mHostTime) : ll_host_now_ns();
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
                        if (spk) atomic_fetch_add_explicit(&spk->_underrunSamples, n, memory_order_relaxed);
                        ll_record_render_reference(spk, samples, n, hostStartNs);
                        return noErr;
                    }
                    // CoreAudio may request a quantum much larger than 480.
                    // Keep the usual 30ms priming target on normal devices;
                    // large quanta need room for at least one callback plus a
                    // small jitter margin. Storage remains hard-bounded.
                    spk->_playoutQuantum = MIN(n, (size_t)LL_RING);
                    size_t primeTarget = MIN((size_t)LL_RING,
                        MAX((size_t)LL_PLAYOUT_TARGET, spk->_playoutQuantum + LL_FRAME));
                    if (!spk->_playoutPrimed && spk->_count >= primeTarget)
                        spk->_playoutPrimed = YES;
                    size_t available = 0;
                    if (spk->_playoutPrimed) {
                        // Smoothly compensate small software/hardware clock differences.
                        // Within the deadband preserve the original samples exactly;
                        // outside use at most +/- 0.1% rate correction.
                        size_t low = MAX((size_t)LL_PLAYOUT_LOW, spk->_playoutQuantum);
                        size_t high = MIN((size_t)LL_RING,
                            MAX((size_t)LL_PLAYOUT_HIGH, spk->_playoutQuantum + 2 * LL_FRAME));
                        double step = spk->_count < low ? 0.999
                            : (spk->_count > high ? 1.001 : 1.0);
                        for (; available < n && spk->_count; ++available) {
                            size_t index = spk->_readIndex;
                            float a = spk->_ring[index];
                            float b = spk->_count > 1 ? spk->_ring[(index + 1) % LL_RING] : a;
                            samples[available] = a + (b - a) * (float)spk->_playoutPhase;
                            spk->_playoutPhase += step;
                            size_t consumed = MIN((size_t)spk->_playoutPhase, spk->_count);
                            spk->_playoutPhase -= consumed;
                            spk->_readIndex = (index + consumed) % LL_RING;
                            spk->_count -= consumed;
                        }
                        if (available) spk->_playoutStarted = YES;
                        if (!spk->_count || available < n) {
                            spk->_playoutPrimed = NO;
                            spk->_playoutPhase = 0;
                        }
                    }
                    // Startup silence is intentional; count every subsequent
                    // silent rebuffer quantum and oversized callback shortfall.
                    if (spk->_playoutStarted || n > LL_RING)
                        atomic_fetch_add_explicit(&spk->_underrunSamples, n - available, memory_order_relaxed);
                    os_unfair_lock_unlock(&spk->_lock);
                    *isSilence = available == 0;
                    ll_record_render_reference(spk, samples, n, hostStartNs);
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
    // Preserve the usual 80ms backlog bound. Only grow the logical limit for
    // observed oversized hardware quanta, never beyond fixed 160ms storage.
    size_t limit = MIN((size_t)LL_RING,
        MAX((size_t)LL_RING_NORMAL_LIMIT, speaker->_playoutQuantum + 4 * LL_FRAME));
    if (speaker->_count + count > limit) {
        size_t overflow = speaker->_count + count - limit;
        speaker->_readIndex = (speaker->_readIndex + overflow) % LL_RING;
        speaker->_count -= overflow;
        speaker->_playoutPhase = 0;
        atomic_fetch_add_explicit(&speaker->_overflowSamples, overflow, memory_order_relaxed);
    }
    size_t writeIndex = (speaker->_readIndex + speaker->_count) % LL_RING;
    for (size_t i = 0; i < count; ++i)
        speaker->_ring[(writeIndex + i) % LL_RING] = samples[i] / 32768.0f;
    speaker->_count += count;
    os_unfair_lock_unlock(&speaker->_lock);
}
// Called only by the playout worker. Returns at most one frame with the age
// of its source-render timestamp, without touching the actual audio queue.
int ll_mac_spk_pop_reference(void *handle, int16_t *samples, size_t count, int64_t *ageNs) {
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
    *ageNs = ll_host_age_ns(timestamp);
    return 1;
}

// Aggregate diagnostics, no audio content.
void ll_mac_spk_stats(void *handle, uint64_t *under, uint64_t *over, uint64_t *refDrops) {
    if (!handle || !under || !over || !refDrops) return;
    LLSpeaker *speaker = (__bridge LLSpeaker *)handle;
    *under = atomic_load_explicit(&speaker->_underrunSamples, memory_order_relaxed);
    *over = atomic_load_explicit(&speaker->_overflowSamples, memory_order_relaxed);
    *refDrops = atomic_load_explicit(&speaker->_referenceDrops, memory_order_relaxed);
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

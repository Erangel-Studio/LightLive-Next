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
- (void)resetCaptureTimeline;
@end

@implementation LLFramer
- (void)resetCaptureTimeline {
    _used = 0;
    _captureTimelineValid = NO;
    [self.converter reset];
}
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


// AVAudioEngine taps may batch 100–400ms even when 480 frames are requested.
// Use an input sink for hardware quanta instead. It runs on the realtime IO
// thread, so its only work is a bounded copy into a preallocated SPSC ring.
// Conversion, Rust callbacks and all locks/allocations run on a dedicated
// non-realtime worker. The ring stores at most 80ms of sample frames.
enum { LL_MIC_SLOTS = 8, LL_MIC_MAX_FRAMES = 8192, LL_MIC_MAX_BUFFERS = 32 };

typedef struct {
    uint32_t frames;
    uint64_t hostStartNs;
} LLMicSlot;

@interface LLMicRing : NSObject {
@public
    LLMicSlot _slots[LL_MIC_SLOTS];
    uint8_t *_storage;
    uint32_t _capacity, _buffers, _bytesPerFrame;
    double _rate;
    atomic_uint_fast64_t _readIndex, _writeIndex, _queuedFrames;
    atomic_uint_fast64_t _callbackCount, _inputFrames, _droppedFrames, _maxCallback;
    atomic_bool _stopped;
}
- (instancetype)initWithRate:(double)rate buffers:(uint32_t)buffers bytesPerFrame:(uint32_t)bpf;
@end

@implementation LLMicRing
- (instancetype)initWithRate:(double)rate buffers:(uint32_t)buffers bytesPerFrame:(uint32_t)bpf {
    self = [super init];
    if (!self || !isfinite(rate) || rate <= 0 || !buffers || buffers > LL_MIC_MAX_BUFFERS
        || !bpf || bpf > 128 || buffers * bpf > 128) return nil;
    _rate = rate;
    _buffers = buffers;
    _bytesPerFrame = bpf;
    _capacity = (uint32_t)fmin(LL_MIC_MAX_FRAMES, ceil(rate * 0.08));
    if (!_capacity) return nil;
    _storage = calloc(LL_MIC_SLOTS * (size_t)_capacity * buffers, bpf);
    if (!_storage) return nil;
    atomic_init(&_readIndex, 0);
    atomic_init(&_writeIndex, 0);
    atomic_init(&_queuedFrames, 0);
    atomic_init(&_callbackCount, 0);
    atomic_init(&_inputFrames, 0);
    atomic_init(&_droppedFrames, 0);
    atomic_init(&_maxCallback, 0);
    atomic_init(&_stopped, false);
    return self;
}
- (void)dealloc {
    free(_storage);
}
@end

static uint8_t *ll_mic_plane(__unsafe_unretained LLMicRing *ring, uint64_t slot, uint32_t plane) {
    return ring->_storage + ((slot % LL_MIC_SLOTS) * ring->_buffers + plane)
        * (size_t)ring->_capacity * ring->_bytesPerFrame;
}
static uint64_t ll_mic_duration_ns(__unsafe_unretained LLMicRing *ring, uint32_t frames) {
    return (uint64_t)((double)frames * NSEC_PER_SEC / ring->_rate);
}

// Producer owns the current write slot until release-publishing its index;
// reader copies out before release-advancing read. No blocking or allocation.
static void ll_mic_push(__unsafe_unretained LLMicRing *ring, const AudioBufferList *input, uint32_t frames,
                        uint64_t hostStartNs) {
    if (!frames || atomic_load_explicit(&ring->_stopped, memory_order_relaxed)) return;
    atomic_fetch_add_explicit(&ring->_callbackCount, 1, memory_order_relaxed);
    atomic_fetch_add_explicit(&ring->_inputFrames, frames, memory_order_relaxed);
    uint64_t oldMax = atomic_load_explicit(&ring->_maxCallback, memory_order_relaxed);
    if (frames > oldMax) atomic_store_explicit(&ring->_maxCallback, frames, memory_order_relaxed);

    // Every plane must agree with the connected hardware format and frame count.
    if (!input || input->mNumberBuffers != ring->_buffers) {
        atomic_fetch_add_explicit(&ring->_droppedFrames, frames, memory_order_relaxed);
        return;
    }
    const size_t bytes = (size_t)frames * ring->_bytesPerFrame;
    for (uint32_t plane = 0; plane < ring->_buffers; plane++) {
        const AudioBuffer *buf = &input->mBuffers[plane];
        if (!buf->mData || buf->mDataByteSize < bytes) {
            atomic_fetch_add_explicit(&ring->_droppedFrames, frames, memory_order_relaxed);
            return;
        }
    }

    uint64_t write = atomic_load_explicit(&ring->_writeIndex, memory_order_relaxed);
    uint64_t read = atomic_load_explicit(&ring->_readIndex, memory_order_acquire);
    uint64_t queued = atomic_load_explicit(&ring->_queuedFrames, memory_order_acquire);
    if (write - read >= LL_MIC_SLOTS || queued >= ring->_capacity) {
        atomic_fetch_add_explicit(&ring->_droppedFrames, frames, memory_order_relaxed);
        return;
    }
    // Preserve freshest samples from an unusually large hardware quantum.
    // The total queued sample duration stays bounded even for 8192-frame IO.
    uint32_t kept = (uint32_t)MIN((uint64_t)frames, ring->_capacity - queued);
    uint32_t skip = frames - kept;
    if (skip) {
        hostStartNs += ll_mic_duration_ns(ring, skip);
        atomic_fetch_add_explicit(&ring->_droppedFrames, skip, memory_order_relaxed);
    }
    for (uint32_t plane = 0; plane < ring->_buffers; plane++) {
        memcpy(ll_mic_plane(ring, write, plane),
            (const uint8_t *)input->mBuffers[plane].mData + (size_t)skip * ring->_bytesPerFrame,
            (size_t)kept * ring->_bytesPerFrame);
    }
    ring->_slots[write % LL_MIC_SLOTS] = (LLMicSlot){kept, hostStartNs};
    atomic_fetch_add_explicit(&ring->_queuedFrames, kept, memory_order_release);
    atomic_store_explicit(&ring->_writeIndex, write + 1, memory_order_release);
}

// Consumer releases the slot only after copying out, before DSP/conversion.
static BOOL ll_mic_pop(LLMicRing *ring, AVAudioPCMBuffer *target, uint64_t *hostStartNs) {
    uint64_t read = atomic_load_explicit(&ring->_readIndex, memory_order_relaxed);
    uint64_t write = atomic_load_explicit(&ring->_writeIndex, memory_order_acquire);
    if (read == write) return NO;
    LLMicSlot slot = ring->_slots[read % LL_MIC_SLOTS];
    target.frameLength = slot.frames;
    AudioBufferList *output = target.mutableAudioBufferList;
    for (uint32_t plane = 0; plane < ring->_buffers; plane++)
        memcpy(output->mBuffers[plane].mData, ll_mic_plane(ring, read, plane),
            (size_t)slot.frames * ring->_bytesPerFrame);
    *hostStartNs = slot.hostStartNs;
    atomic_fetch_sub_explicit(&ring->_queuedFrames, slot.frames, memory_order_release);
    atomic_store_explicit(&ring->_readIndex, read + 1, memory_order_release);
    return YES;
}

@interface LLMicWorker : NSObject
@property(nonatomic,strong) LLMicRing *ring;
@property(nonatomic,strong) LLFramer *framer;
@property(nonatomic,strong) AVAudioPCMBuffer *buffer;
@end
@implementation LLMicWorker
@end

static void *ll_mic_worker(void *context) {
    @autoreleasepool {
        LLMicWorker *worker = (__bridge_transfer LLMicWorker *)context;
        LLMicRing *ring = worker.ring;
        uint64_t previousEndNs = 0;
        while (!atomic_load_explicit(&ring->_stopped, memory_order_acquire)) {
            @autoreleasepool {
                uint64_t startNs = 0;
                if (!ll_mic_pop(ring, worker.buffer, &startNs)) {
                    const struct timespec wait = {0, 1000000}; // 1ms; never sleep on IO thread
                    nanosleep(&wait, NULL);
                    continue;
                }
                // Do not process backlog beyond the 80ms native live window.
                const uint64_t now = ll_host_now_ns();
                const uint64_t endNs = startNs + ll_mic_duration_ns(ring, worker.buffer.frameLength);
                if (now > endNs && now - endNs > 80 * NSEC_PER_MSEC) {
                    atomic_fetch_add_explicit(&ring->_droppedFrames, worker.buffer.frameLength, memory_order_relaxed);
                    [worker.framer resetCaptureTimeline];
                    previousEndNs = 0;
                    continue;
                }
                // Native drops can be shorter than the framer's general
                // 50ms clock re-anchor threshold. Do not join partial PCM
                // across a measured discontinuity in hardware callback time.
                uint64_t gap = startNs > previousEndNs ? startNs - previousEndNs : previousEndNs - startNs;
                if (previousEndNs && gap > 3 * NSEC_PER_MSEC)
                    [worker.framer resetCaptureTimeline];
                previousEndNs = endNs;
                AVAudioTime *time = [AVAudioTime timeWithHostTime:AudioConvertNanosToHostTime(startNs)];
                [worker.framer appendAudioBuffer:worker.buffer atTime:time];
            }
        }
    }
    return NULL;
}

@interface LLMic : NSObject {
@public
    pthread_t _workerThread;
    BOOL _workerStarted;
}
@property(nonatomic,strong) AVAudioEngine *engine;
@property(nonatomic,strong) AVAudioSinkNode *sink;
@property(nonatomic,strong) LLMicRing *ring;
- (void)stop;
@end
@implementation LLMic
- (void)stop {
    if (self.ring) atomic_store_explicit(&self.ring->_stopped, true, memory_order_release);
    @try { [self.engine stop]; }
    @catch (__unused NSException *exception) {}
    if (_workerStarted) {
        if (pthread_equal(pthread_self(), _workerThread))
            pthread_detach(_workerThread); // worker context owns its ring until exit
        else
            pthread_join(_workerThread, NULL);
        _workerStarted = NO;
    }
    if (self.sink) {
        @try {
            if (self.sink.engine == self.engine) {
                [self.engine disconnectNodeInput:self.sink];
                [self.engine detachNode:self.sink];
            }
        } @catch (__unused NSException *exception) {}
        self.sink = nil;
    }
}
@end

void *ll_mac_mic_start(uint32_t device, uintptr_t token, LLTimedPCMCallback callback, char *error, size_t cap) {
    @autoreleasepool {
        if (ll_mac_mic_permission() != AVAuthorizationStatusAuthorized) {
            ll_error(error, cap, @"Microphone permission not granted");
            return NULL;
        }
        LLMic *mic = [LLMic new];
        @try {
            mic.engine = [AVAudioEngine new];
            AVAudioInputNode *input = mic.engine.inputNode;
            if (!ll_set_device(input, device, error, cap)) return NULL;
            AVAudioFormat *format = [input outputFormatForBus:0];
            if (!format.channelCount || format.sampleRate <= 0) {
                ll_error(error, cap, @"Microphone is unavailable"); return NULL;
            }
            const AudioStreamBasicDescription *asbd = format.streamDescription;
            LLMicRing *ring = [[LLMicRing alloc] initWithRate:format.sampleRate
                buffers:format.isInterleaved ? 1 : format.channelCount bytesPerFrame:asbd->mBytesPerFrame];
            if (!ring) {
                ll_error(error, cap, @"Unsupported microphone format or buffer allocation failed"); return NULL;
            }
            mic.ring = ring;

            LLMicWorker *worker = [LLMicWorker new];
            worker.ring = ring;
            worker.framer = [LLFramer new];
            worker.framer.token = token;
            worker.framer.timedPcm = callback;
            worker.buffer = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:ring->_capacity];
            if (!worker.buffer) {
                ll_error(error, cap, @"Microphone buffer allocation failed"); return NULL;
            }

            // The sink strongly owns the ring only, not the engine or mic:
            // no engine->block->engine cycle, and no dangling raw callback token.
            mic.sink = [[AVAudioSinkNode alloc] initWithReceiverBlock:
                ^OSStatus(const AudioTimeStamp *timestamp, AVAudioFrameCount frameCount, const AudioBufferList *inputData) {
                    uint64_t hostStartNs;
                    if (timestamp && (timestamp->mFlags & kAudioTimeStampHostTimeValid)) {
                        hostStartNs = AudioConvertHostTimeToNanos(timestamp->mHostTime);
                    } else {
                        uint64_t now = ll_host_now_ns();
                        uint64_t duration = ll_mic_duration_ns(ring, frameCount);
                        hostStartNs = now > duration ? now - duration : 0;
                    }
                    ll_mic_push(ring, inputData, frameCount, hostStartNs);
                    return noErr;
                }];
            [mic.engine attachNode:mic.sink];
            [mic.engine connect:input to:mic.sink format:format];

            // Start the non-RT worker before IO begins. On every failure path
            // stop/join it and disconnect the sink before releasing its ring.
            void *workerContext = (__bridge_retained void *)worker;
            if (pthread_create(&mic->_workerThread, NULL, ll_mic_worker, workerContext) != 0) {
                __unused LLMicWorker *release = (__bridge_transfer LLMicWorker *)workerContext;
                [mic stop];
                ll_error(error, cap, @"Microphone worker start failed"); return NULL;
            }
            mic->_workerStarted = YES;
            NSError *err = nil;
            [mic.engine prepare];
            if (![mic.engine startAndReturnError:&err]) {
                [mic stop];
                ll_error(error, cap, err.localizedDescription ?: @"Microphone start failed");
                return NULL;
            }
            return (__bridge_retained void *)mic;
        } @catch (NSException *exception) {
            [mic stop];
            ll_error(error, cap, exception.reason ?: @"Microphone start exception");
            return NULL;
        }
    }
}

void ll_mac_mic_stop(void *handle) {
    if (!handle) return;
    @autoreleasepool {
        LLMic *mic = (__bridge_transfer LLMic *)handle;
        [mic stop];
    }
}

void ll_mac_mic_stats(void *handle, uint64_t *callbackCount, uint64_t *inputFrames,
                     uint64_t *droppedFrames, uint64_t *maxCallback, double *sampleRate) {
    if (!handle) return;
    LLMic *mic = (__bridge LLMic *)handle;
    LLMicRing *ring = mic.ring;
    *callbackCount = atomic_load_explicit(&ring->_callbackCount, memory_order_relaxed);
    *inputFrames = atomic_load_explicit(&ring->_inputFrames, memory_order_relaxed);
    *droppedFrames = atomic_load_explicit(&ring->_droppedFrames, memory_order_relaxed);
    *maxCallback = atomic_load_explicit(&ring->_maxCallback, memory_order_relaxed);
    *sampleRate = ring->_rate;
}

// Deterministic native fixture; never opens a microphone, speaker or engine.
// Verify large callback truncation, hard sample capacity, chronological FIFO
// order and timestamp adjustment on dropped initial samples.
int ll_mac_mic_ring_self_test(void) {
    @autoreleasepool {
        const double rate = 48000;
        AVAudioFormat *format = [[AVAudioFormat alloc] initWithCommonFormat:AVAudioPCMFormatFloat32
            sampleRate:rate channels:1 interleaved:NO];
        LLMicRing *ring = [[LLMicRing alloc] initWithRate:rate buffers:1 bytesPerFrame:sizeof(float)];
        AVAudioPCMBuffer *in = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:8192];
        AVAudioPCMBuffer *out = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:ring->_capacity];
        if (!ring || !in || !out || ring->_capacity != 3840) return 1;
        uint64_t at = 0;
        // A 4096-frame callback is 85.3ms; only its newest 80ms fit.
        in.frameLength = 4096;
        for (uint32_t i = 0; i < in.frameLength; i++) in.floatChannelData[0][i] = (float)i;
        ll_mic_push(ring, in.audioBufferList, 4096, NSEC_PER_SEC);
        if (atomic_load(&ring->_queuedFrames) != 3840 || atomic_load(&ring->_droppedFrames) != 256) return 2;
        if (!ll_mic_pop(ring, out, &at) || out.frameLength != 3840
            || out.floatChannelData[0][0] != 256
            || at != NSEC_PER_SEC + ll_mic_duration_ns(ring, 256)) return 3;
        // 8192 frames with 480 queued: trim oldest input to available capacity.
        in.frameLength = 480;
        in.floatChannelData[0][0] = 123;
        ll_mic_push(ring, in.audioBufferList, 480, 2 * NSEC_PER_SEC);
        in.frameLength = 8192;
        for (uint32_t i = 0; i < in.frameLength; i++) in.floatChannelData[0][i] = (float)i;
        ll_mic_push(ring, in.audioBufferList, 8192, 3 * NSEC_PER_SEC);
        if (atomic_load(&ring->_queuedFrames) != 3840 || atomic_load(&ring->_maxCallback) != 8192
            || atomic_load(&ring->_droppedFrames) != 256 + 4832) return 4;
        if (!ll_mic_pop(ring, out, &at) || out.frameLength != 480
            || out.floatChannelData[0][0] != 123 || at != 2 * NSEC_PER_SEC) return 5;
        if (!ll_mic_pop(ring, out, &at) || out.frameLength != 3360
            || out.floatChannelData[0][0] != 4832
            || at != 3 * NSEC_PER_SEC + ll_mic_duration_ns(ring, 4832)) return 6;
        if (atomic_load(&ring->_queuedFrames) != 0 || ll_mic_pop(ring, out, &at)) return 7;
        for (int interleaved = 0; interleaved <= 1; interleaved++) {
            AVAudioFormat *stereo = [[AVAudioFormat alloc] initWithCommonFormat:AVAudioPCMFormatFloat32
                sampleRate:44100 channels:2 interleaved:interleaved != 0];
            LLMicRing *dual = [[LLMicRing alloc] initWithRate:44100 buffers:interleaved ? 1 : 2
                bytesPerFrame:stereo.streamDescription->mBytesPerFrame];
            AVAudioPCMBuffer *source = [[AVAudioPCMBuffer alloc] initWithPCMFormat:stereo frameCapacity:441];
            AVAudioPCMBuffer *dest = [[AVAudioPCMBuffer alloc] initWithPCMFormat:stereo frameCapacity:dual->_capacity];
            if (!dual || !source || !dest || dual->_capacity != 3528) return 8;
            source.frameLength = 441;
            const AudioBufferList *abl = source.audioBufferList;
            for (uint32_t plane = 0; plane < abl->mNumberBuffers; plane++)
                memset(abl->mBuffers[plane].mData, 0x31 + plane, abl->mBuffers[plane].mDataByteSize);
            ll_mic_push(dual, abl, 441, 9 * NSEC_PER_SEC);
            if (!ll_mic_pop(dual, dest, &at) || dest.frameLength != 441 || at != 9 * NSEC_PER_SEC) return 9;
            const AudioBufferList *actual = dest.audioBufferList;
            for (uint32_t plane = 0; plane < abl->mNumberBuffers; plane++)
                if (memcmp(abl->mBuffers[plane].mData, actual->mBuffers[plane].mData,
                           abl->mBuffers[plane].mDataByteSize) != 0) return 10;
        }
        return 0;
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

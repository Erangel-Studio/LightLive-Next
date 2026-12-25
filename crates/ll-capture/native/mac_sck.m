#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>

typedef void (*FrameCB)(void *, const uint8_t *, uint32_t, uint32_t, size_t, uint64_t);
typedef void (*ClosedCB)(void *);

API_AVAILABLE(macos(12.3))
@interface LLCaptureSession : NSObject <SCStreamOutput, SCStreamDelegate>
@property(nonatomic,strong) SCStream *stream;
@property(nonatomic,strong) dispatch_queue_t queue;
@property(nonatomic,strong) dispatch_semaphore_t firstFrame;
@property(nonatomic,strong) dispatch_source_t monitor;
@property(nonatomic,assign) void *context;
@property(nonatomic,assign) FrameCB frameCB;
@property(nonatomic,assign) ClosedCB closedCB;
@property(nonatomic,assign) BOOL started;
@property(nonatomic,assign) BOOL delivered;
@property(nonatomic,assign) BOOL failed;
-(void)disable;
@end

@implementation LLCaptureSession
-(void)disable {
    @synchronized(self) { self.context = NULL; self.started = NO; if (self.monitor) { dispatch_source_cancel(self.monitor); self.monitor = nil; } }
}
-(void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream; (void)error;
    @synchronized(self) {
        self.failed = YES;
        dispatch_semaphore_signal(self.firstFrame);
        if (self.started && self.context && self.closedCB) self.closedCB(self.context);
        self.context = NULL;
    }
}
-(void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type {
    (void)stream;
    if (type != SCStreamOutputTypeScreen || !CMSampleBufferIsValid(sample)) return;
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    if (!attachments || CFArrayGetCount(attachments) == 0) return;
    NSDictionary *info = (__bridge NSDictionary *)CFArrayGetValueAtIndex(attachments, 0);
    NSNumber *status = info[SCStreamFrameInfoStatus];
    if (!status || status.integerValue != SCFrameStatusComplete) return;
    CVPixelBufferRef pixel = CMSampleBufferGetImageBuffer(sample);
    if (!pixel || CVPixelBufferGetPixelFormatType(pixel) != kCVPixelFormatType_32BGRA ||
        CVPixelBufferLockBaseAddress(pixel, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) return;
    @synchronized(self) {
        if (self.context && self.frameCB) {
            uint32_t width = (uint32_t)CVPixelBufferGetWidth(pixel);
            uint32_t height = (uint32_t)CVPixelBufferGetHeight(pixel);
            size_t stride = CVPixelBufferGetBytesPerRow(pixel);
            CMTime pts = CMSampleBufferGetPresentationTimeStamp(sample);
            double seconds = CMTimeGetSeconds(pts);
            if (width > 1 && height > 1 && CVPixelBufferGetBaseAddress(pixel) && stride >= (size_t)width * 4) {
                self.frameCB(self.context, CVPixelBufferGetBaseAddress(pixel), width, height, stride,
                             isfinite(seconds) && seconds >= 0 ? (uint64_t)(seconds * 1000000.0) : 0);
                if (!self.delivered) { self.delivered = YES; dispatch_semaphore_signal(self.firstFrame); }
            }
        }
    }
    CVPixelBufferUnlockBaseAddress(pixel, kCVPixelBufferLock_ReadOnly);
}
@end

// Synchronous entry points called only from blocking workers. On every failure
// detach the Rust pointer before releasing the ARC-owned session.
void *ll_sck_start(uint32_t sourceId, bool window, uint32_t width, uint32_t height,
                   uint32_t fps, void *ctx, FrameCB frame, ClosedCB closed) {
    if (@available(macOS 12.3, *)) {
        @autoreleasepool {
            dispatch_semaphore_t contentReady = dispatch_semaphore_create(0);
            __block SCShareableContent *content = nil;
            [SCShareableContent getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:YES completionHandler:^(SCShareableContent *result, NSError *error) {
                if (!error) content = result;
                dispatch_semaphore_signal(contentReady);
            }];
            if (dispatch_semaphore_wait(contentReady, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC)) != 0 || !content) return NULL;
            SCContentFilter *filter = nil;
            if (window) {
                for (SCWindow *w in content.windows) if (w.windowID == sourceId) { filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:w]; break; }
            } else {
                for (SCDisplay *d in content.displays) if (d.displayID == sourceId) { filter = [[SCContentFilter alloc] initWithDisplay:d excludingWindows:@[]]; break; }
            }
            if (!filter) return NULL;
            LLCaptureSession *session = [LLCaptureSession new];
            session.queue = dispatch_queue_create("studio.lightlive.capture.frames", DISPATCH_QUEUE_SERIAL);
            session.firstFrame = dispatch_semaphore_create(0);
            session.context = ctx; session.frameCB = frame; session.closedCB = closed;
            SCStreamConfiguration *config = [SCStreamConfiguration new];
            config.width = width; config.height = height;
            config.pixelFormat = kCVPixelFormatType_32BGRA;
            config.minimumFrameInterval = CMTimeMake(1, MAX(fps, 1));
            config.queueDepth = 3;
            config.showsCursor = YES;
            session.stream = [[SCStream alloc] initWithFilter:filter configuration:config delegate:session];
            NSError *outError = nil;
            if (![session.stream addStreamOutput:session type:SCStreamOutputTypeScreen sampleHandlerQueue:session.queue error:&outError]) { [session disable]; return NULL; }
            dispatch_semaphore_t ready = dispatch_semaphore_create(0);
            __block BOOL ok = NO;
            [session.stream startCaptureWithCompletionHandler:^(NSError *error) { ok = error == nil; dispatch_semaphore_signal(ready); }];
            if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 4 * NSEC_PER_SEC)) != 0 || !ok ||
                dispatch_semaphore_wait(session.firstFrame, dispatch_time(DISPATCH_TIME_NOW, 4 * NSEC_PER_SEC)) != 0) {
                [session disable]; [session.stream stopCaptureWithCompletionHandler:^(NSError *error) {(void)error;}]; return NULL;
            }
            @synchronized(session) {
                if (session.failed || !session.delivered) { [session disable]; return NULL; }
                session.started = YES;
            }
            session.monitor = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, session.queue);
            dispatch_source_set_timer(session.monitor, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC), NSEC_PER_SEC, 100000000);
            __weak LLCaptureSession *weakSession = session;
            dispatch_source_set_event_handler(session.monitor, ^{
                LLCaptureSession *strongSession = weakSession;
                if (!strongSession) return;
                BOOL alive = !window && CGDisplayIsActive(sourceId);
                if (window) {
                    CFArrayRef infos = CGWindowListCopyWindowInfo(kCGWindowListOptionIncludingWindow, sourceId);
                    alive = infos && CFArrayGetCount(infos) > 0;
                    if (infos) CFRelease(infos);
                }
                if (!alive || !CGPreflightScreenCaptureAccess()) {
                    @synchronized(strongSession) {
                        if (strongSession.context && strongSession.closedCB) strongSession.closedCB(strongSession.context);
                        [strongSession disable];
                    }
                }
            });
            dispatch_resume(session.monitor);
            return (__bridge_retained void *)session;
        }
    }
    return NULL;
}

void ll_sck_stop(void *opaque) {
    if (@available(macOS 12.3, *)) {
        if (!opaque) return;
        @autoreleasepool {
            LLCaptureSession *session = (__bridge_transfer LLCaptureSession *)opaque;
            [session disable];
            NSError *error = nil;
            [session.stream removeStreamOutput:session type:SCStreamOutputTypeScreen error:&error];
            dispatch_semaphore_t done = dispatch_semaphore_create(0);
            [session.stream stopCaptureWithCompletionHandler:^(NSError *e) { (void)e; dispatch_semaphore_signal(done); }];
            (void)dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
        }
    }
}

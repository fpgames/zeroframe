// Native ScreenCaptureKit persistent hot-stream bridge for ZeroFrame on macOS.
// Uses public Apple ScreenCaptureKit, CoreVideo, and ImageIO APIs:
// - High-frequency minimumFrameInterval (1/120s) with queueDepth = 8 and capturesAudio = NO
// - Persistent warm SCStream so every frame grab reads directly from the latest CVPixelBuffer (< 5ms)
// - Hardware-accelerated ImageIO JPEG encoding directly from CVPixelBuffer

#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>
#import <os/lock.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
    uint64_t seq;
    uint64_t timestamp_ms;
    uint32_t width;
    uint32_t height;
    uint32_t source_width;
    uint32_t source_height;
    double target_x;
    double target_y;
    double target_w;
    double target_h;
    double scale_factor;
    uint8_t *jpeg_data;
    size_t jpeg_len;
    uint8_t luma[256 * 160];
} ZeroFrameOut;

@interface ZeroFrameSCKHolder : NSObject <SCStreamOutput, SCStreamDelegate> {
    os_unfair_lock _lock;
    CVPixelBufferRef _latestBuffer;
    uint64_t _seq;
    uint64_t _timestampMs;
}
@property(nonatomic, strong) SCStream *stream;
@property(nonatomic, strong) dispatch_queue_t queue;
@property(nonatomic, assign) uint32_t targetKind; // 0 = display, 1 = window
@property(nonatomic, assign) uint64_t targetId;
@property(nonatomic, assign) uint32_t maxWidth;
@property(nonatomic, assign) uint32_t sourceWidth;
@property(nonatomic, assign) uint32_t sourceHeight;
@property(nonatomic, assign) CGRect targetRect;
@property(nonatomic, assign) double scaleFactor;
@property(nonatomic, assign) BOOL active;
@property(nonatomic, strong) dispatch_semaphore_t firstFrameSem;
@end

@implementation ZeroFrameSCKHolder

- (instancetype)init {
    self = [super init];
    if (self) {
        _lock = OS_UNFAIR_LOCK_INIT;
        _latestBuffer = NULL;
        _seq = 0;
        _timestampMs = 0;
        _queue = dispatch_queue_create("com.fpgames.zeroframe.sck", DISPATCH_QUEUE_SERIAL);
        _firstFrameSem = dispatch_semaphore_create(0);
    }
    return self;
}

- (void)dealloc {
    os_unfair_lock_lock(&_lock);
    if (_latestBuffer) {
        CVPixelBufferRelease(_latestBuffer);
        _latestBuffer = NULL;
    }
    os_unfair_lock_unlock(&_lock);
}

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
    if (type != SCStreamOutputTypeScreen || !CMSampleBufferIsValid(sampleBuffer)) {
        return;
    }
    CVImageBufferRef img = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (!img) {
        return;
    }
    CVPixelBufferRetain(img);
    uint64_t nowMs = (uint64_t)([[NSDate date] timeIntervalSince1970] * 1000.0);
    BOOL isFirst = NO;

    os_unfair_lock_lock(&_lock);
    if (_latestBuffer) {
        CVPixelBufferRelease(_latestBuffer);
    }
    _latestBuffer = img;
    _seq += 1;
    _timestampMs = nowMs;
    isFirst = (_seq == 1);
    os_unfair_lock_unlock(&_lock);

    if (isFirst) {
        dispatch_semaphore_signal(_firstFrameSem);
    }
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    self.active = NO;
}

- (CVPixelBufferRef)copyLatestBuffer:(uint64_t *)outSeq timestamp:(uint64_t *)outTs {
    os_unfair_lock_lock(&_lock);
    CVPixelBufferRef buf = _latestBuffer;
    if (buf) {
        CVPixelBufferRetain(buf);
    }
    if (outSeq) *outSeq = _seq;
    if (outTs) *outTs = _timestampMs;
    os_unfair_lock_unlock(&_lock);
    return buf;
}

@end

static ZeroFrameSCKHolder *g_holder = nil;
static os_unfair_lock g_globalLock = OS_UNFAIR_LOCK_INIT;

static void compute_luma_256x160(const uint8_t *base, size_t width, size_t height, size_t stride,
                                 uint8_t *outLuma) {
    const size_t cols = 256;
    const size_t rows = 160;
    size_t xs[256];
    for (size_t c = 0; c < cols; c++) {
        size_t x = (c * width + width / 2) / cols;
        if (x >= width) x = width - 1;
        xs[c] = x * 4;
    }
    for (size_t r = 0; r < rows; r++) {
        size_t y = (r * height + height / 2) / rows;
        if (y >= height) y = height - 1;
        const uint8_t *row = base + y * stride;
        for (size_t c = 0; c < cols; c++) {
            size_t o = xs[c];
            uint32_t b = row[o];
            uint32_t g = row[o + 1];
            uint32_t red = row[o + 2];
            outLuma[r * cols + c] = (uint8_t)((b * 29 + g * 150 + red * 77) >> 8);
        }
    }
}

static NSData *encode_bgra_to_jpeg(const uint8_t *base, size_t width, size_t height, size_t stride,
                                   uint8_t qualityPct) {
    CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    if (!cs) cs = CGColorSpaceCreateDeviceRGB();
    CGBitmapInfo info = kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst;
    CGContextRef ctx = CGBitmapContextCreate((void *)base, width, height, 8, stride, cs, info);
    CGColorSpaceRelease(cs);
    if (!ctx) return nil;

    CGImageRef cgImg = CGBitmapContextCreateImage(ctx);
    CGContextRelease(ctx);
    if (!cgImg) return nil;

    NSMutableData *data = [NSMutableData dataWithCapacity:65536];
    CFStringRef uti = (__bridge CFStringRef)UTTypeJPEG.identifier;
    CGImageDestinationRef dest = CGImageDestinationCreateWithData((__bridge CFMutableDataRef)data, uti, 1, NULL);
    if (!dest) {
        CGImageRelease(cgImg);
        return nil;
    }
    double q = ((double)qualityPct) / 100.0;
    if (q < 0.1) q = 0.1;
    if (q > 1.0) q = 1.0;
    NSDictionary *opts = @{(__bridge NSString *)kCGImageDestinationLossyCompressionQuality : @(q)};
    CGImageDestinationAddImage(dest, cgImg, (__bridge CFDictionaryRef)opts);
    BOOL ok = CGImageDestinationFinalize(dest);
    CFRelease(dest);
    CGImageRelease(cgImg);
    return ok ? data : nil;
}

static void fit_patch_28(uint32_t w, uint32_t h, uint32_t maxW, uint32_t *outW, uint32_t *outH) {
    if (w == 0) w = 1;
    if (h == 0) h = 1;
    uint32_t tw = w < maxW ? w : maxW;
    if (tw < 280) tw = w < 280 ? w : 280;
    while (1) {
        uint32_t th = (uint32_t)llround(((double)h * (double)tw) / (double)w);
        if (th < 1) th = 1;
        uint32_t patches = ((tw + 27) / 28) * ((th + 27) / 28);
        if ((patches <= 1568 && tw <= 1568 && th <= 1568) || tw <= 280) {
            // Ensure even dimensions for hardware pipelines.
            *outW = (tw & ~1u) ? (tw & ~1u) : 2;
            *outH = (th & ~1u) ? (th & ~1u) : 2;
            return;
        }
        tw = (tw > 308) ? (tw - 28) : 280;
    }
}

int zf_sck_preflight_permission(void) {
    return CGPreflightScreenCaptureAccess() ? 1 : 0;
}

int zf_sck_is_hot_active(void) {
    os_unfair_lock_lock(&g_globalLock);
    int active = (g_holder != nil && g_holder.active) ? 1 : 0;
    os_unfair_lock_unlock(&g_globalLock);
    return active;
}

int zf_sck_focus_pid(uint32_t pid) {
    @autoreleasepool {
        NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        BOOL ok = NO;
        if (app) {
            ok = [app activateWithOptions:(NSApplicationActivateIgnoringOtherApps | NSApplicationActivateAllWindows)];
        }
        if (AXIsProcessTrusted()) {
            AXUIElementRef axApp = AXUIElementCreateApplication((pid_t)pid);
            if (axApp) {
                AXUIElementSetAttributeValue(axApp, kAXFrontmostAttribute, kCFBooleanTrue);
                CFTypeRef mainWin = NULL;
                if (AXUIElementCopyAttributeValue(axApp, kAXMainWindowAttribute, &mainWin) == kAXErrorSuccess && mainWin) {
                    AXUIElementPerformAction((AXUIElementRef)mainWin, kAXRaiseAction);
                    CFRelease(mainWin);
                } else {
                    CFTypeRef wins = NULL;
                    if (AXUIElementCopyAttributeValue(axApp, kAXWindowsAttribute, &wins) == kAXErrorSuccess && wins) {
                        if (CFGetTypeID(wins) == CFArrayGetTypeID() && CFArrayGetCount((CFArrayRef)wins) > 0) {
                            AXUIElementRef w0 = (AXUIElementRef)CFArrayGetValueAtIndex((CFArrayRef)wins, 0);
                            AXUIElementPerformAction(w0, kAXRaiseAction);
                        }
                        CFRelease(wins);
                    }
                }
                CFRelease(axApp);
                ok = YES;
            }
        }
        return ok ? 1 : 0;
    }
}

char *zf_sck_list_windows_json(void) {
    @autoreleasepool {
        CFArrayRef list = CGWindowListCopyWindowInfo(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID);
        NSMutableArray *items = [NSMutableArray array];
        pid_t frontPid = [[NSWorkspace sharedWorkspace] frontmostApplication].processIdentifier;
        double mainScale = [NSScreen mainScreen].backingScaleFactor ?: 2.0;

        if (list) {
            NSArray *arr = (__bridge NSArray *)list;
            for (NSDictionary *dict in arr) {
                NSInteger layer = [dict[(__bridge NSString *)kCGWindowLayer] integerValue];
                if (layer != 0) continue;
                NSDictionary *b = dict[(__bridge NSString *)kCGWindowBounds];
                double w = [b[@"Width"] doubleValue];
                double h = [b[@"Height"] doubleValue];
                if (w < 64.0 || h < 64.0) continue;

                uint64_t wid = [dict[(__bridge NSString *)kCGWindowNumber] unsignedLongLongValue];
                uint32_t pid = [dict[(__bridge NSString *)kCGWindowOwnerPID] unsignedIntValue];
                NSString *owner = dict[(__bridge NSString *)kCGWindowOwnerName] ?: @"";
                NSString *title = dict[(__bridge NSString *)kCGWindowName] ?: @"";

                [items addObject:@{
                    @"window_id" : @(wid),
                    @"pid" : @(pid),
                    @"app_name" : owner,
                    @"title" : title,
                    @"x" : @([b[@"X"] doubleValue]),
                    @"y" : @([b[@"Y"] doubleValue]),
                    @"width" : @(w),
                    @"height" : @(h),
                    @"scale_factor" : @(mainScale),
                    @"is_focused" : (pid == (uint32_t)frontPid) ? @YES : @NO
                }];
            }
            CFRelease(list);
        }

        NSError *err = nil;
        NSData *json = [NSJSONSerialization dataWithJSONObject:items options:0 error:&err];
        if (!json) return strdup("[]");
        char *out = (char *)malloc(json.length + 1);
        memcpy(out, json.bytes, json.length);
        out[json.length] = '\0';
        return out;
    }
}

void zf_sck_free_string(char *ptr) {
    if (ptr) free(ptr);
}

void zf_sck_free_frame(ZeroFrameOut *out) {
    if (out && out->jpeg_data) {
        free(out->jpeg_data);
        out->jpeg_data = NULL;
        out->jpeg_len = 0;
    }
}

static int start_or_reuse_stream(uint32_t targetKind, uint64_t targetId, uint32_t maxWidth,
                                 char *errBuf, size_t errCap) {
    os_unfair_lock_lock(&g_globalLock);
    ZeroFrameSCKHolder *cur = g_holder;
    BOOL reuse = (cur != nil && cur.active && cur.targetKind == targetKind &&
                  cur.targetId == targetId && cur.maxWidth == maxWidth);
    os_unfair_lock_unlock(&g_globalLock);
    if (reuse) {
        return 0;
    }

    if (cur != nil && cur.stream != nil) {
        dispatch_semaphore_t stopSem = dispatch_semaphore_create(0);
        [cur.stream stopCaptureWithCompletionHandler:^(NSError * _Nullable error) {
            (void)error;
            dispatch_semaphore_signal(stopSem);
        }];
        dispatch_semaphore_wait(stopSem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1 * NSEC_PER_SEC)));
    }

    __block SCShareableContent *content = nil;
    __block NSError *contentErr = nil;
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    [SCShareableContent getShareableContentExcludingDesktopWindows:NO
                                               onScreenWindowsOnly:YES
                                                 completionHandler:^(SCShareableContent *sc, NSError *err) {
        content = sc;
        contentErr = err;
        dispatch_semaphore_signal(sem);
    }];
    if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(5 * NSEC_PER_SEC))) != 0) {
        snprintf(errBuf, errCap, "SCShareableContent timed out");
        return -1;
    }
    if (!content) {
        snprintf(errBuf, errCap, "SCShareableContent failed: %s",
                 contentErr ? contentErr.localizedDescription.UTF8String : "unknown");
        return -2;
    }

    SCContentFilter *filter = nil;
    CGRect targetRect = CGRectZero;
    double scaleFactor = [NSScreen mainScreen].backingScaleFactor ?: 2.0;

    if (targetKind == 1) {
        SCWindow *matched = nil;
        for (SCWindow *w in content.windows) {
            if ((uint64_t)w.windowID == targetId) {
                matched = w;
                break;
            }
        }
        if (!matched) {
            snprintf(errBuf, errCap, "window_id=%llu not found in SCShareableContent", targetId);
            return -3;
        }
        filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:matched];
        targetRect = matched.frame;
    } else {
        SCDisplay *matched = nil;
        for (SCDisplay *d in content.displays) {
            if (targetId == 0 || (uint64_t)d.displayID == targetId) {
                matched = d;
                break;
            }
        }
        if (!matched && content.displays.count > 0) {
            matched = content.displays.firstObject;
        }
        if (!matched) {
            snprintf(errBuf, errCap, "no display found in SCShareableContent");
            return -3;
        }
        filter = [[SCContentFilter alloc] initWithDisplay:matched excludingWindows:@[]];
        targetRect = matched.frame;
    }

    // Resolve backing scale factor from the actual display containing targetRect (supports mixed-DPI setups).
    CGPoint centerPt = CGPointMake(CGRectGetMidX(targetRect), CGRectGetMidY(targetRect));
    CGDirectDisplayID hitDisplays[4];
    uint32_t hitCount = 0;
    if (CGGetDisplaysWithPoint(centerPt, 4, hitDisplays, &hitCount) == kCGErrorSuccess && hitCount > 0) {
        CGRect dBounds = CGDisplayBounds(hitDisplays[0]);
        size_t pxW = CGDisplayPixelsWide(hitDisplays[0]);
        if (dBounds.size.width > 0.0 && pxW > 0) {
            double computed = (double)pxW / dBounds.size.width;
            if (computed >= 1.0) {
                scaleFactor = computed;
            }
        }
    }

    uint32_t srcW = (uint32_t)llround(targetRect.size.width * scaleFactor);
    uint32_t srcH = (uint32_t)llround(targetRect.size.height * scaleFactor);
    uint32_t outW = 0, outH = 0;
    fit_patch_28(srcW, srcH, maxWidth, &outW, &outH);

    SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
    cfg.width = outW;
    cfg.height = outH;
    cfg.pixelFormat = kCVPixelFormatType_32BGRA;
    cfg.colorSpaceName = kCGColorSpaceSRGB;
    cfg.scalesToFit = YES;
    cfg.showsCursor = YES;
    cfg.capturesAudio = NO;
    cfg.queueDepth = 8;
    // Keep the persistent stream fresh at up to 120 Hz sampling intervals.
    cfg.minimumFrameInterval = CMTimeMake(1, 120);

    ZeroFrameSCKHolder *holder = [[ZeroFrameSCKHolder alloc] init];
    holder.targetKind = targetKind;
    holder.targetId = targetId;
    holder.maxWidth = maxWidth;
    holder.sourceWidth = srcW;
    holder.sourceHeight = srcH;
    holder.targetRect = targetRect;
    holder.scaleFactor = scaleFactor;

    SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:holder];
    NSError *addErr = nil;
    if (![stream addStreamOutput:holder type:SCStreamOutputTypeScreen sampleHandlerQueue:holder.queue error:&addErr]) {
        snprintf(errBuf, errCap, "addStreamOutput failed: %s",
                 addErr ? addErr.localizedDescription.UTF8String : "unknown");
        return -4;
    }

    __block NSError *startErr = nil;
    dispatch_semaphore_t startSem = dispatch_semaphore_create(0);
    [stream startCaptureWithCompletionHandler:^(NSError * _Nullable err) {
        startErr = err;
        dispatch_semaphore_signal(startSem);
    }];
    if (dispatch_semaphore_wait(startSem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(5 * NSEC_PER_SEC))) != 0) {
        snprintf(errBuf, errCap, "startCapture timed out");
        return -5;
    }
    if (startErr) {
        snprintf(errBuf, errCap, "startCapture failed: %s", startErr.localizedDescription.UTF8String);
        return -6;
    }

    holder.stream = stream;
    holder.active = YES;

    os_unfair_lock_lock(&g_globalLock);
    g_holder = holder;
    os_unfair_lock_unlock(&g_globalLock);

    // Wait up to 2s for first warm frame.
    dispatch_semaphore_wait(holder.firstFrameSem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC)));
    return 0;
}

int zf_sck_grab_frame(uint32_t targetKind, uint64_t targetId, uint32_t maxWidth,
                         uint8_t jpegQuality, ZeroFrameOut *out, char *errBuf, size_t errCap) {
    @autoreleasepool {
        memset(out, 0, sizeof(*out));
        int rc = start_or_reuse_stream(targetKind, targetId, maxWidth, errBuf, errCap);
        if (rc != 0) return rc;

        os_unfair_lock_lock(&g_globalLock);
        ZeroFrameSCKHolder *holder = g_holder;
        os_unfair_lock_unlock(&g_globalLock);
        if (!holder) {
            snprintf(errBuf, errCap, "stream holder missing");
            return -7;
        }

        uint64_t seq = 0, ts = 0;
        CVPixelBufferRef buf = [holder copyLatestBuffer:&seq timestamp:&ts];
        if (!buf) {
            snprintf(errBuf, errCap, "no frame received from SCStream yet");
            return -8;
        }

        CVPixelBufferLockBaseAddress(buf, kCVPixelBufferLock_ReadOnly);
        const uint8_t *base = (const uint8_t *)CVPixelBufferGetBaseAddress(buf);
        size_t w = CVPixelBufferGetWidth(buf);
        size_t h = CVPixelBufferGetHeight(buf);
        size_t stride = CVPixelBufferGetBytesPerRow(buf);

        if (!base || w == 0 || h == 0) {
            CVPixelBufferUnlockBaseAddress(buf, kCVPixelBufferLock_ReadOnly);
            CVPixelBufferRelease(buf);
            snprintf(errBuf, errCap, "empty CVPixelBuffer");
            return -9;
        }

        compute_luma_256x160(base, w, h, stride, out->luma);
        NSData *jpeg = encode_bgra_to_jpeg(base, w, h, stride, jpegQuality);

        CVPixelBufferUnlockBaseAddress(buf, kCVPixelBufferLock_ReadOnly);
        CVPixelBufferRelease(buf);

        if (!jpeg || jpeg.length == 0) {
            snprintf(errBuf, errCap, "JPEG encode failed");
            return -10;
        }

        out->jpeg_data = (uint8_t *)malloc(jpeg.length);
        if (!out->jpeg_data) {
            snprintf(errBuf, errCap, "oom");
            return -11;
        }
        memcpy(out->jpeg_data, jpeg.bytes, jpeg.length);
        out->jpeg_len = jpeg.length;
        out->seq = seq;
        out->timestamp_ms = ts;
        out->width = (uint32_t)w;
        out->height = (uint32_t)h;
        out->source_width = holder.sourceWidth;
        out->source_height = holder.sourceHeight;
        out->target_x = holder.targetRect.origin.x;
        out->target_y = holder.targetRect.origin.y;
        out->target_w = holder.targetRect.size.width;
        out->target_h = holder.targetRect.size.height;
        out->scale_factor = holder.scaleFactor;
        return 0;
    }
}

// --- On-demand macOS Accessibility (AXUIElement) inspection ---
// Strictly opt-in (never invoked on the hot capture/input path so GPU games incur 0 ms overhead).

static NSString *zf_ax_copy_string(AXUIElementRef el, CFStringRef attr) {
    CFTypeRef val = NULL;
    if (AXUIElementCopyAttributeValue(el, attr, &val) != kAXErrorSuccess || !val) {
        return nil;
    }
    NSString *result = nil;
    if (CFGetTypeID(val) == CFStringGetTypeID()) {
        result = [(__bridge NSString *)val copy];
    } else if (CFGetTypeID(val) == CFNumberGetTypeID()) {
        result = [(__bridge NSNumber *)val stringValue];
    }
    CFRelease(val);
    return result;
}

static BOOL zf_ax_copy_bool(AXUIElementRef el, CFStringRef attr, BOOL fallback) {
    CFTypeRef val = NULL;
    if (AXUIElementCopyAttributeValue(el, attr, &val) != kAXErrorSuccess || !val) {
        return fallback;
    }
    BOOL out = fallback;
    if (CFGetTypeID(val) == CFBooleanGetTypeID()) {
        out = CFBooleanGetValue((CFBooleanRef)val) ? YES : NO;
    }
    CFRelease(val);
    return out;
}

static BOOL zf_ax_copy_rect(AXUIElementRef el, CGRect *outRect) {
    CFTypeRef posRef = NULL;
    CFTypeRef sizeRef = NULL;
    if (AXUIElementCopyAttributeValue(el, kAXPositionAttribute, &posRef) != kAXErrorSuccess || !posRef) {
        return NO;
    }
    if (AXUIElementCopyAttributeValue(el, kAXSizeAttribute, &sizeRef) != kAXErrorSuccess || !sizeRef) {
        CFRelease(posRef);
        return NO;
    }
    CGPoint pt = CGPointZero;
    CGSize sz = CGSizeZero;
    BOOL ok = NO;
    if (CFGetTypeID(posRef) == AXValueGetTypeID() && CFGetTypeID(sizeRef) == AXValueGetTypeID()) {
        ok = AXValueGetValue((AXValueRef)posRef, kAXValueCGPointType, &pt) &&
             AXValueGetValue((AXValueRef)sizeRef, kAXValueCGSizeType, &sz);
    }
    CFRelease(posRef);
    CFRelease(sizeRef);
    if (!ok) return NO;
    *outRect = CGRectMake(pt.x, pt.y, sz.width, sz.height);
    return YES;
}

typedef struct {
    AXUIElementRef el;
    uint32_t depth;
} ZeroFrameAxNode;

char *zf_ax_inspect_json(uint32_t pid, int hasPoint, double px, double py, uint32_t maxElements) {
    @autoreleasepool {
        if (!AXIsProcessTrusted()) {
            return strdup("[]");
        }
        if (maxElements == 0 || maxElements > 256) {
            maxElements = 120;
        }

        AXUIElementRef root = NULL;
        if (hasPoint) {
            AXUIElementRef sysWide = AXUIElementCreateSystemWide();
            if (sysWide) {
                AXUIElementRef hit = NULL;
                if (AXUIElementCopyElementAtPosition(sysWide, (float)px, (float)py, &hit) == kAXErrorSuccess && hit) {
                    root = hit;
                }
                CFRelease(sysWide);
            }
        } else {
            pid_t targetPid = (pid_t)pid;
            if (targetPid <= 0) {
                NSRunningApplication *front = [[NSWorkspace sharedWorkspace] frontmostApplication];
                if (front) {
                    targetPid = front.processIdentifier;
                }
            }
            if (targetPid > 0) {
                AXUIElementRef app = AXUIElementCreateApplication(targetPid);
                if (app) {
                    CFTypeRef focusedWin = NULL;
                    if (AXUIElementCopyAttributeValue(app, kAXFocusedWindowAttribute, &focusedWin) == kAXErrorSuccess &&
                        focusedWin && CFGetTypeID(focusedWin) == AXUIElementGetTypeID()) {
                        root = (AXUIElementRef)focusedWin;
                    } else {
                        if (focusedWin) CFRelease(focusedWin);
                        CFTypeRef wins = NULL;
                        if (AXUIElementCopyAttributeValue(app, kAXWindowsAttribute, &wins) == kAXErrorSuccess &&
                            wins && CFGetTypeID(wins) == CFArrayGetTypeID()) {
                            CFArrayRef arr = (CFArrayRef)wins;
                            if (CFArrayGetCount(arr) > 0) {
                                root = (AXUIElementRef)CFRetain(CFArrayGetValueAtIndex(arr, 0));
                            }
                        }
                        if (wins) CFRelease(wins);
                    }
                    CFRelease(app);
                }
            }
        }

        if (!root) {
            return strdup("[]");
        }

        const size_t queueCap = 512;
        const uint32_t maxDepth = hasPoint ? 3 : 6;
        ZeroFrameAxNode *queue = (ZeroFrameAxNode *)calloc(queueCap, sizeof(ZeroFrameAxNode));
        if (!queue) {
            CFRelease(root);
            return strdup("[]");
        }

        size_t head = 0, tail = 0;
        queue[tail++] = (ZeroFrameAxNode){ root, 0 };

        NSMutableArray *outArr = [NSMutableArray arrayWithCapacity:64];
        while (head < tail && (uint32_t)outArr.count < maxElements) {
            ZeroFrameAxNode cur = queue[head++];
            AXUIElementRef el = cur.el;

            NSString *role = zf_ax_copy_string(el, kAXRoleAttribute) ?: @"AXUnknown";
            NSString *title = zf_ax_copy_string(el, kAXTitleAttribute);
            if (title.length == 0) {
                title = zf_ax_copy_string(el, kAXDescriptionAttribute);
            }
            if (title.length == 0) {
                title = zf_ax_copy_string(el, kAXIdentifierAttribute);
            }
            NSString *value = zf_ax_copy_string(el, kAXValueAttribute);
            if (value.length > 200) {
                value = [value substringToIndex:200];
            }
            BOOL enabled = zf_ax_copy_bool(el, kAXEnabledAttribute, YES);
            BOOL focused = zf_ax_copy_bool(el, kAXFocusedAttribute, NO);

            CGRect rect = CGRectZero;
            BOOL hasRect = zf_ax_copy_rect(el, &rect);

            // Keep visible elements with non-trivial bounds or meaningful semantic labels.
            if (hasRect && rect.size.width >= 2.0 && rect.size.height >= 2.0) {
                NSMutableDictionary *d = [NSMutableDictionary dictionaryWithDictionary:@{
                    @"id": @(outArr.count + 1),
                    @"role": role,
                    @"label": title ?: @"",
                    @"x": @(rect.origin.x),
                    @"y": @(rect.origin.y),
                    @"width": @(rect.size.width),
                    @"height": @(rect.size.height),
                    @"enabled": @(enabled),
                    @"focused": @(focused),
                }];
                if (value.length > 0) {
                    d[@"value"] = value;
                }
                [outArr addObject:d];
            }

            if (cur.depth < maxDepth && tail < queueCap) {
                CFTypeRef childrenRef = NULL;
                if (AXUIElementCopyAttributeValue(el, kAXChildrenAttribute, &childrenRef) == kAXErrorSuccess &&
                    childrenRef && CFGetTypeID(childrenRef) == CFArrayGetTypeID()) {
                    CFArrayRef children = (CFArrayRef)childrenRef;
                    CFIndex n = CFArrayGetCount(children);
                    for (CFIndex i = 0; i < n && tail < queueCap; i++) {
                        CFTypeRef child = CFArrayGetValueAtIndex(children, i);
                        if (child && CFGetTypeID(child) == AXUIElementGetTypeID()) {
                            queue[tail++] = (ZeroFrameAxNode){
                                (AXUIElementRef)CFRetain(child),
                                cur.depth + 1
                            };
                        }
                    }
                }
                if (childrenRef) {
                    CFRelease(childrenRef);
                }
            }

            CFRelease(el);
        }

        // Release any remaining elements still in queue.
        while (head < tail) {
            CFRelease(queue[head++].el);
        }
        free(queue);

        NSData *data = [NSJSONSerialization dataWithJSONObject:outArr options:0 error:nil];
        if (!data) return strdup("[]");
        NSString *json = [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding];
        return strdup(json ? json.UTF8String : "[]");
    }
}

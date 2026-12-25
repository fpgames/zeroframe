// Native macOS AI Virtual Cursor Overlay (`NSWindowSharingNone`, click-through, non-activating)
// and public TCC permission helpers (`CGRequestScreenCaptureAccess`, `AXIsProcessTrustedWithOptions`).
//
// Exact macOS counterpart to `windows/overlay.rs`:
// - Excluded from ScreenCaptureKit / CGWindowList captures via `NSWindowSharingNone`
// - Click-through (`ignoresMouseEvents = YES`) and non-activating (`orderFrontRegardless`)
// - Empty window title so `zeroframe windows` never lists it
// - Smooth electric-cyan pointer + expanding click ripple + automatic idle fade-out (0% CPU idle)

#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#include <math.h>
#include <stdint.h>

static const CGFloat kSpriteSize = 96.0;
static const CGFloat kHotspot = 48.0;
static const CFTimeInterval kGlideSec = 0.16;
static const CFTimeInterval kRippleSec = 0.38;
static const CFTimeInterval kIdleHoldSec = 2.0;
static const CFTimeInterval kIdleFadeSec = 0.55;

@interface ZFCursorView : NSView
@property (nonatomic, assign) double rippleProgress; // < 0 means inactive
@property (nonatomic, assign) double fadeAlpha;
@end

@implementation ZFCursorView

- (BOOL)isOpaque {
    return NO;
}

- (void)drawRect:(NSRect)dirtyRect {
    (void)dirtyRect;
    CGContextRef ctx = [[NSGraphicsContext currentContext] CGContext];
    if (!ctx) return;

    CGContextClearRect(ctx, self.bounds);
    double alpha = fmax(0.0, fmin(1.0, self.fadeAlpha));
    if (alpha <= 0.005) return;

    // AppKit uses bottom-left origin; flip so hotspot (48, 48) matches top-left cursor tip.
    CGContextSaveGState(ctx);
    CGContextTranslateCTM(ctx, 0.0, self.bounds.size.height);
    CGContextScaleCTM(ctx, 1.0, -1.0);

    // 1. Expanding luminous click ripple centered on hotspot.
    if (self.rippleProgress >= 0.0 && self.rippleProgress < 1.0) {
        double p = self.rippleProgress;
        double ease = 1.0 - pow(1.0 - p, 3.0);
        CGFloat radius = 7.0 + ease * 31.0;
        CGFloat ringAlpha = (1.0 - p) * 0.85 * alpha;

        CGContextSetRGBStrokeColor(ctx, 0.14, 0.86, 1.0, ringAlpha);
        CGContextSetLineWidth(ctx, 2.6);
        CGContextStrokeEllipseInRect(
            ctx,
            CGRectMake(kHotspot - radius, kHotspot - radius, radius * 2.0, radius * 2.0)
        );

        CGFloat fillAlpha = (1.0 - p) * 0.20 * alpha;
        CGContextSetRGBFillColor(ctx, 0.14, 0.86, 1.0, fillAlpha);
        CGContextFillEllipseInRect(
            ctx,
            CGRectMake(kHotspot - radius, kHotspot - radius, radius * 2.0, radius * 2.0)
        );
    }

    // 2. Electric-cyan AI pointer with crisp white border and soft drop glow.
    CGMutablePathRef arrow = CGPathCreateMutable();
    CGPathMoveToPoint(arrow, NULL, kHotspot, kHotspot);
    CGPathAddLineToPoint(arrow, NULL, kHotspot, kHotspot + 23.0);
    CGPathAddLineToPoint(arrow, NULL, kHotspot + 5.8, kHotspot + 17.5);
    CGPathAddLineToPoint(arrow, NULL, kHotspot + 10.6, kHotspot + 26.2);
    CGPathAddLineToPoint(arrow, NULL, kHotspot + 14.0, kHotspot + 24.4);
    CGPathAddLineToPoint(arrow, NULL, kHotspot + 9.2, kHotspot + 15.8);
    CGPathAddLineToPoint(arrow, NULL, kHotspot + 16.8, kHotspot + 15.8);
    CGPathCloseSubpath(arrow);

    CGContextSaveGState(ctx);
    CGContextSetShadowWithColor(
        ctx,
        CGSizeMake(0.0, 1.5),
        4.0,
        [[NSColor colorWithRed:0.0 green:0.12 blue:0.22 alpha:0.55 * alpha] CGColor]
    );
    CGContextAddPath(ctx, arrow);
    CGContextSetRGBFillColor(ctx, 0.06, 0.84, 0.98, 0.96 * alpha);
    CGContextFillPath(ctx);
    CGContextRestoreGState(ctx);

    CGContextAddPath(ctx, arrow);
    CGContextSetRGBStrokeColor(ctx, 1.0, 1.0, 1.0, 0.96 * alpha);
    CGContextSetLineWidth(ctx, 1.6);
    CGContextSetLineJoin(ctx, kCGLineJoinRound);
    CGContextStrokePath(ctx);

    CGPathRelease(arrow);
    CGContextRestoreGState(ctx);
}

@end

@interface ZFCursorController : NSObject
@property (nonatomic, strong) NSWindow *window;
@property (nonatomic, strong) ZFCursorView *view;
@property (nonatomic, strong) NSTimer *timer;
@property (nonatomic, assign) BOOL hasPos;
@property (nonatomic, assign) CGPoint fromPt;
@property (nonatomic, assign) CGPoint toPt;
@property (nonatomic, assign) CGPoint curPt;
@property (nonatomic, assign) CFTimeInterval moveStart;
@property (nonatomic, assign) CFTimeInterval rippleStart; // 0 = inactive
@property (nonatomic, assign) CFTimeInterval lastActivity;
@end

@implementation ZFCursorController

+ (instancetype)shared {
    static ZFCursorController *inst = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        inst = [[ZFCursorController alloc] init];
    });
    return inst;
}

- (BOOL)ensureWindow {
    if (self.window) return YES;
    // Initialize AppKit in accessory mode (no Dock icon, no menu bar) only when the overlay is
    // actually needed, and safely no-op in headless/SSH sessions with no attached screens.
    NSApplication *app = [NSApplication sharedApplication];
    [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
    if ([NSScreen screens].count == 0) return NO;

    NSRect frame = NSMakeRect(0, 0, kSpriteSize, kSpriteSize);
    NSWindow *win = [[NSWindow alloc] initWithContentRect:frame
                                                styleMask:NSWindowStyleMaskBorderless
                                                  backing:NSBackingStoreBuffered
                                                    defer:NO];
    if (!win) return NO;

    win.opaque = NO;
    win.backgroundColor = [NSColor clearColor];
    win.hasShadow = NO;
    win.ignoresMouseEvents = YES;
    win.releasedWhenClosed = NO;
    win.title = @"";
    win.level = NSScreenSaverWindowLevel;
    win.sharingType = NSWindowSharingNone;
    win.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces
                           | NSWindowCollectionBehaviorStationary
                           | NSWindowCollectionBehaviorIgnoresCycle
                           | NSWindowCollectionBehaviorFullScreenAuxiliary;

    ZFCursorView *view = [[ZFCursorView alloc] initWithFrame:NSMakeRect(0, 0, kSpriteSize, kSpriteSize)];
    view.rippleProgress = -1.0;
    view.fadeAlpha = 1.0;
    win.contentView = view;

    self.window = win;
    self.view = view;
    return YES;
}

- (void)positionAtCGPoint:(CGPoint)cgPt {
    CGRect mainBounds = CGDisplayBounds(CGMainDisplayID());
    CGFloat appKitY = mainBounds.size.height - cgPt.y;
    NSPoint origin = NSMakePoint(round(cgPt.x - kHotspot), round(appKitY - kHotspot));
    [self.window setFrameOrigin:origin];
}

- (void)handleMove:(CGPoint)pt click:(BOOL)isClick {
    if (![self ensureWindow]) return;

    CFTimeInterval now = CFAbsoluteTimeGetCurrent();
    if (!self.hasPos) {
        self.fromPt = pt;
        self.curPt = pt;
        self.hasPos = YES;
    } else {
        self.fromPt = self.curPt;
    }
    self.toPt = pt;
    self.moveStart = now;
    self.lastActivity = now;
    if (isClick) {
        self.rippleStart = now;
    }

    [self positionAtCGPoint:self.curPt];
    self.view.fadeAlpha = 1.0;
    [self.window orderFrontRegardless];
    [self.view setNeedsDisplay:YES];

    if (!self.timer) {
        self.timer = [NSTimer scheduledTimerWithTimeInterval:(1.0 / 60.0)
                                                      target:self
                                                    selector:@selector(onTick:)
                                                    userInfo:nil
                                                     repeats:YES];
        [[NSRunLoop mainRunLoop] addTimer:self.timer forMode:NSRunLoopCommonModes];
    }
}

- (void)onTick:(NSTimer *)t {
    (void)t;
    if (!self.window) return;

    CFTimeInterval now = CFAbsoluteTimeGetCurrent();
    double moveT = fmax(0.0, fmin(1.0, (now - self.moveStart) / kGlideSec));
    double ease = 1.0 - pow(1.0 - moveT, 3.0);
    self.curPt = CGPointMake(
        self.fromPt.x + (self.toPt.x - self.fromPt.x) * ease,
        self.fromPt.y + (self.toPt.y - self.fromPt.y) * ease
    );

    if (self.rippleStart > 0.0) {
        double rp = (now - self.rippleStart) / kRippleSec;
        if (rp >= 1.0) {
            self.rippleStart = 0.0;
            self.view.rippleProgress = -1.0;
        } else {
            self.view.rippleProgress = fmax(0.0, rp);
        }
    } else {
        self.view.rippleProgress = -1.0;
    }

    CFTimeInterval idle = now - self.lastActivity;
    double alpha = 1.0;
    if (idle > kIdleHoldSec) {
        alpha = 1.0 - (idle - kIdleHoldSec) / kIdleFadeSec;
    }

    if (alpha <= 0.0) {
        [self.window orderOut:nil];
        [self.timer invalidate];
        self.timer = nil;
        self.hasPos = NO;
        return;
    }

    [self positionAtCGPoint:self.curPt];
    self.view.fadeAlpha = alpha;
    [self.view setNeedsDisplay:YES];
}

- (void)shutdown {
    [self.timer invalidate];
    self.timer = nil;
    [self.window orderOut:nil];
    self.window = nil;
    self.view = nil;
    self.hasPos = NO;
}

@end

void zf_overlay_move(double x, double y) {
    dispatch_async(dispatch_get_main_queue(), ^{
        @autoreleasepool {
            [[ZFCursorController shared] handleMove:CGPointMake(x, y) click:NO];
        }
    });
}

void zf_overlay_click(double x, double y) {
    dispatch_async(dispatch_get_main_queue(), ^{
        @autoreleasepool {
            [[ZFCursorController shared] handleMove:CGPointMake(x, y) click:YES];
        }
    });
}

void zf_overlay_shutdown(void) {
    if ([NSThread isMainThread]) {
        @autoreleasepool {
            [[ZFCursorController shared] shutdown];
        }
    } else {
        dispatch_async(dispatch_get_main_queue(), ^{
            @autoreleasepool {
                [[ZFCursorController shared] shutdown];
            }
        });
    }
}

static volatile int32_t g_main_loop_stopped = 0;

/// Pump the macOS main CFRunLoop at 0% idle CPU while Rust's Tokio worker thread runs so AppKit
/// overlay animations and main-queue dispatches execute natively in CLI/MCP processes.
void zf_run_main_runloop(void) {
    while (!__atomic_load_n(&g_main_loop_stopped, __ATOMIC_ACQUIRE)) {
        @autoreleasepool {
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.25, true);
        }
    }
}

void zf_stop_main_runloop(void) {
    __atomic_store_n(&g_main_loop_stopped, 1, __ATOMIC_RELEASE);
    CFRunLoopStop(CFRunLoopGetMain());
}

/// Request macOS Screen Recording and Accessibility consent using Apple's documented public APIs.
/// Writes 1/0 into `out_screen` and `out_ax`.
void zf_request_permissions(int32_t *out_screen, int32_t *out_ax) {
    @autoreleasepool {
        int32_t sc = CGPreflightScreenCaptureAccess() ? 1 : 0;
        if (!sc) {
            sc = CGRequestScreenCaptureAccess() ? 1 : 0;
        }
        NSDictionary *opts = @{ (__bridge id)kAXTrustedCheckOptionPrompt : @YES };
        int32_t ax = AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)opts) ? 1 : 0;
        if (out_screen) *out_screen = sc;
        if (out_ax) *out_ax = ax;
    }
}

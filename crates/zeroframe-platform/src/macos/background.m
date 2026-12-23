// Background input for macOS: deliver mouse, keyboard and scroll events straight to one window with
// the documented CGEventPostToPid / NSEvent / Accessibility APIs. Nothing here goes through the HID
// event tap, so the real cursor, the keyboard focus and the frontmost app never change.

#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#include <math.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static const int64_t kZeroFrameTag = 0x5A45524F4652; // "ZEROFR"

static void tag_and_post(uint32_t pid, CGEventRef ev) {
    CGEventSetIntegerValueField(ev, kCGEventSourceUserData, kZeroFrameTag);
    CGEventPostToPid((pid_t)pid, ev);
}

// --- App-local activation ------------------------------------------------------------------------
// AppKit drops the first click on a window of an inactive app, and many games pause while inactive.
// Telling only the target process that it became active avoids both. The window server is not
// involved, so whatever the user is working in stays frontmost.

// 1 = the app believes it is active, 0 = it does not, -1 = no answer (busy or not an AppKit app).
int zf_bg_believes_active(uint32_t pid) {
    @autoreleasepool {
        AXUIElementRef app = AXUIElementCreateApplication((pid_t)pid);
        if (!app) return -1;
        AXUIElementSetMessagingTimeout(app, 0.25f);
        CFTypeRef val = NULL;
        int out = -1;
        if (AXUIElementCopyAttributeValue(app, kAXFrontmostAttribute, &val) == kAXErrorSuccess && val) {
            if (CFGetTypeID(val) == CFBooleanGetTypeID()) out = CFBooleanGetValue(val) ? 1 : 0;
            CFRelease(val);
        }
        CFRelease(app);
        return out;
    }
}

int zf_bg_set_active(uint32_t pid, uint32_t windowId, int active) {
    @autoreleasepool {
        NSEvent *ev = [NSEvent otherEventWithType:NSEventTypeAppKitDefined
                                         location:NSZeroPoint
                                    modifierFlags:0
                                        timestamp:NSProcessInfo.processInfo.systemUptime
                                     windowNumber:windowId
                                          context:nil
                                          subtype:active ? NSEventSubtypeApplicationActivated
                                                         : NSEventSubtypeApplicationDeactivated
                                            data1:0
                                            data2:0];
        if (!ev.CGEvent) return 0;
        tag_and_post(pid, ev.CGEvent);
        return 1;
    }
}

// --- Mouse ---------------------------------------------------------------------------------------

// `x`, `y` are points from the window's top-left corner.
//
// The target window belongs to another process, so NSEvent has no window to convert against and
// treats the location as bottom-left screen coordinates. The receiver flips it back using its own
// window height, which cancels out when we flip with the primary display height here.
static CGEventRef window_mouse_event(uint32_t windowId, uint32_t type, double x, double y,
                                     int32_t clickCount, uint64_t flags) {
    double primaryHeight = CGDisplayBounds(CGMainDisplayID()).size.height;
    BOOL pressed = type == NSEventTypeLeftMouseDown || type == NSEventTypeRightMouseDown ||
                   type == NSEventTypeOtherMouseDown || type == NSEventTypeLeftMouseDragged;
    NSEvent *ev = [NSEvent mouseEventWithType:(NSEventType)type
                                     location:NSMakePoint(x, primaryHeight - y)
                                modifierFlags:(NSEventModifierFlags)flags
                                    timestamp:NSProcessInfo.processInfo.systemUptime
                                 windowNumber:windowId
                                      context:nil
                                  eventNumber:0
                                   clickCount:clickCount
                                     pressure:pressed ? 1.0f : 0.0f];
    CGEventRef cg = ev.CGEvent;
    return cg ? (CGEventRef)CFRetain(cg) : NULL;
}

int zf_bg_mouse(uint32_t pid, uint32_t windowId, uint32_t type, double x, double y,
                int32_t clickCount, int32_t dx, int32_t dy, uint64_t flags) {
    @autoreleasepool {
        CGEventRef ev = window_mouse_event(windowId, type, x, y, clickCount, flags);
        if (!ev) return 0;
        if (type == NSEventTypeOtherMouseDown || type == NSEventTypeOtherMouseUp) {
            CGEventSetIntegerValueField(ev, kCGMouseEventButtonNumber, kCGMouseButtonCenter);
        }
        if (dx != 0 || dy != 0) {
            CGEventSetIntegerValueField(ev, kCGMouseEventDeltaX, dx);
            CGEventSetIntegerValueField(ev, kCGMouseEventDeltaY, dy);
        }
        tag_and_post(pid, ev);
        CFRelease(ev);
        return 1;
    }
}

int zf_bg_scroll(uint32_t pid, uint32_t windowId, double x, double y, int32_t dx, int32_t dy,
                 uint64_t flags) {
    @autoreleasepool {
        // CGEventCreateScrollWheelEvent2 cannot address a window, so start from an addressed mouse
        // event and turn it into a line-based wheel event.
        CGEventRef ev = window_mouse_event(windowId, NSEventTypeMouseMoved, x, y, 0, flags);
        if (!ev) return 0;
        CGEventSetType(ev, kCGEventScrollWheel);
        CGEventSetIntegerValueField(ev, kCGScrollWheelEventIsContinuous, 0);
        CGEventSetIntegerValueField(ev, kCGScrollWheelEventDeltaAxis1, dy);
        CGEventSetIntegerValueField(ev, kCGScrollWheelEventDeltaAxis2, dx);
        CGEventSetDoubleValueField(ev, kCGScrollWheelEventFixedPtDeltaAxis1, dy);
        CGEventSetDoubleValueField(ev, kCGScrollWheelEventFixedPtDeltaAxis2, dx);
        CGEventSetIntegerValueField(ev, kCGScrollWheelEventPointDeltaAxis1, dy * 10);
        CGEventSetIntegerValueField(ev, kCGScrollWheelEventPointDeltaAxis2, dx * 10);
        tag_and_post(pid, ev);
        CFRelease(ev);
        return 1;
    }
}

// --- Keyboard ------------------------------------------------------------------------------------

int zf_bg_key(uint32_t pid, uint16_t keycode, int down, uint64_t modifierFlags) {
    // A private source keeps modifiers the user is physically holding out of the game, and ours out
    // of whatever the user is typing.
    CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStatePrivate);
    CGEventRef ev = CGEventCreateKeyboardEvent(src, keycode, down ? true : false);
    if (src) CFRelease(src);
    if (!ev) return 0;
    // Keep the bits the system derives from the key itself (arrow / keypad / function keys).
    uint64_t derived = CGEventGetFlags(ev) & (kCGEventFlagMaskNumericPad | kCGEventFlagMaskSecondaryFn);
    CGEventSetFlags(ev, derived | modifierFlags);
    tag_and_post(pid, ev);
    CFRelease(ev);
    return 1;
}

int zf_bg_text(uint32_t pid, const uint16_t *utf16, size_t len) {
    for (int down = 1; down >= 0; down--) {
        CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStatePrivate);
        CGEventRef ev = CGEventCreateKeyboardEvent(src, 0, down ? true : false);
        if (src) CFRelease(src);
        if (!ev) return 0;
        CGEventSetFlags(ev, 0);
        CGEventKeyboardSetUnicodeString(ev, len, utf16);
        tag_and_post(pid, ev);
        CFRelease(ev);
    }
    return 1;
}

// --- Window lookup, focus and minimized windows --------------------------------------------------

// kCGWindowListOptionIncludingWindow returns nothing for minimized windows; this call does.
static NSDictionary *window_info(uint32_t windowId) {
    const void *ids[1] = {(const void *)(uintptr_t)windowId};
    CFArrayRef query = CFArrayCreate(NULL, ids, 1, NULL);
    NSArray *arr = CFBridgingRelease(CGWindowListCreateDescriptionFromArray(query));
    CFRelease(query);
    return arr.firstObject;
}

static CGRect info_bounds(NSDictionary *info) {
    CGRect r = CGRectNull;
    NSDictionary *b = info[(__bridge NSString *)kCGWindowBounds];
    if (b) CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)b, &r);
    return r;
}

static BOOL ax_rect(AXUIElementRef win, CGRect *out) {
    CFTypeRef pos = NULL, size = NULL;
    CGPoint p = CGPointZero;
    CGSize s = CGSizeZero;
    BOOL ok = AXUIElementCopyAttributeValue(win, kAXPositionAttribute, &pos) == kAXErrorSuccess &&
              AXUIElementCopyAttributeValue(win, kAXSizeAttribute, &size) == kAXErrorSuccess &&
              AXValueGetValue(pos, kAXValueCGPointType, &p) &&
              AXValueGetValue(size, kAXValueCGSizeType, &s);
    if (pos) CFRelease(pos);
    if (size) CFRelease(size);
    if (ok) *out = CGRectMake(p.x, p.y, s.width, s.height);
    return ok;
}

// Accessibility has no public window-id attribute, so match on title and frame. Returns +1 retained.
static AXUIElementRef copy_ax_window(uint32_t pid, uint32_t windowId) {
    NSDictionary *info = window_info(windowId);
    CGRect want = info_bounds(info);
    NSString *title = info[(__bridge NSString *)kCGWindowName] ?: @"";
    AXUIElementRef app = AXUIElementCreateApplication((pid_t)pid);
    if (!app) return NULL;
    AXUIElementSetMessagingTimeout(app, 0.5f);
    CFArrayRef wins = NULL;
    AXUIElementRef best = NULL;
    double bestScore = 1e9;
    if (AXUIElementCopyAttributeValue(app, kAXWindowsAttribute, (CFTypeRef *)&wins) == kAXErrorSuccess && wins) {
        for (CFIndex i = 0; i < CFArrayGetCount(wins); i++) {
            AXUIElementRef w = (AXUIElementRef)CFArrayGetValueAtIndex(wins, i);
            CGRect r;
            if (!ax_rect(w, &r) || CGRectIsNull(want)) continue;
            double score = fabs(r.origin.x - want.origin.x) + fabs(r.origin.y - want.origin.y) +
                           fabs(r.size.width - want.size.width) + fabs(r.size.height - want.size.height);
            CFTypeRef t = NULL;
            if (AXUIElementCopyAttributeValue(w, kAXTitleAttribute, &t) == kAXErrorSuccess && t) {
                if (![(__bridge NSString *)t isEqual:title]) score += 50.0;
                CFRelease(t);
            }
            if (score < bestScore) {
                bestScore = score;
                if (best) CFRelease(best);
                best = (AXUIElementRef)CFRetain(w);
            }
        }
    }
    if (wins) CFRelease(wins);
    CFRelease(app);
    if (best && bestScore > 200.0) {
        CFRelease(best);
        best = NULL;
    }
    return best;
}

// Raise exactly this window (not just any window of the app) and make its app frontmost.
// --- Foreground checks ------------------------------------------------------------------------
// Foreground input goes to the active app and to whatever window is under the real cursor, so it is
// only sent after both are confirmed to be the target.

// pid of the app that receives keyboard input now, 0 if unknown. NSWorkspace's frontmostApplication
// goes stale in processes without a main run loop (CLI, MCP server), so ask Accessibility, and fall
// back to the owner of the frontmost normal window.
int zf_frontmost_pid(void) {
    @autoreleasepool {
        if (AXIsProcessTrusted()) {
            AXUIElementRef sys = AXUIElementCreateSystemWide();
            if (sys) {
                AXUIElementSetMessagingTimeout(sys, 0.25f);
                CFTypeRef focused = NULL;
                pid_t pid = 0;
                if (AXUIElementCopyAttributeValue(sys, kAXFocusedApplicationAttribute, &focused) == kAXErrorSuccess
                    && focused) {
                    AXUIElementGetPid((AXUIElementRef)focused, &pid);
                }
                if (focused) CFRelease(focused);
                CFRelease(sys);
                if (pid > 0) return (int)pid;
            }
        }
        NSArray *list = CFBridgingRelease(CGWindowListCopyWindowInfo(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
        for (NSDictionary *info in list) {
            if ([info[(id)kCGWindowLayer] intValue] != 0) continue;
            NSNumber *alpha = info[(id)kCGWindowAlpha];
            if (alpha && alpha.doubleValue <= 0.01) continue;
            return [info[(id)kCGWindowOwnerPID] intValue];
        }
        return 0;
    }
}

// Window that would take a click at a global point (top-left origin, points). Returns 1 and fills
// the ids when found; windowId is 0 when only the owning app is known.
// Note: macOS sheets and panels are separate windows, so they count as covering the target.
// Accessibility hit-testing follows the same rules as a real click, including click-through
// overlays (Notification Center and the Dock list full-screen windows that clicks pass through).
// Without it, only normal, floating and panel window layers are considered.
int zf_window_at(double x, double y, uint32_t *windowId, uint32_t *pid) {
    @autoreleasepool {
        if (AXIsProcessTrusted()) {
            AXUIElementRef sys = AXUIElementCreateSystemWide();
            if (sys) {
                AXUIElementSetMessagingTimeout(sys, 0.25f);
                AXUIElementRef hit = NULL;
                AXError err = AXUIElementCopyElementAtPosition(sys, (float)x, (float)y, &hit);
                CFRelease(sys);
                pid_t owner = 0;
                if (err == kAXErrorSuccess && hit) {
                    AXUIElementGetPid(hit, &owner);
                }
                if (hit) CFRelease(hit);
                if (owner > 0) {
                    // Which of that app's windows: its frontmost one under the point. Only that app's
                    // windows are looked at, so other apps' click-through overlays do not matter.
                    *windowId = 0;
                    *pid = (uint32_t)owner;
                    NSArray *mine = CFBridgingRelease(CGWindowListCopyWindowInfo(
                        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
                    for (NSDictionary *info in mine) {
                        if ([info[(id)kCGWindowOwnerPID] intValue] != owner) continue;
                        if ([info[(id)kCGWindowLayer] intValue] < 0) continue;
                        NSNumber *alpha = info[(id)kCGWindowAlpha];
                        if (alpha && alpha.doubleValue <= 0.01) continue;
                        CGRect r;
                        if (!CGRectMakeWithDictionaryRepresentation(
                                (__bridge CFDictionaryRef)info[(id)kCGWindowBounds], &r)) {
                            continue;
                        }
                        if (!CGRectContainsPoint(r, CGPointMake(x, y))) continue;
                        *windowId = [info[(id)kCGWindowNumber] unsignedIntValue];
                        break;
                    }
                    return 1;
                }
            }
        }
        NSArray *list = CFBridgingRelease(CGWindowListCopyWindowInfo(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
        int maxLayer = (int)CGWindowLevelForKey(kCGUtilityWindowLevelKey);
        CGPoint p = CGPointMake(x, y);
        for (NSDictionary *info in list) {
            int layer = [info[(id)kCGWindowLayer] intValue];
            if (layer < 0 || layer > maxLayer) continue;
            NSNumber *alpha = info[(id)kCGWindowAlpha];
            if (alpha && alpha.doubleValue <= 0.01) continue;
            if ([info[(id)kCGWindowOwnerName] isEqualToString:@"Window Server"]) continue;
            CGRect r;
            if (!CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)info[(id)kCGWindowBounds], &r)) {
                continue;
            }
            if (!CGRectContainsPoint(r, p)) continue;
            *windowId = [info[(id)kCGWindowNumber] unsignedIntValue];
            *pid = [info[(id)kCGWindowOwnerPID] unsignedIntValue];
            return 1;
        }
        return 0;
    }
}

int zf_focus_window(uint32_t pid, uint32_t windowId) {
    @autoreleasepool {
        NSRunningApplication *run = [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        BOOL ok = [run activateWithOptions:NSApplicationActivateIgnoringOtherApps];
        if (AXIsProcessTrusted()) {
            AXUIElementRef app = AXUIElementCreateApplication((pid_t)pid);
            if (app) {
                AXUIElementSetMessagingTimeout(app, 0.5f);
                ok = AXUIElementSetAttributeValue(app, kAXFrontmostAttribute, kCFBooleanTrue) == kAXErrorSuccess || ok;
                CFRelease(app);
            }
            AXUIElementRef win = copy_ax_window(pid, windowId);
            if (win) {
                AXUIElementSetAttributeValue(win, kAXMainAttribute, kCFBooleanTrue);
                AXUIElementPerformAction(win, kAXRaiseAction);
                CFRelease(win);
            }
        }
        return ok ? 1 : 0;
    }
}

char *zf_list_minimized_windows_json(void) {
    @autoreleasepool {
        NSArray *all = CFBridgingRelease(CGWindowListCopyWindowInfo(
            kCGWindowListOptionAll | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
        NSMutableArray *items = [NSMutableArray array];
        for (NSDictionary *info in all) {
            if ([info[(__bridge NSString *)kCGWindowLayer] integerValue] != 0) continue;
            if ([info[(__bridge NSString *)kCGWindowIsOnscreen] boolValue]) continue;
            CGRect r = info_bounds(info);
            if (CGRectIsNull(r) || r.size.width < 64.0 || r.size.height < 64.0) continue;
            uint32_t pid = [info[(__bridge NSString *)kCGWindowOwnerPID] unsignedIntValue];
            uint32_t wid = [info[(__bridge NSString *)kCGWindowNumber] unsignedIntValue];
            if (pid == (uint32_t)getpid()) continue;
            AXUIElementRef win = copy_ax_window(pid, wid);
            if (!win) continue;
            CFTypeRef mini = NULL;
            BOOL isMini = AXUIElementCopyAttributeValue(win, kAXMinimizedAttribute, &mini) == kAXErrorSuccess &&
                          mini && CFGetTypeID(mini) == CFBooleanGetTypeID() && CFBooleanGetValue(mini);
            if (mini) CFRelease(mini);
            CFRelease(win);
            if (!isMini) continue;
            [items addObject:@{
                @"window_id" : @(wid),
                @"pid" : @(pid),
                @"app_name" : info[(__bridge NSString *)kCGWindowOwnerName] ?: @"",
                @"title" : info[(__bridge NSString *)kCGWindowName] ?: @"",
                @"x" : @(r.origin.x),
                @"y" : @(r.origin.y),
                @"width" : @(r.size.width),
                @"height" : @(r.size.height),
                @"scale_factor" : @([NSScreen mainScreen].backingScaleFactor ?: 2.0),
                @"is_focused" : @NO,
                @"is_minimized" : @YES
            }];
        }
        NSData *json = [NSJSONSerialization dataWithJSONObject:items options:0 error:nil];
        if (!json) return strdup("[]");
        char *out = (char *)malloc(json.length + 1);
        memcpy(out, json.bytes, json.length);
        out[json.length] = '\0';
        return out;
    }
}

static NSDictionary *front_window_info(void) {
    NSArray *arr = CFBridgingRelease(CGWindowListCopyWindowInfo(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
    for (NSDictionary *info in arr) {
        if ([info[(__bridge NSString *)kCGWindowLayer] integerValue] != 0) continue;
        CGRect r = info_bounds(info);
        if (r.size.width >= 64.0 && r.size.height >= 64.0) return info;
    }
    return nil;
}

// Un-minimize without activating, then put the user's window back on top of it.
int zf_restore_window_quietly(uint32_t pid, uint32_t windowId) {
    @autoreleasepool {
        NSDictionary *front = front_window_info();
        CGRect want = info_bounds(window_info(windowId));
        AXUIElementRef win = copy_ax_window(pid, windowId);
        if (!win) return 0;
        BOOL ok = AXUIElementSetAttributeValue(win, kAXMinimizedAttribute, kCFBooleanFalse) == kAXErrorSuccess;
        CFRelease(win);
        if (!ok) return 0;
        BOOL onScreen = NO;
        for (int i = 0; i < 300 && !onScreen; i++) {
            usleep(10 * 1000);
            onScreen = [window_info(windowId)[(__bridge NSString *)kCGWindowIsOnscreen] boolValue];
        }
        uint32_t frontPid = [front[(__bridge NSString *)kCGWindowOwnerPID] unsignedIntValue];
        uint32_t frontId = [front[(__bridge NSString *)kCGWindowNumber] unsignedIntValue];
        if (front && frontId != windowId) {
            AXUIElementRef userWin = copy_ax_window(frontPid, frontId);
            if (userWin) {
                AXUIElementPerformAction(userWin, kAXRaiseAction);
                CFRelease(userWin);
            }
        }
        // The Dock animation grows the window from an icon-sized frame for about half a second.
        for (int i = 0, settled = 0; i < 150 && settled < 3; i++) {
            usleep(20 * 1000);
            CGRect now = info_bounds(window_info(windowId));
            BOOL same = fabs(now.size.width - want.size.width) < 1.0 &&
                        fabs(now.size.height - want.size.height) < 1.0;
            settled = same ? settled + 1 : 0;
        }
        return onScreen ? 1 : 0;
    }
}

// Minimal pure-canvas "game" used by the live background-control tests on macOS.
// It never exposes accessibility children and records what the game itself received into a JSON file,
// so tests assert on in-process ground truth instead of on what the sender claims it sent.
//
//   canvas_game <title> <state.json> <x> <y>
//
// The window opens behind every other window and never activates itself.
#import <Cocoa/Cocoa.h>

static NSString *gStatePath;

@interface GameView : NSView
@property(nonatomic) NSInteger clicks, rightClicks, doubleClicks, drags, jumps, scrolls;
@property(nonatomic) double lastX, lastY, dragDx, dragDy, yaw, pitch, wHeldMs, sprintMs, scrollY;
@property(nonatomic) NSTimeInterval wDownAt, sprintDownAt;
@property(nonatomic) BOOL shiftDown, wDown, everActive;
@property(nonatomic, strong) NSMutableString *typed;
@end

@implementation GameView
- (instancetype)initWithFrame:(NSRect)f {
    if ((self = [super initWithFrame:f])) _typed = [NSMutableString string];
    return self;
}
- (BOOL)isFlipped { return YES; }
- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)isAccessibilityElement { return NO; }

- (void)save {
    NSDictionary *d = @{
        @"clicks" : @(_clicks), @"right_clicks" : @(_rightClicks), @"double_clicks" : @(_doubleClicks),
        @"last_x" : @(_lastX), @"last_y" : @(_lastY), @"drags" : @(_drags),
        @"drag_dx" : @(_dragDx), @"drag_dy" : @(_dragDy), @"yaw" : @(_yaw), @"pitch" : @(_pitch),
        @"w_held_ms" : @(_wHeldMs), @"sprint_ms" : @(_sprintMs), @"jumps" : @(_jumps),
        @"scrolls" : @(_scrolls), @"scroll_y" : @(_scrollY), @"typed" : _typed,
        @"ever_active" : @(_everActive), @"window_id" : @(self.window.windowNumber),
        @"pid" : @(getpid())
    };
    NSData *j = [NSJSONSerialization dataWithJSONObject:d options:NSJSONWritingSortedKeys error:nil];
    [j writeToFile:gStatePath atomically:YES];
    self.needsDisplay = YES;
}

- (void)note:(NSEvent *)e {
    NSPoint p = [self convertPoint:e.locationInWindow fromView:nil];
    _lastX = p.x;
    _lastY = p.y;
}
- (void)mouseDown:(NSEvent *)e {
    [self note:e];
    _clicks += 1;
    if (e.clickCount == 2) _doubleClicks += 1;
    [self save];
}
- (void)rightMouseDown:(NSEvent *)e { [self note:e]; _rightClicks += 1; [self save]; }
- (void)mouseDragged:(NSEvent *)e {
    _drags += 1; _dragDx += e.deltaX; _dragDy += e.deltaY;
    [self note:e]; [self save];
}
- (void)mouseMoved:(NSEvent *)e { _yaw += e.deltaX; _pitch += e.deltaY; [self save]; }
- (void)scrollWheel:(NSEvent *)e { _scrolls += 1; _scrollY += e.scrollingDeltaY; [self save]; }

- (void)updateSprint {
    NSTimeInterval now = NSProcessInfo.processInfo.systemUptime;
    BOOL sprinting = _wDown && _shiftDown;
    if (sprinting && _sprintDownAt == 0) _sprintDownAt = now;
    if (!sprinting && _sprintDownAt > 0) { _sprintMs += (now - _sprintDownAt) * 1000; _sprintDownAt = 0; }
}
- (void)flagsChanged:(NSEvent *)e {
    _shiftDown = (e.modifierFlags & NSEventModifierFlagShift) != 0;
    [self updateSprint];
    [self save];
}
- (void)keyDown:(NSEvent *)e {
    if (e.isARepeat) return;
    if (e.keyCode == 13 && !_wDown) { _wDown = YES; _wDownAt = NSProcessInfo.processInfo.systemUptime; }
    if (e.keyCode == 49) _jumps += 1;
    if (e.characters.length) [_typed appendString:e.characters];
    [self updateSprint];
    [self save];
}
- (void)keyUp:(NSEvent *)e {
    if (e.keyCode == 13 && _wDown) {
        _wDown = NO;
        _wHeldMs += (NSProcessInfo.processInfo.systemUptime - _wDownAt) * 1000;
    }
    [self updateSprint];
    [self save];
}

- (void)drawRect:(NSRect)r {
    [[NSColor colorWithCalibratedHue:fmod(0.6 + _clicks * 0.13, 1.0) saturation:0.5 brightness:0.35 alpha:1] setFill];
    NSRectFill(self.bounds);
    double x = fmod(120 + _yaw * 0.5 + 10000, self.bounds.size.width);
    [[NSColor orangeColor] setFill];
    NSRectFill(NSMakeRect(x, 200 - _jumps * 10, 60, 60));
    NSString *s = [NSString stringWithFormat:@"clicks %ld  yaw %.0f  sprint %.0fms  jumps %ld  text %@",
                   (long)_clicks, _yaw, _sprintMs, (long)_jumps, _typed];
    [s drawAtPoint:NSMakePoint(20, 20) withAttributes:@{
        NSForegroundColorAttributeName : NSColor.whiteColor,
        NSFontAttributeName : [NSFont systemFontOfSize:20]}];
}
@end

int main(int argc, const char **argv) {
    @autoreleasepool {
        if (argc < 5) return 2;
        gStatePath = @(argv[2]);
        NSApplication *app = NSApplication.sharedApplication;
        app.activationPolicy = NSApplicationActivationPolicyRegular;
        NSRect content = NSMakeRect(atof(argv[3]), atof(argv[4]), 800, 480);
        NSWindow *w = [[NSWindow alloc]
            initWithContentRect:content
                      styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskResizable
                        backing:NSBackingStoreBuffered
                          defer:NO];
        w.title = @(argv[1]);
        w.acceptsMouseMovedEvents = YES;
        GameView *v = [[GameView alloc] initWithFrame:NSMakeRect(0, 0, 800, 480)];
        w.contentView = v;
        [w makeFirstResponder:v];
        [w orderBack:nil];
        [NSNotificationCenter.defaultCenter addObserverForName:NSApplicationDidBecomeActiveNotification
                                                        object:nil queue:nil
                                                    usingBlock:^(NSNotification *n) { v.everActive = YES; [v save]; }];
        [v save];
        [app run];
    }
    return 0;
}

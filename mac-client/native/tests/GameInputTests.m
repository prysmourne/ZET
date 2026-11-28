// Process-local AppKit input tests use a mock cursor grab and mouse reports.
// No event is posted to other apps or delivered remotely.
#import "../GameInput.h"
#import <Carbon/Carbon.h>
#import <CoreGraphics/CoreGraphics.h>
#import <IOKit/hidsystem/ev_keymap.h>
#import <QuartzCore/CAMetalLayer.h>
#include <stdlib.h>
#include <unistd.h>

#define CHECK(expr) do { if (!(expr)) { fprintf(stderr, "line %d: %s\n", __LINE__, #expr); exit(1); } } while (0)

@interface NuvSurface (InputTest)
-(BOOL)lockPointer;
-(void)unlockPointer;
-(BOOL)handleLocalEvent:(NSEvent *)event;
@end

// A locked screen cannot activate our real test window. Mouse-only runs
// simulate focus and bypass WindowServer dispatch, using the same fixtures.
@interface FixtureWindow : NSWindow
@end
@implementation FixtureWindow
-(BOOL)isKeyWindow { return YES; }
@end
@interface FixtureApplication : NSApplication
@property(nonatomic, weak) NSWindow *focused;
@end
@implementation FixtureApplication
-(BOOL)isActive { return self.focused != nil; }
-(NSWindow *)keyWindow { return self.focused; }
@end

@interface TestSurface : NuvSurface <NuvGameInputSink>
@property(nonatomic) NSInteger grabs;
@property(nonatomic, strong) NSMutableArray *sent;
@end
@implementation TestSurface
-(CGSize)inputVideoSize { return CGSizeMake(1920, 1080); }
-(void)sendInputEvent:(NSDictionary *)input { [_sent addObject:input]; }
-(BOOL)lockPointer { _grabs++; return YES; }
-(void)unlockPointer { _grabs--; }
-(void)inputNotice:(NSString *)message { [_sent addObject:message]; }
@end

@interface FixtureMove : NSEvent
@property(nonatomic, weak) NSWindow *testWindow;
@property(nonatomic) CGFloat dx, dy;
@end
@implementation FixtureMove
-(NSEventType)type { return NSEventTypeMouseMoved; }
-(NSWindow *)window { return _testWindow; }
-(CGEventRef)CGEvent { return NULL; }
-(CGFloat)deltaX { return _dx; }
-(CGFloat)deltaY { return _dy; }
@end

@interface MenuProbe : NSObject
@property(nonatomic) int calls;
-(void)shortcut:(id)sender;
@end
@implementation MenuProbe
-(void)shortcut:(id)sender { _calls++; }
@end

static NSEvent *keyEvent(NSWindow *window, NSEventType type, unsigned short key, NSString *characters, NSUInteger flags) {
    return [NSEvent keyEventWithType:type location:NSZeroPoint modifierFlags:flags timestamp:0
        windowNumber:window.windowNumber context:nil characters:characters charactersIgnoringModifiers:characters
        isARepeat:NO keyCode:key];
}
static void key(NSWindow *w, NSEventType type, unsigned short key, NSString *str, NSUInteger flags) {
    [NSApp sendEvent:keyEvent(w, type, key, str, flags)];
}
static NSEvent *mouse(NSWindow *w, NSEventType type, NSPoint position) {
    return [NSEvent mouseEventWithType:type location:position modifierFlags:0 timestamp:0
        windowNumber:w.windowNumber context:nil eventNumber:1 clickCount:1 pressure:1];
}
static void click(NSWindow *w, NSPoint position) {
    if ([w isKindOfClass:FixtureWindow.class]) {
        [w.contentView mouseDown:mouse(w,NSEventTypeLeftMouseDown,position)];
        [w.contentView mouseUp:mouse(w,NSEventTypeLeftMouseUp,position)];
        return;
    }
    [NSApp sendEvent:mouse(w, NSEventTypeLeftMouseDown, position)];
    [NSApp sendEvent:mouse(w, NSEventTypeLeftMouseUp, position)];
}
static void side(TestSurface *surface, int button, BOOL down) {
    CGEventRef event = CGEventCreateMouseEvent(NULL, down ? kCGEventOtherMouseDown : kCGEventOtherMouseUp,
        CGPointMake(180,180), (CGMouseButton)button);
    NSEvent *e = [NSEvent eventWithCGEvent:event];
    CHECK(e.buttonNumber == button);
    if (down) [surface otherMouseDown:e]; else [surface otherMouseUp:e];
    CFRelease(event);
}
static void expect(TestSurface *surface, NSArray *wanted) {
    if (![surface.sent isEqualToArray:wanted]) {
        NSLog(@"expected %@, got %@",wanted,surface.sent);
        exit(1);
    }
    [surface.sent removeAllObjects];
}
static NSDictionary *keyMessage(NSString *code, BOOL down) {
    return @{@"type": @"key", @"code": code, @"down": @(down)};
}

static void checkExtendedKeys(TestSurface *surface, NSWindow *window) {
    struct { unsigned short key; NSString *code; } keys[] = {
        {kVK_F13, @"F13"}, {kVK_F20, @"F20"}, {kVK_ANSI_Keypad0, @"Numpad0"},
        {kVK_ANSI_Keypad9, @"Numpad9"}, {kVK_ANSI_KeypadEnter, @"NumpadEnter"},
        {kVK_ANSI_KeypadPlus, @"NumpadAdd"}, {kVK_ANSI_KeypadClear, @"NumLock"},
        {kVK_ISO_Section, @"IntlBackslash"}, {kVK_Help, @"Insert"}, {kVK_ContextualMenu, @"ContextMenu"},
    };
    for (size_t i = 0; i < sizeof(keys)/sizeof(keys[0]); i++) {
        CHECK([surface handleLocalEvent:keyEvent(window,NSEventTypeKeyDown,keys[i].key,@"",0)]);
        CHECK([surface handleLocalEvent:keyEvent(window,NSEventTypeKeyUp,keys[i].key,@"",0)]);
        expect(surface,@[keyMessage(keys[i].code,YES),keyMessage(keys[i].code,NO)]);
    }
    for (NSNumber *flags in @[@(NSEventModifierFlagCapsLock), @(NSEventModifierFlagCapsLock), @0, @0]) {
        CHECK([surface handleLocalEvent:keyEvent(window,NSEventTypeFlagsChanged,kVK_CapsLock,@"",flags.unsignedIntegerValue)]);
    }
    expect(surface,@[keyMessage(@"CapsLock",YES),keyMessage(@"CapsLock",NO),
        keyMessage(@"CapsLock",YES),keyMessage(@"CapsLock",NO)]);
    NSEvent *repeat = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
        modifierFlags:0 timestamp:0 windowNumber:window.windowNumber context:nil
        characters:@"a" charactersIgnoringModifiers:@"a" isARepeat:YES keyCode:kVK_ANSI_A];
    CHECK([surface handleLocalEvent:repeat]);
    CHECK([surface handleLocalEvent:keyEvent(window,NSEventTypeKeyDown,kVK_ANSI_A,@"a",0)]);
    CHECK([surface handleLocalEvent:repeat]);
    CHECK([surface handleLocalEvent:keyEvent(window,NSEventTypeKeyUp,kVK_ANSI_A,@"a",0)]);
    expect(surface,@[keyMessage(@"KeyA",YES),@{@"type":@"key",@"code":@"KeyA",@"down":@YES,@"repeat":@YES},keyMessage(@"KeyA",NO)]);
}

static void pump(NSTimeInterval interval) {
    NSDate *until = [NSDate dateWithTimeIntervalSinceNow:interval];
    while ([until timeIntervalSinceNow] > 0) {
        NSEvent *e = [NSApp nextEventMatchingMask:NSEventMaskAny untilDate:until
            inMode:NSDefaultRunLoopMode dequeue:YES];
        if (e) [NSApp sendEvent:e];
        [NSApp updateWindows];
    }
}

static void moveEvent(TestSurface *surface, NSEvent *event) {
    if ([surface.window isKindOfClass:FixtureWindow.class]) CHECK([surface handleLocalEvent:event]);
    else [NSApp sendEvent:event];
}

static void checkDefaultPointer(TestSurface *surface, NSWindow *w, NSPoint center) {
    click(w,center);
    CHECK(surface.grabs == 0);
    expect(surface,@[@{@"type":@"move",@"x":@0.5,@"y":@0.5},@{@"type":@"button",@"button":@0,@"down":@YES},
        @{@"type":@"move",@"x":@0.5,@"y":@0.5},@{@"type":@"button",@"button":@0,@"down":@NO}]);
    NSUInteger chord = NSEventModifierFlagCommand | NSEventModifierFlagShift;
    CHECK([surface handleLocalEvent:keyEvent(w,NSEventTypeKeyDown,0x2e,@"m",chord)]);
    CHECK([surface handleLocalEvent:keyEvent(w,NSEventTypeKeyUp,0x2e,@"m",chord)]);
    expect(surface,@[@{@"type":@"reset"}]);
    CHECK(w.titlebarAccessoryViewControllers.count == 0 && w.subtitle.length == 0);
}

static void checkMouse(TestSurface *surface, NSWindow *w) {
    // The same AppKit event carries distinct system-scaled and unaccelerated
    // deltas. The default must follow local tracking speed, independent of
    // window size and any camera preferences from older clients.
    CGEventRef cg = CGEventCreateMouseEvent(NULL,kCGEventMouseMoved,CGPointMake(180,180),kCGMouseButtonLeft);
    CGEventSetIntegerValueField(cg,kCGEventUnacceleratedPointerMovementX,1);
    CGEventSetIntegerValueField(cg,kCGEventUnacceleratedPointerMovementY,-2);
    CGEventSetIntegerValueField(cg,kCGMouseEventDeltaX,8);
    CGEventSetIntegerValueField(cg,kCGMouseEventDeltaY,-16);
    NSEvent *raw = [NSEvent eventWithCGEvent:cg];
    moveEvent(surface,raw);
    expect(surface,@[@{@"type":@"relative",@"dx":@8,@"dy":@(-16)}]);
    FixtureMove *trackpad = [FixtureMove new];
    trackpad.testWindow = w;
    trackpad.dx = 42000; trackpad.dy = -5;
    CHECK([surface handleLocalEvent:trackpad]);
    trackpad.dx = 0.25; trackpad.dy = -0.5;
    for (int i=0;i<4;i++) CHECK([surface handleLocalEvent:trackpad]);
    expect(surface,@[@{@"type":@"relative",@"dx":@32767,@"dy":@(-5)},
        @{@"type":@"relative",@"dx":@9233,@"dy":@0},
        @{@"type":@"relative",@"dx":@0,@"dy":@(-1)},@{@"type":@"relative",@"dx":@1,@"dy":@(-1)}]);

    side(surface,3,YES); side(surface,4,YES); side(surface,3,NO); side(surface,4,NO);
    expect(surface,@[@{@"type":@"button",@"button":@3,@"down":@YES},@{@"type":@"button",@"button":@4,@"down":@YES},
        @{@"type":@"button",@"button":@3,@"down":@NO},@{@"type":@"button",@"button":@4,@"down":@NO}]);
    CFRelease(cg);
}

int main(int argc, const char *argv[]) { @autoreleasepool {
    alarm(20); // Do not leave a test window open if AppKit enters a tracking loop.
    BOOL fixture = argc == 2 && strcmp(argv[1],"--mouse-only") == 0;
    if (fixture) [FixtureApplication sharedApplication]; else [NSApplication sharedApplication];
    [NSUserDefaults.standardUserDefaults setBool:YES forKey:@"NuvionCameraRaw"];
    [NSUserDefaults.standardUserDefaults setInteger:800 forKey:@"NuvionCameraPercent"];
    [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
    [NSApp finishLaunching];
    Class windowClass = fixture ? FixtureWindow.class : NSWindow.class;
    NSWindow *w = [[windowClass alloc] initWithContentRect:NSMakeRect(60, 60, 640, 500)
        styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskResizable
        backing:NSBackingStoreBuffered defer:NO];
    w.title = @"Nuvion game input test";
    w.releasedWhenClosed = NO;
    w.collectionBehavior |= NSWindowCollectionBehaviorFullScreenPrimary;
    TestSurface *surface = [[TestSurface alloc] initWithFrame:NSMakeRect(0, 0, 640, 500)];
    surface.sent = [NSMutableArray new];
    surface.inputSink = surface;
    surface.layer = [CAMetalLayer layer];
    surface.wantsLayer = YES;
    w.contentView = surface;
    [surface installInput];
    CHECK(w.titlebarAccessoryViewControllers.count == 0 && w.subtitle.length == 0);

    NSPoint center = NSMakePoint(320, 250);
    if (fixture) {
        ((FixtureApplication *)NSApp).focused = w;
        [w makeFirstResponder:surface];
        click(w,center);
        CHECK(!surface.grabs && !surface.sent.count);
        surface.granted = YES;
        checkDefaultPointer(surface, w, center);
        click(w,center);
        expect(surface,@[@{@"type":@"relative", @"dx":@0, @"dy":@0}]);
        checkExtendedKeys(surface,w);
        checkMouse(surface,w);
        [surface removeInput];
        puts("AppKit mouse fixtures passed: visible desktop cursor, 1x tracking, relative motion, fractional deltas and side buttons.");
        return 0;
    }

    MenuProbe *probe = [MenuProbe new];
    NSMenu *menu = [NSMenu new];
    NSMenuItem *item = [[NSMenuItem alloc] initWithTitle:@"Local shortcut test"
        action:@selector(shortcut:) keyEquivalent:@"k"];
    item.target = probe;
    [menu addItem:item]; NSApp.mainMenu = menu;

    if (@available(macOS 14.0, *)) [NSApp activate]; else [NSApp activateIgnoringOtherApps:YES];
    [w makeKeyAndOrderFront:nil];
    [w makeFirstResponder:surface];
    pump(0.4);
    if (!w.isKeyWindow || w.firstResponder != surface)
        NSLog(@"Window activation failed: active=%d, key=%@, responder=%@",NSApp.isActive,NSApp.keyWindow,w.firstResponder);
    CHECK(w.isKeyWindow && w.firstResponder == surface);

    click(w, center);
    CHECK(!surface.sent.count && !surface.grabs);
    surface.granted = YES;
    click(w, NSMakePoint(40,40));
    CHECK(!surface.sent.count && !surface.grabs); // letterbox
    checkDefaultPointer(surface, w, center);
    click(w, center);
    CHECK(surface.grabs == 1);
    expect(surface, @[@{@"type":@"relative", @"dx":@0, @"dy":@0}]);
    checkExtendedKeys(surface,w);

    // Command key equivalents, Space and Escape go through NSApplication's
    // normal event dispatcher (the game view owns no text or media controls).
    NSUInteger command = NSEventModifierFlagCommand | NX_DEVICELCMDKEYMASK;
    key(w,NSEventTypeFlagsChanged,0x37,@"", command);
    key(w,NSEventTypeKeyDown,0x28,@"k",command);
    key(w,NSEventTypeKeyUp,0x28,@"k",command);
    key(w,NSEventTypeFlagsChanged,0x37,@"",0);
    key(w,NSEventTypeKeyDown,0x31,@" ",0); key(w,NSEventTypeKeyUp,0x31,@" ",0);
    key(w,NSEventTypeKeyDown,0x35,@"\x1b",0); key(w,NSEventTypeKeyUp,0x35,@"\x1b",0);
    CHECK(!probe.calls && surface.grabs == 1);
    expect(surface,@[keyMessage(@"MetaLeft",YES),keyMessage(@"KeyK",YES),keyMessage(@"KeyK",NO),
        keyMessage(@"MetaLeft",NO),keyMessage(@"Space",YES),keyMessage(@"Space",NO),
        keyMessage(@"Escape",YES),keyMessage(@"Escape",NO)]);

    NSUInteger shift = NSEventModifierFlagShift, ctrl = NSEventModifierFlagControl;
    key(w,NSEventTypeFlagsChanged,0x38,@"",shift|NX_DEVICELSHIFTKEYMASK);
    key(w,NSEventTypeFlagsChanged,0x3b,@"",shift|ctrl|NX_DEVICELSHIFTKEYMASK|NX_DEVICELCTLKEYMASK);
    key(w,NSEventTypeKeyDown,0x35,@"\x1b",shift|ctrl); key(w,NSEventTypeKeyUp,0x35,@"\x1b",shift|ctrl);
    key(w,NSEventTypeFlagsChanged,0x3b,@"",shift|NX_DEVICELSHIFTKEYMASK);
    key(w,NSEventTypeFlagsChanged,0x38,@"",0);
    CHECK(surface.grabs == 1);
    expect(surface,@[keyMessage(@"ShiftLeft",YES),keyMessage(@"ControlLeft",YES),keyMessage(@"Escape",YES),
        keyMessage(@"Escape",NO),keyMessage(@"ControlLeft",NO),keyMessage(@"ShiftLeft",NO)]);
    key(w,NSEventTypeFlagsChanged,0x38,@"",shift|NX_DEVICELSHIFTKEYMASK);
    key(w,NSEventTypeFlagsChanged,0x3c,@"",shift|NX_DEVICELSHIFTKEYMASK|NX_DEVICERSHIFTKEYMASK);
    key(w,NSEventTypeFlagsChanged,0x38,@"",shift|NX_DEVICERSHIFTKEYMASK);
    key(w,NSEventTypeFlagsChanged,0x3c,@"",0);
    key(w,NSEventTypeFlagsChanged,0x3d,@"",NSEventModifierFlagOption);
    key(w,NSEventTypeFlagsChanged,0x3d,@"",0);
    expect(surface,@[keyMessage(@"ShiftLeft",YES),keyMessage(@"ShiftRight",YES),keyMessage(@"ShiftLeft",NO),
        keyMessage(@"ShiftRight",NO),keyMessage(@"AltRight",YES),keyMessage(@"AltRight",NO)]);

    checkMouse(surface,w);
    NSWindow *other = [[NSWindow alloc] initWithContentRect:NSMakeRect(20,20,120,100)
        styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:NO];
    CHECK(![surface handleLocalEvent:keyEvent(other,NSEventTypeKeyDown,0x31,@" ",0)]);
    CHECK(!surface.sent.count);
    key(w,NSEventTypeKeyDown,0x0d,@"w",0);
    [NSNotificationCenter.defaultCenter postNotificationName:NSApplicationDidResignActiveNotification object:NSApp];
    CHECK(!surface.grabs);
    key(w,NSEventTypeKeyUp,0x0d,@"w",0);
    expect(surface,@[keyMessage(@"KeyW",YES),@{@"type":@"reset"}]);
    click(w,center);
    expect(surface,@[@{@"type":@"relative",@"dx":@0,@"dy":@0}]);

    key(w,NSEventTypeFlagsChanged,0x38,@"",shift|NX_DEVICELSHIFTKEYMASK);
    key(w,NSEventTypeKeyDown,0x35,@"\x1b",shift); key(w,NSEventTypeKeyUp,0x35,@"\x1b",shift);
    CHECK(!surface.grabs);
    expect(surface,@[keyMessage(@"ShiftLeft",YES),@{@"type":@"reset"}]);
    key(w,NSEventTypeKeyDown,0x28,@"k",command);
    key(w,NSEventTypeKeyUp,0x28,@"k",command);
    CHECK(probe.calls == 1);

    // Enter an actual full-screen Space via the local shortcut, capture the
    // picture anew and verify normal Space and Esc remain remote in it.
    __block BOOL fullscreen = NO;
    NSNotificationCenter *nc = NSNotificationCenter.defaultCenter;
    id enter = [nc addObserverForName:NSWindowDidEnterFullScreenNotification object:w
        queue:nil usingBlock:^(NSNotification *unused __attribute__((unused))) { fullscreen = YES; }];
    id leave = [nc addObserverForName:NSWindowDidExitFullScreenNotification object:w
        queue:nil usingBlock:^(NSNotification *unused __attribute__((unused))) { fullscreen = NO; }];
    NSUInteger fullscreenChord = NSEventModifierFlagControl | NSEventModifierFlagCommand;
    key(w,NSEventTypeKeyDown,0x03,@"f",fullscreenChord);
    for (int i = 0; i < 50 && !fullscreen; i++) pump(0.05);
    CHECK(fullscreen && (w.styleMask & NSWindowStyleMaskFullScreen));
    key(w,NSEventTypeKeyUp,0x03,@"f",fullscreenChord);
    click(w,NSMakePoint(NSMidX(surface.bounds), NSMidY(surface.bounds)));
    key(w,NSEventTypeKeyDown,0x31,@" ",0); key(w,NSEventTypeKeyUp,0x31,@" ",0);
    key(w,NSEventTypeKeyDown,0x35,@"\x1b",0); key(w,NSEventTypeKeyUp,0x35,@"\x1b",0);
    CHECK(fullscreen && surface.grabs == 1);
    expect(surface,@[@{@"type":@"relative",@"dx":@0,@"dy":@0},keyMessage(@"Space",YES),keyMessage(@"Space",NO),
        keyMessage(@"Escape",YES),keyMessage(@"Escape",NO)]);
    key(w,NSEventTypeKeyDown,0x03,@"f",fullscreenChord);
    for (int i = 0; i < 50 && fullscreen; i++) pump(0.05);
    CHECK(!fullscreen && !surface.grabs);
    expect(surface,@[@{@"type":@"reset"}]);
    key(w,NSEventTypeKeyUp,0x03,@"f",fullscreenChord);
    [nc removeObserver:enter]; [nc removeObserver:leave];

    key(w,NSEventTypeKeyDown,0x2e,@"m",command|shift);
    key(w,NSEventTypeKeyUp,0x2e,@"m",command|shift);
    click(w,center);
    CHECK(!surface.grabs);
    expect(surface,@[@{@"type":@"move",@"x":@0.5,@"y":@0.5},@{@"type":@"button",@"button":@0,@"down":@YES},
        @{@"type":@"move",@"x":@0.5,@"y":@0.5},@{@"type":@"button",@"button":@0,@"down":@NO}]);
    surface.granted = NO;
    CHECK(![surface handleLocalEvent:keyEvent(w,NSEventTypeKeyDown,0x31,@" ",0)]);
    expect(surface,@[@{@"type":@"reset"}]);
    [surface removeInput];
    [w close];
    puts("AppKit game input passed: visible pointer, authorized capture, relative movement, trackpad, shortcuts, modifiers, full-screen Space/Escape and release.");
    return 0;
}}

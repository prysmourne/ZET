#import "GameInput.h"
#import <CoreGraphics/CoreGraphics.h>
#import <IOKit/hidsystem/ev_keymap.h>
#import <QuartzCore/CAMetalLayer.h>

// The host accepts physical DOM codes, independent of the client keyboard layout.
static NSString *keyCode(unsigned key) {
    static NSString *const keys[128] = {
        [0x00] = @"KeyA", [0x0b] = @"KeyB", [0x08] = @"KeyC",
        [0x02] = @"KeyD", [0x0e] = @"KeyE", [0x03] = @"KeyF",
        [0x05] = @"KeyG", [0x04] = @"KeyH", [0x22] = @"KeyI",
        [0x26] = @"KeyJ", [0x28] = @"KeyK", [0x25] = @"KeyL",
        [0x2e] = @"KeyM", [0x2d] = @"KeyN", [0x1f] = @"KeyO",
        [0x23] = @"KeyP", [0x0c] = @"KeyQ", [0x0f] = @"KeyR",
        [0x01] = @"KeyS", [0x11] = @"KeyT", [0x20] = @"KeyU",
        [0x09] = @"KeyV", [0x0d] = @"KeyW", [0x07] = @"KeyX",
        [0x10] = @"KeyY", [0x06] = @"KeyZ", [0x12] = @"Digit1",
        [0x13] = @"Digit2", [0x14] = @"Digit3", [0x15] = @"Digit4",
        [0x17] = @"Digit5", [0x16] = @"Digit6", [0x1a] = @"Digit7",
        [0x1c] = @"Digit8", [0x19] = @"Digit9", [0x1d] = @"Digit0",
        [0x1b] = @"Minus", [0x18] = @"Equal", [0x21] = @"BracketLeft",
        [0x1e] = @"BracketRight", [0x2a] = @"Backslash", [0x29] = @"Semicolon",
        [0x27] = @"Quote", [0x32] = @"Backquote", [0x2b] = @"Comma",
        [0x2f] = @"Period", [0x2c] = @"Slash", [0x30] = @"Tab",
        [0x24] = @"Enter", [0x33] = @"Backspace", [0x35] = @"Escape",
        [0x31] = @"Space", [0x38] = @"ShiftLeft", [0x3c] = @"ShiftRight",
        [0x3b] = @"ControlLeft", [0x3e] = @"ControlRight", [0x3a] = @"AltLeft",
        [0x3d] = @"AltRight", [0x37] = @"MetaLeft", [0x36] = @"MetaRight",
        [0x7b] = @"ArrowLeft", [0x7c] = @"ArrowRight", [0x7e] = @"ArrowUp",
        [0x7d] = @"ArrowDown", [0x73] = @"Home", [0x77] = @"End",
        [0x74] = @"PageUp", [0x79] = @"PageDown", [0x75] = @"Delete",
        [0x7a] = @"F1", [0x78] = @"F2", [0x63] = @"F3",
        [0x76] = @"F4", [0x60] = @"F5", [0x61] = @"F6",
        [0x62] = @"F7", [0x64] = @"F8", [0x65] = @"F9",
        [0x6d] = @"F10", [0x67] = @"F11", [0x6f] = @"F12",
        [0x69] = @"F13", [0x6b] = @"F14", [0x71] = @"F15",
        [0x6a] = @"F16", [0x40] = @"F17", [0x4f] = @"F18",
        [0x50] = @"F19", [0x5a] = @"F20", [0x52] = @"Numpad0",
        [0x53] = @"Numpad1", [0x54] = @"Numpad2", [0x55] = @"Numpad3",
        [0x56] = @"Numpad4", [0x57] = @"Numpad5", [0x58] = @"Numpad6",
        [0x59] = @"Numpad7", [0x5b] = @"Numpad8", [0x5c] = @"Numpad9",
        [0x41] = @"NumpadDecimal", [0x43] = @"NumpadMultiply", [0x45] = @"NumpadAdd",
        [0x4b] = @"NumpadDivide", [0x4c] = @"NumpadEnter", [0x4e] = @"NumpadSubtract",
        [0x51] = @"NumpadEqual", [0x47] = @"NumLock", [0x39] = @"CapsLock",
        [0x0a] = @"IntlBackslash", [0x72] = @"Insert", [0x6e] = @"ContextMenu",
    };
    return key < sizeof(keys) / sizeof(*keys) ? keys[key] : nil;
}

static NSUInteger modifierMask(unsigned key) {
    switch (key) {
        case 0x38: return NX_DEVICELSHIFTKEYMASK;
        case 0x3c: return NX_DEVICERSHIFTKEYMASK;
        case 0x3b: return NX_DEVICELCTLKEYMASK;
        case 0x3e: return NX_DEVICERCTLKEYMASK;
        case 0x3a: return NX_DEVICELALTKEYMASK;
        case 0x3d: return NX_DEVICERALTKEYMASK;
        case 0x37: return NX_DEVICELCMDKEYMASK;
        case 0x36: return NX_DEVICERCMDKEYMASK;
        default: return 0;
    }
}

static NSUInteger modifierFamily(unsigned key) {
    switch (key) {
        case 0x38: case 0x3c: return NSEventModifierFlagShift;
        case 0x3b: case 0x3e: return NSEventModifierFlagControl;
        case 0x3a: case 0x3d: return NSEventModifierFlagOption;
        case 0x37: case 0x36: return NSEventModifierFlagCommand;
        default: return 0;
    }
}

@implementation NuvSurface {
    id _monitor;
    BOOL _relative, _captured, _locked, _capsLock, _keys[128], _localKeys[128];
    unsigned _buttons;
    double _wheelX, _wheelY, _dx, _dy;
}
-(BOOL)isFlipped { return YES; }
-(BOOL)acceptsFirstResponder { return YES; }
-(BOOL)acceptsFirstMouse:(NSEvent *)event { return YES; }

-(void)adjustPixels {
    CAMetalLayer *layer = (CAMetalLayer *)self.layer;
    layer.contentsScale = self.window ? self.window.backingScaleFactor : 1;
    layer.drawableSize = [self convertSizeToBacking:self.bounds.size];
}
-(void)layout { [super layout]; [self adjustPixels]; }
-(void)viewDidChangeBackingProperties { [super viewDidChangeBackingProperties]; [self adjustPixels]; }

-(void)installInput {
    NSEventMask events = NSEventMaskKeyDown | NSEventMaskKeyUp | NSEventMaskFlagsChanged |
        NSEventMaskMouseMoved | NSEventMaskLeftMouseDragged | NSEventMaskRightMouseDragged |
        NSEventMaskOtherMouseDragged;
    __weak NuvSurface *weakView = self;
    _monitor = [NSEvent addLocalMonitorForEventsMatchingMask:events handler:^NSEvent *(NSEvent *e) {
        return [weakView handleLocalEvent:e] ? nil : e;
    }];
    [NSNotificationCenter.defaultCenter addObserver:self selector:@selector(appResigned:)
        name:NSApplicationDidResignActiveNotification object:NSApp];
}
-(void)removeInput {
    if (_monitor) {
        [NSEvent removeMonitor:_monitor];
        _monitor = nil;
    }
    [NSNotificationCenter.defaultCenter removeObserver:self];
    [self releaseInput];
}
-(void)appResigned:(NSNotification *)note { [self releaseInput]; }
-(BOOL)resignFirstResponder {
    [self releaseInput];
    return [super resignFirstResponder];
}
-(void)setGranted:(BOOL)granted {
    if (_granted == granted) return;
    [self releaseInput];
    _granted = granted;
}
-(void)send:(NSDictionary *)input {
    if (_granted && _captured) {
        [self.inputSink sendInputEvent:input];
    }
}
-(BOOL)lockPointer {
    if (CGAssociateMouseAndMouseCursorPosition(false) != kCGErrorSuccess) return NO;
    [NSCursor hide];
    return YES;
}
-(void)unlockPointer {
    CGAssociateMouseAndMouseCursorPosition(true);
    [NSCursor unhide];
}
-(void)releaseInput {
    [self send:@{@"type":@"reset"}];
    if (_locked) [self unlockPointer];
    _captured = _locked = NO;
    _buttons = 0;
    memset(_keys, 0, sizeof(_keys));
    _wheelX = _wheelY = _dx = _dy = 0;
}
-(void)toggleMode {
    [self releaseInput];
    _relative = !_relative;
    [self.window makeFirstResponder:self];
}
-(void)key:(unsigned)key down:(BOOL)down {
    NSString *code = keyCode(key);
    if (!code || _keys[key] == down) return;
    _keys[key] = down;
    [self send:@{@"type":@"key", @"code":code, @"down":@(down)}];
}
-(void)syncHeldModifiers:(NSEventModifierFlags)flags {
    _capsLock = (flags & NSEventModifierFlagCapsLock) != 0;
    // A modifier can already be held when a click transfers input to the game.
    for (unsigned key = 0x36; key <= 0x3e; key++) {
        if (flags & modifierMask(key)) [self key:key down:YES];
    }
}
-(void)modifierChanged:(NSEvent *)e {
    unsigned key = e.keyCode;
    if (key == 0x39) {
        // AppKit reports the latched state. Send one tap per toggle to the host.
        BOOL on = (e.modifierFlags & NSEventModifierFlagCapsLock) != 0;
        if (_capsLock != on) {
            _capsLock = on;
            [self key:key down:YES];
            [self key:key down:NO];
        }
        return;
    }
    NSUInteger mask = modifierMask(key), family = modifierFamily(key);
    if (!mask) return;
    // External keyboards and generated events can omit device bits. When bits
    // exist, each side has independent up/down state even if both are held.
    NSEventModifierFlags flags = e.modifierFlags;
    NSUInteger both = 0;
    for (unsigned k=0x36; k<=0x3e; k++) if (modifierFamily(k) == family) both |= modifierMask(k);
    BOOL down = (flags & both) ? (flags & mask) != 0 : (flags & family) && !_keys[key];
    [self key:key down:down];
}
-(BOOL)handleLocalEvent:(NSEvent *)e {
    NSWindow *w = self.window;
    if (!w || !w.isKeyWindow || (e.window ? e.window != w : NSApp.keyWindow != w)) return NO;
    if (e.type == NSEventTypeMouseMoved || e.type == NSEventTypeLeftMouseDragged ||
        e.type == NSEventTypeRightMouseDragged || e.type == NSEventTypeOtherMouseDragged) {
        if (!_locked) return NO;
        [self relativeMotion:e];
        return YES;
    }
    unsigned key = e.keyCode;
    if (e.type == NSEventTypeKeyUp && key < 128 && _localKeys[key]) {
        _localKeys[key] = NO;
        return YES;
    }
    if (w.firstResponder != self) return NO;
    if (e.type == NSEventTypeKeyDown) {
        if (key < 128) {
            if (e.isARepeat && _localKeys[key]) return YES;
            // A local shortcut can lose its key-up while focus is elsewhere.
            if (!e.isARepeat) _localKeys[key] = NO;
        }
        NSEventModifierFlags chord = e.modifierFlags & (NSEventModifierFlagCommand | NSEventModifierFlagControl |
            NSEventModifierFlagShift | NSEventModifierFlagOption);
        BOOL release = key == 0x35 && _captured && chord == NSEventModifierFlagShift;
        BOOL full = key == 0x03 && chord == (NSEventModifierFlagControl | NSEventModifierFlagCommand);
        BOOL mode = key == 0x2e && chord == (NSEventModifierFlagCommand | NSEventModifierFlagShift);
        if (release || full || mode) {
            _localKeys[key] = YES;
            if (!e.isARepeat) {
                if (mode) [self toggleMode];
                else {
                    [self releaseInput];
                    if (full) [w toggleFullScreen:self];
                }
            }
            return YES;
        }
    }
    if (!_captured || !_granted) return NO;
    // The local monitor runs before menu key equivalents, text input and
    // full-screen Escape handling. Command key-up also reaches this path.
    if (e.type == NSEventTypeFlagsChanged) [self modifierChanged:e];
    else if (e.type == NSEventTypeKeyUp || !e.isARepeat) [self key:key down:e.type == NSEventTypeKeyDown];
    else if (key < 128 && _keys[key])
        [self send:@{@"type":@"key", @"code":keyCode(key), @"down":@YES, @"repeat":@YES}];
    return YES;
}
-(BOOL)point:(NSEvent *)e clamp:(BOOL)clamp x:(double *)x y:(double *)y {
    CGRect box = NuvVideoRect(self.bounds.size, [self.inputSink inputVideoSize]);
    if (CGRectIsEmpty(box)) return NO;
    NSPoint pos = [self convertPoint:e.locationInWindow fromView:nil];
    if (!clamp && !CGRectContainsPoint(box, pos)) return NO;
    *x = fmax(0, fmin(1, (pos.x - box.origin.x) / box.size.width));
    *y = fmax(0, fmin(1, (pos.y - box.origin.y) / box.size.height));
    return YES;
}
-(BOOL)position:(NSEvent *)e {
    if (!_captured || !_granted || !self.window.isKeyWindow) return NO;
    if (_locked) return YES;
    double x, y;
    if (![self point:e clamp:_buttons != 0 x:&x y:&y]) return NO;
    [self send:@{@"type":@"move", @"x":@(x), @"y":@(y)}];
    return YES;
}
-(void)flushMotion {
    while (fabs(_dx) >= 1 || fabs(_dy) >= 1) {
        int dx = (int)fmax(-32767, fmin(32767, _dx)), dy = (int)fmax(-32767, fmin(32767, _dy));
        [self.inputSink sendInputEvent:@{@"type":@"relative", @"dx":@(dx), @"dy":@(dy)}];
        _dx -= dx; _dy -= dy;
    }
}
-(void)relativeMotion:(NSEvent *)e {
    // AppKit applies the local tracking speed. Retain fractions for trackpads.
    _dx += e.deltaX;
    _dy += e.deltaY;
    [self flushMotion];
}
-(void)mouseMoved:(NSEvent *)e { [self position:e]; }
-(void)mouseDragged:(NSEvent *)e { [self mouseMoved:e]; }
-(void)rightMouseDragged:(NSEvent *)e { [self mouseMoved:e]; }
-(void)otherMouseDragged:(NSEvent *)e { [self mouseMoved:e]; }
-(void)button:(int)button down:(BOOL)down event:(NSEvent *)e {
    if (!_captured) {
        if (button != 0 || !down || !_granted || !self.window.isKeyWindow) return;
        double x, y;
        if (![self point:e clamp:NO x:&x y:&y] || ![self.window makeFirstResponder:self]) return;
        if (_relative) {
            if (![self lockPointer]) {
                [self.inputSink inputNotice:@"Could not capture the mouse. Press ⌘⇧M to switch to pointer mode."];
                return;
            }
            _locked = YES;
        }
        _captured = YES;
        [self syncHeldModifiers:e.modifierFlags];
        if (_locked) {
            [self send:@{@"type":@"relative", @"dx":@0, @"dy":@0}];
            return; // The capture click must not fire in the remote game.
        }
    }
    if (![self position:e]) return;
    unsigned bit = 1u << button;
    if (down == !!(_buttons & bit)) return;
    if (down) _buttons |= bit; else _buttons &= ~bit;
    [self send:@{@"type":@"button", @"button":@(button), @"down":@(down)}];
}
-(void)mouseDown:(NSEvent *)e { [self button:0 down:YES event:e]; }
-(void)mouseUp:(NSEvent *)e { [self button:0 down:NO event:e]; }
-(void)rightMouseDown:(NSEvent *)e { [self button:2 down:YES event:e]; }
-(void)rightMouseUp:(NSEvent *)e { [self button:2 down:NO event:e]; }
-(void)otherButton:(NSEvent *)e down:(BOOL)down {
    NSInteger native = e.buttonNumber;
    if (native >= 2 && native <= 4)
        [self button:native == 2 ? 1 : (int)native down:down event:e];
}
-(void)otherMouseDown:(NSEvent *)e { [self otherButton:e down:YES]; }
-(void)otherMouseUp:(NSEvent *)e { [self otherButton:e down:NO]; }
-(void)scrollWheel:(NSEvent *)e {
    if (![self position:e]) return;
    double scale = e.hasPreciseScrollingDeltas ? 1.0/80.0 : 1.0;
    _wheelX -= e.scrollingDeltaX * scale;
    _wheelY -= e.scrollingDeltaY * scale;
    while (fabs(_wheelX) >= 1 || fabs(_wheelY) >= 1) {
        int x = (int)fmax(-273, fmin(273, _wheelX)), y = (int)fmax(-273, fmin(273, _wheelY));
        [self send:@{@"type":@"wheel", @"x":@(x), @"y":@(y)}];
        _wheelX -= x; _wheelY -= y;
    }
}
@end

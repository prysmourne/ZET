// Exercise the public native player bridge with two separate Metal windows.
#import "../Player.h"
#import "../GameInput.h"

#define CHECK(expr) do { if (!(expr)) { fprintf(stderr, "line %d: %s\n", __LINE__, #expr); exit(1); } } while (0)

static void event(void *context, int kind, const char *message __attribute__((unused)),
                  const char *grant __attribute__((unused))) {
    if (kind == NuvClosed) (*(int *)context)++;
}

static void pump(void) {
    __block BOOL flushed = NO;
    dispatch_async(dispatch_get_main_queue(), ^{ flushed = YES; });
    while (!flushed) [NSRunLoop.mainRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.01]];
}

static NSWindow *window(NSString *name) {
    for (NSWindow *w in NSApp.windows) if ([w.title isEqual:name]) return w;
    return nil;
}

static NSTextField *label(NSWindow *window) {
    [window.contentView layoutSubtreeIfNeeded];
    for (NSView *sub in window.contentView.subviews)
        for (NSView *field in sub.subviews)
            if ([field isKindOfClass:NSTextField.class]) return (NSTextField *)field;
    return nil;
}

static void debug(void *player, NSString *text) {
    NSData *bytes = [text dataUsingEncoding:NSUTF8StringEncoding];
    nuv_player_set_debug_info(player, bytes.bytes, bytes.length);
    pump();
}

static BOOL fitsOneLine(NSTextField *label, NSString *field) {
    NSRange characters = [label.stringValue rangeOfString:field];
    CHECK(characters.location != NSNotFound);
    NSTextStorage *storage = [[NSTextStorage alloc] initWithString:label.stringValue
        attributes:@{NSFontAttributeName:label.font}];
    NSLayoutManager *layout = [NSLayoutManager new];
    NSRect bounds = [label.cell titleRectForBounds:label.bounds];
    NSTextContainer *container = [[NSTextContainer alloc] initWithContainerSize:NSMakeSize(NSWidth(bounds), CGFLOAT_MAX)];
    container.lineFragmentPadding = 0;
    [layout addTextContainer:container];
    [storage addLayoutManager:layout];
    [layout ensureLayoutForTextContainer:container];
    NSRange glyphs = [layout glyphRangeForCharacterRange:characters actualCharacterRange:NULL], line;
    [layout lineFragmentRectForGlyphAtIndex:glyphs.location effectiveRange:&line];
    return NSMaxRange(glyphs) <= NSMaxRange(line);
}

int main(void) { @autoreleasepool {
    [NSApplication sharedApplication];
    int closedA = 0, closedB = 0;
    void *a = nuv_player_create(&closedA, event, true, "Debug A", false);
    void *b = nuv_player_create(&closedB, event, true, "Debug B", false);
    CHECK(a && b);
    NSWindow *wa = window(@"Debug A"), *wb = window(@"Debug B");
    CHECK(wa && wb && !label(wa) && !label(wb));
    CHECK([wa.firstResponder isKindOfClass:NuvSurface.class] && wa.firstResponder != wb.firstResponder);
    NSString *metrics = @"Resolution 3420 × 2148  ·  Target 60.0 FPS  ·  Host capture 46.0 FPS  ·  "
        "Windows capture Standard interval  ·  Encoded 46.0 FPS  ·  Displayed 45.0 FPS  ·  RTT 8.3 ms  ·  "
        "Decode time 2.5 ms  ·  Video received 1.16 Mbit/s  ·  Encoder target 2.50 Mbit/s  ·  "
        "Computer audio Opus stereo  ·  Recovered by FEC 0\nClick to control · ⌘⇧M switches mouse mode · Shift+Esc releases";
    debug(a, metrics);
    CHECK([label(wa).superview.accessibilityValue isEqual:metrics] && !label(wb));
    debug(b, @"Resolution 1280 × 720  ·  RTT 2.0 ms");
    CHECK([label(wb).stringValue containsString:@"1280"] && [label(wa).superview.accessibilityValue isEqual:metrics]);
    CGFloat wide = label(wa).frame.size.height;
    [wa setContentSize:NSMakeSize(380, 300)];
    NSTextField *narrow = label(wa);
    CGFloat height = NSHeight(narrow.bounds);
    NSSize needed = [narrow.cell cellSizeForBounds:NSMakeRect(0, 0, NSWidth(narrow.bounds), CGFLOAT_MAX)];
    CHECK(height > wide && height + 1 >= needed.height);
    CHECK(NSContainsRect(wa.contentView.bounds, narrow.superview.frame));
    CHECK(NSMaxY(narrow.superview.frame) == NSMaxY(wa.contentView.safeAreaRect));
    NSPoint point = [narrow convertPoint:NSMakePoint(5, 5) toView:wa.contentView.superview];
    NSView *surface = [wa.contentView hitTest:point];
    CHECK([surface isKindOfClass:NuvSurface.class] && NSEqualRects(surface.frame, wa.contentView.bounds));
    CHECK(wa.firstResponder == surface);
    NSString *longError = @"Computer audio Audio output could not start because the selected device was unplugged";
    NSString *checkWrap = [NSString stringWithFormat:@"Target 60.0 FPS  ·  Video received 1.16 Mbit/s  ·  Recovered by FEC 0  ·  %@\nClick to control", longError];
    debug(a, checkWrap);
    for (NSNumber *width in @[@240, @380, @960]) {
        [wa setContentSize:NSMakeSize(width.doubleValue, 480)];
        NSTextField *wrapped = label(wa);
        CHECK(fitsOneLine(wrapped, @"Video received 1.16 Mbit/s"));
        CHECK(fitsOneLine(wrapped, @"Recovered by FEC 0"));
        CHECK([wrapped.superview.accessibilityValue isEqual:checkWrap]);
        if (width.doubleValue == 240.) CHECK(!fitsOneLine(wrapped, longError));
    }
    debug(a, nil);
    CHECK(!label(wa) && label(wb));
    debug(a, @"RTT 1.0 ms");
    CHECK([label(wa).stringValue isEqual:@"RTT 1.0 ms"]);
    [wa close];
    CHECK(closedA == 1 && closedB == 0 && label(wb));
    nuv_player_destroy(a);
    debug(b, @"RTT 3.0 ms");
    CHECK(closedB == 0 && [label(wb).stringValue isEqual:@"RTT 3.0 ms"]);
    nuv_player_destroy(b);
    puts("AppKit stream diagnostics passed: two independent windows, wrapping, hit testing, toggling and close.");
    return 0;
} }

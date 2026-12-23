// A separate executable gives AppKit the process main thread. Exercise the
// production view without requiring a particular keyboard source to be active.
#import "../../src/overlay/macos/input.m"
#include <assert.h>
#include <string.h>

static unsigned last, count;
static void receive(const void *context, NSWindow *window, unsigned kind, const char *bytes,
                    NSUInteger length, NSRange selected, NSRange replacement) {
    last = kind;
    ++count;
    if (kind == DDMark && count == 1) {
        assert(length == strlen("ni") && !memcmp(bytes, "ni", length));
        assert(NSEqualRanges(selected, NSMakeRange(2, 0)));
        assert(NSEqualRanges(replacement, NSMakeRange(1, 2)));
        deskdive_input_sync(window, "anib", 4, NSMakeRange(1, 2), NSMakeRange(3, 0));
    } else if (kind == DDMark) {
        assert(length == strlen("かな") && !memcmp(bytes, "かな", length));
        assert(NSEqualRanges(selected, NSMakeRange(0, 2)));
        assert(NSEqualRanges(replacement, NSMakeRange(1, 1)));
        deskdive_input_sync(window, "aかなb", strlen("aかなb"), NSMakeRange(1, 2), NSMakeRange(1, 2));
    } else if (kind == DDInsert) {
        assert(length == strlen("你") && !memcmp(bytes, "你", length));
        assert(replacement.location == NSNotFound);
        deskdive_input_sync(window, "a你b", strlen("a你b"), unspecified, NSMakeRange(2, 0));
    } else if (kind == DDCancel) {
        deskdive_input_sync(window, "a你b", strlen("a你b"), unspecified, NSMakeRange(2, 0));
    }
}

static NSRect firstRect(id view, NSRange range, NSRange *actual) {
    SEL selector = @selector(firstRectForCharacterRange:actualRange:);
#if defined(__x86_64__)
    NSRect result;
    ((void (*)(NSRect *, id, SEL, NSRange, NSRange *))objc_msgSend_stret)(
        &result, view, selector, range, actual);
    return result;
#else
    return ((NSRect (*)(id, SEL, NSRange, NSRange *))objc_msgSend)(view, selector, range, actual);
#endif
}

int main(void) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(100, 80, 400, 44)
            styleMask:NSWindowStyleMaskBorderless backing:NSBackingStoreBuffered defer:NO];
        deskdive_input_install(window, NULL, receive);
        DeskDiveInputView *view = (DeskDiveInputView *)window.contentView;
        assert([view conformsToProtocol:@protocol(NSTextInputClient)]);
        assert(deskdive_input_focus(window, true, false));

        deskdive_input_sync(window, "a😀b", strlen("a😀b"), unspecified, NSMakeRange(4, 0));
        NSRange actual;
        NSAttributedString *pair = [view attributedSubstringForProposedRange:NSMakeRange(1, 2)
                                                                actualRange:&actual];
        assert([pair.string isEqualToString:@"😀"] && actual.length == 2);
        assert(![view attributedSubstringForProposedRange:NSMakeRange(1, 1) actualRange:&actual]);
        assert(actual.location == NSNotFound);
        [view setMarkedText:[[NSAttributedString alloc] initWithString:@"ni"]
              selectedRange:NSMakeRange(2, 0) replacementRange:NSMakeRange(1, 2)];
        assert(view.hasMarkedText && last == DDMark);
        // Let AppKit dispatch pending input-context work while the conversion
        // is paused. No candidate has been accepted and Return is not pending.
        [NSRunLoop.currentRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.2]];
        assert(count == 1 && view.hasMarkedText && [view->document isEqualToString:@"anib"]);
        NSRange mark = ((NSRange (*)(id, SEL))objc_msgSend)(view, @selector(markedRange));
        assert(NSEqualRanges(mark, NSMakeRange(1, 2)));
        NSRect local = NSMakeRect(42, 12, 0, 20);
        deskdive_input_anchor(window, local);
        NSRect screen = firstRect(view, view.selectedRange, &actual);
        assert(NSEqualRects(screen, [window convertRectToScreen:local]));
        assert(NSEqualRanges(actual, NSMakeRange(3, 0)));
        [window setFrameOrigin:NSMakePoint(-180, 190)];
        assert(NSEqualRects(firstRect(view, view.selectedRange, NULL), [window convertRectToScreen:local]));

        assert(deskdive_input_focus(window, false, false));
        [view unmarkText];
        [view insertText:@"stale" replacementRange:unspecified];
        assert(count == 1 && view.hasMarkedText);
        assert(NSEqualRects(firstRect(view, view.selectedRange, NULL), NSZeroRect));
        assert(deskdive_input_focus(window, true, false));
        assert(NSEqualRanges(view.markedRange, mark));
        [view insertText:@"你" replacementRange:unspecified];
        [view unmarkText];
        assert(count == 2 && last == DDInsert && !view.hasMarkedText);
        [view doCommandBySelector:@selector(insertNewline:)];
        assert(count == 3 && last == DDEnter);

        [view setMarkedText:@"かな" selectedRange:NSMakeRange(0, 2) replacementRange:NSMakeRange(1, 1)];
        assert(view.hasMarkedText && NSEqualRanges(view.selectedRange, NSMakeRange(1, 2)));
        NSEvent *escape = [NSEvent keyEventWithType:NSEventTypeKeyDown location:NSZeroPoint
            modifierFlags:0 timestamp:0 windowNumber:window.windowNumber context:nil
            characters:@"\033" charactersIgnoringModifiers:@"\033" isARepeat:NO keyCode:53];
        [view keyDown:escape];
        [view unmarkText];
        assert(count == 5 && last == DDCancel && !view.hasMarkedText);
        assert([view->document isEqualToString:@"a你b"]);

        // Permanent blur occurs *during* a second conversion. Ignore tardy
        // callbacks from the old context even after discardMarkedText returns.
        [view setMarkedText:@"かな" selectedRange:NSMakeRange(0, 2) replacementRange:NSMakeRange(1, 1)];
        assert(count == 6 && last == DDMark && view.hasMarkedText);
        assert(deskdive_input_focus(window, false, true));
        [view insertText:@"仮名" replacementRange:unspecified];
        [view unmarkText];
        [view setMarkedText:@"late" selectedRange:NSMakeRange(4, 0) replacementRange:unspecified];
        [NSRunLoop.currentRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.05]];
        assert(count == 6 && !view.hasMarkedText && !view->document.length);
        assert(NSEqualRanges(view.selectedRange, NSMakeRange(0, 0)));
        assert(NSEqualRanges(view.markedRange, unspecified));
        assert(deskdive_input_focus(window, true, false));
        [view unmarkText];
        assert(count == 6 && !view.hasMarkedText && window.firstResponder == view);
    }
    return 0;
}

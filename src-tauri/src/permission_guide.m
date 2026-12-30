#import <AppKit/AppKit.h>

// A transparent hit target over the web icon. The original drag event belongs
// to this view, even on the first click while System Settings is active.
@interface RekkDragSource : NSView <NSDraggingSource>
@end

@implementation RekkDragSource
- (BOOL)acceptsFirstMouse:(NSEvent *)event { return YES; }

// Consume the press so WKWebView cannot start a second drag.
- (void)mouseDown:(NSEvent *)event {}

- (void)resetCursorRects {
    [self addCursorRect:self.bounds cursor:NSCursor.openHandCursor];
}

- (void)mouseDragged:(NSEvent *)event {
    NSURL *bundle = NSBundle.mainBundle.bundleURL;
    if (![bundle.pathExtension isEqualToString:@"app"]) return;
    NSDraggingItem *item = [[NSDraggingItem alloc] initWithPasteboardWriter:bundle];
    [item setDraggingFrame:self.bounds contents:NSApp.applicationIconImage];
    [self beginDraggingSessionWithItems:@[item] event:event source:self];
}

- (NSDragOperation)draggingSession:(NSDraggingSession *)session
    sourceOperationMaskForDraggingContext:(NSDraggingContext)context {
    return context == NSDraggingContextOutsideApplication ? NSDragOperationCopy : NSDragOperationNone;
}
@end

void rekk_set_drag_icon(void *handle, double x, double y, double width, double height) {
    NSView *webview = (__bridge NSView *)handle;
    RekkDragSource *icon = nil;
    for (NSView *child in webview.subviews) {
        if ([child isKindOfClass:RekkDragSource.class]) {
            icon = (RekkDragSource *)child;
            break;
        }
    }
    if (width <= 0 || height <= 0) {
        [icon removeFromSuperview];
        return;
    }
    if (!webview.isFlipped) y = NSHeight(webview.bounds) - y - height;
    if (!icon) {
        icon = [RekkDragSource new];
        [webview addSubview:icon];
    }
    icon.frame = NSMakeRect(x, y, width, height);
    [webview.window invalidateCursorRectsForView:icon];
}

// Window bounds are in Quartz coordinates. AppKit measures y from the bottom
// of the primary screen, even for displays above it.
static NSRect settingsFrame(void) {
    NSRunningApplication *settings =
        [NSRunningApplication runningApplicationsWithBundleIdentifier:@"com.apple.systempreferences"].firstObject;
    if (!settings) return NSZeroRect;
    NSArray *windows = CFBridgingRelease(CGWindowListCopyWindowInfo(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
    for (NSDictionary *window in windows) {
        if ([window[(id)kCGWindowOwnerPID] intValue] != settings.processIdentifier ||
            [window[(id)kCGWindowLayer] intValue] != 0) continue;
        CGRect rect;
        if (CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)window[(id)kCGWindowBounds], &rect)
            && rect.size.width > 300 && rect.size.height > 300) {
            rect.origin.y = NSMaxY(NSScreen.screens.firstObject.frame) - NSMaxY(rect);
            return rect;
        }
    }
    return NSZeroRect;
}

static void placeGuide(NSWindow *guide, int attempts, NSPoint origin) {
    if (!guide.visible || !NSEqualPoints(origin, guide.frame.origin)) return;
    NSRect settings = settingsFrame();
    if (NSIsEmptyRect(settings) && attempts > 0) {
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 200 * NSEC_PER_MSEC), dispatch_get_main_queue(), ^{
            placeGuide(guide, attempts - 1, origin);
        });
        return;
    }
    NSRect area = guide.screen.visibleFrame;
    for (NSScreen *screen in NSScreen.screens) {
        if (NSPointInRect(NSMakePoint(NSMidX(settings), NSMidY(settings)), screen.frame)) {
            area = screen.visibleFrame;
            break;
        }
    }
    NSSize size = guide.frame.size;
    CGFloat left = NSMinX(settings) - size.width - 12;
    CGFloat right = NSMaxX(settings) + 12;
    CGFloat x = left >= NSMinX(area) ? left : right;
    if (NSIsEmptyRect(settings) || x + size.width > NSMaxX(area)) x = NSMinX(area) + 8;
    CGFloat y = NSIsEmptyRect(settings) ? NSMidY(area) - size.height / 2 : NSMaxY(settings) - size.height;
    [guide setFrameOrigin:NSMakePoint(x, MAX(NSMinY(area), MIN(y, NSMaxY(area) - size.height)))];
}

void rekk_position_guide(void *handle) {
    NSWindow *guide = ((__bridge NSView *)handle).window;
    // System Settings may take several seconds to appear on a cold launch.
    placeGuide(guide, 30, guide.frame.origin);
}

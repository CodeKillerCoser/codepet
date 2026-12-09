#import <AppKit/AppKit.h>

extern bool cp_main_window_toolbar_anchor(NSWindow *, double *, double *);

int main(void) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        NSWindowStyleMask mask = NSWindowStyleMaskTitled | NSWindowStyleMaskResizable |
            NSWindowStyleMaskClosable | NSWindowStyleMaskFullSizeContentView;
        NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(80, 80, 980, 700)
            styleMask:mask backing:NSBackingStoreBuffered defer:NO];
        window.titlebarAppearsTransparent = YES;
        for (int i = 0; i < 1000; i++) {
            @autoreleasepool {
                [window setContentSize:NSMakeSize(820 + (i % 5) * 40, 600 + (i % 3) * 50)];
                double left, centerY;
                if (!cp_main_window_toolbar_anchor(window, &left, &centerY)) return 1;
                NSButton *button = [window standardWindowButton:NSWindowZoomButton];
                NSView *content = window.contentView;
                NSRect rect = [button.superview convertRect:button.frame toView:content];
                double expectedY = content.isFlipped
                    ? NSMidY(rect) - NSMinY(content.bounds)
                    : NSMaxY(content.bounds) - NSMidY(rect);
                if (fabs(left - NSMaxX(rect) - 12) > 0.01 || fabs(centerY - expectedY) > 0.01) {
                    fprintf(stderr, "Invalid toolbar anchor at resize %d\n", i);
                    return 2;
                }
            }
        }
    }
    puts("1000 AppKit toolbar anchor checks passed");
    return 0;
}

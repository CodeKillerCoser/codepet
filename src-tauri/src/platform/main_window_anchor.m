#import <AppKit/AppKit.h>

#if __has_feature(objc_arc)
#error "Compile this borrowed window geometry query without ARC"
#endif

// The caller runs on the main thread and keeps the window alive. Only the
// numeric geometry crosses the FFI boundary. Both getters lend views owned
// by the window; this non-ARC routine never retains or releases either view.
bool cp_main_window_toolbar_anchor(NSWindow *window, double *left, double *centerY) {
    NSView *content = window.contentView;
    NSButton *button = [window standardWindowButton:NSWindowZoomButton];
    if (!content || !button || button.window != window || content.window != window) {
        return false;
    }
    NSRect rect = [button convertRect:button.bounds toView:content];
    *left = NSMaxX(rect) + 12.0;
    *centerY = content.isFlipped
        ? NSMidY(rect) - NSMinY(content.bounds)
        : NSMaxY(content.bounds) - NSMidY(rect);
    return true;
}

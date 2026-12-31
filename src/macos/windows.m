// Window management, as Rectangle's: the window in front (its app's
// focused one, not a floating panel), where it is, moving and sizing it
// (Accessibility), full screen, and the screens' room (less the menu bar
// and the Dock). Points from the main screen's top left, y down.

#import <AppKit/AppKit.h>
#include <dlfcn.h>
#include <stdatomic.h>
#import <ApplicationServices/ApplicationServices.h>

// The front app's window to move, retained (NULL if none): its focused
// one, or its main one if that's a panel (Quick Open's, say).
static AXUIElementRef front_window(pid_t *pid_out) {
    NSRunningApplication *front = NSWorkspace.sharedWorkspace.frontmostApplication;
    if (!front) {
        return NULL;
    }
    pid_t pid = front.processIdentifier;
    if (pid_out) {
        *pid_out = pid;
    }
    AXUIElementRef app = AXUIElementCreateApplication(pid);
    AXUIElementRef window = NULL;
    for (NSString *name in @[(__bridge NSString *)kAXFocusedWindowAttribute, (__bridge NSString *)kAXMainWindowAttribute]) {
        CFStringRef attribute = (__bridge CFStringRef)name;
        CFTypeRef value = NULL;
        if (AXUIElementCopyAttributeValue(app, attribute, &value) != kAXErrorSuccess || !value) {
            continue;
        }
        CFTypeRef subrole = NULL;
        AXUIElementCopyAttributeValue(value, kAXSubroleAttribute, &subrole);
        bool panel = subrole && (CFEqual(subrole, kAXFloatingWindowSubrole) || CFEqual(subrole, kAXSystemFloatingWindowSubrole));
        if (subrole) {
            CFRelease(subrole);
        }
        if (!panel) {
            window = (AXUIElementRef)value;
            break;
        }
        CFRelease(value);
    }
    CFRelease(app);
    return window;
}

// This app's window in front (not a panel: Quick Open's), for moving its
// own windows without Accessibility (see `nf_window_set`).
static NSWindow *own_window(void) {
    NSWindow *window = NSApp.keyWindow;
    if (!window || [window isKindOfClass:NSPanel.class]) {
        window = NSApp.mainWindow;
    }
    if (!window || [window isKindOfClass:NSPanel.class]) {
        window = nil;
        for (NSWindow *w in NSApp.orderedWindows) {
            if (w.isVisible && ![w isKindOfClass:NSPanel.class] && (w.styleMask & NSWindowStyleMaskTitled)) {
                window = w;
                break;
            }
        }
    }
    return window;
}

static bool frame_of(AXUIElementRef window, double *x, double *y, double *w, double *h) {
    CFTypeRef position = NULL, size = NULL;
    CGPoint p;
    CGSize s;
    bool ok = AXUIElementCopyAttributeValue(window, kAXPositionAttribute, &position) == kAXErrorSuccess
        && AXUIElementCopyAttributeValue(window, kAXSizeAttribute, &size) == kAXErrorSuccess
        && AXValueGetValue(position, kAXValueCGPointType, &p) && AXValueGetValue(size, kAXValueCGSizeType, &s);
    if (position) {
        CFRelease(position);
    }
    if (size) {
        CFRelease(size);
    }
    if (ok) {
        *x = p.x, *y = p.y, *w = s.width, *h = s.height;
    }
    return ok;
}

// The window in front: where it is, its app, and a key for it (the same
// while it's open). False if there's none (or no Accessibility).
bool nf_window_get(double *x, double *y, double *w, double *h, int32_t *pid, uint64_t *key) {
    @autoreleasepool {
        pid_t owner = 0;
        AXUIElementRef window = front_window(&owner);
        if (!window) {
            return false;
        }
        bool ok = frame_of(window, x, y, w, h);
        *pid = owner;
        *key = (uint64_t)CFHash(window) ^ ((uint64_t)owner << 32);
        CFRelease(window);
        return ok;
    }
}

static void set_frame(AXUIElementRef window, CGRect frame) {
    CGPoint p = frame.origin;
    CGSize s = frame.size;
    AXValueRef position = AXValueCreate(kAXValueCGPointType, &p);
    AXValueRef size = AXValueCreate(kAXValueCGSizeType, &s);
    // (Size, place, size: a window too big for where it's going is sized
    // first, and one stopped at a screen's edge is sized again.)
    AXUIElementSetAttributeValue(window, kAXSizeAttribute, size);
    AXUIElementSetAttributeValue(window, kAXPositionAttribute, position);
    AXUIElementSetAttributeValue(window, kAXSizeAttribute, size);
    CFRelease(position);
    CFRelease(size);
}

// Move and size the window in front. Its app's "enhanced user interface"
// (on with VoiceOver, and in some apps) animates and fights it: off
// meanwhile, as Rectangle does.
bool nf_window_set(double x, double y, double w, double h) {
    @autoreleasepool {
        // One of this app's own: AppKit moves it, once the shortcut's been
        // handled. (Through Accessibility it'd be resized there and then, in
        // the middle of GPUI's handling it, which misses the resize and
        // draws at the old size.)
        if (NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier == getpid()) {
            dispatch_async(dispatch_get_main_queue(), ^{
                NSWindow *window = own_window();
                CGFloat top = NSScreen.screens.firstObject.frame.size.height;
                [window setFrame:NSMakeRect(x, top - y - h, w, h) display:YES animate:NO];
            });
            return true;
        }
        pid_t pid = 0;
        AXUIElementRef window = front_window(&pid);
        if (!window) {
            return false;
        }
        AXUIElementRef app = AXUIElementCreateApplication(pid);
        CFTypeRef enhanced = NULL;
        AXUIElementCopyAttributeValue(app, CFSTR("AXEnhancedUserInterface"), &enhanced);
        bool was = enhanced && CFBooleanGetValue(enhanced);
        if (enhanced) {
            CFRelease(enhanced);
        }
        if (was) {
            AXUIElementSetAttributeValue(app, CFSTR("AXEnhancedUserInterface"), kCFBooleanFalse);
        }
        set_frame(window, CGRectMake(x, y, w, h));
        if (was) {
            AXUIElementSetAttributeValue(app, CFSTR("AXEnhancedUserInterface"), kCFBooleanTrue);
        }
        CFRelease(app);
        CFRelease(window);
        return true;
    }
}

// The window in front, into full screen or out of it.
bool nf_window_full_screen(void) {
    @autoreleasepool {
        if (NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier == getpid()) {
            dispatch_async(dispatch_get_main_queue(), ^{
                [own_window() toggleFullScreen:nil];
            });
            return true;
        }
        AXUIElementRef window = front_window(NULL);
        if (!window) {
            return false;
        }
        CFTypeRef full = NULL;
        AXUIElementCopyAttributeValue(window, CFSTR("AXFullScreen"), &full);
        bool now = full && CFBooleanGetValue(full);
        if (full) {
            CFRelease(full);
        }
        AXError error = AXUIElementSetAttributeValue(window, CFSTR("AXFullScreen"), now ? kCFBooleanFalse : kCFBooleanTrue);
        CFRelease(window);
        return error == kAXErrorSuccess;
    }
}

// The screens: for each, the room windows have (its visible frame) and
// all of it, 8 numbers (x, y, w, h twice) into `out`. How many.
int32_t nf_screens(double *out, int32_t max) {
    @autoreleasepool {
        NSArray<NSScreen *> *screens = NSScreen.screens;
        CGFloat top = screens.firstObject.frame.size.height;
        int32_t n = 0;
        for (NSScreen *screen in screens) {
            if (n >= max) {
                break;
            }
            NSRect v = screen.visibleFrame, f = screen.frame;
            double *o = out + n * 8;
            o[0] = v.origin.x, o[1] = top - NSMaxY(v), o[2] = v.size.width, o[3] = v.size.height;
            o[4] = f.origin.x, o[5] = top - NSMaxY(f), o[6] = f.size.width, o[7] = f.size.height;
            n++;
        }
        return n;
    }
}

// The text selected in an app (its focused element's, through
// Accessibility), if it says: NULL if none, or it doesn't (some apps don't:
// then copying is the way). Malloc'd.
char *nf_selected_text(int32_t pid) {
    @autoreleasepool {
        if (pid <= 0 || !AXIsProcessTrusted()) return NULL;
        AXUIElementRef app = AXUIElementCreateApplication(pid);
        AXUIElementSetMessagingTimeout(app, 0.3);
        CFTypeRef focused = NULL;
        char *out = NULL;
        if (AXUIElementCopyAttributeValue(app, kAXFocusedUIElementAttribute, &focused) == kAXErrorSuccess && focused) {
            AXUIElementSetMessagingTimeout(focused, 0.3);
            CFTypeRef text = NULL;
            if (AXUIElementCopyAttributeValue(focused, kAXSelectedTextAttribute, &text) == kAXErrorSuccess && text) {
                if (CFGetTypeID(text) == CFStringGetTypeID() && CFStringGetLength(text) > 0) {
                    out = strdup([(__bridge NSString *)text UTF8String]);
                }
                CFRelease(text);
            }
            CFRelease(focused);
        }
        CFRelease(app);
        return out;
    }
}

// The app in front (its pid), as it is now.
int32_t nf_front_pid(void) {
    return NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier;
}

// A window's number, as the window server knows it (private, but what
// every window switcher uses to match Accessibility's windows to it).
extern AXError _AXUIElementGetWindow(AXUIElementRef element, CGWindowID *out);

// What each app last said its windows are (by pid: {"id", "title",
// "minimized"}), when it did, and those being asked now. (All with `said`
// locked.)
static NSCondition *said;
static NSMutableDictionary<NSNumber *, NSArray<NSDictionary *> *> *saidWindows;
static NSMutableDictionary<NSNumber *, NSNumber *> *saidAt;
static NSMutableSet<NSNumber *> *asking;

// Ask an app: nil if it doesn't answer (it's busy, or stuck).
static NSArray<NSDictionary *> *ask_windows(pid_t pid) {
    AXUIElementRef element = AXUIElementCreateApplication(pid);
    AXUIElementSetMessagingTimeout(element, 0.25);
    CFTypeRef windows = NULL;
    AXError error = AXUIElementCopyAttributeValue(element, kAXWindowsAttribute, &windows);
    CFRelease(element);
    if (error == kAXErrorCannotComplete) return nil;
    if (error != kAXErrorSuccess || !windows) return @[];
    NSMutableArray *out = [NSMutableArray array];
    for (id item in (__bridge NSArray *)windows) {
        AXUIElementRef window = (__bridge AXUIElementRef)item;
        CFTypeRef subrole = NULL, title = NULL, minimized = NULL;
        AXUIElementCopyAttributeValue(window, kAXSubroleAttribute, &subrole);
        AXUIElementCopyAttributeValue(window, kAXMinimizedAttribute, &minimized);
        bool away = minimized && CFEqual(minimized, kCFBooleanTrue);
        if (minimized) CFRelease(minimized);
        // (Minimized, any window says it's a dialog.)
        bool standard = subrole && (CFEqual(subrole, kAXStandardWindowSubrole) || (away && CFEqual(subrole, kAXDialogSubrole)));
        if (subrole) CFRelease(subrole);
        CGWindowID number = 0;
        if (!standard || _AXUIElementGetWindow(window, &number) != kAXErrorSuccess || !number) continue;
        AXUIElementCopyAttributeValue(window, kAXTitleAttribute, &title);
        NSString *named = title && CFGetTypeID(title) == CFStringGetTypeID() ? (__bridge NSString *)title : @"";
        [out addObject:@{
            @"id" : @(number),
            @"title" : [named copy],
            @"minimized" : away ? @YES : @NO,
        }];
        if (title) CFRelease(title);
    }
    CFRelease(windows);
    return out;
}

// Ask them all at once (one that's being asked still isn't again).
static void ask_all(NSArray<NSNumber *> *pids) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
      saidWindows = [NSMutableDictionary dictionary];
      saidAt = [NSMutableDictionary dictionary];
      asking = [NSMutableSet set];
      said = [NSCondition new];
    });
    [said lock];
    // (Those that quit.)
    for (NSNumber *pid in saidWindows.allKeys) {
        if (![pids containsObject:pid]) [saidWindows removeObjectForKey:pid], [saidAt removeObjectForKey:pid];
    }
    for (NSNumber *pid in pids) {
        if ([asking containsObject:pid]) continue;
        [asking addObject:pid];
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INTERACTIVE, 0), ^{
          @autoreleasepool {
              NSArray *windows = ask_windows(pid.intValue);
              [said lock];
              [asking removeObject:pid];
              if (windows) saidWindows[pid] = windows;
              // (No answer: what it said before stands, if it ever did.)
              if (windows || !saidWindows[pid]) saidAt[pid] = @(CFAbsoluteTimeGetCurrent());
              [said broadcast];
              [said unlock];
          }
        });
    }
    [said unlock];
}

// What they've said since `start`; from one that takes longer than a moment
// (a game drawing, an app that's stuck), what it said the last time: those
// are put in `late`. (Only one that never said is waited for longer.)
static NSDictionary<NSNumber *, NSArray<NSDictionary *> *> *answers(NSArray<NSNumber *> *pids, CFAbsoluteTime start, NSMutableSet<NSNumber *> *late) {
    [said lock];
    while (true) {
        [late removeAllObjects];
        CFTimeInterval patience = 0.015;
        for (NSNumber *pid in pids) {
            if (saidAt[pid].doubleValue >= start) continue;
            [late addObject:pid];
            if (!saidAt[pid]) patience = 0.5;
        }
        if (!late.count || CFAbsoluteTimeGetCurrent() >= start + patience) break;
        [said waitUntilDate:[NSDate dateWithTimeIntervalSinceReferenceDate:start + patience]];
    }
    NSDictionary *out = [saidWindows copy];
    [said unlock];
    return out;
}

// F2's own, from AppKit on the main thread: asked through Accessibility, F2
// would answer itself on another (and turn its own accessibility on).
static NSArray<NSDictionary *> *own_windows(void) {
    NSMutableArray *out = [NSMutableArray array];
    for (NSWindow *w in NSApp.orderedWindows) {
        if ([w isKindOfClass:NSPanel.class] || !(w.styleMask & NSWindowStyleMaskTitled) || !(w.isVisible || w.isMiniaturized)) continue;
        [out addObject:@{
            @"pid" : @(getpid()),
            @"id" : @(w.windowNumber),
            @"title" : w.title ?: @"",
            @"app" : NSRunningApplication.currentApplication.localizedName ?: @"",
            @"path" : NSBundle.mainBundle.bundlePath ?: @"",
            @"minimized" : w.isMiniaturized ? @YES : @NO,
            @"hidden" : NSApp.isHidden ? @YES : @NO,
        }];
    }
    return out;
}

// Those looked up ahead, for the next `nf_windows`: else it'd wait for the
// main thread, busy opening the panel its list is for. On the main thread.
static _Atomic(CFTypeRef) ownAhead;

void nf_windows_ahead(void) {
    @autoreleasepool {
        CFTypeRef before = atomic_exchange(&ownAhead, CFBridgingRetain(own_windows()));
        if (before) CFRelease(before);
    }
}

static NSArray<NSDictionary *> *take_own(void) {
    NSArray *ahead = CFBridgingRelease(atomic_exchange(&ownAhead, NULL));
    // (Only in the app: a tool or a test has no NSApp, nor a main thread
    // that'd ever run this.)
    if (ahead || !NSApp) return ahead;
    if (NSThread.isMainThread) return own_windows();
    __block NSArray *out;
    dispatch_sync(dispatch_get_main_queue(), ^{ out = own_windows(); });
    return out;
}

// The windows that are up, on any desktop (desktops.m).
NSSet<NSNumber *> *nf_windows_up(void);

// Each app's windows (Accessibility's: not panels or sheets), front to
// back as they're stacked; then those minimized, or their app hidden, or
// on another desktop. JSON: [{"pid", "id", "title", "app", "path",
// "minimized", "hidden", "elsewhere", "w", "h"}] (malloc'd). NULL without
// Accessibility. Not on the main thread: it asks each app, and waits a
// little for them.
char *nf_windows(void) {
    @autoreleasepool {
        if (!AXIsProcessTrusted()) return NULL;
        CFAbsoluteTime start = CFAbsoluteTimeGetCurrent();
        NSMutableArray<NSRunningApplication *> *apps = [NSMutableArray array];
        NSMutableArray<NSNumber *> *pids = [NSMutableArray array];
        for (NSRunningApplication *app in NSWorkspace.sharedWorkspace.runningApplications) {
            if (app.activationPolicy != NSApplicationActivationPolicyRegular || app.terminated || app.processIdentifier == getpid()) continue;
            [apps addObject:app];
            [pids addObject:@(app.processIdentifier)];
        }
        ask_all(pids);
        // (Meanwhile: how far back each on-screen window is, and all the
        // window server has.)
        NSMutableDictionary<NSNumber *, NSNumber *> *depth = [NSMutableDictionary dictionary];
        CFArrayRef stacked = CGWindowListCopyWindowInfo(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID);
        if (stacked) {
            NSArray *list = (__bridge NSArray *)stacked;
            for (NSUInteger i = 0; i < list.count; i++) {
                NSDictionary *w = list[i];
                if ([w[(__bridge NSString *)kCGWindowLayer] intValue] == 0) depth[w[(__bridge NSString *)kCGWindowNumber]] = @(i);
            }
            CFRelease(stacked);
        }
        NSMutableArray<NSDictionary *> *found = [NSMutableArray array];
        NSArray<NSDictionary *> *own = take_own();
        for (NSDictionary *w in own) {
            NSMutableDictionary *m = [w mutableCopy];
            m[@"depth"] = depth[w[@"id"]] ?: @(NSIntegerMax);
            [found addObject:m];
        }
        NSArray *everywhere = CFBridgingRelease(CGWindowListCopyWindowInfo(kCGWindowListOptionAll | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
        NSMutableSet<NSNumber *> *late = [NSMutableSet set];
        NSDictionary<NSNumber *, NSArray<NSDictionary *> *> *windows = answers(pids, start, late);
        NSSet<NSNumber *> *there = late.count ? [NSSet setWithArray:[everywhere valueForKey:(__bridge NSString *)kCGWindowNumber] ?: @[]] : nil;
        NSSet<NSNumber *> *up = nf_windows_up();
        // (Apps that don't say they've any, games mostly, or not in time.)
        NSMutableSet<NSNumber *> *silent = [NSMutableSet set];
        for (NSRunningApplication *app in apps) {
            NSNumber *pid = @(app.processIdentifier);
            bool before = [late containsObject:pid];
            if (!windows[pid].count || before) [silent addObject:pid];
            for (NSDictionary *w in windows[pid]) {
                NSNumber *number = w[@"id"], *at = depth[number];
                // (What it said before: closed since, or on another desktop
                // from this one.)
                if (before && ![there containsObject:number]) continue;
                bool minimized = [w[@"minimized"] boolValue] && !(before && at);
                if (before && !at && !minimized && !app.hidden && up && ![up containsObject:number]) continue;
                [found addObject:@{
                    @"pid" : pid,
                    @"id" : number,
                    @"title" : w[@"title"],
                    @"app" : app.localizedName ?: @"",
                    @"path" : app.bundleURL.path ?: @"",
                    @"minimized" : minimized ? @YES : @NO,
                    @"hidden" : app.hidden ? @YES : @NO,
                    @"elsewhere" : before && !at && !minimized && !app.hidden ? @YES : @NO,
                    @"depth" : at ?: @(NSIntegerMax),
                }];
            }
        }
        // Windows on other desktops: Accessibility only says what's on this
        // one; the window server knows them all (their titles with Screen
        // Recording allowed). A real window has a title and a size (not an
        // app's 1×1 helpers, its bars, its blank squares).
        NSMutableSet<NSNumber *> *listed = [NSMutableSet set];
        for (NSDictionary *w in found) [listed addObject:w[@"id"]];
        // The same for those here of an app that doesn't say it has any.
        for (NSDictionary *w in everywhere) {
            NSNumber *number = w[(__bridge NSString *)kCGWindowNumber];
            pid_t pid = [w[(__bridge NSString *)kCGWindowOwnerPID] intValue];
            NSString *title = w[(__bridge NSString *)kCGWindowName];
            CGRect bounds = CGRectZero;
            CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)w[(__bridge NSString *)kCGWindowBounds], &bounds);
            if ([w[(__bridge NSString *)kCGWindowLayer] intValue] != 0 || pid == getpid() || [listed containsObject:number] || (depth[number] && ![silent containsObject:@(pid)]) || !title.length
                || bounds.size.width < 200 || bounds.size.height < 120) {
                continue;
            }
            NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
            if (!app || app.activationPolicy != NSApplicationActivationPolicyRegular) continue;
            // (Closed, its app keeping it for later.)
            if (!depth[number] && !app.hidden && up && ![up containsObject:number]) continue;
            [listed addObject:number];
            [found addObject:@{
                @"pid" : @(pid),
                @"id" : number,
                @"title" : title,
                @"app" : app.localizedName ?: @"",
                @"path" : app.bundleURL.path ?: @"",
                @"minimized" : @NO,
                @"hidden" : app.hidden ? @YES : @NO,
                @"elsewhere" : depth[number] ? @NO : @YES,
                @"depth" : depth[number] ?: @(NSIntegerMax),
            }];
        }
        // (Stable: those not on screen keep their apps' order.)
        NSArray *sorted = [found sortedArrayWithOptions:NSSortStable
                                        usingComparator:^NSComparisonResult(NSDictionary *a, NSDictionary *b) {
                                          return [a[@"depth"] compare:b[@"depth"]];
                                        }];
        // (How big each is, as the window server has it.)
        NSMutableDictionary<NSNumber *, NSDictionary *> *sizes = [NSMutableDictionary dictionary];
        for (NSDictionary *w in everywhere) sizes[w[(__bridge NSString *)kCGWindowNumber]] = w[(__bridge NSString *)kCGWindowBounds];
        NSMutableArray *out = [NSMutableArray array];
        for (NSDictionary *w in sorted) {
            NSMutableDictionary *m = [w mutableCopy];
            [m removeObjectForKey:@"depth"];
            NSDictionary *size = sizes[w[@"id"]];
            m[@"w"] = size[@"Width"] ?: @0;
            m[@"h"] = size[@"Height"] ?: @0;
            [out addObject:m];
        }
        NSData *json = [NSJSONSerialization dataWithJSONObject:out options:0 error:NULL];
        return json ? strndup(json.bytes, json.length) : NULL;
    }
}

// The Accessibility element of window `number` of app `pid` wherever it
// is, other desktops too, which the app's window list leaves out: made from
// a remote token (the app's pid, "coco", an element id), the ids tried in
// turn, as AltTab finds them. NULL if none is that window (+1).
static AXUIElementRef element_anywhere(pid_t pid, uint32_t number) {
    static AXUIElementRef (*from_token)(CFDataRef);
    static dispatch_once_t once;
    dispatch_once(&once, ^{
      from_token = dlsym(RTLD_DEFAULT, "_AXUIElementCreateWithRemoteToken");
    });
    if (!from_token) return NULL;
    uint8_t token[20] = {0};
    memcpy(token, &pid, sizeof pid);
    int32_t coco = 0x636f636f;
    memcpy(token + 8, &coco, sizeof coco);
    for (uint64_t id = 0; id < 1000; id++) {
        memcpy(token + 12, &id, sizeof id);
        CFDataRef data = CFDataCreate(NULL, token, sizeof token);
        AXUIElementRef element = from_token(data);
        CFRelease(data);
        if (!element) continue;
        AXUIElementSetMessagingTimeout(element, 0.05);
        CGWindowID n = 0;
        if (_AXUIElementGetWindow(element, &n) == kAXErrorSuccess && n == number) {
            // (The window itself, not something in it.)
            CFTypeRef role = NULL;
            AXUIElementCopyAttributeValue(element, kAXRoleAttribute, &role);
            bool window = role && CFEqual(role, kAXWindowRole);
            if (role) CFRelease(role);
            if (window) return element;
        }
        CFRelease(element);
    }
    return NULL;
}

// The window server's own "this window, in front" (private, as window
// managers use it: yabai's way): it goes to the window's desktop. Looked up,
// not linked: false if this macOS hasn't it.
static bool window_server_focus(pid_t pid, uint32_t number) {
    static OSStatus (*front)(ProcessSerialNumber *, uint32_t, uint32_t);
    static OSStatus (*post)(ProcessSerialNumber *, uint8_t *);
    static dispatch_once_t once;
    dispatch_once(&once, ^{
      void *skylight = dlopen("/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight", RTLD_LAZY);
      if (skylight) {
          front = dlsym(skylight, "_SLPSSetFrontProcessWithOptions");
          post = dlsym(skylight, "SLPSPostEventRecordTo");
      }
    });
    if (!front || !post) {
        NSLog(@"switch window: no window server focus here");
        return false;
    }
    ProcessSerialNumber psn = {0, 0};
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    OSStatus found = GetProcessForPID(pid, &psn);
#pragma clang diagnostic pop
    if (found != noErr) {
        NSLog(@"switch window: no process for %d (%d)", pid, (int)found);
        return false;
    }
    // (0x200: as the user asked for it.)
    OSStatus fronted = front(&psn, number, 0x200);
    if (fronted != noErr) {
        NSLog(@"switch window: window server focus failed (%d)", (int)fronted);
        return false;
    }
    // (Then the window made key, as a click on it would: two event records.)
    uint8_t record[0xf8] = {0};
    record[0x04] = 0xf8;
    record[0x3a] = 0x10;
    memcpy(&record[0x3c], &number, sizeof number);
    memset(&record[0x20], 0xff, 0x10);
    record[0x08] = 0x01;
    post(&psn, record);
    record[0x08] = 0x02;
    post(&psn, record);
    return true;
}

// Bring the window `number` of the app `pid` forward: shown again if it
// was minimized or its app hidden, raised, and its app put in front (on
// another desktop: that desktop gone to). False if it's gone. Not on the
// main thread.
bool nf_window_focus(int32_t pid, uint32_t number) {
    @autoreleasepool {
        // One of F2's own: AppKit's, on the main thread (through
        // Accessibility it'd be done here, off it, and AppKit stops F2).
        if (pid == getpid()) {
            __block bool done = false;
            void (^focus)(void) = ^{
              NSWindow *w = [NSApp windowWithWindowNumber:number];
              if (!w) return;
              if (NSApp.isHidden) [NSApp unhide:nil];
              if (w.isMiniaturized) [w deminiaturize:nil];
              if (@available(macOS 14, *)) {
                  [NSApp activate];
              } else {
                  [NSApp activateIgnoringOtherApps:YES];
              }
              [w makeKeyAndOrderFront:nil];
              done = true;
            };
            if (NSThread.isMainThread) {
                focus();
            } else {
                dispatch_sync(dispatch_get_main_queue(), focus);
            }
            return done;
        }
        NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
        if (!app || !AXIsProcessTrusted()) return false;
        AXUIElementRef element = AXUIElementCreateApplication(pid);
        AXUIElementSetMessagingTimeout(element, 0.5);
        CFTypeRef windows = NULL;
        bool done = false;
        if (AXUIElementCopyAttributeValue(element, kAXWindowsAttribute, &windows) == kAXErrorSuccess && windows) {
            for (id item in (__bridge NSArray *)windows) {
                AXUIElementRef window = (__bridge AXUIElementRef)item;
                CGWindowID n = 0;
                if (_AXUIElementGetWindow(window, &n) != kAXErrorSuccess || n != number) continue;
                if (app.hidden) [app unhide];
                AXUIElementSetAttributeValue(window, kAXMinimizedAttribute, kCFBooleanFalse);
                AXUIElementSetAttributeValue(window, kAXMainAttribute, kCFBooleanTrue);
                AXUIElementPerformAction(window, kAXRaiseAction);
                AXUIElementSetAttributeValue(element, kAXFrontmostAttribute, kCFBooleanTrue);
                [app activateWithOptions:0];
                done = true;
                break;
            }
            CFRelease(windows);
        }
        // (Not on this desktop: the app's window list leaves it out. Its
        // element found anyway; the window server brings it, and its desktop;
        // and it's raised, as AltTab does.)
        if (!done) {
            if (app.hidden) [app unhide];
            AXUIElementRef there = element_anywhere(pid, number);
            bool fronted = window_server_focus(pid, number);
            if (there) {
                AXUIElementSetAttributeValue(there, kAXMinimizedAttribute, kCFBooleanFalse);
                AXUIElementSetAttributeValue(there, kAXMainAttribute, kCFBooleanTrue);
                AXError raised = AXUIElementPerformAction(there, kAXRaiseAction);
                NSLog(@"switch window: %u on another desktop: found, window server %@, raised (%d)", number, fronted ? @"ok" : @"failed", (int)raised);
                CFRelease(there);
            } else {
                NSLog(@"switch window: %u on another desktop: not found, window server %@", number, fronted ? @"ok" : @"failed");
            }
            if (!fronted) [app activateWithOptions:0];
            done = true;
        }
        CFRelease(element);
        return done;
    }
}

// The element of window `number` of app `pid`: in its app's list, or, on
// another desktop, wherever it is. NULL if it has none (+1). (There, it has
// one once anyone's asked for it while its desktop was on, as F2 does each
// time you come to one; or if it's its app's main one, as one you've just
// opened is.)
static AXUIElementRef window_element(pid_t pid, uint32_t number) {
    if (!AXIsProcessTrusted()) return NULL;
    AXUIElementRef app = AXUIElementCreateApplication(pid), found = NULL;
    AXUIElementSetMessagingTimeout(app, 0.5);
    CFTypeRef windows = NULL;
    if (AXUIElementCopyAttributeValue(app, kAXWindowsAttribute, &windows) == kAXErrorSuccess && windows) {
        for (id item in (__bridge NSArray *)windows) {
            CGWindowID n = 0;
            if (_AXUIElementGetWindow((__bridge AXUIElementRef)item, &n) != kAXErrorSuccess || n != number) continue;
            found = (AXUIElementRef)CFRetain((__bridge CFTypeRef)item);
            break;
        }
        CFRelease(windows);
    }
    CFTypeRef main = NULL;
    CGWindowID n = 0;
    if (!found && AXUIElementCopyAttributeValue(app, kAXMainWindowAttribute, &main) == kAXErrorSuccess && main) {
        if (_AXUIElementGetWindow((AXUIElementRef)main, &n) == kAXErrorSuccess && n == number) found = (AXUIElementRef)CFRetain(main);
        CFRelease(main);
    }
    CFRelease(app);
    return found ?: element_anywhere(pid, number);
}

// Its close button, if it has one that can be pressed (+1).
static AXUIElementRef close_button(AXUIElementRef window) {
    CFTypeRef button = NULL, on = NULL;
    if (AXUIElementCopyAttributeValue(window, kAXCloseButtonAttribute, &button) != kAXErrorSuccess || !button) return NULL;
    AXUIElementCopyAttributeValue((AXUIElementRef)button, kAXEnabledAttribute, &on);
    bool off = on && CFEqual(on, kCFBooleanFalse);
    if (on) CFRelease(on);
    if (off) CFRelease(button);
    return off ? NULL : (AXUIElementRef)button;
}

// (F2's own windows are AppKit's, on the main thread: see `nf_window_focus`.)
static void with_own(uint32_t number, void (^then)(NSWindow *)) {
    void (^run)(void) = ^{
      NSWindow *w = [NSApp windowWithWindowNumber:number];
      if (w) then(w);
    };
    if (NSThread.isMainThread) run();
    else dispatch_sync(dispatch_get_main_queue(), run);
}

// Whether window `number` of app `pid` can be closed from here: it has a
// close button (a game's mostly hasn't, that anyone's told of). Not on the
// main thread.
bool nf_window_closable(int32_t pid, uint32_t number) {
    @autoreleasepool {
        if (pid == getpid()) {
            __block bool can = false;
            with_own(number, ^(NSWindow *w) { can = (w.styleMask & NSWindowStyleMaskClosable) != 0; });
            return can;
        }
        AXUIElementRef window = window_element(pid, number);
        AXUIElementRef button = window ? close_button(window) : NULL;
        if (button) CFRelease(button);
        if (window) CFRelease(window);
        return button != NULL;
    }
}

// Close window `number` of app `pid`, by its own close button, wherever it
// is: the app does what it does then (asks to save, say). True once it's
// gone; false if it still isn't after a second. Not on the main thread.
bool nf_window_close(int32_t pid, uint32_t number) {
    @autoreleasepool {
        // (An app may keep a closed window for later: then it's only not up.)
        bool was = [nf_windows_up() containsObject:@(number)];
        AXUIElementRef window = NULL;
        if (pid == getpid()) {
            with_own(number, ^(NSWindow *w) { [w performClose:nil]; });
        } else {
            window = window_element(pid, number);
            AXUIElementRef button = window ? close_button(window) : NULL;
            if (!button) {
                if (window) CFRelease(window);
                return false;
            }
            // (Not an answer to wait for: it may come once you've said
            // whether to save.)
            AXUIElementSetMessagingTimeout(button, 0.25);
            AXUIElementPerformAction(button, kAXPressAction);
            CFRelease(button);
        }
        bool gone = false;
        for (CFAbsoluteTime until = CFAbsoluteTimeGetCurrent() + 1; !gone && CFAbsoluteTimeGetCurrent() < until;) {
            @autoreleasepool {
                NSArray *there = CFBridgingRelease(CGWindowListCopyWindowInfo(kCGWindowListOptionIncludingWindow, number));
                CFTypeRef role = NULL;
                NSSet<NSNumber *> *up = was ? nf_windows_up() : nil;
                gone = !there.count || (up && ![up containsObject:@(number)])
                    || (window && AXUIElementCopyAttributeValue(window, kAXRoleAttribute, &role) == kAXErrorInvalidUIElement);
                if (role) CFRelease(role);
            }
            if (!gone) usleep(10000);
        }
        if (window) CFRelease(window);
        return gone;
    }
}

// The window you're in: the frontmost one of the app in front (0: none).
uint32_t nf_front_window(void) {
    @autoreleasepool {
        pid_t front = NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier;
        NSArray *stacked = CFBridgingRelease(CGWindowListCopyWindowInfo(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
        for (NSDictionary *w in stacked) {
            CGRect bounds = CGRectZero;
            CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)w[(__bridge NSString *)kCGWindowBounds], &bounds);
            // (Not an app's bars and 1×1 helpers.)
            if ([w[(__bridge NSString *)kCGWindowOwnerPID] intValue] == front && [w[(__bridge NSString *)kCGWindowLayer] intValue] == 0 && bounds.size.width >= 200 && bounds.size.height >= 120) {
                return [w[(__bridge NSString *)kCGWindowNumber] unsignedIntValue];
            }
        }
        return 0;
    }
}

// `changed` each time an app comes forward, or another desktop does. (Asked
// for once: again does nothing.)
void nf_watch_fronts(void (*changed)(void)) {
    static bool watching;
    if (watching) return;
    watching = true;
    for (NSNotificationName name in @[NSWorkspaceDidActivateApplicationNotification, NSWorkspaceActiveSpaceDidChangeNotification]) {
        [NSWorkspace.sharedWorkspace.notificationCenter addObserverForName:name object:nil queue:nil usingBlock:^(__unused NSNotification *note) { changed(); }];
    }
}

// While Switch Window's keys are held, the keys pressed are its own, not the
// app's in front (⌘Q would quit it): each goes to `pressed`, with whether ⇧
// is down, and no further. On its own thread; `held` (as CGEventFlags): any
// of these let go, they're the app's again, whatever F2 is up to.
static CFMachPortRef switchTap;
static _Atomic(uint64_t) switchHeld;
static void (*switchPressed)(int32_t key, bool shift);

static CGEventRef switch_event(__unused CGEventTapProxy proxy, CGEventType type, CGEventRef event, __unused void *info) {
    uint64_t held = switchHeld;
    if (type != kCGEventKeyDown) {
        if (held && (type == kCGEventTapDisabledByTimeout || type == kCGEventTapDisabledByUserInput)) CGEventTapEnable(switchTap, true);
        return event;
    }
    CGEventFlags flags = CGEventGetFlags(event);
    if (!held || (flags & held) != held) return event;
    switchPressed((int32_t)CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode), (flags & kCGEventFlagMaskShift) != 0);
    return NULL;
}

// (`held` 0: no more.)
void nf_switch_keys(uint64_t held, void (*pressed)(int32_t key, bool shift)) {
    if (!held) {
        switchHeld = 0;
        if (switchTap) CGEventTapEnable(switchTap, false);
        return;
    }
    switchPressed = pressed;
    switchHeld = held;
    if (switchTap) {
        CGEventTapEnable(switchTap, true);
        return;
    }
    // (None without Accessibility.)
    CFMachPortRef tap = CGEventTapCreate(kCGSessionEventTap, kCGHeadInsertEventTap, kCGEventTapOptionDefault, CGEventMaskBit(kCGEventKeyDown), switch_event, NULL);
    if (!tap) return;
    switchTap = tap;
    NSThread *thread = [[NSThread alloc] initWithBlock:^{
      CFRunLoopSourceRef source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, tap, 0);
      CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes);
      CFRelease(source);
      CFRunLoopRun();
    }];
    thread.name = @"F2 switching keys";
    thread.qualityOfService = NSQualityOfServiceUserInteractive;
    [thread start];
}

// Whether all of these (CGEventFlags) are held down now.
bool nf_keys_held(uint64_t flags) {
    return (CGEventSourceFlagsState(kCGEventSourceStateHIDSystemState) & flags) == flags;
}

// How tall a window's title bar is (with no toolbar, as a disk image's
// window has): what's under it is that much less than the window.
double nf_titlebar_height(void) {
    NSRect content = NSMakeRect(0, 0, 100, 100);
    NSWindowStyleMask style = NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskMiniaturizable;
    return [NSWindow frameRectForContentRect:content styleMask:style].size.height - content.size.height;
}

// Let the process `pid` (F2's own dialog, run as a process of its own)
// come forward: since macOS 14 the app in front has to let it.
void nf_yield_to(int32_t pid) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (@available(macOS 14, *)) {
            NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
            if (app) [NSApp yieldActivationToApplication:app];
        }
    });
}

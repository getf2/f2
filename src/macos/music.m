#import <AppKit/AppKit.h>
#import <CoreServices/CoreServices.h>

// Whether F2 may send Apple Events to the app `bundle`: 0 yes, -1743 no,
// -1744 macOS would ask, -600 it isn't open, -1712 it didn't say in time.
// With `ask`, macOS asks (once; it waits for the answer: not on the main
// thread).
//
// macOS's check can wait on the app for good: Spotify once left it waiting
// for hours, F2 frozen with it. So it's asked aside, and F2 waits for it a
// few seconds at most (two minutes when you're asked). Until a check that
// ran late comes back, that app isn't asked again (until it's opened again):
// one thread stuck, not one a song.
int nf_automation(const char *bundle, bool ask) {
    static NSMutableSet<NSString *> *asking;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ asking = [NSMutableSet set]; });
    @autoreleasepool {
        NSString *app = [NSString stringWithUTF8String:bundle];
        if (!app) return -1;
        NSRunningApplication *running = [NSRunningApplication runningApplicationsWithBundleIdentifier:app].firstObject;
        if (!running) return procNotFound;
        NSString *asked = [NSString stringWithFormat:@"%@ %d", app, running.processIdentifier];
        @synchronized (asking) {
            if ([asking containsObject:asked]) return errAETimeout;
            [asking addObject:asked];
        }
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        __block OSStatus said = errAETimeout;
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
            @autoreleasepool {
                NSAppleEventDescriptor *target = [NSAppleEventDescriptor descriptorWithBundleIdentifier:app];
                OSStatus status = AEDeterminePermissionToAutomateTarget(target.aeDesc, typeWildCard, typeWildCard, ask);
                @synchronized (asking) {
                    said = status;
                    [asking removeObject:asked];
                }
                dispatch_semaphore_signal(done);
            }
        });
        int64_t wait = (ask ? 120 : 3) * NSEC_PER_SEC;
        if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, wait)) != 0) return errAETimeout;
        return (int)said;
    }
}

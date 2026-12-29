// Switching desktops (Spaces) at once, without macOS's slide. The Dock is
// what switches them, and it always slides, however few points are left: so
// it's told of a swipe on a trackpad that's all but over already, and very
// fast. Nothing's left to slide. (The window server can be asked itself,
// SLSManagedDisplaySetCurrentSpace: the old desktop's windows then stay on
// the screen.)
//
// None of this is documented. The swipe's fields, and what macOS 27 wants
// besides (the trackpad's own HID event, at the end of the event's bytes),
// are after InstantSpaceSwitcher, by jurplel, under the MIT License (in
// F2's Acknowledgements): https://github.com/jurplel/InstantSpaceSwitcher

#import <Cocoa/Cocoa.h>
#include <dlfcn.h>
#include <mach/mach_time.h>

// ---- What macOS has: the desktops, and its own shortcuts to them.

typedef struct {
    int (*connection)(void);
    CFArrayRef (*displays)(int);
    uint64_t (*current)(int, CFStringRef);
    CFArrayRef (*of_windows)(int, int, CFArrayRef);
    CFArrayRef (*with)(int, uint32_t, CFArrayRef, uint32_t, uint64_t *, uint64_t *);
    bool (*key_on)(int);
    int (*key_set)(int, bool);
    int (*key_get)(int, uint16_t *, uint16_t *, uint32_t *);
} SkyLight;

static const SkyLight *skylight(void) {
    static SkyLight s;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
      void *lib = dlopen("/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight", RTLD_LAZY);
      if (!lib) return;
      s.connection = dlsym(lib, "SLSMainConnectionID");
      s.displays = dlsym(lib, "SLSCopyManagedDisplaySpaces");
      s.current = dlsym(lib, "SLSManagedDisplayGetCurrentSpace");
      s.of_windows = dlsym(lib, "SLSCopySpacesForWindows");
      s.with = dlsym(lib, "SLSCopyWindowsWithOptionsAndTags");
      s.key_on = dlsym(lib, "SLSIsSymbolicHotKeyEnabled");
      s.key_set = dlsym(lib, "SLSSetSymbolicHotKeyEnabled");
      s.key_get = dlsym(lib, "SLSGetSymbolicHotKeyValue");
    });
    return &s;
}

// The display the pointer's on, by its UUID: the one a swipe is for.
static NSString *pointer_display(void) {
    CGEventRef now = CGEventCreate(NULL);
    if (!now) return nil;
    CGPoint at = CGEventGetLocation(now);
    CFRelease(now);
    CGDirectDisplayID display = 0;
    uint32_t n = 0;
    if (CGGetDisplaysWithPoint(at, 1, &display, &n) != kCGErrorSuccess || !n) return nil;
    CFUUIDRef uuid = CGDisplayCreateUUIDFromDisplayID(display);
    if (!uuid) return nil;
    NSString *name = CFBridgingRelease(CFUUIDCreateString(NULL, uuid));
    CFRelease(uuid);
    return name;
}

// The display the pointer's on, as the window server has it: its name
// ("Display Identifier") and its desktops ("Spaces"). nil if it won't say.
static NSDictionary *display_here(void) {
    const SkyLight *s = skylight();
    if (!s->connection || !s->displays || !s->current) return nil;
    NSArray *displays = CFBridgingRelease(s->displays(s->connection()));
    if (![displays isKindOfClass:NSArray.class] || !displays.count) return nil;
    NSDictionary *mine = displays.firstObject;
    // (One for them all when displays don't have their own Spaces.)
    if (displays.count > 1) {
        NSString *pointer = pointer_display();
        for (NSDictionary *d in displays) {
            if (pointer && [d[@"Display Identifier"] isKindOfClass:NSString.class] && [d[@"Display Identifier"] caseInsensitiveCompare:pointer] == NSOrderedSame) mine = d;
        }
    }
    return [mine[@"Display Identifier"] isKindOfClass:NSString.class] && [mine[@"Spaces"] isKindOfClass:NSArray.class] ? mine : nil;
}

// The desktops of the display the pointer's on, first to last as Mission
// Control has them: each one's kind in `kinds` (0: a desktop, 4: an app in
// full screen), which is on now in `at`, and which display in `display` (a
// number that's its own). How many; 0 if macOS won't say.
int32_t nf_desktops(int32_t *kinds, int32_t max, int32_t *at, uint64_t *display) {
    @autoreleasepool {
        NSDictionary *mine = display_here();
        if (!mine) return 0;
        NSString *name = mine[@"Display Identifier"];
        NSArray *spaces = mine[@"Spaces"];
        uint64_t current = skylight()->current(skylight()->connection(), (__bridge CFStringRef)name);
        int32_t n = 0;
        *at = -1;
        for (NSDictionary *space in spaces) {
            if (n >= max) break;
            if ([space[@"id64"] unsignedLongLongValue] == current) *at = n;
            kinds[n++] = [space[@"type"] intValue];
        }
        *display = name.hash;
        return *at < 0 ? 0 : n;
    }
}

// Which of them (as `nf_desktops` counts) the window `number` is on: the one
// that's on now, if it's on several. -1 if none: it's on another display's.
int32_t nf_window_desktop(uint32_t number) {
    @autoreleasepool {
        const SkyLight *s = skylight();
        NSDictionary *mine = display_here();
        if (!mine || !s->of_windows) return -1;
        // (7: whichever, on now or not.)
        NSArray *on = CFBridgingRelease(s->of_windows(s->connection(), 7, (__bridge CFArrayRef) @[@(number)]));
        if (![on isKindOfClass:NSArray.class]) return -1;
        NSNumber *current = @(s->current(s->connection(), (__bridge CFStringRef)mine[@"Display Identifier"]));
        int32_t n = 0, found = -1;
        for (NSDictionary *space in mine[@"Spaces"]) {
            NSNumber *id = space[@"id64"];
            if (id && [on containsObject:id] && (found < 0 || [id isEqual:current])) found = n;
            n++;
        }
        return found;
    }
}

// The windows that are up, on any desktop of any display: not those their
// app closed and keeps for later, which the window server still has, and
// still says are on a desktop. nil if macOS won't say.
NSSet<NSNumber *> *nf_windows_up(void) {
    const SkyLight *s = skylight();
    if (!s->connection || !s->displays || !s->with) return nil;
    int connection = s->connection();
    NSArray *displays = CFBridgingRelease(s->displays(connection));
    if (![displays isKindOfClass:NSArray.class]) return nil;
    NSMutableArray<NSNumber *> *desktops = [NSMutableArray array];
    for (NSDictionary *display in displays) {
        for (NSDictionary *desktop in display[@"Spaces"]) {
            if (desktop[@"id64"]) [desktops addObject:desktop[@"id64"]];
        }
    }
    uint64_t set = 0, clear = 0;
    NSArray *up = desktops.count ? CFBridgingRelease(s->with(connection, 0, (__bridge CFArrayRef)desktops, 2, &set, &clear)) : nil;
    return [up isKindOfClass:NSArray.class] && up.count ? [NSSet setWithArray:up] : nil;
}

// Whether System Settings has macOS's own shortcut `id` on. (Never touched
// there: ⌃← and ⌃→ are on, ⌃1, ⌃2… aren't.)
static bool key_meant(int32_t id) {
    CFPreferencesAppSynchronize(CFSTR("com.apple.symbolichotkeys"));
    NSDictionary *keys = CFBridgingRelease(CFPreferencesCopyAppValue(CFSTR("AppleSymbolicHotKeys"), CFSTR("com.apple.symbolichotkeys")));
    NSDictionary *key = [keys isKindOfClass:NSDictionary.class] ? keys[[NSString stringWithFormat:@"%d", id]] : nil;
    return [key isKindOfClass:NSDictionary.class] ? [key[@"enabled"] boolValue] : id < 118;
}

// macOS's own shortcut `id` (1, 2: ⌘Tab, ⇧⌘Tab; 79, 81: the desktop
// before, after; 118…: its first, second…): whether it's on (or should be: an F2 that crashed left
// it off), its key's code and its modifiers (as CGEventFlags has them).
bool nf_macos_key(int32_t id, uint32_t *code, uint32_t *flags) {
    const SkyLight *s = skylight();
    if (!s->key_on || !s->key_get) return false;
    uint16_t character = 0, key = 0;
    if (s->key_get(id, &character, &key, flags) != 0) return false;
    *code = key;
    @autoreleasepool {
        return s->key_on(id) || key_meant(id);
    }
}

// Those turned off here, to give back as F2 quits.
static NSMutableIndexSet *keysOff;

// Turn macOS's own shortcut `id` off (F2 has its keys), or on again. Only
// till you log out, and only while F2's open: System Settings still says
// what it said.
void nf_macos_key_set(int32_t id, bool on) {
    const SkyLight *s = skylight();
    if (!s->key_set) return;
    if (!keysOff) {
        keysOff = [NSMutableIndexSet new];
        [NSNotificationCenter.defaultCenter addObserverForName:NSApplicationWillTerminateNotification
                                                        object:nil
                                                         queue:nil
                                                    usingBlock:^(__unused NSNotification *n) {
                                                      [keysOff enumerateIndexesUsingBlock:^(NSUInteger key, __unused BOOL *stop) { skylight()->key_set((int)key, true); }];
                                                      [keysOff removeAllIndexes];
                                                    }];
    }
    s->key_set(id, on);
    if (on) [keysOff removeIndex:(NSUInteger)id];
    else [keysOff addIndex:(NSUInteger)id];
}

// ---- The swipe.

// (CGEvent's fields for a gesture.)
enum { FieldType = 55, FieldHIDType = 110, FieldMotion = 123, FieldProgress = 124, FieldX = 125, FieldVelocityX = 129, FieldVelocityY = 130, FieldPhase = 132, FieldPhaseToo = 134, FieldZoom = 138, FieldTime = 169 };
enum { TypeGesture = 29, TypeDock = 30 };
enum { HIDVelocityEvent = 9, HIDDockSwipe = 23 };
enum { Began = 1, Changed = 2, Ended = 4 };
enum { Sideways = 1 };

// (The trackpad's HID event, as the kernel lays it out: numbers in 16.16.)
#pragma pack(push, 1)
typedef struct {
    uint32_t size, type, options;
    uint8_t depth, reserved[3];
} HIDBase;
typedef struct {
    uint64_t time, sender;
    uint32_t options, attributes, count;
    HIDBase swipe;
    int32_t x, y, z;
    uint32_t mask;
    uint16_t motion, flavor;
    int32_t progress;
    HIDBase velocity;
    int32_t vx, vy, vz;
} HIDSwipe;
#pragma pack(pop)
_Static_assert(sizeof(HIDSwipe) == 28 + 40 + 28, "the HID event's layout");
_Static_assert(offsetof(HIDSwipe, velocity) == 28 + 40, "the HID event's layout");

static int32_t fixed(double v) { return (int32_t)(v * 65536); }

// `event` with the HID event macOS 27's Dock reads (its field 4205) added
// to its bytes. NULL if they aren't laid out as we know them.
static CGEventRef with_hid(CGEventRef event, int phase, double progress, double velocity) {
    HIDSwipe hid = {
        .time = CGEventGetTimestamp(event) ?: mach_absolute_time(),
        .count = 1,
        .swipe = {.size = offsetof(HIDSwipe, velocity) - offsetof(HIDSwipe, swipe), .type = HIDDockSwipe, .options = (uint32_t)phase << 24},
        .x = fixed(0.1),
        .motion = Sideways,
        .flavor = 3, // (The Dock's, by the main gesture.)
        // (Least there is, for one that has only begun.)
        .progress = fixed(progress) ?: (progress > 0 ? 1 : -1),
    };
    size_t size = offsetof(HIDSwipe, velocity);
    if (phase == Ended) {
        hid.count = 2;
        hid.velocity = (HIDBase){.size = sizeof hid - offsetof(HIDSwipe, velocity), .type = HIDVelocityEvent, .depth = 1};
        hid.vx = fixed(velocity);
        size = sizeof hid;
    }
    NSData *plain = CFBridgingRelease(CGEventCreateData(NULL, event));
    const uint8_t version2[] = {0, 0, 0, 2};
    if (plain.length < sizeof version2 || memcmp(plain.bytes, version2, sizeof version2)) return NULL;
    NSMutableData *data = [plain mutableCopy];
    const uint16_t head[] = {CFSwapInt16HostToBig((uint16_t)size), CFSwapInt16HostToBig(4205)};
    [data appendBytes:head length:sizeof head];
    [data appendBytes:&hid length:size];
    return CGEventCreateFromData(NULL, (__bridge CFDataRef)data);
}

static bool post_phase(int phase, bool right) {
    CGEventRef event = CGEventCreate(NULL);
    if (!event) return false;
    CGEventSetIntegerValueField(event, FieldType, TypeDock);
    CGEventSetIntegerValueField(event, FieldHIDType, HIDDockSwipe);
    CGEventSetIntegerValueField(event, FieldPhase, phase);
    CGEventSetIntegerValueField(event, FieldMotion, Sideways);
    const double least = 0.000016;
    if (NSProcessInfo.processInfo.operatingSystemVersion.majorVersion < 27) {
        const double sign = right ? 1 : -1;
        CGEventSetDoubleValueField(event, FieldProgress, sign * least);
        CGEventSetDoubleValueField(event, FieldVelocityX, sign * 2000);
        CGEventSetDoubleValueField(event, FieldVelocityY, sign * 2000);
        CGEventPost(kCGSessionEventTap, event);
        CFRelease(event);
        return true;
    }
    // (Fingers going left is the desktop on the right, unless scrolling
    // isn't natural.)
    CFPreferencesAppSynchronize(kCFPreferencesAnyApplication);
    Boolean set = false;
    const bool natural = CFPreferencesGetAppBooleanValue(CFSTR("com.apple.swipescrolldirection"), kCFPreferencesAnyApplication, &set) || !set;
    const double sign = right == natural ? -1 : 1;
    // (All the way across, once begun: one that ends where it began may come
    // to a desktop whose windows were never drawn.)
    const double progress = sign * (phase == Began ? least : 1), velocity = phase == Ended ? sign * 9999 : 0;
    CGEventSetDoubleValueField(event, FieldProgress, progress);
    CGEventSetIntegerValueField(event, FieldPhaseToo, phase);
    CGEventSetDoubleValueField(event, FieldZoom, 3);
    CGEventSetDoubleValueField(event, FieldTime, (double)mach_absolute_time());
    CGEventSetDoubleValueField(event, FieldX, 0.1);
    CGEventSetDoubleValueField(event, FieldVelocityX, velocity);
    CGEventRef whole = with_hid(event, phase, progress, velocity);
    CFRelease(event);
    if (!whole) return false;
    // (A gesture comes with each, or the Dock doesn't look at it.)
    CGEventRef gesture = CGEventCreate(NULL);
    if (!gesture) {
        CFRelease(whole);
        return false;
    }
    CGEventSetIntegerValueField(gesture, FieldType, TypeGesture);
    CGEventPost(kCGSessionEventTap, whole);
    CGEventPost(kCGSessionEventTap, gesture);
    CFRelease(whole);
    CFRelease(gesture);
    return true;
}

// Go `times` desktops to the right, or left, at once. Never more than there
// are that way: past the last, macOS 27's Dock can hang. False if it can't
// be asked. (It takes Accessibility.)
bool nf_desktop_swipe(bool right, int32_t times) {
    @autoreleasepool {
        for (int32_t i = 0; i < times; i++) {
            // (All three: with two, Mission Control breaks.)
            if (!post_phase(Began, right) || !post_phase(Changed, right) || !post_phase(Ended, right)) return false;
        }
        return true;
    }
}

// Whether a mouse button's down.
bool nf_mouse_held(void) { return NSEvent.pressedMouseButtons != 0; }

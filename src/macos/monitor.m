// How the Mac's doing, in the menu bar (see src/monitor.rs, which looks):
// its own item, a small graph and a number for each thing shown. Its menu
// has the last few minutes of each, every core, the disk, and the apps
// using the most, each with a button to quit it.
//
// The menu's one view draws all of it, and is only there while it's open.

#import <AppKit/AppKit.h>
#import <IOKit/IOKitLib.h>

enum { Cores = 64, History = 90, Rows = 5 };

// (As monitor.rs has them.)
enum { ToldOpened = 1, ToldClosed = 2, ToldQuit = 3, ToldSettings = 4, ToldAsleep = 5, ToldAwake = 6 };

// (macos.rs's MonitorSample, MonitorLook and RawMonitorApp.)
typedef struct {
    double user, system;
    int32_t core_count;
    float cores[Cores];
    double memory_apps, memory_wired, memory_compressed, memory_total;
    double swap;
    double pressure;
    int32_t pressure_level;
    double graphics;
    double down, up;
} nf_monitor_sample_t;

typedef struct {
    bool processor, memory, graphics, network;
    bool graphs, numbers;
    bool used;
} nf_monitor_look_t;

typedef struct {
    const char *name;
    const char *path;
    int32_t pid;
    double cpu;
    double memory;
} nf_monitor_app_t;

typedef void (*nf_monitor_told)(int32_t what, int64_t id);

// What's been, oldest first; `count` of them so far. (On the main thread,
// as all of this but what's sent.)
typedef struct {
    float values[History];
    int count;
} Past;

static void past_add(Past *past, double value) {
    if (past->count == History) {
        memmove(past->values, past->values + 1, (History - 1) * sizeof(float));
        past->count--;
    }
    past->values[past->count++] = (float)value;
}

static nf_monitor_told monitorTold;
static nf_monitor_look_t monitorLook;
static nf_monitor_sample_t monitorNow;
static bool monitorLooked;
static double monitorDiskFree, monitorDiskSize;
static Past pastProcessor, pastPressure, pastGraphics, pastDown, pastUp;

static NSStatusItem *monitorItem;
static bool monitorOpen;

// ---- Words and colors.

static NSString *percent(double share) {
    return [NSString stringWithFormat:@"%.0f%%", MIN(MAX(share, 0), 1) * 100];
}

// (An app's is of one core, as Activity Monitor says it: past 100 with
// more than one at work.)
static NSString *percent_of_core(double cpu) {
    return cpu < 9.95 ? [NSString stringWithFormat:@"%.1f%%", cpu] : [NSString stringWithFormat:@"%.0f%%", cpu];
}

// Memory, as Activity Monitor says it (1024s).
static NSString *memory_size(double bytes) {
    double gb = bytes / 1073741824.0;
    if (gb >= 99.95) return [NSString stringWithFormat:@"%.0f GB", gb];
    if (gb >= 1) return [NSString stringWithFormat:@"%.1f GB", gb];
    return [NSString stringWithFormat:@"%.0f MB", bytes / 1048576.0];
}

// A disk's, as Finder says it (1000s).
static NSString *disk_size(double bytes) {
    double gb = bytes / 1e9;
    if (gb >= 1000) return [NSString stringWithFormat:@"%.2f TB", gb / 1000];
    return gb >= 100 ? [NSString stringWithFormat:@"%.0f GB", gb] : [NSString stringWithFormat:@"%.1f GB", gb];
}

static NSString *rate(double bytes) {
    if (bytes < 999.5e3) return [NSString stringWithFormat:@"%.0f KB/s", bytes / 1e3];
    if (bytes < 99.95e6) return [NSString stringWithFormat:@"%.1f MB/s", bytes / 1e6];
    if (bytes < 999.5e6) return [NSString stringWithFormat:@"%.0f MB/s", bytes / 1e6];
    return [NSString stringWithFormat:@"%.1f GB/s", bytes / 1e9];
}

static double memory_used(void) {
    return MIN(monitorNow.memory_apps + monitorNow.memory_wired + monitorNow.memory_compressed, monitorNow.memory_total);
}

static double memory_used_share(void) {
    return monitorNow.memory_total > 0 ? memory_used() / monitorNow.memory_total : 0;
}

// Memory's color: how hard macOS finds it to make room.
static NSColor *pressure_color(void) {
    switch (monitorNow.pressure_level) {
        case 2: return NSColor.systemRedColor;
        case 1: return NSColor.systemOrangeColor;
        default: return NSColor.systemGreenColor;
    }
}

static NSString *pressure_word(void) {
    switch (monitorNow.pressure_level) {
        case 2: return @"nearly out";
        case 1: return @"tight";
        default: return @"fine";
    }
}

static NSFont *digits(CGFloat size, NSFontWeight weight) {
    return [NSFont monospacedDigitSystemFontOfSize:size weight:weight];
}

// ---- Drawing.

static CGFloat text_width(NSString *text, NSFont *font) {
    return ceil([text sizeWithAttributes:@{NSFontAttributeName : font}].width);
}

// `text`, its line's middle at `y`.
static void draw_text(NSString *text, CGFloat x, CGFloat y, NSFont *font, NSColor *color) {
    NSDictionary *attributes = @{NSFontAttributeName : font, NSForegroundColorAttributeName : color};
    NSSize size = [text sizeWithAttributes:attributes];
    [text drawAtPoint:NSMakePoint(x, y - size.height / 2) withAttributes:attributes];
}

static void draw_text_right(NSString *text, CGFloat right, CGFloat y, NSFont *font, NSColor *color) {
    draw_text(text, right - text_width(text, font), y, font, color);
}

static NSImage *symbol(NSString *name, CGFloat size, NSColor *color) {
    NSImage *image = [NSImage imageWithSystemSymbolName:name accessibilityDescription:nil];
    NSImageSymbolConfiguration *how = [NSImageSymbolConfiguration configurationWithPointSize:size weight:NSFontWeightMedium];
    if (color) {
        if (@available(macOS 12.0, *)) how = [how configurationByApplyingConfiguration:[NSImageSymbolConfiguration configurationWithHierarchicalColor:color]];
    }
    return [image imageWithSymbolConfiguration:how];
}

// ---- In the menu bar.

static const CGFloat kBarHeight = 16, kBarGraph = 26, kBarGauge = 5, kBarGap = 9;

// Memory's own: a stick of it, seen from the side, with its chips and the
// contacts below (macOS's "memorychip" is all but the processor's at this
// size). On whole points, to be sharp on a screen that isn't Retina too.
static NSString *const kMemoryStick = @"memory stick";

static NSImage *memory_stick(NSColor *color) {
    // (17 wide, and a point of room after it.)
    return [NSImage imageWithSize:NSMakeSize(18, 12)
                          flipped:NO
                   drawingHandler:^BOOL(__unused NSRect rect) {
                     [color set];
                     [[NSBezierPath bezierPathWithRoundedRect:NSMakeRect(0.5, 2.5, 16, 9) xRadius:1.5 yRadius:1.5] stroke];
                     for (int chip = 0; chip < 3; chip++) NSRectFill(NSMakeRect(3 + chip * 4, 5, 3, 4));
                     for (int contact = 0; contact < 7; contact++) {
                         // (Where one's missing is the notch.)
                         if (contact != 2) NSRectFill(NSMakeRect(2 + contact * 2, 0, 1, 2));
                     }
                     return YES;
                   }];
}

// The item's fonts (the numbers', and the network's two lines'), and the
// room each one's widest number takes: kept, as macOS has the item drawn
// again and again, for each screen's menu bar.
static NSFont *barFont, *barSmallFont;
static CGFloat barRoom, barSmallRoom;

static void bar_fonts(void) {
    if (barFont) return;
    barFont = digits(12, NSFontWeightRegular);
    barSmallFont = digits(9, NSFontWeightMedium);
    barRoom = text_width(@"100%", barFont);
    barSmallRoom = text_width(@"99.9 MB/s", barSmallFont);
}

// A symbol, kept too if it's black (a template's, as nearly always).
static NSImage *bar_symbol(NSString *name, CGFloat size, NSColor *color) {
    static NSMutableDictionary<NSString *, NSImage *> *kept;
    NSImage *(^drawn)(void) = ^{ return [name isEqual:kMemoryStick] ? memory_stick(color) : symbol(name, size, color); };
    if (![color isEqual:NSColor.blackColor]) return drawn();
    if (!kept) kept = [NSMutableDictionary dictionary];
    return kept[name] ?: (kept[name] = drawn() ?: [NSImage new]);
}

// One thing shown: its symbol, a graph of what's been (a gauge for memory:
// it hardly moves), and its number. Drawn at `x`, or only measured; how
// wide it is. The number has room for the widest, so nothing beside it
// moves as it changes.
static CGFloat bar_part(NSString *name, const Past *past, double now, NSColor *color, CGFloat x, bool draw) {
    CGFloat start = x, middle = kBarHeight / 2;
    NSImage *image = bar_symbol(name, 11, color);
    if (draw) [image drawInRect:NSMakeRect(x, middle - image.size.height / 2, image.size.width, image.size.height)];
    x += ceil(image.size.width) + 3;
    if (monitorLook.graphs && past) {
        if (draw) {
            NSRect box = NSMakeRect(x, 1.5, kBarGraph, kBarHeight - 3);
            NSBezierPath *round = [NSBezierPath bezierPathWithRoundedRect:box xRadius:2.5 yRadius:2.5];
            [[color colorWithAlphaComponent:0.18] setFill];
            [round fill];
            [NSGraphicsContext saveGraphicsState];
            [round addClip];
            [color setFill];
            // A bar each, two points across, the newest at the right.
            int bars = (int)(kBarGraph / 2);
            for (int i = 0; i < bars && i < past->count; i++) {
                CGFloat tall = MAX(0.5, MIN(past->values[past->count - 1 - i], 1) * NSHeight(box));
                NSRectFill(NSMakeRect(NSMaxX(box) - (i + 1) * 2, NSMinY(box), 1.5, tall));
            }
            [NSGraphicsContext restoreGraphicsState];
        }
        x += kBarGraph + 4;
    } else if (monitorLook.graphs) {
        if (draw) {
            NSRect box = NSMakeRect(x, 1.5, kBarGauge, kBarHeight - 3);
            NSBezierPath *round = [NSBezierPath bezierPathWithRoundedRect:box xRadius:2 yRadius:2];
            [[color colorWithAlphaComponent:0.25] setFill];
            [round fill];
            [NSGraphicsContext saveGraphicsState];
            [round addClip];
            [color setFill];
            NSRectFill(NSMakeRect(NSMinX(box), NSMinY(box), NSWidth(box), MAX(1, MIN(now, 1) * NSHeight(box))));
            [NSGraphicsContext restoreGraphicsState];
        }
        x += kBarGauge + 4;
    }
    if (monitorLook.numbers) {
        bar_fonts();
        if (draw) draw_text(monitorLooked ? percent(now) : @"–", x, middle, barFont, color);
        x += barRoom;
    } else {
        x -= 4;
    }
    return x - start;
}

// The network's: what's going up over what's coming down.
static CGFloat bar_network(NSColor *color, CGFloat x, bool draw) {
    bar_fonts();
    NSFont *font = barSmallFont;
    CGFloat arrow = 9;
    if (draw) {
        draw_text(@"↑", x, kBarHeight - 4, font, color);
        draw_text(@"↓", x, 4, font, color);
        draw_text(rate(monitorNow.up), x + arrow, kBarHeight - 4, font, color);
        draw_text(rate(monitorNow.down), x + arrow, 4, font, color);
    }
    return arrow + barSmallRoom;
}

// All of it in a row, `memory` in its own color. How wide it is.
static CGFloat bar_draw(NSColor *color, NSColor *memory, bool draw) {
    CGFloat x = 0;
    if (monitorLook.processor) x += bar_part(@"cpu", &pastProcessor, monitorNow.user + monitorNow.system, color, x, draw) + kBarGap;
    if (monitorLook.memory) x += bar_part(kMemoryStick, NULL, monitorLook.used ? memory_used_share() : monitorNow.pressure, memory, x, draw) + kBarGap;
    if (monitorLook.graphics) x += bar_part(@"display", &pastGraphics, monitorNow.graphics, color, x, draw) + kBarGap;
    if (monitorLook.network) x += bar_network(color, x, draw) + kBarGap;
    if (x == 0) {
        // (Nothing chosen: something to click, all the same.)
        NSImage *image = bar_symbol(@"gauge.with.dots.needle.33percent", 13, color);
        if (draw) [image drawInRect:NSMakeRect(0, (kBarHeight - image.size.height) / 2, image.size.width, image.size.height)];
        return ceil(image.size.width);
    }
    return x - kBarGap;
}

static NSString *bar_spoken(void) {
    NSMutableArray<NSString *> *parts = [NSMutableArray array];
    [parts addObject:[NSString stringWithFormat:@"Processor %@", percent(monitorNow.user + monitorNow.system)]];
    [parts addObject:[NSString stringWithFormat:@"Memory pressure %@, %@", percent(monitorNow.pressure), pressure_word()]];
    if (monitorLook.graphics && monitorNow.graphics >= 0) [parts addObject:[NSString stringWithFormat:@"Graphics %@", percent(monitorNow.graphics)]];
    if (monitorLook.network) [parts addObject:[NSString stringWithFormat:@"Network %@ down, %@ up", rate(monitorNow.down), rate(monitorNow.up)]];
    return [parts componentsJoinedByString:@". "];
}

// What there is to see of it: the same as last time, and it's left alone.
static NSString *bar_seen(void) {
    NSMutableString *seen = [NSMutableString stringWithFormat:@"%d", monitorLooked];
    const nf_monitor_look_t *look = &monitorLook;
    if (look->processor) [seen appendFormat:@" p%@", percent(monitorNow.user + monitorNow.system)];
    if (look->memory) [seen appendFormat:@" m%@ %d", percent(look->used ? memory_used_share() : monitorNow.pressure), monitorNow.pressure_level];
    if (look->graphics) [seen appendFormat:@" g%@", percent(monitorNow.graphics)];
    if (look->network) [seen appendFormat:@" %@ %@", rate(monitorNow.up), rate(monitorNow.down)];
    [seen appendFormat:@" %d%d%d", look->graphs, look->numbers, look->used];
    const Past *graphs[] = {look->graphs && look->processor ? &pastProcessor : NULL, look->graphs && look->graphics ? &pastGraphics : NULL};
    for (int g = 0; g < 2; g++) {
        for (int i = 0; graphs[g] && i < (int)(kBarGraph / 2) && i < graphs[g]->count; i++) {
            // (To half a point: a pixel.)
            [seen appendFormat:@",%.0f", graphs[g]->values[graphs[g]->count - 1 - i] * kBarHeight * 2];
        }
        [seen appendString:@"/"];
    }
    return seen;
}

static void bar_show(void) {
    if (!monitorItem) return;
    static NSString *last;
    NSString *seen = bar_seen();
    if ([seen isEqual:last] && monitorItem.button.image) return;
    last = seen;
    // (A template, colored as the menu bar's are, unless memory's short:
    // then it says so in color.)
    bool alert = monitorLook.memory && monitorLooked && monitorNow.pressure_level > 0;
    NSImage *image = [NSImage imageWithSize:NSMakeSize(bar_draw(NSColor.blackColor, NSColor.blackColor, false), kBarHeight)
                                    flipped:NO
                             drawingHandler:^BOOL(__unused NSRect rect) {
                               NSColor *color = alert ? NSColor.labelColor : NSColor.blackColor;
                               bar_draw(color, alert ? pressure_color() : color, true);
                               return YES;
                             }];
    image.template = !alert;
    monitorItem.button.image = image;
    monitorItem.button.accessibilityLabel = monitorLooked ? bar_spoken() : @"System Monitor";
}

// ---- The menu.

@interface NFMonitorApp : NSObject
@property NSString *name, *path;
@property pid_t pid;
@property double cpu, memory;
@end

@implementation NFMonitorApp
@end

static const CGFloat kWide = 310, kSide = 14, kRow = 24;
static const CGFloat kMemoryColumn = 74, kProcessorColumn = 50;

@interface NFMonitorView : NSView
@property NSArray<NFMonitorApp *> *apps;   // those shown
@property NSArray<NFMonitorApp *> *known;  // all that were sent
@end

// Sorted by memory (else by the processor), as it was left.
static bool monitorByMemory;
static __weak NFMonitorView *monitorView;

@implementation NFMonitorView {
    NSMutableDictionary<NSString *, NSImage *> *_icons;
    NSMutableSet<NSNumber *> *_quitting;
    NSButton *_quit, *_byProcessor, *_byMemory;
    CGFloat _rowsTop;
    NSInteger _over;
}

- (instancetype)init {
    self = [super initWithFrame:NSMakeRect(0, 0, kWide, 100)];
    _icons = [NSMutableDictionary dictionary];
    _quitting = [NSMutableSet set];
    _over = -1;
    _byProcessor = [self button:@"CPU" action:@selector(sortByProcessor:)];
    _byMemory = [self button:@"Memory" action:@selector(sortByMemory:)];
    _quit = [NSButton buttonWithImage:symbol(@"xmark.circle.fill", 13, nil) target:self action:@selector(quit:)];
    _quit.bordered = NO;
    _quit.contentTintColor = NSColor.secondaryLabelColor;
    _quit.hidden = YES;
    [self addSubview:_quit];
    // (As tall as what it draws, which finds out where the apps are.)
    CGFloat tall = [self layOut:NO];
    [self setFrameSize:NSMakeSize(kWide, tall)];
    [self place];
    [self addTrackingArea:[[NSTrackingArea alloc] initWithRect:NSZeroRect
                                                       options:NSTrackingMouseMoved | NSTrackingMouseEnteredAndExited | NSTrackingActiveAlways | NSTrackingInVisibleRect
                                                         owner:self
                                                      userInfo:nil]];
    return self;
}

- (BOOL)isFlipped {
    return YES;
}

- (NSButton *)button:(NSString *)title action:(SEL)action {
    NSButton *button = [NSButton buttonWithTitle:title target:self action:action];
    button.bordered = NO;
    button.toolTip = [NSString stringWithFormat:@"Those using the most %@ first", [title isEqual:@"CPU"] ? @"of the processor" : @"memory"];
    [self addSubview:button];
    return button;
}

// The columns' names, the one it's sorted by darker.
- (void)place {
    CGFloat right = kWide - kSide;
    for (NSButton *button in @[ _byMemory, _byProcessor ]) {
        bool chosen = (button == _byMemory) == monitorByMemory;
        button.attributedTitle = [[NSAttributedString alloc] initWithString:button.title
                                                                 attributes:@{
                                                                     NSFontAttributeName : [NSFont systemFontOfSize:11 weight:chosen ? NSFontWeightSemibold : NSFontWeightRegular],
                                                                     NSForegroundColorAttributeName : chosen ? NSColor.labelColor : NSColor.secondaryLabelColor,
                                                                 }];
        button.accessibilityLabel = button.toolTip;
        NSSize size = button.attributedTitle.size;
        button.frame = NSMakeRect(right - ceil(size.width), _rowsTop - 21, ceil(size.width), 16);
        right -= kMemoryColumn;
    }
}

- (void)sortByProcessor:(__unused id)sender {
    [self sortByMemoryIs:false];
}

- (void)sortByMemory:(__unused id)sender {
    [self sortByMemoryIs:true];
}

- (void)sortByMemoryIs:(bool)memory {
    monitorByMemory = memory;
    [self place];
    [self chooseApps:YES];
}

// The apps shown: the first few, as they're sorted. While the pointer's
// over them they stay where they are (their numbers don't), so the one
// that's clicked is the one that was there.
- (void)chooseApps:(BOOL)sort {
    if (!sort && _over >= 0 && self.apps.count) {
        NSMutableArray *same = [NSMutableArray array];
        for (NFMonitorApp *app in self.apps) {
            NSUInteger at = [self.known indexOfObjectPassingTest:^BOOL(NFMonitorApp *k, __unused NSUInteger i, __unused BOOL *stop) {
              return k.pid == app.pid;
            }];
            [same addObject:at == NSNotFound ? app : self.known[at]];
        }
        self.apps = same;
    } else {
        NSArray *sorted = [self.known sortedArrayUsingComparator:^NSComparisonResult(NFMonitorApp *a, NFMonitorApp *b) {
          double x = monitorByMemory ? a.memory : a.cpu, y = monitorByMemory ? b.memory : b.cpu;
          return x > y ? NSOrderedAscending : x < y ? NSOrderedDescending : NSOrderedSame;
        }];
        self.apps = [sorted subarrayWithRange:NSMakeRange(0, MIN(sorted.count, (NSUInteger)Rows))];
    }
    [self pointAt:_over];
    self.needsDisplay = YES;
}

- (void)mouseMoved:(NSEvent *)event {
    CGFloat y = [self convertPoint:event.locationInWindow fromView:nil].y - _rowsTop;
    NSInteger row = y >= 0 ? (NSInteger)(y / kRow) : -1;
    [self pointAt:row < Rows ? row : -1];
}

- (void)mouseEntered:(NSEvent *)event {
    [self mouseMoved:event];
}

- (void)mouseExited:(__unused NSEvent *)event {
    [self pointAt:-1];
}

- (void)pointAt:(NSInteger)row {
    if (row != _over) self.needsDisplay = YES;
    _over = row;
    NFMonitorApp *app = row >= 0 && row < (NSInteger)self.apps.count ? self.apps[(NSUInteger)row] : nil;
    // (Not F2 itself, from its own menu.)
    _quit.hidden = !app || app.pid == NSProcessInfo.processInfo.processIdentifier || [_quitting containsObject:@(app.pid)];
    if (_quit.hidden) return;
    _quit.tag = app.pid;
    _quit.toolTip = [NSString stringWithFormat:@"Quit %@", app.name];
    _quit.accessibilityLabel = _quit.toolTip;
    _quit.frame = NSMakeRect(kWide - kSide - kMemoryColumn - kProcessorColumn - 20, _rowsTop + row * kRow + (kRow - 18) / 2, 18, 18);
}

- (void)quit:(NSButton *)button {
    [_quitting addObject:@(button.tag)];
    monitorTold(ToldQuit, button.tag);
    [self pointAt:_over];
    self.needsDisplay = YES;
}

- (NSImage *)icon:(NSString *)path {
    NSImage *icon = _icons[path];
    if (!icon) {
        icon = [NSWorkspace.sharedWorkspace iconForFile:path];
        _icons[path] = icon;
    }
    return icon;
}

// What's been, as a line over its shade, the newest at the right; `most`
// is as high as it goes.
- (void)graph:(const Past *)past in:(NSRect)box most:(double)most color:(NSColor *)color shade:(BOOL)shade {
    if (past->count < 2) return;
    CGFloat step = NSWidth(box) / (History - 1);
    NSBezierPath *line = [NSBezierPath bezierPath];
    line.lineWidth = 1.25;
    line.lineJoinStyle = NSLineJoinStyleRound;
    CGFloat left = NSMaxX(box) - (past->count - 1) * step;
    for (int i = 0; i < past->count; i++) {
        CGFloat share = most > 0 ? MIN(MAX(past->values[i] / most, 0), 1) : 0;
        // (The line's own width kept inside.)
        NSPoint at = NSMakePoint(left + i * step, NSMaxY(box) - 1 - share * (NSHeight(box) - 2));
        if (i == 0) [line moveToPoint:at];
        else [line lineToPoint:at];
    }
    [NSGraphicsContext saveGraphicsState];
    [[NSBezierPath bezierPathWithRoundedRect:box xRadius:5 yRadius:5] addClip];
    if (shade) {
        NSBezierPath *under = [line copy];
        [under lineToPoint:NSMakePoint(NSMaxX(box), NSMaxY(box))];
        [under lineToPoint:NSMakePoint(left, NSMaxY(box))];
        [under closePath];
        [[color colorWithAlphaComponent:0.22] setFill];
        [under fill];
    }
    [color setStroke];
    [line stroke];
    [NSGraphicsContext restoreGraphicsState];
}

static void box_draw(NSRect box) {
    [[NSColor.labelColor colorWithAlphaComponent:0.06] setFill];
    [[NSBezierPath bezierPathWithRoundedRect:box xRadius:5 yRadius:5] fill];
}

// A share of `box`, filled from its left.
static void bar_fill(NSRect box, double share, NSColor *color) {
    CGFloat round = NSHeight(box) / 2;
    [[NSColor.labelColor colorWithAlphaComponent:0.1] setFill];
    [[NSBezierPath bezierPathWithRoundedRect:box xRadius:round yRadius:round] fill];
    box.size.width = MAX(NSHeight(box), NSWidth(box) * MIN(MAX(share, 0), 1));
    [color setFill];
    [[NSBezierPath bezierPathWithRoundedRect:box xRadius:round yRadius:round] fill];
}

- (void)drawRect:(__unused NSRect)dirty {
    [self layOut:YES];
}

// Everything, from the top down; or only how tall it is.
- (CGFloat)layOut:(BOOL)draw {
    CGFloat left = kSide, right = kWide - kSide, wide = right - left, y = 6;
    NSFont *title = [NSFont systemFontOfSize:13 weight:NSFontWeightSemibold];
    NSFont *value = digits(13, NSFontWeightRegular), *small = digits(11, NSFontWeightRegular);
    NSColor *label = NSColor.labelColor, *second = NSColor.secondaryLabelColor;
    const nf_monitor_sample_t *now = &monitorNow;
    void (^rule)(CGFloat) = ^(CGFloat at) {
      if (!draw) return;
      [NSColor.separatorColor setFill];
      NSRectFillUsingOperation(NSMakeRect(left, at, wide, 1), NSCompositingOperationSourceOver);
    };

    // The processor: all of it, then each core.
    if (draw) {
        draw_text(@"Processor", left, y + 8, title, label);
        draw_text_right(monitorLooked ? percent(now->user + now->system) : @"–", right, y + 8, value, label);
        NSRect box = NSMakeRect(left, y + 21, wide, 40);
        box_draw(box);
        [self graph:&pastProcessor in:box most:1 color:NSColor.systemBlueColor shade:YES];
        int n = MAX(now->core_count, 1);
        CGFloat gap = n > 32 ? 1 : 3, each = MIN((wide - gap * (n - 1)) / n, 24);
        for (int i = 0; i < now->core_count; i++) {
            NSRect core = NSMakeRect(left + i * (each + gap), y + 66, each, 16);
            NSBezierPath *round = [NSBezierPath bezierPathWithRoundedRect:core xRadius:2 yRadius:2];
            [[label colorWithAlphaComponent:0.06] setFill];
            [round fill];
            [NSGraphicsContext saveGraphicsState];
            [round addClip];
            [NSColor.systemBlueColor setFill];
            CGFloat tall = MIN(MAX(now->cores[i], 0), 1) * NSHeight(core);
            NSRectFill(NSMakeRect(NSMinX(core), NSMaxY(core) - tall, each, tall));
            [NSGraphicsContext restoreGraphicsState];
        }
        NSString *said = [NSString stringWithFormat:@"Apps %@, system %@", percent(now->user), percent(now->system)];
        if (NSProcessInfo.processInfo.thermalState >= NSProcessInfoThermalStateSerious) said = [said stringByAppendingString:@". Hot, so macOS is slowing it down"];
        draw_text(said, left, y + 92, small, second);
    }
    y += 109;
    rule(y - 4);

    // The memory: its pressure over time, and what's using it.
    y += 5;
    if (draw) {
        draw_text(@"Memory", left, y + 8, title, label);
        draw_text_right([NSString stringWithFormat:@"%@ of %.0f GB", memory_size(memory_used()), now->memory_total / 1073741824.0], right, y + 8, value, label);
        NSRect box = NSMakeRect(left, y + 21, wide, 30);
        box_draw(box);
        [self graph:&pastPressure in:box most:1 color:pressure_color() shade:YES];
        draw_text([NSString stringWithFormat:@"Pressure %@, %@", percent(now->pressure), pressure_word()], left, y + 61, small, second);
        if (now->swap >= 1048576) draw_text_right([NSString stringWithFormat:@"%@ swapped to disk", memory_size(now->swap)], right, y + 61, small, second);
        NSString *parts = [NSString stringWithFormat:@"Apps %@, wired %@, compressed %@", memory_size(now->memory_apps), memory_size(now->memory_wired), memory_size(now->memory_compressed)];
        draw_text(parts, left, y + 76, small, second);
    }
    y += 93;
    rule(y - 4);

    // Graphics, on a line (a Mac that doesn't say has none).
    y += 5;
    if (draw) {
        draw_text(@"Graphics", left, y + 9, title, label);
        NSRect box = NSMakeRect(left + 86, y, wide - 86 - 44, 18);
        box_draw(box);
        if (now->graphics >= 0) [self graph:&pastGraphics in:box most:1 color:NSColor.systemPurpleColor shade:YES];
        draw_text_right(now->graphics >= 0 && monitorLooked ? percent(now->graphics) : @"–", right, y + 9, value, label);
    }
    y += 27;
    rule(y - 1);

    // The network: down shaded, up a line, both to the same height.
    y += 8;
    if (draw) {
        draw_text(@"Network", left, y + 8, title, label);
        CGFloat x = right - text_width(rate(now->up), value);
        draw_text(rate(now->up), x, y + 8, value, label);
        draw_text(@"↑", x - 13, y + 8, title, NSColor.systemOrangeColor);
        x = right - 96 - text_width(rate(now->down), value);
        draw_text(rate(now->down), x, y + 8, value, label);
        draw_text(@"↓", x - 13, y + 8, title, NSColor.systemTealColor);
        NSRect box = NSMakeRect(left, y + 21, wide, 30);
        box_draw(box);
        // (As high as the most there's been: 100 KB/s at least, so a
        // trickle isn't a flood.)
        double most = 100e3;
        for (int i = 0; i < pastDown.count; i++) most = MAX(most, MAX(pastDown.values[i], pastUp.values[i]));
        [self graph:&pastDown in:box most:most color:NSColor.systemTealColor shade:YES];
        [self graph:&pastUp in:box most:most color:NSColor.systemOrangeColor shade:NO];
    }
    y += 62;
    rule(y - 3);

    // The disk.
    y += 6;
    if (draw) {
        draw_text(@"Disk", left, y + 8, title, label);
        if (monitorDiskSize > 0) {
            double free = monitorDiskFree / monitorDiskSize;
            draw_text_right([NSString stringWithFormat:@"%@ free of %@", disk_size(monitorDiskFree), disk_size(monitorDiskSize)], right, y + 8, value, label);
            bar_fill(NSMakeRect(left, y + 22, wide, 6), 1 - free, free < 0.05 ? NSColor.systemRedColor : NSColor.systemGrayColor);
        }
    }
    y += 38;
    rule(y - 3);

    // The apps.
    y += 5;
    if (draw) draw_text(@"Apps", left, y + 9, title, label);
    y += 22;
    _rowsTop = y;
    if (draw && !self.apps.count) draw_text(@"Looking…", left, y + kRow / 2, small, second);
    for (NSUInteger i = 0; draw && i < self.apps.count; i++) {
        NFMonitorApp *app = self.apps[i];
        CGFloat top = y + i * kRow, middle = top + kRow / 2;
        if ((NSInteger)i == _over) {
            [[label colorWithAlphaComponent:0.08] setFill];
            [[NSBezierPath bezierPathWithRoundedRect:NSMakeRect(left - 6, top + 1, wide + 12, kRow - 2) xRadius:6 yRadius:6] fill];
        }
        [[self icon:app.path] drawInRect:NSMakeRect(left, middle - 8, 16, 16) fromRect:NSZeroRect operation:NSCompositingOperationSourceOver fraction:1 respectFlipped:YES hints:nil];
        NSMutableParagraphStyle *cut = [NSMutableParagraphStyle new];
        cut.lineBreakMode = NSLineBreakByTruncatingTail;
        NSFont *font = [NSFont systemFontOfSize:13];
        CGFloat room = wide - 22 - kMemoryColumn - kProcessorColumn - ((NSInteger)i == _over ? 20 : 0);
        CGFloat tall = ceil(font.ascender - font.descender);
        [app.name drawWithRect:NSMakeRect(left + 22, middle - tall / 2, room, tall)
                       options:NSStringDrawingUsesLineFragmentOrigin | NSStringDrawingTruncatesLastVisibleLine
                    attributes:@{NSFontAttributeName : font, NSForegroundColorAttributeName : label, NSParagraphStyleAttributeName : cut}
                       context:nil];
        if ([_quitting containsObject:@(app.pid)]) {
            bool gone = ![NSRunningApplication runningApplicationWithProcessIdentifier:app.pid];
            draw_text_right(gone ? @"Quit" : @"Quitting…", right, middle, small, second);
            continue;
        }
        draw_text_right(percent_of_core(app.cpu), right - kMemoryColumn, middle, digits(12, NSFontWeightRegular), monitorByMemory ? second : label);
        draw_text_right(memory_size(app.memory), right, middle, digits(12, NSFontWeightRegular), monitorByMemory ? label : second);
    }
    return y + Rows * kRow + 2;
}

@end

@interface NFMonitorTarget : NSObject <NSMenuDelegate>
@end

@implementation NFMonitorTarget
- (void)menuNeedsUpdate:(NSMenu *)menu {
    if (menu.itemArray.firstObject.view) return;
    NFMonitorView *view = [NFMonitorView new];
    monitorView = view;
    menu.itemArray.firstObject.view = view;
}
- (void)menuWillOpen:(__unused NSMenu *)menu {
    monitorOpen = true;
    if (monitorTold) monitorTold(ToldOpened, 0);
}
- (void)menuDidClose:(NSMenu *)menu {
    monitorOpen = false;
    if (monitorTold) monitorTold(ToldClosed, 0);
    // (Once it's done closing: its icons and all, let go of.)
    [self performSelector:@selector(empty:) withObject:menu afterDelay:0.5];
}
- (void)empty:(NSMenu *)menu {
    if (!monitorOpen) menu.itemArray.firstObject.view = nil;
}
- (void)settings:(__unused id)sender {
    monitorTold(ToldSettings, 0);
}
- (void)activity:(__unused id)sender {
    NSURL *app = [NSWorkspace.sharedWorkspace URLForApplicationWithBundleIdentifier:@"com.apple.ActivityMonitor"];
    if (app) [NSWorkspace.sharedWorkspace openApplicationAtURL:app configuration:NSWorkspaceOpenConfiguration.configuration completionHandler:nil];
}
- (void)open {
    [monitorItem.button performClick:nil];
}
- (void)asleep:(__unused NSNotification *)note {
    if (monitorTold) monitorTold(ToldAsleep, 0);
}
- (void)awake:(__unused NSNotification *)note {
    if (monitorTold) monitorTold(ToldAwake, 0);
}
@end

static NFMonitorTarget *monitorTarget;

// ---- From F2.

// Up, as `look` says; or gone (NULL). On the main thread.
void nf_monitor_setup(const nf_monitor_look_t *look, nf_monitor_told told) {
    @autoreleasepool {
        monitorTold = told;
        NSNotificationCenter *center = NSWorkspace.sharedWorkspace.notificationCenter;
        if (!look) {
            if (monitorItem) [NSStatusBar.systemStatusBar removeStatusItem:monitorItem];
            if (monitorTarget) [center removeObserver:monitorTarget];
            monitorItem = nil;
            monitorTarget = nil;
            monitorLooked = false;
            pastProcessor.count = pastPressure.count = pastGraphics.count = pastDown.count = pastUp.count = 0;
            return;
        }
        monitorLook = *look;
        if (!monitorItem) {
            monitorTarget = [NFMonitorTarget new];
            [center addObserver:monitorTarget selector:@selector(asleep:) name:NSWorkspaceScreensDidSleepNotification object:nil];
            [center addObserver:monitorTarget selector:@selector(awake:) name:NSWorkspaceScreensDidWakeNotification object:nil];
            NSMenu *menu = [NSMenu new];
            menu.delegate = monitorTarget;
            [menu addItem:[NSMenuItem new]];
            [menu addItem:NSMenuItem.separatorItem];
            NSMenuItem *activity = [[NSMenuItem alloc] initWithTitle:@"Activity Monitor" action:@selector(activity:) keyEquivalent:@""];
            NSMenuItem *settings = [[NSMenuItem alloc] initWithTitle:@"Monitor Settings…" action:@selector(settings:) keyEquivalent:@""];
            for (NSMenuItem *item in @[ activity, settings ]) {
                item.target = monitorTarget;
                [menu addItem:item];
            }
            monitorItem = [NSStatusBar.systemStatusBar statusItemWithLength:NSVariableStatusItemLength];
            // (So it stays where it's dragged to.)
            monitorItem.autosaveName = @"Monitor";
            monitorItem.menu = menu;
        }
        bar_show();
    }
}

// How it's doing now. (From the thread that looks: shown on the main one.)
void nf_monitor_sample(const nf_monitor_sample_t *sample) {
    nf_monitor_sample_t now = *sample;
    dispatch_async(dispatch_get_main_queue(), ^{
      if (!monitorItem) return;
      monitorNow = now;
      monitorLooked = true;
      past_add(&pastProcessor, now.user + now.system);
      past_add(&pastPressure, now.pressure);
      past_add(&pastGraphics, MAX(now.graphics, 0));
      past_add(&pastDown, now.down);
      past_add(&pastUp, now.up);
      bar_show();
      monitorView.needsDisplay = YES;
    });
}

void nf_monitor_disk(double free, double size) {
    dispatch_async(dispatch_get_main_queue(), ^{
      monitorDiskFree = free;
      monitorDiskSize = size;
      monitorView.needsDisplay = YES;
    });
}

void nf_monitor_apps(const nf_monitor_app_t *apps, size_t count) {
    @autoreleasepool {
        NSMutableArray<NFMonitorApp *> *known = [NSMutableArray array];
        for (size_t i = 0; i < count; i++) {
            NFMonitorApp *app = [NFMonitorApp new];
            app.name = @(apps[i].name) ?: @"";
            app.path = @(apps[i].path) ?: @"";
            app.pid = apps[i].pid;
            app.cpu = apps[i].cpu;
            app.memory = apps[i].memory;
            [known addObject:app];
        }
        dispatch_async(dispatch_get_main_queue(), ^{
          NFMonitorView *view = monitorView;
          view.known = known;
          [view chooseApps:NO];
        });
    }
}

// Its menu, opened as a click does. (From the run loop, not from here: the
// menu runs its own till it's closed, and F2 would wait for it.)
void nf_monitor_open(void) {
    [monitorTarget performSelector:@selector(open) withObject:nil afterDelay:0];
}

// How busy the graphics are, 0 to 1, as their driver says (the busiest, on
// a Mac with two); less than nothing if it doesn't.
double nf_graphics_use(void) {
    double most = -1;
    io_iterator_t each = 0;
    if (IOServiceGetMatchingServices(MACH_PORT_NULL, IOServiceMatching("IOAccelerator"), &each) != KERN_SUCCESS) return most;
    for (io_object_t service; (service = IOIteratorNext(each)); IOObjectRelease(service)) {
        CFTypeRef found = IORegistryEntryCreateCFProperty(service, CFSTR("PerformanceStatistics"), kCFAllocatorDefault, 0);
        if (!found) continue;
        if (CFGetTypeID(found) == CFDictionaryGetTypeID()) {
            NSNumber *used = ((__bridge NSDictionary *)found)[@"Device Utilization %"];
            if ([used isKindOfClass:NSNumber.class]) most = MAX(most, MIN(used.doubleValue / 100, 1));
        }
        CFRelease(found);
    }
    IOObjectRelease(each);
    return most;
}

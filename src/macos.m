#import <AppKit/AppKit.h>
#import <IOKit/IOKitLib.h>
#import <QuartzCore/QuartzCore.h>
#import <mach/mach.h>
#import <mach/mach_time.h>
#import <net/if.h>
#import <net/route.h>
#import <sys/mount.h>
#import <sys/sysctl.h>

// The same layout as Machine in stats.rs. Rates are computed from successive totals.
typedef struct {
    uint64_t busy, idle, used, ram, swap, available;
    uint64_t read, write, received, sent;
    uint64_t ticks;
    double seconds_per_tick;
    int32_t gpu, battery, cores;
    uint32_t pressure;
    char chip[96];
} Machine;

static id properties(io_object_t service, NSString *key) {
    return CFBridgingRelease(IORegistryEntryCreateCFProperty(
        service, (__bridge CFStringRef)key, kCFAllocatorDefault, 0));
}

static void hardware(Machine *m) {
    io_iterator_t disks;
    if (IOServiceGetMatchingServices(kIOMainPortDefault, IOServiceMatching("IOBlockStorageDriver"), &disks) == KERN_SUCCESS) {
        io_object_t disk;
        bool found = false;
        while ((disk = IOIteratorNext(disks))) {
            NSDictionary *stats = properties(disk, @"Statistics");
            if (stats) {
                found = true;
                m->read += [stats[@"Bytes (Read)"] unsignedLongLongValue];
                m->write += [stats[@"Bytes (Write)"] unsignedLongLongValue];
            }
            IOObjectRelease(disk);
        }
        IOObjectRelease(disks);
        if (!found) m->read = UINT64_MAX;
    } else m->read = UINT64_MAX;

    io_object_t gpu = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("IOAccelerator"));
    if (gpu) {
        NSNumber *value = properties(gpu, @"PerformanceStatistics")[@"Device Utilization %"];
        if (value) m->gpu = value.intValue;
        IOObjectRelease(gpu);
    }
    io_object_t battery = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("AppleSmartBattery"));
    if (battery) {
        NSNumber *charge = properties(battery, @"CurrentCapacity");
        NSNumber *max = properties(battery, @"MaxCapacity");
        if (charge && max.intValue > 0) m->battery = 100 * charge.intValue / max.intValue;
        IOObjectRelease(battery);
    }
}

// Read 64-bit interface counters. Count physical ports once, excluding VPN and loopback copies.
static void network(Machine *m) {
    int mib[] = {CTL_NET, PF_ROUTE, 0, 0, NET_RT_IFLIST2, 0};
    size_t len;
    m->received = UINT64_MAX;
    if (sysctl(mib, 6, NULL, &len, NULL, 0)) return;
    NSMutableData *data = [NSMutableData dataWithLength:len];
    if (sysctl(mib, 6, data.mutableBytes, &len, NULL, 0)) return;
    const char *p = data.bytes;
    const char *end = p + len;
    while ((size_t)(end - p) >= sizeof(struct rt_msghdr)) {
        const struct if_msghdr2 *msg = (const void *)p;
        if (!msg->ifm_msglen || msg->ifm_msglen > end - p) break;
        if (msg->ifm_type == RTM_IFINFO2 && msg->ifm_msglen >= sizeof(*msg)) {
            char name[IF_NAMESIZE];
            if (if_indextoname(msg->ifm_index, name) && !strncmp(name, "en", 2)) {
                if (m->received == UINT64_MAX) m->received = 0;
                m->received += msg->ifm_data.ifi_ibytes;
                m->sent += msg->ifm_data.ifi_obytes;
            }
        }
        p += msg->ifm_msglen;
    }
}

bool raster_machine(Machine *m) {
    @autoreleasepool {
        host_t host = mach_host_self();
        host_cpu_load_info_data_t cpu;
        vm_statistics64_data_t vm;
        mach_msg_type_number_t nc = HOST_CPU_LOAD_INFO_COUNT, nv = HOST_VM_INFO64_COUNT;
        bool ok = host_statistics(host, HOST_CPU_LOAD_INFO, (host_info_t)&cpu, &nc) == KERN_SUCCESS
               && host_statistics64(host, HOST_VM_INFO64, (host_info64_t)&vm, &nv) == KERN_SUCCESS;
        mach_port_deallocate(mach_task_self(), host);
        mach_timebase_info_data_t timebase;
        if (!ok || mach_timebase_info(&timebase) != KERN_SUCCESS) return false;
        m->ticks = mach_absolute_time();
        m->seconds_per_tick = 1e-9 * timebase.numer / timebase.denom;
        m->busy = (uint64_t)cpu.cpu_ticks[CPU_STATE_USER] + cpu.cpu_ticks[CPU_STATE_SYSTEM] + cpu.cpu_ticks[CPU_STATE_NICE];
        m->idle = cpu.cpu_ticks[CPU_STATE_IDLE];
        m->ram = NSProcessInfo.processInfo.physicalMemory;
        // File-backed cache and purgeable pages can be reclaimed.
        m->used = ((uint64_t)vm.internal_page_count + vm.wire_count + vm.compressor_page_count - vm.purgeable_count) * vm_kernel_page_size;
        m->cores = (int32_t)NSProcessInfo.processInfo.activeProcessorCount;
        size_t len = sizeof(m->chip);
        sysctlbyname("machdep.cpu.brand_string", m->chip, &len, NULL, 0);
        len = sizeof(m->pressure);
        if (sysctlbyname("kern.memorystatus_vm_pressure_level", &m->pressure, &len, NULL, 0)) {
            m->pressure = 0;
        }
        struct xsw_usage swap;
        len = sizeof(swap);
        m->swap = sysctlbyname("vm.swapusage", &swap, &len, NULL, 0) ? UINT64_MAX : swap.xsu_used;
        struct statfs fs;
        m->available = statfs("/", &fs) ? UINT64_MAX : (uint64_t)fs.f_bavail * fs.f_bsize;
        m->gpu = m->battery = -1;
        hardware(m);
        network(m);
        return true;
    }
}

// AppKit supplies the actual installed icons and SF Symbols. GPUI expects BGRA pixels.
bool raster_icon(const char *key, uint8_t *pixels, int side) {
    @autoreleasepool {
        NSString *name = [NSString stringWithUTF8String:key];
        BOOL app = [name hasPrefix:@"/"];
        NSImage *image = app ? [NSWorkspace.sharedWorkspace iconForFile:name]
                             : [NSImage imageWithSystemSymbolName:name accessibilityDescription:nil];
        if (!image) return false;
        CGColorSpaceRef space = CGColorSpaceCreateDeviceRGB();
        CGContextRef bitmap = CGBitmapContextCreate(pixels, side, side, 8, side * 4, space,
            kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little);
        CGColorSpaceRelease(space);
        if (!bitmap) return false;
        [NSGraphicsContext saveGraphicsState];
        NSGraphicsContext.currentContext = [NSGraphicsContext graphicsContextWithCGContext:bitmap flipped:NO];
        NSSize size = image.size;
        CGFloat scale = side / MAX(size.width, size.height);
        NSRect rect = NSMakeRect((side - size.width * scale) / 2, (side - size.height * scale) / 2,
                                 size.width * scale, size.height * scale);
        [image drawInRect:rect fromRect:NSZeroRect operation:NSCompositingOperationCopy fraction:1];
        [NSGraphicsContext restoreGraphicsState];
        CGContextRelease(bitmap);
        return true;
    }
}

// One layer per chart lets the compositor scroll the trace without waking GPUI every frame.
typedef struct {
    CALayer *clip, *dots;
    CAShapeLayer *line, *area;
    CATextLayer *number;
    NSData *samples;
    double tick;
} Plot;
static Plot plots[4];

bool raster_reduce_motion(void) {
    return NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion;
}

// Blend successive real readings without redrawing the process table for each frame.
void raster_number(unsigned index, const char *text, bool live, double x, double y, double w, double h) {
    NSView *view = (NSApp.mainWindow ?: NSApp.windows.firstObject).contentView;
    if (!view.layer || index >= 4) return;
    CATextLayer *label = plots[index].number;
    NSString *value = [NSString stringWithUTF8String:text];
    CGRect frame = CGRectMake(x + 11, NSHeight(view.bounds) - y - h + 1, w - 15, h - 4);
    BOOL resize = !CGRectEqualToRect(frame, label.frame) || label.contentsScale != view.window.backingScaleFactor;
    BOOL changed = ![[(NSAttributedString *)label.string string] isEqualToString:value];
    if (!live) [label removeAllAnimations];
    if (!changed && !resize) return;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    if (!label) {
        label = plots[index].number = [CATextLayer layer];
        label.zPosition = 1;
        [view.layer addSublayer:label];
    }
    label.frame = frame;
    label.contentsScale = view.window.backingScaleFactor;
    if (live && !resize) {
        CATransition *fade = [CATransition animation];
        fade.duration = 0.18;
        fade.type = kCATransitionFade;
        [label addAnimation:fade forKey:kCATransition];
    }
    BOOL compact = h <= 30;
    NSMutableAttributedString *string = [[NSMutableAttributedString alloc] initWithString:value attributes:@{
        NSFontAttributeName: [NSFont monospacedDigitSystemFontOfSize:compact ? 21 : 25 weight:NSFontWeightMedium],
        NSForegroundColorAttributeName: [NSColor colorWithWhite:0.95 alpha:1]
    }];
    NSRange space = [value rangeOfString:@" "];
    if (space.location != NSNotFound) {
        [string addAttributes:@{
            NSFontAttributeName: [NSFont systemFontOfSize:compact ? 12 : 13],
            NSForegroundColorAttributeName: [NSColor colorWithSRGBRed:0.69 green:0.69 blue:0.72 alpha:1],
        } range:NSMakeRange(space.location, value.length - space.location)];
    }
    label.string = string;
    [CATransaction commit];
}

static void dither(CALayer *layer, CGColorRef color) {
    static const uint8_t bayer[4][4] = {{0,8,2,10},{12,4,14,6},{3,11,1,9},{15,7,13,5}};
    size_t w = ceil(layer.bounds.size.width / 2), h = ceil(layer.bounds.size.height / 2);
    CGColorSpaceRef space = CGColorSpaceCreateDeviceRGB();
    CGContextRef bitmap = CGBitmapContextCreate(NULL, w, h, 8, 0, space, (CGBitmapInfo)kCGImageAlphaPremultipliedLast);
    CGColorSpaceRelease(space);
    if (!bitmap) return;
    CGContextSetFillColorWithColor(bitmap, color);
    for (size_t y = 0; y < h; y++) {
        CGFloat t = (CGFloat)y / h;
        CGContextSetAlpha(bitmap, 0.18 + 0.60 * t);
        for (size_t x = 0; x < w; x++) {
            if ((bayer[y%4][x%4] + 0.5) / 16 < 0.15 + 0.72 * t)
                CGContextFillRect(bitmap, CGRectMake(x, y, 1, 1));
        }
    }
    layer.contents = CFBridgingRelease(CGBitmapContextCreateImage(bitmap));
    CGContextRelease(bitmap);
}

// Both paths use the same control points so each measured peak moves to its new x.
static CGPathRef curve(const float *values, size_t n, CGFloat step, CGFloat h,
                       BOOL prepend, BOOL append, float extra, BOOL fill) {
    CGMutablePathRef path = CGPathCreateMutable();
    BOOL pen = NO;
    CGFloat left = 0;
    // The incoming vertex starts off the right edge and the outgoing one ends off the left.
    for (NSInteger i = -prepend; i < (NSInteger)n + append; i++) {
        float value = i < 0 || i >= (NSInteger)n ? extra : values[i];
        if (value < 0) { pen = NO; continue; }
        CGFloat x = i * step, y = 1 + (h - 2) * value;
        if (!pen) {
            CGPathMoveToPoint(path, NULL, x, y);
            left = x;
        } else {
            CGPoint prev = CGPathGetCurrentPoint(path);
            CGFloat dx = (x - prev.x) * 0.35;
            CGPathAddCurveToPoint(path, NULL, prev.x + dx, prev.y, x - dx, y, x, y);
        }
        pen = YES;
        if (n == 1) CGPathAddLineToPoint(path, NULL, step, y);
        if (fill && (i + 1 == (NSInteger)n + append ||
                     (i + 1 == (NSInteger)n ? extra : values[i+1]) < 0)) {
            CGPathAddLineToPoint(path, NULL, n == 1 ? step : x, 0);
            CGPathAddLineToPoint(path, NULL, left, 0);
            CGPathCloseSubpath(path);
        }
    }
    return path;
}

void raster_plot(unsigned index, unsigned rgb, const float *samples, size_t n, double tick,
                 bool live, double x, double y, double w, double h) {
    NSView *view = (NSApp.mainWindow ?: NSApp.windows.firstObject).contentView;
    if (!view.layer || index >= 4 || w < 2 || h < 2) return;
    Plot *p = &plots[index];
    CGRect frame = CGRectMake(x, NSHeight(view.bounds) - y - h, w, h);
    BOOL resize = !CGRectEqualToRect(frame, p->clip.frame) ||
                  p->line.contentsScale != view.window.backingScaleFactor;
    size_t count = p->samples.length / sizeof(float);
    if (!resize && p->tick == tick && count == n) {
        if (!live) {
            [p->line removeAnimationForKey:@"path"];
            [p->area removeAnimationForKey:@"path"];
        }
        return;
    }
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    if (!p->clip) {
        p->clip = [CALayer layer];
        p->clip.masksToBounds = YES;
        p->clip.cornerRadius = 4;
        p->clip.maskedCorners = kCALayerMinXMinYCorner | kCALayerMaxXMinYCorner;
        p->clip.zPosition = 1;
        p->dots = [CALayer layer];
        p->dots.magnificationFilter = kCAFilterNearest;
        p->area = [CAShapeLayer layer];
        p->dots.mask = p->area;
        p->line = [CAShapeLayer layer];
        p->line.strokeColor = [NSColor colorWithSRGBRed:(rgb >> 16) / 255.0
            green:((rgb >> 8) & 255) / 255.0 blue:(rgb & 255) / 255.0 alpha:1].CGColor;
        p->line.lineWidth = 1.8;
        p->line.lineJoin = kCALineJoinRound;
        p->line.fillColor = nil;
        [p->clip addSublayer:p->dots];
        [p->clip addSublayer:p->line];
        [view.layer addSublayer:p->clip];
    }
    p->clip.frame = frame;
    if (resize) {
        p->dots.frame = p->line.frame = p->area.frame = p->clip.bounds;
        p->area.contentsScale = p->line.contentsScale = view.window.backingScaleFactor;
        dither(p->dots, p->line.strokeColor);
    }
    const float *old = p->samples.bytes;
    float first[2];
    if (count == 1 && n == 2) {
        // A lone sample is drawn as a horizontal line across the whole plot.
        first[0] = first[1] = old[0];
        old = first;
        count = 2;
    }
    BOOL advance = !resize && live && count >= 2 && (n == count || n == count + 1)
                   && tick > p->tick && tick - p->tick < 1.5;
    // Gaps in a metric have to break both paths at the same vertex.
    for (size_t i = n == count; advance && i < count; i++)
        if ((old[i] < 0) != (samples[i - (n == count)] < 0)) advance = NO;

    for (int fill = 0; fill <= 1; fill++) {
        CAShapeLayer *shape = fill ? p->area : p->line;
        CGPathRef end = curve(samples, n, w / MAX(1, (NSInteger)n-1), h,
                              advance && n == count, NO, advance ? old[0] : 0, fill);
        shape.path = end;
        CGPathRelease(end);
        if (!advance) {
            [shape removeAnimationForKey:@"path"];
            continue;
        }
        CABasicAnimation *move = [CABasicAnimation animationWithKeyPath:@"path"];
        move.fromValue = CFBridgingRelease(curve(old, count, w/(count-1), h, NO, YES, samples[n-1], fill));
        move.toValue = (__bridge id)shape.path;
        move.duration = 1.0;
        move.timingFunction = [CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionLinear];
        [shape addAnimation:move forKey:@"path"];
    }
    p->samples = [NSData dataWithBytes:samples length:n * sizeof(float)];
    p->tick = tick;
    [CATransaction commit];
}

// GPUI draws into a single Metal view. Keep stable VoiceOver elements for the visible readings.
void raster_readout(const char *value, double x, double y, double width, double height) {
    static NSMutableArray<NSAccessibilityElement *> *items;
    static NSUInteger next;
    NSView *view = (NSApp.mainWindow ?: NSApp.windows.firstObject).contentView;
    if (!view) return;
    if (!items) {
        // Two Metal drawables keep one frame in flight and one on screen.
        CALayer *backing = view.subviews.firstObject.layer;
        if ([backing isKindOfClass:CAMetalLayer.class]) {
            ((CAMetalLayer *)backing).maximumDrawableCount = 2;
        }
        items = [NSMutableArray array];
        view.accessibilityElement = YES;
        view.accessibilityRole = NSAccessibilityGroupRole;
        view.accessibilityLabel = @"System usage";
        view.accessibilityHelp = @"Command F searches. Tab changes the filter. Command 1 through 4 sorts by CPU, memory, disk or network. Left and right browse history. Up and down select rows, then right expands and left collapses. Space pauses or returns to live.";
    }
    if (!value) {
        if (items.count > next) [items removeObjectsInRange:NSMakeRange(next, items.count - next)];
        if (view.accessibilityChildren.count != next) view.accessibilityChildren = items.copy;
        next = 0;
        return;
    }
    if (items.count == next) {
        [items addObject:[NSAccessibilityElement accessibilityElementWithRole:NSAccessibilityStaticTextRole
                                        frame:NSZeroRect label:nil parent:view]];
    }
    NSAccessibilityElement *item = items[next++];
    item.accessibilityFrameInParentSpace = NSMakeRect(x, NSHeight(view.bounds) - y - height, width, height);
    item.accessibilityValue = [NSString stringWithUTF8String:value];
}

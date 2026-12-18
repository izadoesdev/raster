#import <AppKit/AppKit.h>
#import <IOKit/IOKitLib.h>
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

// GPUI draws into a single Metal view. Keep stable VoiceOver elements for the visible readings.
void raster_readout(const char *value, double x, double y, double width, double height) {
    static NSMutableArray<NSAccessibilityElement *> *items;
    static NSUInteger next;
    NSView *view = (NSApp.mainWindow ?: NSApp.windows.firstObject).contentView;
    if (!view) return;
    if (!items) {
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

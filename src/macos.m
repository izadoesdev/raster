#import <AppKit/AppKit.h>
#import <IOKit/IOKitLib.h>
#import <QuartzCore/QuartzCore.h>
#import <libproc.h>
#import <sys/proc.h>
#import <mach/mach.h>
#import <mach/mach_time.h>
#import <os/lock.h>
#import <net/if.h>
#import <net/route.h>
#import <sys/ioctl.h>
#import <sys/kern_control.h>
#import <sys/mount.h>
#import <sys/sys_domain.h>
#import <sys/sysctl.h>

// The same layout as Machine in stats.rs. Rates are computed from successive totals.
typedef struct {
    uint64_t gpu_memory, wired, compressed;
    uint32_t performance, efficiency, gpu_cores;
    int32_t renderer, tiler, cycles, thermal, power;
    float celsius[2];
    char gpu_name[96];
} Hardware;

typedef struct {
    uint64_t busy, idle, used, ram, swap, available;
    uint64_t read, write, received, sent;
    uint64_t ticks;
    double seconds_per_tick;
    int32_t gpu, battery, cores;
    uint32_t pressure;
    char chip[96];
    Hardware hardware;
} Machine;

static id properties(io_object_t service, NSString *key) {
    return CFBridgingRelease(IORegistryEntryCreateCFProperty(
        service, (__bridge CFStringRef)key, kCFAllocatorDefault, 0));
}

static int32_t utilization(NSNumber *value) {
    return [value isKindOfClass:NSNumber.class] && value.doubleValue >= 0 && value.doubleValue <= 100
        ? value.intValue : -1;
}

static void hardware(Machine *m, bool dashboard) {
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
    Hardware *h = &m->hardware;
    if (gpu) {
        NSDictionary *stats = properties(gpu, @"PerformanceStatistics");
        if ([stats isKindOfClass:NSDictionary.class]) {
            m->gpu = utilization(stats[@"Device Utilization %"]);
            if (dashboard) {
                h->renderer = utilization(stats[@"Renderer Utilization %"]);
                h->tiler = utilization(stats[@"Tiler Utilization %"]);
                NSNumber *memory = stats[@"In use system memory"];
                if ([memory isKindOfClass:NSNumber.class] && memory.longLongValue >= 0)
                    h->gpu_memory = memory.unsignedLongLongValue;
            }
        }
        IOObjectRelease(gpu);
    }
    io_object_t battery = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("AppleSmartBattery"));
    if (battery) {
        NSNumber *charge = properties(battery, @"CurrentCapacity");
        NSNumber *max = properties(battery, @"MaxCapacity");
        if ([charge isKindOfClass:NSNumber.class] && [max isKindOfClass:NSNumber.class] &&
            max.doubleValue > 0 && charge.doubleValue >= 0 && charge.doubleValue <= max.doubleValue)
            m->battery = 100 * charge.doubleValue / max.doubleValue;
        if (dashboard) {
            NSNumber *cycles = properties(battery, @"CycleCount");
            if ([cycles isKindOfClass:NSNumber.class] && cycles.unsignedLongLongValue <= INT32_MAX)
                h->cycles = cycles.intValue;
            NSNumber *external = properties(battery, @"ExternalConnected");
            NSNumber *charging = properties(battery, @"IsCharging");
            if ([external isKindOfClass:NSNumber.class]) {
                if (!external.boolValue) h->power = 1;
                else if (![charging isKindOfClass:NSNumber.class]) h->power = 2;
                else h->power = charging.boolValue ? 3 : 4;
            }
        }
        IOObjectRelease(battery);
    }
}

// Read-only AppleSMC key metadata (9) and data (5). Only float sensors report
// Celsius in this layout. Missing or unfamiliar keys do not contribute to the mean.
typedef struct {
    uint32_t key;
    uint8_t version[6];
    uint32_t limits[4];
    struct { uint32_t size, type; uint8_t attributes; } info;
    uint8_t result, status, command;
    uint32_t index;
    uint8_t data[32];
} SensorMessage;
_Static_assert(sizeof(SensorMessage) == 80, "AppleSMC message layout");

static bool readSensor(io_connect_t port, uint32_t key, uint32_t bytes, SensorMessage *reply) {
    SensorMessage request = { .key = key, .command = bytes ? 5 : 9, .info.size = bytes };
    size_t size = sizeof(*reply);
    return IOConnectCallStructMethod(port, 2, &request, sizeof(request), reply, &size) == KERN_SUCCESS &&
           size == sizeof(*reply) && !reply->result;
}

static bool sensorType(io_connect_t port, uint32_t key, uint32_t type, uint32_t size) {
    SensorMessage meta;
    return readSensor(port, key, 0, &meta) && meta.info.size == size && meta.info.type == type;
}

static float readFloat(io_connect_t port, uint32_t key) {
    SensorMessage reply;
    float value;
    if (!readSensor(port, key, sizeof(value), &reply)) return NAN;
    memcpy(&value, reply.data, sizeof(value));
    return value;
}

// Keep only the available keys after discovery. The lists are zero-terminated.
static float temperature(io_connect_t port, uint32_t *keys, bool discover) {
    float sum = 0;
    size_t valid = 0;
    if (discover) {
        size_t n = 0;
        for (size_t i = 0; keys[i]; i++) {
            if (sensorType(port, keys[i], 'flt ', sizeof(float)))
                keys[n++] = keys[i];
        }
        keys[n] = 0;
    }
    for (size_t i = 0; keys[i]; i++) {
        float c = readFloat(port, keys[i]);
        if (c > 10 && c < 130) { sum += c; valid++; }
    }
    return valid ? sum / valid : 0;
}

static void sensors(Hardware *h, bool m3, void *context, void (*fan)(void *, float)) {
    io_service_t smc = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("AppleSMC"));
    if (!smc) return;
    io_connect_t port;
    kern_return_t opened = IOServiceOpen(smc, mach_task_self(), 0, &port);
    IOObjectRelease(smc);
    if (opened != KERN_SUCCESS) return;

    // Probe known die sensors once instead of walking thousands of SMC keys each second.
    static uint32_t cpu[] = {'Tp01','Tp05','Tp09','Tp0D','Tp0V','Tp0Y','Tp0b','Tp0e',
                             'Te05','Te0S','Tp00','Tp04','Tp0O','Tp0R',0};
    static uint32_t gpu[] = {'Tg05','Tg0G','Tg0H','Tg0K','Tg0L','Tg0f','Tg0j','Tg1U','Tg1k','Tg0U','Tg0X',0};
    static uint32_t cpu3[] = {'Te05','Te0L','Te0P','Te0S','Tf04','Tf09','Tf44','Tf49',0};
    static uint32_t gpu3[] = {'Tf14','Tf18','Tf24','Tf28',0};
    static os_unfair_lock lock = OS_UNFAIR_LOCK_INIT;
    os_unfair_lock_lock(&lock);
    static bool discovered;
    h->celsius[0] = temperature(port, m3 ? cpu3 : cpu, !discovered);
    h->celsius[1] = temperature(port, m3 ? gpu3 : gpu, !discovered);
    discovered = true;
    os_unfair_lock_unlock(&lock);

    SensorMessage count;
    if (sensorType(port, 'FNum', 'ui8 ', 1) && readSensor(port, 'FNum', 1, &count)) {
        // F0Ac through F9Ac carry the actual RPM, distinct from controller target speeds.
        for (unsigned i = 0; i < count.data[0]; i++) {
            uint32_t key = 'F0Ac' + (i << 16);
            float rpm = i < 10 && sensorType(port, key, 'flt ', sizeof(float)) ? readFloat(port, key) : NAN;
            fan(context, rpm);
        }
    }
    IOServiceClose(port);
}

static Hardware chipModel(void) {
    static Hardware model;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        char name[32] = {};
        size_t size = sizeof(name);
        if (!sysctlbyname("hw.perflevel0.name", name, &size, NULL, 0) && !strcmp(name, "Performance")) {
            size = sizeof(model.performance);
            sysctlbyname("hw.perflevel0.physicalcpu", &model.performance, &size, NULL, 0);
        }
        size = sizeof(name);
        if (!sysctlbyname("hw.perflevel1.name", name, &size, NULL, 0) && !strcmp(name, "Efficiency")) {
            size = sizeof(model.efficiency);
            sysctlbyname("hw.perflevel1.physicalcpu", &model.efficiency, &size, NULL, 0);
        }
        io_service_t gpu = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("IOAccelerator"));
        if (gpu) {
            NSString *name = properties(gpu, @"model");
            NSNumber *cores = properties(gpu, @"gpu-core-count");
            if ([name isKindOfClass:NSString.class])
                [name getCString:model.gpu_name maxLength:sizeof(model.gpu_name) encoding:NSUTF8StringEncoding];
            if ([cores isKindOfClass:NSNumber.class] && cores.intValue > 0) model.gpu_cores = cores.unsignedIntValue;
            IOObjectRelease(gpu);
        }
    });
    return model;
}

// Apple silicon exposes cumulative GPU nanoseconds per client, independently of device load.
// Read the properties together so a disappearing queue can't change owners during a scan.
bool raster_gpu_times(void *context, void (*record)(void *, int32_t, uint64_t, uint64_t)) {
    @autoreleasepool {
        io_object_t gpu = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("IOAccelerator"));
        if (!gpu) return false;
        io_iterator_t clients;
        kern_return_t status = IORegistryEntryGetChildIterator(gpu, kIOServicePlane, &clients);
        IOObjectRelease(gpu);
        if (status != KERN_SUCCESS) return false;

        bool found = false, valid = true;
        io_object_t client;
        while (valid && (client = IOIteratorNext(clients))) {
            if (!IOObjectConformsTo(client, "AGXDeviceUserClient")) {
                IOObjectRelease(client);
                continue;
            }
            uint64_t entry;
            CFMutableDictionaryRef raw = NULL;
            valid = IORegistryEntryGetRegistryEntryID(client, &entry) == KERN_SUCCESS &&
                IORegistryEntryCreateCFProperties(client, &raw, kCFAllocatorDefault, 0) == KERN_SUCCESS;
            IOObjectRelease(client);
            NSDictionary *props = CFBridgingRelease(raw);
            NSString *creator = props[@"IOUserClientCreator"];
            NSArray *queues = props[@"AppUsage"];
            int pid;
            char comma;
            if (!valid || ![creator isKindOfClass:NSString.class] || ![queues isKindOfClass:NSArray.class] ||
                sscanf(creator.UTF8String, "pid %d%c", &pid, &comma) != 2 || comma != ',' || pid <= 0) {
                valid = false;
                break;
            }
            uint64_t total = 0;
            for (NSDictionary *queue in queues) {
                NSNumber *time = [queue isKindOfClass:NSDictionary.class] ? queue[@"accumulatedGPUTime"] : nil;
                if (![time isKindOfClass:NSNumber.class] || time.longLongValue < 0 ||
                    __builtin_add_overflow(total, time.unsignedLongLongValue, &total)) {
                    valid = false;
                    break;
                }
                found = true;
            }
            if (valid) record(context, pid, entry, total);
        }
        valid = valid && IOIteratorIsValid(clients);
        IOObjectRelease(clients);
        return valid && found;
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

// Private XNU bsd/net/ntstat.h revision 9. Reject unfamiliar layouts and let nettop sample instead.
enum { StatAddAll = 1002, StatGetUpdate = 1007, StatSourceUpdate = 10006, StatContinuation = 2 };
typedef struct { uint64_t context; uint32_t type; uint16_t length, flags; } StatHeader;
typedef struct { StatHeader h; uint64_t filter, events; uint32_t provider, pid; uuid_t uuid; } StatAdd;
typedef struct { StatHeader h; uint64_t source; } StatQuery;
typedef struct {
    StatHeader h;
    uint64_t source, events, rxPackets, rx, txPackets, tx, other[10];
    uint32_t provider, reserved;
} StatUpdate;
_Static_assert(sizeof(StatUpdate) == 152, "Unexpected network statistics layout");
typedef void (*Traffic)(void *, int32_t, uint64_t, uint64_t);

static bool trafficRequest(int fd, const StatHeader *request, void *context, Traffic record) {
    // Responses are queued synchronously. A missing end marker invalidates the whole sample.
    uint8_t packet[8192];
    bool sendRequest = true;
    for (int i = 0; i < 4096; i++) {
        if (sendRequest && send(fd, request, request->length, MSG_DONTWAIT) != request->length) return false;
        sendRequest = false;
        ssize_t n = recv(fd, packet, sizeof packet, MSG_DONTWAIT);
        if (n <= 0 || n >= (ssize_t)sizeof packet) return false;
        for (size_t pos = 0; pos < (size_t)n;) {
            StatHeader h;
            if (n - pos < sizeof h) return false;
            memcpy(&h, packet + pos, sizeof h);
            if (h.length < sizeof h || h.length > n - pos) return false;
            if (h.type == 0 && h.context == request->context) {
                if (pos + h.length != (size_t)n || (h.flags & ~StatContinuation)) return false;
                if (!h.flags) return true;
                sendRequest = true; // Continuation uses the same context.
                break;
            }
            // Only accept solicited updates. A closing socket can also send a final copy.
            StatUpdate u;
            if (request->type != StatGetUpdate || h.type != StatSourceUpdate || h.flags || h.length < sizeof u) return false;
            memcpy(&u, packet + pos, sizeof u);
            bool udp = u.provider == 4 || u.provider == 5;
            if (!udp && u.provider != 2 && u.provider != 3 && u.provider != 8) return false;
            if (h.length != (udp ? 432 : 496)) return false;
            int32_t pid;
            memcpy(&pid, packet + pos + sizeof u + (udp ? 128 : 116), sizeof pid);
            if (pid > 0) record(context, pid, u.rx, u.tx);
            pos += h.length;
        }
    }
    return false;
}

bool raster_traffic(uint64_t interfaces, void *context, Traffic record) {
    if (NSProcessInfo.processInfo.operatingSystemVersion.majorVersion != 26) return false;
    int fd = socket(PF_SYSTEM, SOCK_DGRAM, SYSPROTO_CONTROL);
    if (fd < 0) return false;
    struct ctl_info info = {.ctl_name = "com.apple.network.statistics"};
    bool ok = !fcntl(fd, F_SETFD, FD_CLOEXEC) && !ioctl(fd, CTLIOCGINFO, &info);
    struct sockaddr_ctl addr = {.sc_len = sizeof addr, .sc_family = AF_SYSTEM,
                                .ss_sysaddr = AF_SYS_CONTROL, .sc_id = info.ctl_id};
    // The default 8 KiB queue can silently drop records within a single 100-source page.
    int room = 512 * 1024;
    ok = ok && !connect(fd, (struct sockaddr *)&addr, sizeof addr)
            && !setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &room, sizeof room);
    const int providers[] = {2, 3, 4, 5, 8}; // Kernel and userland TCP/UDP, then QUIC.
    for (size_t i = 0; ok && i < sizeof providers / sizeof *providers; i++) {
        StatAdd add = {.h = {providers[i], StatAddAll, sizeof add, 0}, .provider = providers[i],
                       .filter = interfaces | 0x100000}; // Suppress source-added notifications.
        ok = trafficRequest(fd, &add.h, context, record);
    }
    StatQuery query = {.h = {9, StatGetUpdate, sizeof query, 1 | StatContinuation}, .source = UINT64_MAX};
    ok = ok && trafficRequest(fd, &query.h, context, record);
    close(fd);
    return ok;
}

// Concurrent monitors can receive identical cached HOST_CPU_LOAD_INFO samples.
static bool cpuTotals(host_t host, Machine *m, void *context, void (*core)(void *, uint64_t, uint64_t)) {
    natural_t cores;
    processor_info_array_t stats;
    mach_msg_type_number_t count;
    if (host_processor_info(host, PROCESSOR_CPU_LOAD_INFO, &cores, &stats, &count) != KERN_SUCCESS)
        return false;
    bool valid = cores > 0 && count / PROCESSOR_CPU_LOAD_INFO_COUNT == cores;
    processor_cpu_load_info_t cpu = (processor_cpu_load_info_t)stats;
    if (valid) {
        for (natural_t i = 0; i < cores; ++i) {
            unsigned int *ticks = cpu[i].cpu_ticks;
            uint64_t busy = (uint64_t)ticks[CPU_STATE_USER] + ticks[CPU_STATE_SYSTEM] + ticks[CPU_STATE_NICE];
            if (context) core(context, busy, ticks[CPU_STATE_IDLE]);
            m->busy += busy;
            m->idle += ticks[CPU_STATE_IDLE];
        }
    }
    vm_deallocate(mach_task_self(), (vm_address_t)stats, count * sizeof(*stats));
    return valid;
}

bool raster_machine(Machine *m, bool summary, void *context,
                    void (*core)(void *, uint64_t, uint64_t), void (*fan)(void *, float)) {
    @autoreleasepool {
        host_t host = mach_host_self();
        vm_statistics64_data_t vm;
        mach_msg_type_number_t nv = HOST_VM_INFO64_COUNT;
        bool ok = cpuTotals(host, m, context, core)
               && host_statistics64(host, HOST_VM_INFO64, (host_info64_t)&vm, &nv) == KERN_SUCCESS
               && nv >= HOST_VM_INFO64_REV1_COUNT;
        mach_port_deallocate(mach_task_self(), host);
        mach_timebase_info_data_t timebase;
        if (!ok || mach_timebase_info(&timebase) != KERN_SUCCESS) return false;
        m->ticks = mach_absolute_time();
        m->seconds_per_tick = 1e-9 * timebase.numer / timebase.denom;
        m->ram = NSProcessInfo.processInfo.physicalMemory;
        // File-backed cache and purgeable pages can be reclaimed.
        m->used = ((uint64_t)vm.internal_page_count + vm.wire_count + vm.compressor_page_count - vm.purgeable_count) * vm_kernel_page_size;
        m->cores = (int32_t)NSProcessInfo.processInfo.activeProcessorCount;
        m->gpu = m->battery = -1;
        Hardware *h = &m->hardware;
        if (context) *h = chipModel();
        h->wired = (uint64_t)vm.wire_count * vm_kernel_page_size;
        h->compressed = (uint64_t)vm.compressor_page_count * vm_kernel_page_size;
        h->gpu_memory = UINT64_MAX;
        h->renderer = h->tiler = h->cycles = h->thermal = -1;
        if (summary) return true;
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
        hardware(m, context != NULL);
        network(m);
        if (context) {
            h->thermal = NSProcessInfo.processInfo.thermalState;
            sensors(h, strstr(m->chip, "Apple M3") != NULL, context, fan);
        }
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

extern bool raster_valid_target(const char *target);

// The status item, device dialog and utility panels also have windows. Keep drawing into the dashboard.
static NSWindow *dashboard(void) {
    static __weak NSWindow *window;
    if (!window) {
        if (NSApp.mainWindow && ![NSApp.mainWindow isKindOfClass:NSPanel.class] &&
            [NSApp.mainWindow.title isEqualToString:@"Raster"]) {
            window = NSApp.mainWindow;
        } else {
            for (NSWindow *candidate in NSApp.windows) {
                if (![candidate isKindOfClass:NSPanel.class] &&
                    [candidate.title isEqualToString:@"Raster"]) {
                    window = candidate;
                    break;
                }
            }
        }
    }
    return window;
}

bool raster_dashboard_hidden(void) {
    NSWindow *window = dashboard();
    return NSApp.hidden || window.miniaturized || (window && !window.visible);
}

static BOOL managedInstall, updateQueued, checkingUpdate, showUpdateResult, updateSheetOpen;
static NSString *const autoUpdateKey = @"AutomaticallyUpdateRaster";
static NSString *const menuBarKey = @"ShowMenuBarStatus";
static NSString *const splitNetworkKey = @"SplitNetworkColumns";
static NSString *const relativeNetworkKey = @"RelativeNetworkGraph";

static void syncSettingsPanel(void);
static void (*settingsChangedCallback)(void);

static BOOL defaultBool(NSString *key, BOOL fallback) {
    id value = [NSUserDefaults.standardUserDefaults objectForKey:key];
    if ([value isKindOfClass:NSNumber.class]) return [value boolValue];
    if ([value isKindOfClass:NSString.class]) {
        NSString *text = [(NSString *)value stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet].lowercaseString;
        if ([text isEqualToString:@"1"] || [text isEqualToString:@"true"] || [text isEqualToString:@"yes"]) return YES;
        if ([text isEqualToString:@"0"] || [text isEqualToString:@"false"] || [text isEqualToString:@"no"]) return NO;
    }
    return fallback;
}

static BOOL showMenuBarStatus(void) {
    return defaultBool(menuBarKey, YES);
}

bool raster_split_network_columns(void) {
    return defaultBool(splitNetworkKey, NO);
}

bool raster_relative_network_graph(void) {
    return defaultBool(relativeNetworkKey, YES);
}

void raster_on_settings_change(void (*callback)(void)) {
    settingsChangedCallback = callback;
}

bool raster_update_queued(void) {
    return updateQueued;
}

// Only a stable Raster release can trigger Homebrew. Never run an asset URL or command from the feed.
static NSString *releaseVersion(NSData *data) {
    id release = data ? [NSJSONSerialization JSONObjectWithData:data options:0 error:nil] : nil;
    if (![release isKindOfClass:NSDictionary.class]) return nil;
    NSString *tag = release[@"tag_name"];
    if (![tag isKindOfClass:NSString.class] || tag.length > 48 ||
        [tag rangeOfString:@"\\Araster-v[0-9]+[.][0-9]+[.][0-9]+\\z" options:NSRegularExpressionSearch].location == NSNotFound)
        return nil;
    return [tag substringFromIndex:@"raster-v".length];
}

static void updateResult(NSString *latest) {
    NSUserDefaults *defaults = NSUserDefaults.standardUserDefaults;
    NSString *current = [NSBundle.mainBundle objectForInfoDictionaryKey:@"CFBundleShortVersionString"];
    BOOL available = latest && current && [latest compare:current options:NSNumericSearch] == NSOrderedDescending;
    BOOL automatic = managedInstall && [defaults boolForKey:autoUpdateKey];
    if (latest) {
        if (managedInstall && !available) [defaults setObject:NSDate.date forKey:@"LastRasterUpdateCheck"];
        updateQueued = available && (automatic || updateQueued);
    }
    if (!showUpdateResult) return;
    showUpdateResult = NO;
    NSAlert *alert = [NSAlert new];
    NSString *detail;
    if (!latest) {
        alert.messageText = @"Couldn’t check for updates";
        detail = @"GitHub didn’t return a release. Try again later.";
    } else if (!current || available) {
        alert.messageText = [NSString stringWithFormat:@"Raster %@ is available", latest];
        detail = managedInstall ? @"Homebrew can update Raster when you quit. Your current session stays open until then."
                                : @"Download the new version from GitHub.";
    } else {
        alert.messageText = @"Raster is up to date";
        detail = [NSString stringWithFormat:@"The latest public release is %@.", latest];
    }
    alert.informativeText = [NSString stringWithFormat:@"Installed version %@. %@%@", current ?: @"(development)", detail,
        managedInstall ? @"" : @" Automatic updates require a Homebrew installation."];
    BOOL offer = available && managedInstall;
    [alert addButtonWithTitle:offer ? @"Update on Quit" : @"Done"];
    if (offer) [alert addButtonWithTitle:@"Not Now"];
    [alert addButtonWithTitle:@"View Releases"];
    if (managedInstall) {
        alert.showsSuppressionButton = YES;
        alert.suppressionButton.title = @"Automatically install updates on quit";
        alert.suppressionButton.state = automatic ? NSControlStateValueOn : NSControlStateValueOff;
    }
    NSWindow *host = dashboard();
    if (!host) return;
    updateSheetOpen = YES;
    syncSettingsPanel();
    [alert beginSheetModalForWindow:host completionHandler:^(NSModalResponse response) {
        updateSheetOpen = NO;
        if (managedInstall) {
            BOOL box = alert.suppressionButton.state == NSControlStateValueOn;
            if (box != automatic) [defaults setBool:box forKey:autoUpdateKey];
            BOOL enabled = [defaults boolForKey:autoUpdateKey];
            if (offer) updateQueued = response == NSAlertFirstButtonReturn || (enabled && response != NSAlertSecondButtonReturn);
            else if (!enabled) updateQueued = NO;
        }
        syncSettingsPanel();
        if (response == (offer ? NSAlertThirdButtonReturn : NSAlertSecondButtonReturn)) {
            [NSWorkspace.sharedWorkspace openURL:[NSURL URLWithString:@"https://github.com/izadoesdev/homebrew-tap/releases/latest"]];
        }
    }];
}

static void checkRelease(BOOL manual) {
    NSUserDefaults *defaults = NSUserDefaults.standardUserDefaults;
    if (!manual && (!managedInstall || ![defaults boolForKey:autoUpdateKey] || updateQueued)) return;
    if (manual) showUpdateResult = YES;
    if (checkingUpdate) return;
    checkingUpdate = YES;
    NSURL *url = [NSURL URLWithString:@"https://api.github.com/repos/izadoesdev/homebrew-tap/releases/latest"];
    NSURLRequest *request = [NSURLRequest requestWithURL:url cachePolicy:NSURLRequestReloadIgnoringLocalCacheData timeoutInterval:12];
    [[NSURLSession.sharedSession dataTaskWithRequest:request completionHandler:^(NSData *data, NSURLResponse *response, NSError *error) {
        NSString *latest = !error && [(NSHTTPURLResponse *)response statusCode] == 200 ? releaseVersion(data) : nil;
        dispatch_async(dispatch_get_main_queue(), ^{
            checkingUpdate = NO;
            updateResult(latest);
        });
    }] resume];
}

void raster_check_updates(void) {
    if (!dashboard().attachedSheet) checkRelease(YES);
}

static BOOL updateCheckOverdue(void) {
    id previous = [NSUserDefaults.standardUserDefaults objectForKey:@"LastRasterUpdateCheck"];
    if (![previous isKindOfClass:NSDate.class]) return YES;
    NSTimeInterval elapsed = -[(NSDate *)previous timeIntervalSinceNow];
    return elapsed < 0 || elapsed >= 24 * 60 * 60;
}

void raster_updates_init(bool managed) {
    managedInstall = managed;
    if (!managed) return;
    id previous = [NSUserDefaults.standardUserDefaults objectForKey:@"LastRasterUpdateCheck"];
    NSTimeInterval day = 24 * 60 * 60;
    NSTimer *timer = [NSTimer scheduledTimerWithTimeInterval:day repeats:YES block:^(__unused NSTimer *timer) {
        checkRelease(NO);
    }];
    if ([previous isKindOfClass:NSDate.class] && !updateCheckOverdue())
        timer.fireDate = [(NSDate *)previous dateByAddingTimeInterval:day];
    else checkRelease(NO);
}

@interface RasterMenuChoice : NSObject
@property NSInteger tag;
@property (strong) NSPopUpButton *onSwitch;
@end
@implementation RasterMenuChoice
- (void)choose:(NSMenuItem *)item { self.tag = item.tag; }
- (void)platformChanged:(NSSegmentedControl *)os {
    BOOL windows = os.selectedSegment == 1;
    if (windows && self.onSwitch.indexOfSelectedItem == 2) [self.onSwitch selectItemAtIndex:0];
    [self.onSwitch itemAtIndex:2].hidden = windows;
}
+ (void)showDashboard:(id)sender {
    [NSApp unhide:sender];
    if (dashboard().miniaturized) [dashboard() deminiaturize:sender];
    if (@available(macOS 14, *)) [NSApp activate];
    else [NSApp activateIgnoringOtherApps:YES];
    [dashboard() makeKeyAndOrderFront:sender];
}
@end

// Older systems can still inspect and copy rows without falling back to a bare PID.
extern int proc_signal_with_audittoken(audit_token_t *, int) __attribute__((weak_import));

typedef struct {
    pid_t pid;
    uint64_t start;
    const char *name;
} MenuProcess;

int raster_process_token(pid_t pid, uint64_t start, audit_token_t *token, bool *stopped) {
    if (!proc_signal_with_audittoken) return ENOTSUP;
    if (pid <= 1 || pid == getpid() || !start) return EPERM;
    struct proc_bsdshortinfo b;
    if (proc_pidinfo(pid, PROC_PIDT_SHORTBSDINFO, 0, &b, sizeof b) != sizeof b ||
        b.pbsi_status == SZOMB) return ESRCH;
    if (b.pbsi_uid != getuid() || b.pbsi_ruid != getuid() || (b.pbsi_flags & PROC_FLAG_TRACED))
        return EPERM;

    // Pin the execution before comparing it with the sample. The kernel checks the
    // token again at delivery, even if a PID is reused while a sheet is open.
    mach_port_t task;
    if (task_name_for_pid(mach_task_self(), pid, &task) != KERN_SUCCESS) return EPERM;
    mach_msg_type_number_t count = TASK_AUDIT_TOKEN_COUNT;
    kern_return_t status = task_info(task, TASK_AUDIT_TOKEN, (task_info_t)token, &count);
    mach_port_deallocate(mach_task_self(), task);
    if (status != KERN_SUCCESS || count != TASK_AUDIT_TOKEN_COUNT) return EPERM;
    struct rusage_info_v2 usage;
    if (proc_pid_rusage(pid, RUSAGE_INFO_V2, (rusage_info_t *)&usage) ||
        usage.ri_proc_start_abstime != start) return ESRCH;
    *stopped = b.pbsi_status == SSTOP;
    return 0;
}

// A confirmation sheet outlives the menu and the Rust report that supplied its rows.
@interface RasterTarget : NSObject {
    @public
    audit_token_t token;
    bool stopped;
    NSString *title;
}
@end
@implementation RasterTarget
@end

static NSString *processCount(NSUInteger n) {
    return [NSString stringWithFormat:@"%zu %@", n, n == 1 ? @"process" : @"processes"];
}

static NSString *processTitle(NSString *name, pid_t pid) {
    // File names can contain line breaks. Keep one target per line in confirmation sheets.
    name = [[name componentsSeparatedByCharactersInSet:NSCharacterSet.newlineCharacterSet] componentsJoinedByString:@" "];
    return [NSString stringWithFormat:@"%@ · PID %d", name, pid];
}

static NSAlert *processAlert(NSString *title, NSString *message, NSArray<NSString *> *rows) {
    NSAlert *alert = [NSAlert new];
    alert.messageText = title;
    alert.informativeText = message;
    if (rows.count) {
        NSScrollView *list = [NSTextView scrollableTextView];
        list.frame = NSMakeRect(0, 0, 328, MIN(180, 20 * rows.count + 12));
        NSTextView *text = list.documentView;
        text.editable = NO;
        text.font = [NSFont systemFontOfSize:12];
        text.textContainerInset = NSMakeSize(2, 5);
        text.string = [rows componentsJoinedByString:@"\n"];
        alert.accessoryView = list;
    }
    return alert;
}

static void signalProcesses(NSArray<RasterTarget *> *targets, int signal) {
    NSMutableArray *failures = [NSMutableArray array];
    for (RasterTarget *p in targets) {
        if ((signal == SIGSTOP && p->stopped) || (signal == SIGCONT && !p->stopped)) continue;
        int error = proc_signal_with_audittoken(&p->token, signal);
        // A stopped process cannot handle a pending termination request until it runs.
        if (!error && signal == SIGTERM && p->stopped) {
            error = proc_signal_with_audittoken(&p->token, SIGCONT);
            if (error == ESRCH) continue;
        }
        if (error) {
            NSString *reason = error == ESRCH ? @"Process exited or changed" : @(strerror(error));
            [failures addObject:[NSString stringWithFormat:@"%@ — %@", p->title, reason]];
        }
    }
    if (failures.count) {
        NSString *title = [@"Couldn’t control " stringByAppendingString:processCount(failures.count)];
        NSAlert *alert = processAlert(title, @"Check the live list and try again.", failures);
        [alert beginSheetModalForWindow:dashboard() completionHandler:nil];
    }
}

static void controlProcesses(NSArray<RasterTarget *> *targets, NSArray<NSString *> *skipped, int signal, BOOL keyboard) {
    BOOL bulk = targets.count + skipped.count > 1;
    BOOL suspend = signal == SIGSTOP;
    if (signal == SIGCONT || (suspend && !bulk && !keyboard)) {
        signalProcesses(targets, signal);
        return;
    }
    if (suspend) {
        NSMutableArray *running = [NSMutableArray array];
        for (RasterTarget *p in targets) if (!p->stopped) [running addObject:p];
        targets = running;
    }
    if (!targets.count) return;
    BOOL force = signal == SIGKILL;
    NSString *action = suspend ? @"Suspend" : force ? @"Kill" : @"Terminate";
    NSString *subject = bulk ? processCount(targets.count) : targets.firstObject->title;
    NSMutableArray *rows = [NSMutableArray array];
    BOOL stopped = NO;
    for (RasterTarget *p in targets) {
        if (bulk) [rows addObject:p->title];
        stopped |= p->stopped;
    }
    NSString *message = suspend ? @"Execution will pause until you resume it. Other apps may stop responding."
        : force ? @"This stops execution immediately. Unsaved changes will be lost."
        : stopped ? @"Raster will resume suspended processes to handle the exit request. Unsaved changes may be lost."
                  : @"This requests a clean exit. Unsaved changes may be lost.";
    if (skipped.count) {
        message = [message stringByAppendingFormat:@" Raster will skip %zu.", skipped.count];
        [rows addObject:@"\nSkipped"];
        [rows addObjectsFromArray:skipped];
    }
    NSAlert *alert = processAlert([NSString stringWithFormat:@"%@ %@?", action, subject], message, rows);
    [alert addButtonWithTitle:@"Cancel"].keyEquivalent = @"\r";
    [alert addButtonWithTitle:action].hasDestructiveAction = !suspend;
    [alert beginSheetModalForWindow:dashboard() completionHandler:^(NSModalResponse response) {
        if (response == NSAlertSecondButtonReturn) signalProcesses(targets, signal);
    }];
}

enum { Toggle = 100, Activate, Reveal, CopyName, CopyPath, CopyPID, CopyMainPID };

// A shortcut always applies to the selection, never just the main process in a group.
static const struct {
    int tag;
    unichar key;
    NSEventModifierFlags extra;
    NSString *title;
} processKeys[] = {
    { CopyPID, 'c', 0, @"Copy PIDs" },
    { CopyName, 'c', NSEventModifierFlagShift, @"Copy names" },
    { CopyPath, 'c', NSEventModifierFlagOption, @"Copy path" },
    { Reveal, 'r', 0, @"Show in Finder" },
    { -SIGSTOP, 's', 0, @"Suspend…" },
    { -SIGCONT, 's', NSEventModifierFlagShift, @"Resume" },
    { -SIGTERM, 't', 0, @"Terminate…" },
    { -SIGKILL, '\b', 0, @"Kill…" },
};

static const size_t processKeyCount = sizeof processKeys / sizeof *processKeys;

void raster_minimize(void) {
    NSWindow *key = NSApp.keyWindow;
    if (!(key.styleMask & NSWindowStyleMaskMiniaturizable)) return;
    if ([key isKindOfClass:NSPanel.class]) {
        dispatch_async(dispatch_get_main_queue(), ^{
            if (key.visible && !key.miniaturized) [key performMiniaturize:nil];
        });
    } else {
        [key performMiniaturize:nil];
    }
}

bool raster_close_window(void) {
    NSWindow *key = NSApp.keyWindow;
    if (!key || key.sheet) return false;
    if ([key isKindOfClass:NSPanel.class]) {
        if (key.styleMask & NSWindowStyleMaskClosable) {
            dispatch_async(dispatch_get_main_queue(), ^{
                if (key.visible) [key performClose:nil];
            });
        }
        return false;
    }
    return key == dashboard();
}

void raster_show_dashboard(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        [RasterMenuChoice showDashboard:nil];
    });
}

void raster_shortcuts(void) {
    static NSPanel *panel;
    if (panel.visible && !panel.miniaturized) { [panel orderOut:nil]; return; }
    if (dashboard().attachedSheet) return;
    if (!panel) {
        NSGridView *grid = [NSGridView gridViewWithNumberOfColumns:2 rows:0];
        grid.columnSpacing = 32;
        grid.rowSpacing = 5;
        grid.xPlacement = NSGridCellPlacementLeading;
        [grid columnAtIndex:1].xPlacement = NSGridCellPlacementTrailing;
        void (^row)(NSString *, NSString *) = ^(NSString *title, NSString *keys) {
            NSTextField *label = [NSTextField labelWithString:title];
            NSTextField *binding = [NSTextField labelWithString:keys];
            binding.font = [NSFont systemFontOfSize:13 weight:NSFontWeightMedium];
            if (!keys.length) {
                label.font = [NSFont systemFontOfSize:12 weight:NSFontWeightSemibold];
                label.textColor = NSColor.secondaryLabelColor;
            }
            [grid addRowWithViews:@[label, binding]];
        };
        row(@"Process list", @"");
        row(@"Search by name or PID", @"⌘F  or  /");
        row(@"Next / previous filter", @"Tab  /  ⇧Tab");
        row(@"Sort by name", @"⌘0");
        row(@"Sort by CPU, memory, disk, network, GPU", @"⌘1 – ⌘5");
        row(@"Sort by upload (when network is split)", @"⌘6");
        row(@"Select first result / open actions", @"Return");
        row(@"Select first / last row", @"⌘↑  /  ⌘↓");
        row(@"Extend selection", @"⇧↑  /  ⇧↓");
        row(@"Select all results", @"⌘A");
        row(@"Collapse / expand a group", @"←  /  →");
        row(@"Clear selection", @"Esc");
        row(@"Selected processes", @"");
        [grid rowAtIndex:grid.numberOfRows - 1].topPadding = 9;
        for (size_t i = 0; i < processKeyCount; i++) {
            NSEventModifierFlags flags = processKeys[i].extra;
            NSString *prefix = flags == NSEventModifierFlagShift ? @"⇧⌘" : flags == NSEventModifierFlagOption ? @"⌥⌘" : @"⌘";
            NSString *key = processKeys[i].key == '\b' ? @"⌫"
                : [NSString stringWithCharacters:&processKeys[i].key length:1].uppercaseString;
            row(processKeys[i].title, [prefix stringByAppendingString:key]);
        }
        row(@"Monitoring", @"");
        [grid rowAtIndex:grid.numberOfRows - 1].topPadding = 9;
        row(@"Switch Processes and Hardware tabs", @"⌘I");
        row(@"Pause or return to live", @"Space  /  ⌘P");
        row(@"Browse history without a selection", @"←  /  →");
        row(@"Inspect peak CPU, memory, disk, network, GPU", @"⌥⌘1 – ⌥⌘5");
        row(@"Switch / add device", @"⌘D  /  ⇧⌘D");
        row(@"Toggle remote terminal", @"⌘J");
        row(@"Settings", @"⌘,");
        row(@"Minimize window", @"⌘M");
        NSSize size = grid.fittingSize;
        panel = [[NSPanel alloc] initWithContentRect:NSMakeRect(0, 0, size.width + 40, size.height + 32)
            styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable |
                      NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskUtilityWindow
            backing:NSBackingStoreBuffered defer:NO];
        panel.title = @"Keyboard Shortcuts";
        panel.releasedWhenClosed = NO;
        panel.floatingPanel = YES;
        panel.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
        grid.frame = NSMakeRect(20, 16, size.width, size.height);
        [panel.contentView addSubview:grid];
        [panel center];
    }
    if (panel.miniaturized) [panel deminiaturize:nil];
    [panel makeKeyAndOrderFront:nil];
}

int raster_process_shortcut(uint8_t key, bool shift, bool option) {
    NSEventModifierFlags extra = (shift ? NSEventModifierFlagShift : 0) | (option ? NSEventModifierFlagOption : 0);
    for (size_t i = 0; i < processKeyCount; i++)
        if (processKeys[i].key == key && processKeys[i].extra == extra) return processKeys[i].tag;
    return 0;
}

static void processInfo(NSInteger tag, NSString *label, NSString *file, const MenuProcess *members,
                        size_t count, BOOL selection) {
    NSString *copy = nil;
    if (tag == Reveal || tag == CopyPath) {
        if (!file.isAbsolutePath) { NSBeep(); return; }
        if (tag == Reveal) {
            if ([NSFileManager.defaultManager fileExistsAtPath:file])
                [NSWorkspace.sharedWorkspace activateFileViewerSelectingURLs:@[[NSURL fileURLWithPath:file]]];
            else [processAlert(@"File unavailable", file, nil) beginSheetModalForWindow:dashboard() completionHandler:nil];
            return;
        }
        copy = file;
    } else if (tag == CopyName && !selection) {
        copy = label;
    } else {
        BOOL names = tag == CopyName;
        NSMutableArray *values = [NSMutableArray arrayWithCapacity:count];
        for (size_t i = 0; i < count; i++)
            [values addObject:names ? @(members[i].name) : @(members[i].pid).stringValue];
        copy = [values componentsJoinedByString:names ? @"\n" : @" "];
    }
    [NSPasteboard.generalPasteboard clearContents];
    [NSPasteboard.generalPasteboard setString:copy forType:NSPasteboardTypeString];
}

bool raster_process_action(const char *name, const char *path, const MenuProcess *members,
                           size_t count, bool expanded, bool selection, bool live, int shortcut, double x, double y) {
    @autoreleasepool {
        if (!count || dashboard().attachedSheet) return false;
        NSString *label = [NSString stringWithUTF8String:name];
        NSString *file = path ? [NSString stringWithUTF8String:path] : nil;
        if (shortcut > 0) {
            processInfo(shortcut, label, file, members, count, selection);
            return false;
        }
        BOOL group = !selection && count > 1;
        const MenuProcess *target = group || selection ? NULL : members;
        NSRunningApplication *app = nil;
        // Only offer main-process actions when the bundle has a single identifiable owner.
        if (!shortcut && !selection && live && [file hasSuffix:@".app"]) {
            for (size_t i = 0; i < count; i++) {
                NSRunningApplication *candidate = [NSRunningApplication runningApplicationWithProcessIdentifier:members[i].pid];
                if (![candidate.bundleURL.path isEqualToString:file]) continue;
                if (app) { app = nil; target = NULL; break; }
                app = candidate;
                target = &members[i];
            }
        }

        NSString *title = selection ? label : target ? processTitle(label, target->pid)
            : [NSString stringWithFormat:@"%@ · %zu processes", label, count];
        RasterTarget *main = nil;
        NSMutableArray<RasterTarget *> *targets = [NSMutableArray array];
        NSMutableArray<NSString *> *skipped = [NSMutableArray array];
        NSString *unavailable = !path ? @"Remote process · Read only" : !live ? @"Controls require a live reading"
            : !proc_signal_with_audittoken ? @"Controls unavailable on this macOS" : nil;
        if (shortcut && unavailable) { NSBeep(); return false; }
        NSString *mainError = nil;
        NSUInteger stopped = 0;
        if (!unavailable) {
            for (size_t i = 0; i < count; i++) {
                const MenuProcess *m = &members[i];
                RasterTarget *p = [RasterTarget new];
                p->title = m == target ? title : processTitle(@(m->name), m->pid);
                int err = raster_process_token(m->pid, m->start, &p->token, &p->stopped);
                if (err) {
                    NSString *reason = err == ESRCH ? @"Process has exited"
                        : m->pid == getpid() ? @"Raster can’t control itself" : @"Protected process";
                    [skipped addObject:[NSString stringWithFormat:@"%@ — %@", p->title, reason]];
                    if (m == target) mainError = reason;
                    continue;
                }
                if (m == target) main = p;
                [targets addObject:p];
                if (p->stopped) stopped++;
            }
            if (shortcut) {
                if (!targets.count) {
                    [processAlert(@"No available processes", @"The selection is protected or has exited.", skipped)
                        beginSheetModalForWindow:dashboard() completionHandler:nil];
                } else if ((shortcut == -SIGCONT && !stopped) || (shortcut == -SIGSTOP && stopped == targets.count)) {
                    NSBeep();
                } else {
                    controlProcesses(targets, skipped, -shortcut, YES);
                }
                return false;
            }
        }

        NS_VALID_UNTIL_END_OF_SCOPE RasterMenuChoice *choice = [RasterMenuChoice new];
        NSMenu *menu = [[NSMenu alloc] initWithTitle:label];
        menu.autoenablesItems = NO;
        void (^item)(NSString *, NSString *, NSInteger) = ^(NSString *title, NSString *symbol, NSInteger tag) {
            NSMenuItem *row = [menu addItemWithTitle:title action:@selector(choose:) keyEquivalent:@""];
            row.target = choice;
            row.tag = tag;
            row.enabled = tag != 0;
            NSInteger command = !group && tag > 0 && tag < Toggle ? -tag : tag;
            for (size_t i = 0; i < processKeyCount; i++) {
                if (processKeys[i].tag != command) continue;
                row.keyEquivalent = [NSString stringWithCharacters:&processKeys[i].key length:1];
                row.keyEquivalentModifierMask = NSEventModifierFlagCommand | processKeys[i].extra;
                break;
            }
            if (symbol) row.image = [NSImage imageWithSystemSymbolName:symbol accessibilityDescription:nil];
        };
        void (^header)(NSString *) = ^(NSString *text) {
            if (@available(macOS 14, *)) [menu addItem:[NSMenuItem sectionHeaderWithTitle:text]];
            else item(text, nil, 0);
        };
        header(title);
        if (group) item(expanded ? @"Collapse Processes" : @"Show Processes",
                        expanded ? @"chevron.down" : @"chevron.right", Toggle);
        if (app && target->pid != getpid()) item(@"Bring to Front", @"macwindow", Activate);
        if (file.isAbsolutePath) item(@"Show in Finder", @"folder", Reveal);
        if (menu.numberOfItems > 1) [menu addItem:NSMenuItem.separatorItem];
        item(selection ? @"Copy Names" : @"Copy Name", @"doc.on.doc", CopyName);
        item(count == 1 ? @"Copy PID" : @"Copy PIDs", @"number", CopyPID);
        if (group && target) item(@"Copy Main PID", @"number", CopyMainPID);
        if (file.isAbsolutePath) item(@"Copy Path", @"link", CopyPath);
        [menu addItem:NSMenuItem.separatorItem];

        if (unavailable) {
            item(unavailable, @"lock", 0);
        } else {
            if (mainError) item(mainError, @"lock", 0);
            if (main) {
                if (group) header(@"Main process only");
                if (main->stopped) item(@"Resume", @"play", SIGCONT);
                else item(@"Suspend", @"pause", SIGSTOP);
                item(main->stopped ? @"Resume and Terminate…" : @"Terminate…", @"stop", SIGTERM);
                item(@"Kill…", @"xmark.octagon", SIGKILL);
            }
            if (group || selection) {
                if (target) [menu addItem:NSMenuItem.separatorItem];
                if (skipped.count) item([NSString stringWithFormat:@"%zu protected or exited", skipped.count], @"lock", 0);
                if (targets.count) {
                    NSUInteger running = targets.count - stopped;
                    header(processCount(targets.count));
                    // Negative tags distinguish batch actions from the main-process commands.
                    if (running) item([NSString stringWithFormat:@"Suspend %@…", processCount(running)], @"pause", -SIGSTOP);
                    if (stopped) item([@"Resume " stringByAppendingString:processCount(stopped)], @"play", -SIGCONT);
                    item(selection ? @"Terminate Selected…" : @"Terminate All…", @"stop", -SIGTERM);
                    item(selection ? @"Kill Selected…" : @"Kill All…", @"xmark.octagon", -SIGKILL);
                }
            }
        }
        NSView *view = dashboard().contentView;
        [menu popUpMenuPositioningItem:nil atLocation:NSMakePoint(x, view.isFlipped ? y : NSHeight(view.bounds)-y) inView:view];
        switch (choice.tag) {
            case Toggle: return true;
            case Activate: [app activateWithOptions:0]; break;
            case CopyMainPID:
                if (target) processInfo(CopyPID, label, file, target, 1, NO);
                break;
            case Reveal: case CopyPath: case CopyName: case CopyPID:
                processInfo(choice.tag, label, file, members, count, selection);
                break;
            case SIGSTOP: case SIGCONT: case SIGTERM: case SIGKILL:
                if (main) controlProcesses(@[main], nil, (int)choice.tag, NO);
                break;
            case -SIGSTOP: case -SIGCONT: case -SIGTERM: case -SIGKILL:
                if (targets.count) controlProcesses(targets, skipped, -(int)choice.tag, NO);
                break;
        }
        return false;
    }
}

static NSStatusItem *statusItem;
static NSString *lastStatusDevice, *lastStatusSummary, *lastStatusName;

static void applyMenuBarStatus(void) {
    if (!showMenuBarStatus()) {
        if (statusItem) {
            [NSStatusBar.systemStatusBar removeStatusItem:statusItem];
            statusItem = nil;
            lastStatusName = nil;
        }
        return;
    }
    if (!lastStatusDevice || !lastStatusSummary) return;
    if (!statusItem) {
        statusItem = [NSStatusBar.systemStatusBar statusItemWithLength:NSVariableStatusItemLength];
        statusItem.button.target = RasterMenuChoice.class;
        statusItem.button.action = @selector(showDashboard:);
        statusItem.button.font = [NSFont monospacedDigitSystemFontOfSize:11.5 weight:NSFontWeightMedium];
    }
    NSString *name = [[lastStatusDevice componentsSeparatedByString:@"@"] lastObject];
    if (name.length > 14) name = [[name substringToIndex:13] stringByAppendingString:@"…"];
    NSString *label = [NSString stringWithFormat:@"Raster · %@ · %@", lastStatusDevice, lastStatusSummary];
    if ([label isEqual:statusItem.button.toolTip]) return;
    // Reserve both percentages so other menu items stay still as digits change.
    if (![name isEqual:lastStatusName]) {
        lastStatusName = name;
        NSString *widest = [name stringByAppendingString:@"   CPU 100%  RAM 100%"];
        statusItem.length = ceil([widest sizeWithAttributes:@{NSFontAttributeName:statusItem.button.font}].width) + 12;
    }
    statusItem.button.title = [NSString stringWithFormat:@"%@   %@", name, lastStatusSummary];
    statusItem.button.toolTip = label;
    statusItem.button.accessibilityLabel = label;
}

void raster_status(const char *device, const char *summary) {
    @autoreleasepool {
        dashboard();
        lastStatusDevice = [NSString stringWithUTF8String:device];
        lastStatusSummary = [NSString stringWithUTF8String:summary];
        applyMenuBarStatus();
    }
}

@interface RasterSettingsPanel : NSPanel
@end
@implementation RasterSettingsPanel
- (void)cancelOperation:(id)sender { [self performClose:sender]; }
- (void)keyDown:(NSEvent *)event {
    NSEventModifierFlags mods = event.modifierFlags & (
        NSEventModifierFlagCommand | NSEventModifierFlagOption |
        NSEventModifierFlagControl | NSEventModifierFlagShift);
    if (mods == 0 && event.keyCode == 53) {
        [self cancelOperation:nil];
        return;
    }
    [super keyDown:event];
}
- (BOOL)performKeyEquivalent:(NSEvent *)event {
    NSEventModifierFlags mods = event.modifierFlags & (
        NSEventModifierFlagCommand | NSEventModifierFlagOption |
        NSEventModifierFlagControl | NSEventModifierFlagShift);
    if ((mods == NSEventModifierFlagCommand && [event.charactersIgnoringModifiers isEqualToString:@"."]) ||
        (mods == (NSEventModifierFlagCommand | NSEventModifierFlagShift) && [event.characters isEqualToString:@"."])) {
        [self cancelOperation:nil];
        return YES;
    }
    return [super performKeyEquivalent:event];
}
@end

@interface RasterSettingsController : NSObject
@property (strong) NSSwitch *menuBarToggle;
@property (strong) NSSwitch *splitNetworkToggle;
@property (strong) NSSwitch *relativeNetworkToggle;
@property (strong) NSSwitch *autoUpdateToggle;
@end
@implementation RasterSettingsController
- (void)toggleMenuBar:(NSSwitch *)sender {
    [NSUserDefaults.standardUserDefaults setBool:(sender.state == NSControlStateValueOn) forKey:menuBarKey];
    applyMenuBarStatus();
}
- (void)toggleSplitNetwork:(NSSwitch *)sender {
    [NSUserDefaults.standardUserDefaults setBool:(sender.state == NSControlStateValueOn) forKey:splitNetworkKey];
    if (settingsChangedCallback) settingsChangedCallback();
}
- (void)toggleRelativeNetwork:(NSSwitch *)sender {
    [NSUserDefaults.standardUserDefaults setBool:(sender.state == NSControlStateValueOn) forKey:relativeNetworkKey];
    if (settingsChangedCallback) settingsChangedCallback();
}
- (void)toggleAutoUpdate:(NSSwitch *)sender {
    BOOL enabled = sender.state == NSControlStateValueOn;
    [NSUserDefaults.standardUserDefaults setBool:enabled forKey:autoUpdateKey];
    if (!enabled) updateQueued = NO;
    else if (managedInstall && updateCheckOverdue()) checkRelease(NO);
}
@end

static RasterSettingsPanel *settingsPanel;
static RasterSettingsController *settingsController;

static void syncSettingsPanel(void) {
    if (!settingsController) return;
    settingsController.menuBarToggle.state = showMenuBarStatus() ? NSControlStateValueOn : NSControlStateValueOff;
    settingsController.splitNetworkToggle.state = raster_split_network_columns() ? NSControlStateValueOn : NSControlStateValueOff;
    settingsController.relativeNetworkToggle.state = raster_relative_network_graph() ? NSControlStateValueOn : NSControlStateValueOff;
    settingsController.autoUpdateToggle.enabled = managedInstall && !updateSheetOpen;
    settingsController.autoUpdateToggle.state = (managedInstall && [NSUserDefaults.standardUserDefaults boolForKey:autoUpdateKey])
        ? NSControlStateValueOn : NSControlStateValueOff;
}

void raster_settings(void) {
    @autoreleasepool {
        dashboard();
        if (!settingsPanel.visible && dashboard().attachedSheet) return;
        if (!settingsPanel) {
            settingsController = [RasterSettingsController new];
            const CGFloat width = 420, margin = 20, inner = width - 2 * margin;
            NSView *content = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, width, 10)];

            NSTextField *(^heading)(NSString *) = ^(NSString *text) {
                NSTextField *label = [NSTextField labelWithString:text];
                label.font = [NSFont systemFontOfSize:12 weight:NSFontWeightSemibold];
                label.textColor = NSColor.secondaryLabelColor;
                return label;
            };
            NSView *(^toggleRow)(NSString *, NSString *, SEL, NSSwitch *__strong *) = ^(NSString *title, NSString *detail, SEL action, NSSwitch *__strong *outSwitch) {
                NSSwitch *toggle = [NSSwitch new];
                toggle.target = settingsController;
                toggle.action = action;
                toggle.accessibilityLabel = title;
                toggle.accessibilityHelp = detail;
                [toggle sizeToFit];
                *outSwitch = toggle;

                CGFloat textWidth = inner - toggle.frame.size.width - 16;
                NSTextField *titleLabel = [NSTextField labelWithString:title];
                titleLabel.font = [NSFont systemFontOfSize:13 weight:NSFontWeightRegular];
                titleLabel.textColor = NSColor.labelColor;
                [titleLabel sizeToFit];

                NSTextField *noteLabel = [NSTextField wrappingLabelWithString:detail];
                noteLabel.font = [NSFont systemFontOfSize:11.5];
                noteLabel.textColor = NSColor.secondaryLabelColor;
                noteLabel.preferredMaxLayoutWidth = textWidth;
                NSSize noteSize = noteLabel.fittingSize;

                CGFloat textHeight = titleLabel.frame.size.height + 2 + noteSize.height;
                CGFloat rowHeight = MAX(textHeight, toggle.frame.size.height);
                NSView *row = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, inner, ceil(rowHeight))];

                CGFloat textTop = row.frame.size.height - (row.frame.size.height - textHeight) / 2;
                titleLabel.frame = NSMakeRect(0, textTop - titleLabel.frame.size.height, textWidth, titleLabel.frame.size.height);
                noteLabel.frame = NSMakeRect(0, textTop - titleLabel.frame.size.height - 2 - noteSize.height, textWidth, noteSize.height);
                toggle.frame = NSMakeRect(
                    inner - toggle.frame.size.width,
                    round((row.frame.size.height - toggle.frame.size.height) / 2),
                    toggle.frame.size.width,
                    toggle.frame.size.height
                );
                [row addSubview:titleLabel];
                [row addSubview:noteLabel];
                [row addSubview:toggle];
                return row;
            };
            NSBox *(^separator)(void) = ^{
                NSBox *line = [NSBox new];
                line.boxType = NSBoxSeparator;
                return line;
            };

            NSSwitch *menuSwitch, *splitSwitch, *relativeSwitch, *updateSwitch;
            NSView *menuRow = toggleRow(
                @"Show usage in menu bar",
                @"Display live CPU and RAM usage for the active device in the macOS menu bar.",
                @selector(toggleMenuBar:),
                &menuSwitch
            );
            NSView *splitRow = toggleRow(
                @"Separate Download and Upload columns",
                @"Split the Network column into sortable Download and Upload columns in the process list.",
                @selector(toggleSplitNetwork:),
                &splitSwitch
            );
            NSView *relativeRow = toggleRow(
                @"Keep download and upload graphs relative",
                @"Scale both network traces together so small uploads don’t look large next to big downloads.",
                @selector(toggleRelativeNetwork:),
                &relativeSwitch
            );
            NSView *updateRow = toggleRow(
                @"Automatically install updates on quit",
                managedInstall
                    ? @"Checks GitHub daily and upgrades via Homebrew when you quit Raster."
                    : @"Automatic updates require a Homebrew installation.",
                @selector(toggleAutoUpdate:),
                &updateSwitch
            );
            updateSwitch.enabled = managedInstall;

            settingsController.menuBarToggle = menuSwitch;
            settingsController.splitNetworkToggle = splitSwitch;
            settingsController.relativeNetworkToggle = relativeSwitch;
            settingsController.autoUpdateToggle = updateSwitch;

            NSBox *div1 = separator();
            NSBox *div2 = separator();
            NSArray<NSView *> *items = @[
                heading(@"Menu Bar"), menuRow,
                div1,
                heading(@"Network"), splitRow, relativeRow,
                div2,
                heading(@"Updates"), updateRow,
            ];
            CGFloat gaps[] = {0, 8, 14, 14, 8, 12, 14, 14, 8};
            CGFloat heights[9];
            CGFloat total = margin * 2;
            for (size_t i = 0; i < items.count; i++) {
                if (items[i] == div1 || items[i] == div2) {
                    heights[i] = 1;
                } else if (items[i].frame.size.height > 1) {
                    heights[i] = items[i].frame.size.height;
                } else {
                    heights[i] = items[i].fittingSize.height;
                }
                total += heights[i] + gaps[i];
            }
            content.frame = NSMakeRect(0, 0, width, ceil(total));
            CGFloat y = content.frame.size.height - margin;
            for (size_t i = 0; i < items.count; i++) {
                y -= gaps[i] + heights[i];
                items[i].frame = NSMakeRect(margin, y, inner, heights[i]);
                [content addSubview:items[i]];
            }

            settingsPanel = [[RasterSettingsPanel alloc] initWithContentRect:content.frame
                styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable
                backing:NSBackingStoreBuffered defer:NO];
            settingsPanel.title = @"Settings";
            settingsPanel.releasedWhenClosed = NO;
            settingsPanel.hidesOnDeactivate = NO;
            settingsPanel.collectionBehavior = NSWindowCollectionBehaviorMoveToActiveSpace |
                                               NSWindowCollectionBehaviorFullScreenAuxiliary;
            settingsPanel.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
            settingsPanel.autorecalculatesKeyViewLoop = YES;
            settingsPanel.contentView = content;
            [settingsPanel recalculateKeyViewLoop];
            settingsPanel.initialFirstResponder = menuSwitch;
            [settingsPanel center];
        }
        syncSettingsPanel();
        applyMenuBarStatus();
        if (settingsChangedCallback) settingsChangedCallback();
        [settingsPanel makeKeyAndOrderFront:nil];
    }
}

static __weak NSView *terminalPanel;
extern NSView *raster_terminal_show(NSView *, double, double, double, double);

void raster_terminal_frame(double x, double y, double w, double h) {
    terminalPanel = raster_terminal_show(dashboard().contentView, x, y, w, h);
}

// Raster 0.2.0 stored only the OS number. Existing devices stay monitor-only.
static NSDictionary *deviceSettings(id value) {
    if ([value isKindOfClass:NSNumber.class]) return @{@"os":value};
    return value;
}

void raster_saved_devices(void *context, void (*add)(void *, const char *, int)) {
    @autoreleasepool {
        // A command invoked outside the app bundle has no bundle defaults domain.
        NSString *domain = NSBundle.mainBundle.bundleIdentifier ?: @"local.raster.monitor";
        id devices = CFBridgingRelease(CFPreferencesCopyAppValue(
            CFSTR("SSHDevices"), (__bridge CFStringRef)domain));
        if (![devices isKindOfClass:NSDictionary.class]) return;
        for (NSString *host in devices) {
            NSDictionary *settings = deviceSettings(devices[host]);
            if ([settings isKindOfClass:NSDictionary.class] &&
                [settings[@"os"] isKindOfClass:NSNumber.class])
                add(context, host.UTF8String, [settings[@"os"] intValue]);
        }
    }
}

int raster_device_menu(char *target, size_t capacity, bool add, int *terminal, bool *forget) {
    @autoreleasepool {
        NSUserDefaults *defaults = NSUserDefaults.standardUserDefaults;
        NSMutableDictionary *devices = [[defaults dictionaryForKey:@"SSHDevices"] mutableCopy] ?: [NSMutableDictionary dictionary];
        NSString *current = [NSString stringWithUTF8String:target];
        NSDictionary *settings = deviceSettings(devices[current]);
        NSString *address = nil;
        BOOL edit = NO;
        NS_VALID_UNTIL_END_OF_SCOPE RasterMenuChoice *choice = [RasterMenuChoice new];
        if (!add) {
            NSArray *hosts = [devices.allKeys sortedArrayUsingSelector:@selector(localizedStandardCompare:)];
            choice.tag = -1;
            NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Devices"];
            void (^item)(NSString *, NSInteger, BOOL) = ^(NSString *title, NSInteger tag, BOOL selected) {
                NSMenuItem *row = [menu addItemWithTitle:title action:@selector(choose:) keyEquivalent:@""];
                row.tag = tag;
                row.target = choice;
                row.state = selected ? NSControlStateValueOn : NSControlStateValueOff;
            };
            item(@"This Mac", 0, !current.length);
            for (NSUInteger i = 0; i < hosts.count; i++) {
                item(hosts[i], i+1, [current isEqual:hosts[i]]);
            }
            [menu addItem:NSMenuItem.separatorItem];
            item(@"Add Device…", -2, NO);
            if (current.length) {
                item(@"Edit Device…", -3, NO);
                item(@"Forget Device", -4, NO);
            }
            NSView *view = dashboard().contentView;
            CGFloat x = (dashboard().styleMask & NSWindowStyleMaskFullScreen) ? 14 : 96;
            if (NSWidth(view.bounds) >= 700) x += 60;
            [menu popUpMenuPositioningItem:nil atLocation:NSMakePoint(x, view.isFlipped ? 38 : NSHeight(view.bounds)-38) inView:view];
            if (choice.tag == -1) return -1;
            if (choice.tag == 0) return 0;
            if (choice.tag == -4) {
                *forget = true;
                [devices removeObjectForKey:current];
                [defaults setObject:devices forKey:@"SSHDevices"];
                return 0;
            }
            if (choice.tag > 0) address = hosts[choice.tag - 1];
            edit = choice.tag == -3;
        }
        if (!address) {
            NSAlert *alert = [NSAlert new];
            alert.messageText = edit ? @"Edit Device" : @"Add Device";
            alert.informativeText = @"Use an SSH key and a host you’ve verified in Terminal. Linux needs Python 3. Windows needs OpenSSH Server and PowerShell.";
            [alert addButtonWithTitle:@"Connect"];
            [alert addButtonWithTitle:@"Cancel"];
            NSTextField *field = [[NSTextField alloc] initWithFrame:NSMakeRect(0, 39, 308, 24)];
            field.placeholderString = @"user@host:port or SSH alias";
            field.accessibilityLabel = @"SSH destination";
            field.stringValue = edit ? current : @"";
            NSSegmentedControl *os = [NSSegmentedControl segmentedControlWithLabels:@[@"Linux", @"Windows"]
                trackingMode:NSSegmentSwitchTrackingSelectOne target:choice action:@selector(platformChanged:)];
            os.frame = NSMakeRect(0, 73, 308, 26);
            os.selectedSegment = edit && [settings[@"os"] intValue] == 2 ? 1 : 0;
            NSTextField *label = [NSTextField labelWithString:@"On switch"];
            label.frame = NSMakeRect(0, 5, 74, 18);
            NSPopUpButton *action = [[NSPopUpButton alloc] initWithFrame:NSMakeRect(78, 0, 230, 26) pullsDown:NO];
            [action addItemsWithTitles:@[@"Monitor only", @"Open SSH shell", @"Resume tmux session"]];
            action.accessibilityLabel = label.stringValue;
            [action itemAtIndex:1].toolTip = @"Open a shell in Raster. Disconnecting ends the shell.";
            [action itemAtIndex:2].toolTip = @"Create or rejoin the raster session on the Linux device. Requires tmux.";
            if (edit) [action selectItemAtIndex:[settings[@"terminal"] integerValue]];
            choice.onSwitch = action;
            [choice platformChanged:os];
            NSView *form = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, 308, 100)];
            [form addSubview:os];
            [form addSubview:field];
            [form addSubview:label];
            [form addSubview:action];
            alert.accessoryView = form;
            alert.window.initialFirstResponder = field;
            for (;;) {
                if ([alert runModal] != NSAlertFirstButtonReturn) return -1;
                address = [field.stringValue stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
                if ([address lengthOfBytesUsingEncoding:NSUTF8StringEncoding] < capacity && raster_valid_target(address.UTF8String)) break;
                alert.informativeText = @"Enter a host like ubuntu@devbox.local, a host with a port like user@192.168.1.5:2222, or an SSH alias.";
            }
            if (edit) {
                *forget = ![current isEqual:address] || [settings[@"os"] intValue] != os.selectedSegment + 1;
                [devices removeObjectForKey:current];
            }
            devices[address] = @{@"os": @(os.selectedSegment + 1), @"terminal": @(action.indexOfSelectedItem)};
            [defaults setObject:devices forKey:@"SSHDevices"];
        }
        if (![address getCString:target maxLength:capacity encoding:NSUTF8StringEncoding]) return -1;
        settings = deviceSettings(devices[address]);
        *terminal = [settings[@"terminal"] intValue];
        return [settings[@"os"] intValue];
    }
}

// One layer per chart lets the compositor scroll the trace without waking GPUI every frame.
typedef struct {
    CALayer *clip, *dots;
    CAShapeLayer *line, *area, *secondary;
    CATextLayer *number;
    NSData *samples, *secondarySamples;
    double tick;
    BOOL rolling;
} Plot;
enum { PlotCount = 5 };
static Plot plots[PlotCount];

static CGColorRef rgbColor(unsigned rgb) {
    return [NSColor colorWithSRGBRed:((rgb >> 16) & 255) / 255.0
        green:((rgb >> 8) & 255) / 255.0 blue:(rgb & 255) / 255.0 alpha:1].CGColor;
}

void raster_clear_plot(unsigned index) {
    if (index >= PlotCount) return;
    [plots[index].clip removeFromSuperlayer];
    [plots[index].number removeFromSuperlayer];
    plots[index] = (Plot){0};
}

// Hit-test the moving trace at its current position, before inspection freezes it.
size_t raster_plot_slot(unsigned index, double fraction) {
    if (index >= PlotCount) return 0;
    Plot *plot = &plots[index];
    NSInteger last = (NSInteger)(plot->samples.length / sizeof(float)) - 1;
    if (last < 1) return 0;
    CAAnimation *move = [plot->line animationForKey:@"path"];
    if (!move) return lround(fraction * last);
    double elapsed = CACurrentMediaTime() - move.beginTime;
    double remaining = 1 - fmin(1, fmax(0, elapsed / move.duration));
    double slot = plot->rolling ? fraction * last - remaining
                               : fraction * last * (last - 1) / (last - 1 + remaining);
    return lround(fmax(0, slot));
}

bool raster_reduce_motion(void) {
    return NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion;
}

// Blend successive real readings without redrawing the process table for each frame.
void raster_number(unsigned index, const char *text, bool live, double x, double y, double w, double h) {
    NSView *view = dashboard().contentView;
    if (!view.layer || index >= PlotCount) return;
    CATextLayer *label = plots[index].number;
    NSString *value = [NSString stringWithUTF8String:text];
    BOOL dual = [value containsString:@"\n"];
    BOOL compact = h <= 30;
    CGRect frame = dual
        ? CGRectMake(x + 11, NSHeight(view.bounds) - y - h, w - 15, compact ? h - 1 : h - 2)
        : CGRectMake(x + 11, NSHeight(view.bounds) - y - h + 1, w - 15, h - 4);
    BOOL resize = !CGRectEqualToRect(frame, label.frame) || label.contentsScale != view.window.backingScaleFactor;
    BOOL changed = ![[(NSAttributedString *)label.string string] isEqualToString:value];
    if (!live) [label removeAllAnimations];
    if (!changed && !resize) return;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    if (!label) {
        label = plots[index].number = [CATextLayer layer];
        label.zPosition = 1;
        label.wrapped = NO;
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
    NSColor *unitColor = [NSColor colorWithSRGBRed:0.69 green:0.69 blue:0.72 alpha:1];
    NSMutableAttributedString *string;
    if (dual) {
        NSMutableParagraphStyle *para = [NSMutableParagraphStyle new];
        CGFloat lineHeight = compact ? 13.5 : 16.5;
        para.minimumLineHeight = lineHeight;
        para.maximumLineHeight = lineHeight;
        string = [[NSMutableAttributedString alloc] initWithString:value attributes:@{
            NSFontAttributeName: [NSFont monospacedDigitSystemFontOfSize:compact ? 12.0 : 14.5 weight:NSFontWeightMedium],
            NSForegroundColorAttributeName: [NSColor colorWithWhite:0.95 alpha:1],
            NSParagraphStyleAttributeName: para,
        }];
        NSFont *arrowFont = [NSFont systemFontOfSize:compact ? 11.5 : 13.5 weight:NSFontWeightMedium];
        NSFont *unitFont = [NSFont systemFontOfSize:compact ? 10.0 : 11.5];
        NSColor *downColor = [NSColor colorWithSRGBRed:0x72 / 255.0 green:0xdf / 255.0 blue:0xb0 / 255.0 alpha:1];
        NSColor *upColor = [NSColor colorWithSRGBRed:0x76 / 255.0 green:0xae / 255.0 blue:0xff / 255.0 alpha:1];
        [value enumerateSubstringsInRange:NSMakeRange(0, value.length)
                                  options:NSStringEnumerationByLines
                               usingBlock:^(NSString *line, NSRange range, NSRange __unused enclosing, BOOL __unused *stop) {
            if (!range.length) return;
            unichar ch = [line characterAtIndex:0];
            if (ch == 0x2193 || ch == 0x2191) {
                [string addAttributes:@{
                    NSFontAttributeName: arrowFont,
                    NSForegroundColorAttributeName: ch == 0x2193 ? downColor : upColor,
                } range:NSMakeRange(range.location, 1)];
            }
            if (range.length > 2) {
                NSRange space = [line rangeOfString:@" " options:0 range:NSMakeRange(2, range.length - 2)];
                if (space.location != NSNotFound) {
                    [string addAttributes:@{
                        NSFontAttributeName: unitFont,
                        NSForegroundColorAttributeName: unitColor,
                    } range:NSMakeRange(range.location + space.location, range.length - space.location)];
                }
            }
        }];
    } else {
        string = [[NSMutableAttributedString alloc] initWithString:value attributes:@{
            NSFontAttributeName: [NSFont monospacedDigitSystemFontOfSize:compact ? 21 : 25 weight:NSFontWeightMedium],
            NSForegroundColorAttributeName: [NSColor colorWithWhite:0.95 alpha:1]
        }];
        NSRange space = [value rangeOfString:@" "];
        if (space.location != NSNotFound) {
            [string addAttributes:@{
                NSFontAttributeName: [NSFont systemFontOfSize:compact ? 12 : 13],
                NSForegroundColorAttributeName: unitColor,
            } range:NSMakeRange(space.location, value.length - space.location)];
        }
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

void raster_plot(unsigned index, unsigned rgb, const float *samples,
                 unsigned secondaryRgb, const float *secondary, size_t n,
                 double tick, bool live, double x, double y, double w, double h) {
    NSView *view = dashboard().contentView;
    if (!view.layer || index >= PlotCount || w < 2 || h < 2) return;
    Plot *p = &plots[index];
    CGRect frame = CGRectMake(x, NSHeight(view.bounds) - y - h, w, h);
    BOOL resize = !CGRectEqualToRect(frame, p->clip.frame) ||
                  p->line.contentsScale != view.window.backingScaleFactor;
    size_t count = p->samples.length / sizeof(float);
    size_t secondaryCount = p->secondarySamples.length / sizeof(float);
    BOOL samePrimary = count == n && (!n || !memcmp(samples, p->samples.bytes, n * sizeof(float)));
    BOOL sameSecondary = (!secondary && !secondaryCount) ||
        (secondary && secondaryCount == n && (!n || !memcmp(secondary, p->secondarySamples.bytes, n * sizeof(float))));
    if (!resize && p->tick == tick && samePrimary && sameSecondary) {
        if (!live) {
            [p->line removeAnimationForKey:@"path"];
            [p->area removeAnimationForKey:@"path"];
            [p->secondary removeAnimationForKey:@"path"];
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
        p->line.strokeColor = rgbColor(rgb);
        p->line.lineWidth = 1.8;
        p->line.lineJoin = kCALineJoinRound;
        p->line.fillColor = nil;
        [p->clip addSublayer:p->dots];
        [p->clip addSublayer:p->line];
        [view.layer addSublayer:p->clip];
    }
    if (secondary && !p->secondary) {
        p->secondary = [CAShapeLayer layer];
        p->secondary.frame = p->clip.bounds;
        p->secondary.contentsScale = view.window.backingScaleFactor;
        p->secondary.strokeColor = rgbColor(secondaryRgb);
        p->secondary.lineWidth = 1.6;
        p->secondary.lineJoin = kCALineJoinRound;
        p->secondary.fillColor = nil;
        [p->clip insertSublayer:p->secondary below:p->line];
    }
    p->clip.frame = frame;
    if (resize) {
        p->dots.frame = p->line.frame = p->area.frame = p->clip.bounds;
        p->area.contentsScale = p->line.contentsScale = view.window.backingScaleFactor;
        if (p->secondary) {
            p->secondary.frame = p->clip.bounds;
            p->secondary.contentsScale = view.window.backingScaleFactor;
        }
        dither(p->dots, p->line.strokeColor);
    }
    const float *old = p->samples.bytes;
    const float *oldSecondary = p->secondarySamples.bytes;
    float first[2], firstSecondary[2];
    if (count == 1 && n == 2) {
        // A lone sample is drawn as a horizontal line across the whole plot.
        first[0] = first[1] = old[0];
        old = first;
        if (secondary && secondaryCount == 1) {
            firstSecondary[0] = firstSecondary[1] = oldSecondary[0];
            oldSecondary = firstSecondary;
            secondaryCount = 2;
        }
        count = 2;
    }
    BOOL advance = !resize && live && count >= 2 && (n == count || n == count + 1)
                   && tick > p->tick && tick - p->tick < 1.5
                   && (!secondary || secondaryCount == count);
    // Gaps in a metric have to break both paths at the same vertex.
    for (size_t i = n == count; advance && i < count; i++) {
        if ((old[i] < 0) != (samples[i - (n == count)] < 0)) advance = NO;
        if (secondary && (oldSecondary[i] < 0) != (secondary[i - (n == count)] < 0)) advance = NO;
    }

    p->rolling = n == count;
    CFTimeInterval now = CACurrentMediaTime();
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
        move.beginTime = now;
        move.timingFunction = [CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionLinear];
        [shape addAnimation:move forKey:@"path"];
    }
    if (secondary) {
        CGPathRef end = curve(secondary, n, w / MAX(1, (NSInteger)n - 1), h,
                              advance && n == count, NO, advance ? oldSecondary[0] : 0, NO);
        p->secondary.path = end;
        CGPathRelease(end);
        if (!advance) {
            [p->secondary removeAnimationForKey:@"path"];
        } else {
            CABasicAnimation *move = [CABasicAnimation animationWithKeyPath:@"path"];
            move.fromValue = CFBridgingRelease(curve(oldSecondary, count, w / (count - 1), h, NO, YES, secondary[n - 1], NO));
            move.toValue = (__bridge id)p->secondary.path;
            move.duration = 1.0;
            move.beginTime = now;
            move.timingFunction = [CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionLinear];
            [p->secondary addAnimation:move forKey:@"path"];
        }
    } else if (p->secondary) {
        p->secondary.path = NULL;
        [p->secondary removeAnimationForKey:@"path"];
    }
    p->samples = [NSData dataWithBytes:samples length:n * sizeof(float)];
    p->secondarySamples = secondary ? [NSData dataWithBytes:secondary length:n * sizeof(float)] : nil;
    p->tick = tick;
    [CATransaction commit];
}

// GPUI draws into a single Metal view. Keep stable VoiceOver elements for the visible readings.
void raster_readout(const char *value, double x, double y, double width, double height) {
    static NSMutableArray *items;
    static NSUInteger next;
    NSView *view = dashboard().contentView;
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
        view.accessibilityHelp = @"Command comma opens settings. Command D switches devices. Command Shift D adds a device. Command J toggles the remote terminal. Command slash shows keyboard shortcuts. Command M minimizes the window. Command I switches between the Processes and Hardware tabs on this Mac. Command F searches. Tab and Shift Tab change the filter. Command 0 through 5 sorts available columns, and Command 6 sorts by upload when network columns are split. Option Command 1 through 5 inspects chart peaks. Left and right browse history. Up and down select rows, then right expands and left collapses. Command click toggles a row. Shift selects a range. Command A selects all results. Return selects the first result or opens process actions. Command C copies selected process IDs. Command Delete asks to kill the selection. Space pauses or returns to live.";
    }
    if (!value) {
        if (items.count > next) [items removeObjectsInRange:NSMakeRange(next, items.count - next)];
        NSView *panel = terminalPanel;
        BOOL visible = panel.superview == view;
        if (view.accessibilityChildren.count != next + visible ||
            (visible && view.accessibilityChildren.lastObject != panel) ||
            (!visible && view.accessibilityChildren.lastObject == panel)) {
            view.accessibilityChildren = visible ? [items arrayByAddingObject:panel] : items.copy;
        }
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

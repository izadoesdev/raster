#import <Foundation/Foundation.h>
#import <IOKit/IOKitLib.h>

// The SDK exports IOReport but has no public headers. Missing symbols leave the clocks blank.
#define OPTIONAL __attribute__((weak_import))
extern CFMutableDictionaryRef IOReportCopyChannelsInGroup(CFStringRef, CFStringRef, uint64_t, uint64_t, uint64_t) OPTIONAL;
extern void IOReportMergeChannels(CFMutableDictionaryRef, CFDictionaryRef, CFTypeRef) OPTIONAL;
extern CFTypeRef IOReportCreateSubscription(CFTypeRef, CFMutableDictionaryRef, CFMutableDictionaryRef *, uint64_t, CFTypeRef) OPTIONAL;
extern CFDictionaryRef IOReportCreateSamples(CFTypeRef, CFMutableDictionaryRef, CFTypeRef) OPTIONAL;
extern CFDictionaryRef IOReportCreateSamplesDelta(CFDictionaryRef, CFDictionaryRef, CFTypeRef) OPTIONAL;
extern CFStringRef IOReportChannelGetChannelName(CFDictionaryRef) OPTIONAL;
extern int IOReportStateGetCount(CFDictionaryRef) OPTIONAL;
extern CFStringRef IOReportStateGetNameForIndex(CFDictionaryRef, int) OPTIONAL;
extern int64_t IOReportStateGetResidency(CFDictionaryRef, int) OPTIONAL;

static NSArray<NSNumber *> *frequencies(io_service_t pmgr, CFStringRef key, uint32_t *peak) {
    NSData *data = CFBridgingRelease(IORegistryEntryCreateCFProperty(pmgr, key, kCFAllocatorDefault, 0));
    if (![data isKindOfClass:NSData.class] || data.length % 8) return nil;
    // Each pair holds frequency and voltage. M4 CPU frequencies switched from Hz to kHz.
    NSMutableArray *table = [NSMutableArray array];
    uint32_t divisor = 0, highest = 0;
    for (NSUInteger i = 0; i < data.length; i += 8) {
        uint32_t raw;
        [data getBytes:&raw range:NSMakeRange(i, sizeof raw)];
        if (i == 0 && !raw) continue; // GPU OFF has no active residency.
        if (!divisor) divisor = raw >= 100000000 ? 1000000 : 1000;
        uint32_t mhz = raw / divisor;
        if (mhz < 100 || mhz > 10000) return nil;
        [table addObject:@(mhz)];
        highest = MAX(highest, mhz);
    }
    *peak = highest;
    return table;
}

static CFTypeRef subscribe(CFMutableDictionaryRef *selected) {
    if (!IOReportCopyChannelsInGroup || !IOReportMergeChannels || !IOReportCreateSubscription ||
        !IOReportCreateSamples || !IOReportCreateSamplesDelta || !IOReportChannelGetChannelName ||
        !IOReportStateGetCount || !IOReportStateGetNameForIndex || !IOReportStateGetResidency) return NULL;
    CFMutableDictionaryRef cpu = IOReportCopyChannelsInGroup(CFSTR("CPU Stats"), CFSTR("CPU Core Performance States"), 0, 0, 0);
    CFMutableDictionaryRef gpu = IOReportCopyChannelsInGroup(CFSTR("GPU Stats"), CFSTR("GPU Performance States"), 0, 0, 0);
    if (cpu && gpu) IOReportMergeChannels(cpu, gpu, NULL);
    CFTypeRef sub = (cpu || gpu) ? IOReportCreateSubscription(NULL, cpu ?: gpu, selected, 0, NULL) : NULL;
    if (cpu) CFRelease(cpu);
    if (gpu) CFRelease(gpu);
    return sub;
}

// Weight all active cores together. Never shift frequencies onto an unfamiliar state layout.
static void accumulate(CFDictionaryRef channel, NSArray<NSNumber *> *table, double *weighted, double *active) {
    if (!table.count) return;
    int count = IOReportStateGetCount(channel);
    if (count <= 0 || (NSUInteger)count < table.count) return;
    int start = count - (int)table.count;
    double sum = 0, ticks = 0;
    for (int i = 0; i < count; i++) {
        NSString *state = (__bridge NSString *)IOReportStateGetNameForIndex(channel, i);
        if (!state) return;
        BOOL idle = [state isEqualToString:@"DOWN"] || [state isEqualToString:@"IDLE"] || [state isEqualToString:@"OFF"];
        if (idle != (i < start)) return;
        if (idle) continue;
        int64_t time = IOReportStateGetResidency(channel, i);
        if (time < 0) return;
        sum += table[i - start].doubleValue * time;
        ticks += time;
    }
    *weighted += sum;
    *active += ticks;
}

static NSArray<NSNumber *> *tables[3];
static uint32_t peaks[3];
static CFTypeRef subscription;
static CFMutableDictionaryRef selected;

void raster_prepare_clocks(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        @autoreleasepool {
            io_service_t pmgr = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceNameMatching("pmgr"));
            if (!pmgr) return;
            tables[0] = frequencies(pmgr, CFSTR("voltage-states5-sram"), &peaks[0]);
            tables[1] = frequencies(pmgr, CFSTR("voltage-states1-sram"), &peaks[1]);
            tables[2] = frequencies(pmgr, CFSTR("voltage-states9"), &peaks[2]);
            IOObjectRelease(pmgr);
            if (peaks[0] || peaks[1] || peaks[2]) subscription = subscribe(&selected);
        }
    });
}

// Called serially by the local sampler. A pause or device switch breaks the interval.
void raster_clocks(uint64_t previous_tick, uint64_t tick, uint32_t mhz[3], uint32_t max_mhz[3]) {
    static CFDictionaryRef previous;
    static uint64_t last;
    memcpy(max_mhz, peaks, sizeof peaks);
    if (!subscription || !selected) return;
    CFDictionaryRef current = IOReportCreateSamples(subscription, selected, NULL);
    NSDictionary *delta = nil;
    if (previous && current && previous_tick && previous_tick == last && tick > last)
        delta = CFBridgingRelease(IOReportCreateSamplesDelta(previous, current, NULL));
    if (previous) CFRelease(previous);
    previous = current;
    last = tick;
    NSArray *channels = delta[@"IOReportChannels"];
    if (![channels isKindOfClass:NSArray.class]) return;
    double weighted[3] = {0}, active[3] = {0};
    for (NSDictionary *entry in channels) {
        if (![entry isKindOfClass:NSDictionary.class]) continue;
        CFDictionaryRef channel = (__bridge CFDictionaryRef)entry;
        NSString *name = (__bridge NSString *)IOReportChannelGetChannelName(channel);
        int group = [name hasPrefix:@"PCPU"] ? 0 : [name hasPrefix:@"ECPU"] ? 1 : [name isEqualToString:@"GPUPH"] ? 2 : -1;
        if (group >= 0) accumulate(channel, tables[group], &weighted[group], &active[group]);
    }
    for (int i = 0; i < 3; i++)
        if (active[i]) mhz[i] = (uint32_t)llround(weighted[i] / active[i]);
}

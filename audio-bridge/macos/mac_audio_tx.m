// Together MacAudioBridge v2.0
// - Native macOS Menu Bar icon (NSStatusItem) synced bidirectionally with WinAudioBridge
// - 3 Routing Modes: "both" (default, CATapUnmuted), "win" (CATapMutedWhenTapped), "mac" (tap destroyed, local only)
// - Enumerate & switch BOTH Mac output devices (CoreAudio) and Windows output devices (via TCP control port 24802)
// - Automatic tap cleanup on Windows disconnect / mode=mac / exit + 44.1/48kHz linear resampling
#import <Cocoa/Cocoa.h>
#import <CoreAudio/CoreAudio.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <AudioToolbox/AudioToolbox.h>
#import <sys/socket.h>
#import <netinet/in.h>
#import <netinet/tcp.h>
#import <arpa/inet.h>
#import <pthread.h>
#import <signal.h>
#import <stdatomic.h>
#import <unistd.h>
#import <stdint.h>
#import <string.h>
#import <stdio.h>
#import <stdlib.h>

typedef enum {
    ROUTE_BOTH = 0, // Mac + Windows simultaneous (CATapUnmuted)
    ROUTE_WIN  = 1, // Windows only, mute Mac while connected (CATapMutedWhenTapped)
    ROUTE_MAC  = 2  // Mac local only, pause forwarding & destroy tap
} RouteMode;

static const char* mode_to_str(RouteMode m) {
    switch (m) {
        case ROUTE_WIN: return "win";
        case ROUTE_MAC: return "mac";
        default:        return "both";
    }
}

static RouteMode str_to_mode(const char* s) {
    if (!s) return ROUTE_BOTH;
    if (strcmp(s, "win") == 0) return ROUTE_WIN;
    if (strcmp(s, "mac") == 0) return ROUTE_MAC;
    return ROUTE_BOTH;
}

static volatile sig_atomic_t g_running = 1;
static atomic_int g_route_mode = ROUTE_BOTH;
static atomic_int g_route_changed = 0;
static atomic_int g_win_connected = 0;

static char g_target_host[64] = "127.0.0.1";
static int  g_audio_port = 24801;
static int  g_ctrl_port  = 24802;

// Shared control state (protected by g_ctrl_lock)
static pthread_mutex_t g_ctrl_lock = PTHREAD_MUTEX_INITIALIZER;
static int g_ctrl_fd = -1;
static NSMutableArray<NSDictionary*>* g_win_devices = nil; // @{@"id": @(i64), @"name": NSString}
static int64_t g_win_selected_dev = -1;

static void ctrl_send_line_locked(const char* line) {
    if (g_ctrl_fd < 0 || !line) return;
    size_t len = strlen(line);
    char buf[1024];
    if (len + 2 > sizeof(buf)) return;
    memcpy(buf, line, len);
    buf[len] = '\n';
    if (send(g_ctrl_fd, buf, len + 1, 0) <= 0) {
        // Let reader thread detect & reconnect
    }
}

static void ctrl_send_line(const char* line) {
    pthread_mutex_lock(&g_ctrl_lock);
    ctrl_send_line_locked(line);
    pthread_mutex_unlock(&g_ctrl_lock);
}

// ==================== CoreAudio Device Enumeration & Switching ====================
static AudioObjectID get_default_output_device(void) {
    AudioObjectID devID = kAudioObjectUnknown;
    UInt32 sz = sizeof(devID);
    AudioObjectPropertyAddress addr = {
        kAudioHardwarePropertyDefaultOutputDevice,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioObjectGetPropertyData(kAudioObjectSystemObject, &addr, 0, NULL, &sz, &devID);
    return devID;
}

static BOOL set_default_output_device(AudioObjectID devID) {
    AudioObjectPropertyAddress addr = {
        kAudioHardwarePropertyDefaultOutputDevice,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    OSStatus st = AudioObjectSetPropertyData(kAudioObjectSystemObject, &addr, 0, NULL, sizeof(devID), &devID);
    AudioObjectPropertyAddress sysAddr = {
        kAudioHardwarePropertyDefaultSystemOutputDevice,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioObjectSetPropertyData(kAudioObjectSystemObject, &sysAddr, 0, NULL, sizeof(devID), &devID);
    return st == noErr;
}

static NSArray<NSDictionary*>* enumerate_mac_output_devices(void) {
    NSMutableArray<NSDictionary*>* result = [NSMutableArray array];
    AudioObjectID defID = get_default_output_device();

    AudioObjectPropertyAddress listAddr = {
        kAudioHardwarePropertyDevices,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    UInt32 dataSize = 0;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &listAddr, 0, NULL, &dataSize) != noErr || dataSize == 0) {
        return result;
    }
    UInt32 count = dataSize / sizeof(AudioObjectID);
    AudioObjectID* devs = (AudioObjectID*)malloc(dataSize);
    if (!devs) return result;

    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &listAddr, 0, NULL, &dataSize, devs) == noErr) {
        for (UInt32 i = 0; i < count; i++) {
            AudioObjectID d = devs[i];
            // Check output stream count > 0
            AudioObjectPropertyAddress outStreams = {
                kAudioDevicePropertyStreams,
                kAudioDevicePropertyScopeOutput,
                kAudioObjectPropertyElementMain
            };
            UInt32 streamSz = 0;
            if (AudioObjectGetPropertyDataSize(d, &outStreams, 0, NULL, &streamSz) != noErr || streamSz == 0) {
                continue;
            }
            // Skip our own private aggregate tap device
            CFStringRef uidRef = NULL;
            UInt32 uidSz = sizeof(uidRef);
            AudioObjectPropertyAddress uidAddr = {
                kAudioDevicePropertyDeviceUID,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain
            };
            if (AudioObjectGetPropertyData(d, &uidAddr, 0, NULL, &uidSz, &uidRef) == noErr && uidRef) {
                NSString* uid = (__bridge_transfer NSString*)uidRef;
                if ([uid containsString:@"macaudiobridge"]) continue;
            }

            CFStringRef nameRef = NULL;
            UInt32 nameSz = sizeof(nameRef);
            AudioObjectPropertyAddress nameAddr = {
                kAudioObjectPropertyName,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain
            };
            NSString* name = @"Unknown Output";
            if (AudioObjectGetPropertyData(d, &nameAddr, 0, NULL, &nameSz, &nameRef) == noErr && nameRef) {
                name = (__bridge_transfer NSString*)nameRef;
            }
            [result addObject:@{
                @"id": @((uint32_t)d),
                @"name": name,
                @"default": @(d == defID),
            }];
        }
    }
    free(devs);
    return result;
}

static void push_mac_state_to_win(void) {
    NSArray<NSDictionary*>* devs = enumerate_mac_output_devices();
    RouteMode m = (RouteMode)atomic_load(&g_route_mode);
    pthread_mutex_lock(&g_ctrl_lock);
    if (g_ctrl_fd >= 0) {
        char buf[512];
        snprintf(buf, sizeof(buf), "MODE %s", mode_to_str(m));
        ctrl_send_line_locked(buf);
        ctrl_send_line_locked("MAC_DEVS_BEGIN");
        for (NSDictionary* d in devs) {
            uint32_t did = [d[@"id"] unsignedIntValue];
            int isDef = [d[@"default"] boolValue] ? 1 : 0;
            NSString* clean = [[d[@"name"] stringByReplacingOccurrencesOfString:@"\n" withString:@" "]
                               stringByReplacingOccurrencesOfString:@"\r" withString:@" "];
            snprintf(buf, sizeof(buf), "MAC_DEV %u %d %s", did, isDef, [clean UTF8String]);
            ctrl_send_line_locked(buf);
        }
        ctrl_send_line_locked("MAC_DEVS_END");
    }
    pthread_mutex_unlock(&g_ctrl_lock);
}

// ==================== Ring Buffer & Resampler ====================
#define TARGET_RATE 48000.0
#define RING_CAP (48000 * 2 / 5)
static pthread_mutex_t g_ring_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t  g_ring_cond = PTHREAD_COND_INITIALIZER;
static int16_t g_ring[RING_CAP];
static size_t g_rpos = 0, g_wpos = 0, g_count = 0;

static void ring_clear(void) {
    pthread_mutex_lock(&g_ring_lock);
    g_rpos = g_wpos = g_count = 0;
    pthread_mutex_unlock(&g_ring_lock);
}

static void ring_push(const int16_t* samples, size_t n) {
    if (!samples || n == 0) return;
    pthread_mutex_lock(&g_ring_lock);
    for (size_t i = 0; i < n; i++) {
        g_ring[g_wpos] = samples[i];
        g_wpos = (g_wpos + 1) % RING_CAP;
        if (g_count < RING_CAP) g_count++;
        else g_rpos = (g_rpos + 1) % RING_CAP;
    }
    pthread_cond_signal(&g_ring_cond);
    pthread_mutex_unlock(&g_ring_lock);
}

static size_t ring_pop_blocking(int16_t* dst, size_t want) {
    pthread_mutex_lock(&g_ring_lock);
    while (g_count < want && g_running && !atomic_load(&g_route_changed) && atomic_load(&g_route_mode) != ROUTE_MAC) {
        struct timespec ts;
        clock_gettime(CLOCK_REALTIME, &ts);
        ts.tv_nsec += 50000000;
        if (ts.tv_nsec >= 1000000000) { ts.tv_sec += 1; ts.tv_nsec -= 1000000000; }
        pthread_cond_timedwait(&g_ring_cond, &g_ring_lock, &ts);
    }
    size_t got = (g_count >= want) ? want : g_count;
    for (size_t i = 0; i < got; i++) {
        dst[i] = g_ring[g_rpos];
        g_rpos = (g_rpos + 1) % RING_CAP;
    }
    g_count -= got;
    pthread_mutex_unlock(&g_ring_lock);
    return got;
}

static int g_is_non_interleaved = 0;
static uint32_t g_channels = 2;
static double g_src_rate = 48000.0;
static double g_resamp_phase = 0.0;
static float g_prev_l = 0.0f, g_prev_r = 0.0f;

static inline int16_t f32_to_i16(float v) {
    if (v > 1.0f) v = 1.0f;
    else if (v < -1.0f) v = -1.0f;
    return (int16_t)(v * 32767.0f);
}

static OSStatus io_proc(
    AudioObjectID inDevice,
    const AudioTimeStamp* inNow,
    const AudioBufferList* inInputData,
    const AudioTimeStamp* inInputTime,
    AudioBufferList* outOutputData,
    const AudioTimeStamp* inOutputTime,
    void* inClientData
) {
    (void)inDevice; (void)inNow; (void)inInputTime; (void)outOutputData; (void)inOutputTime; (void)inClientData;
    if (!inInputData || inInputData->mNumberBuffers == 0) return noErr;

    float inL[4096], inR[4096];
    size_t frames = 0;

    if (inInputData->mNumberBuffers >= 2 && g_is_non_interleaved) {
        const float* c0 = (const float*)inInputData->mBuffers[0].mData;
        const float* c1 = (const float*)inInputData->mBuffers[1].mData;
        if (!c0) return noErr;
        if (!c1) c1 = c0;
        frames = inInputData->mBuffers[0].mDataByteSize / sizeof(float);
        if (frames > 4096) frames = 4096;
        for (size_t i = 0; i < frames; i++) { inL[i] = c0[i]; inR[i] = c1[i]; }
    } else {
        const AudioBuffer* b = &inInputData->mBuffers[0];
        if (!b->mData) return noErr;
        const float* src = (const float*)b->mData;
        uint32_t ch = b->mNumberChannels ? b->mNumberChannels : g_channels;
        if (ch == 0) ch = 2;
        frames = b->mDataByteSize / (sizeof(float) * ch);
        if (frames > 4096) frames = 4096;
        for (size_t i = 0; i < frames; i++) {
            inL[i] = src[i * ch];
            inR[i] = (ch >= 2) ? src[i * ch + 1] : inL[i];
        }
    }
    if (frames == 0) return noErr;

    int16_t tmp[4096];
    size_t outIdx = 0;

    if (g_src_rate >= 47900.0 && g_src_rate <= 48100.0) {
        for (size_t i = 0; i < frames; i++) {
            tmp[outIdx++] = f32_to_i16(inL[i]);
            tmp[outIdx++] = f32_to_i16(inR[i]);
            if (outIdx >= 4094) { ring_push(tmp, outIdx); outIdx = 0; }
        }
    } else {
        double step = g_src_rate / TARGET_RATE;
        double pos = g_resamp_phase;
        while (pos < (double)frames) {
            int idx = (int)pos;
            double frac = pos - (double)idx;
            float l0 = (idx == 0) ? g_prev_l : inL[idx - 1];
            float r0 = (idx == 0) ? g_prev_r : inR[idx - 1];
            tmp[outIdx++] = f32_to_i16((float)(l0 + (inL[idx] - l0) * frac));
            tmp[outIdx++] = f32_to_i16((float)(r0 + (inR[idx] - r0) * frac));
            if (outIdx >= 4094) { ring_push(tmp, outIdx); outIdx = 0; }
            pos += step;
        }
        g_resamp_phase = pos - (double)frames;
        g_prev_l = inL[frames - 1];
        g_prev_r = inR[frames - 1];
    }
    if (outIdx > 0) ring_push(tmp, outIdx);
    return noErr;
}

static AudioObjectID g_last_default_out_dev = kAudioObjectUnknown;

static OSStatus on_audio_hardware_changed(
    AudioObjectID inObjectID,
    UInt32 inNumberAddresses,
    const AudioObjectPropertyAddress* inAddresses,
    void* inClientData
) {
    (void)inObjectID; (void)inClientData;
    BOOL defaultChanged = NO;
    for (UInt32 i = 0; i < inNumberAddresses; i++) {
        if (inAddresses[i].mSelector == kAudioHardwarePropertyDefaultOutputDevice) {
            AudioObjectID curDef = get_default_output_device();
            if (curDef != kAudioObjectUnknown && curDef != g_last_default_out_dev) {
                g_last_default_out_dev = curDef;
                defaultChanged = YES;
            }
        }
    }
    if (defaultChanged) {
        atomic_store(&g_route_changed, 1);
        pthread_cond_broadcast(&g_ring_cond);
    }
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
        push_mac_state_to_win();
    });
    return noErr;
}

// ==================== Process Tap Lifecycle ====================
typedef struct {
    AudioObjectID tapID;
    AudioObjectID aggID;
    AudioDeviceIOProcID procID;
    int active;
} TapSession;

static void tap_stop(TapSession* s) {
    if (!s || !s->active) return;
    if (s->aggID != kAudioObjectUnknown && s->procID) {
        AudioDeviceStop(s->aggID, s->procID);
        AudioDeviceDestroyIOProcID(s->aggID, s->procID);
    }
    if (s->aggID != kAudioObjectUnknown) AudioHardwareDestroyAggregateDevice(s->aggID);
    if (s->tapID != kAudioObjectUnknown) AudioHardwareDestroyProcessTap(s->tapID);
    s->tapID = kAudioObjectUnknown;
    s->aggID = kAudioObjectUnknown;
    s->procID = NULL;
    s->active = 0;
}

static int tap_start(TapSession* s, int mute_local) {
    memset(s, 0, sizeof(*s));
    s->tapID = kAudioObjectUnknown;
    s->aggID = kAudioObjectUnknown;

    CATapDescription* tapDesc = [[CATapDescription alloc] initStereoGlobalTapButExcludeProcesses:@[]];
    tapDesc.name = @"MacAudioBridge System Tap";
    tapDesc.privateTap = YES;
    tapDesc.muteBehavior = mute_local ? CATapMutedWhenTapped : CATapUnmuted;

    if (AudioHardwareCreateProcessTap(tapDesc, &s->tapID) != noErr || s->tapID == kAudioObjectUnknown) return -1;

    CFStringRef tapUUID = NULL;
    UInt32 propSize = sizeof(tapUUID);
    AudioObjectPropertyAddress uuidAddr = { kAudioTapPropertyUID, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
    if (AudioObjectGetPropertyData(s->tapID, &uuidAddr, 0, NULL, &propSize, &tapUUID) != noErr || !tapUUID) {
        AudioHardwareDestroyProcessTap(s->tapID);
        s->tapID = kAudioObjectUnknown;
        return -2;
    }

    AudioStreamBasicDescription asbd;
    memset(&asbd, 0, sizeof(asbd));
    UInt32 asbdSize = sizeof(asbd);
    AudioObjectPropertyAddress fmtAddr = { kAudioTapPropertyFormat, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
    if (AudioObjectGetPropertyData(s->tapID, &fmtAddr, 0, NULL, &asbdSize, &asbd) == noErr) {
        g_is_non_interleaved = (asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved) ? 1 : 0;
        g_channels = asbd.mChannelsPerFrame ? asbd.mChannelsPerFrame : 2;
        g_src_rate = (asbd.mSampleRate >= 8000.0 && asbd.mSampleRate <= 192000.0) ? asbd.mSampleRate : 48000.0;
        g_resamp_phase = 0.0; g_prev_l = 0.0f; g_prev_r = 0.0f;
    }

    NSString* aggUID = [NSString stringWithFormat:@"org.together.macaudiobridge.agg.%@", [[NSUUID UUID] UUIDString]];
    NSDictionary* aggDesc = @{
        @kAudioAggregateDeviceNameKey: @"MacAudioBridge Tap Device",
        @kAudioAggregateDeviceUIDKey: aggUID,
        @kAudioAggregateDeviceIsPrivateKey: @YES,
        @kAudioAggregateDeviceTapAutoStartKey: @YES,
        @kAudioAggregateDeviceTapListKey: @[
            @{
                @kAudioSubTapUIDKey: (__bridge NSString*)tapUUID,
                @kAudioSubTapDriftCompensationKey: @YES,
            }
        ],
    };
    CFRelease(tapUUID);

    if (AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)aggDesc, &s->aggID) != noErr || s->aggID == kAudioObjectUnknown) {
        AudioHardwareDestroyProcessTap(s->tapID);
        s->tapID = kAudioObjectUnknown;
        return -3;
    }
    if (AudioDeviceCreateIOProcID(s->aggID, io_proc, NULL, &s->procID) != noErr || !s->procID) {
        AudioHardwareDestroyAggregateDevice(s->aggID);
        AudioHardwareDestroyProcessTap(s->tapID);
        s->aggID = s->tapID = kAudioObjectUnknown;
        return -4;
    }
    ring_clear();
    if (AudioDeviceStart(s->aggID, s->procID) != noErr) {
        AudioDeviceDestroyIOProcID(s->aggID, s->procID);
        AudioHardwareDestroyAggregateDevice(s->aggID);
        AudioHardwareDestroyProcessTap(s->tapID);
        s->procID = NULL; s->aggID = s->tapID = kAudioObjectUnknown;
        return -5;
    }
    s->active = 1;
    return 0;
}

static void apply_route_mode(RouteMode m, BOOL notifyWin) {
    atomic_store(&g_route_mode, m);
    atomic_store(&g_route_changed, 1);
    pthread_cond_broadcast(&g_ring_cond);
    if (notifyWin) {
        char buf[64];
        snprintf(buf, sizeof(buf), "MODE %s", mode_to_str(m));
        ctrl_send_line(buf);
    }
}

// ==================== Audio Streaming Thread (Port 24801) ====================
static void* audio_worker_thread(void* arg) {
    (void)arg;
    @autoreleasepool {
        int16_t chunk[480 * 2];
        TapSession tap;
        memset(&tap, 0, sizeof(tap));

        int tap_fail_streak = 0;

        while (g_running) {
            if (atomic_load(&g_route_mode) == ROUTE_MAC) {
                tap_stop(&tap);
                tap_fail_streak = 0;
                usleep(200000);
                continue;
            }

            int fd = socket(AF_INET, SOCK_STREAM, 0);
            if (fd < 0) { sleep(1); continue; }
            int one = 1;
            setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
            struct timeval tv = { .tv_sec = 2, .tv_usec = 0 };
            setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));

            struct sockaddr_in sa;
            memset(&sa, 0, sizeof(sa));
            sa.sin_family = AF_INET;
            sa.sin_port = htons((uint16_t)g_audio_port);
            inet_pton(AF_INET, g_target_host, &sa.sin_addr);

            if (connect(fd, (struct sockaddr*)&sa, sizeof(sa)) != 0) {
                close(fd);
                usleep(500000);
                continue;
            }

            atomic_store(&g_route_changed, 0);
            RouteMode curMode = (RouteMode)atomic_load(&g_route_mode);
            if (curMode == ROUTE_MAC) {
                close(fd);
                continue;
            }
            if (tap_start(&tap, curMode == ROUTE_WIN ? 1 : 0) != 0) {
                close(fd);
                tap_fail_streak++;
                // Exponential backoff (2s -> 4s -> 8s -> 15s) to never spam CoreAudio / macOS permission popups
                int wait_s = (tap_fail_streak == 1) ? 2 : (tap_fail_streak == 2 ? 4 : (tap_fail_streak == 3 ? 8 : 15));
                for (int w = 0; w < wait_s * 5 && g_running && !atomic_load(&g_route_changed); w++) {
                    usleep(200000);
                }
                continue;
            }
            tap_fail_streak = 0;

            while (g_running) {
                if (atomic_load(&g_route_mode) == ROUTE_MAC) {
                    break;
                }
                if (atomic_exchange(&g_route_changed, 0)) {
                    tap_stop(&tap);
                    usleep(120000);
                    if (!g_running || atomic_load(&g_route_mode) == ROUTE_MAC) break;
                    RouteMode m2 = (RouteMode)atomic_load(&g_route_mode);
                    if (tap_start(&tap, m2 == ROUTE_WIN ? 1 : 0) != 0) break;
                }

                size_t got = ring_pop_blocking(chunk, 480 * 2);
                if (got < 480 * 2) continue;

                const uint8_t* ptr = (const uint8_t*)chunk;
                size_t left = got * sizeof(int16_t);
                int ok = 1;
                while (left > 0) {
                    ssize_t w = send(fd, ptr, left, 0);
                    if (w <= 0) { ok = 0; break; }
                    ptr += w;
                    left -= (size_t)w;
                }
                if (!ok) break;
            }

            tap_stop(&tap);
            close(fd);
            usleep(300000);
        }
        tap_stop(&tap);
    }
    return NULL;
}

// ==================== Control Channel Thread (Port 24802) ====================
static void* ctrl_worker_thread(void* arg) {
    (void)arg;
    @autoreleasepool {
        while (g_running) {
            int fd = socket(AF_INET, SOCK_STREAM, 0);
            if (fd < 0) { sleep(1); continue; }
            int one = 1;
            setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));

            struct sockaddr_in sa;
            memset(&sa, 0, sizeof(sa));
            sa.sin_family = AF_INET;
            sa.sin_port = htons((uint16_t)g_ctrl_port);
            inet_pton(AF_INET, g_target_host, &sa.sin_addr);

            if (connect(fd, (struct sockaddr*)&sa, sizeof(sa)) != 0) {
                close(fd);
                atomic_store(&g_win_connected, 0);
                usleep(800000);
                continue;
            }

            pthread_mutex_lock(&g_ctrl_lock);
            g_ctrl_fd = fd;
            pthread_mutex_unlock(&g_ctrl_lock);
            atomic_store(&g_win_connected, 1);

            push_mac_state_to_win();

            FILE* fp = fdopen(dup(fd), "r");
            NSMutableArray<NSDictionary*>* incomingWin = [NSMutableArray array];
            BOOL readingWin = NO;
            char line[1024];

            while (fp && g_running && fgets(line, sizeof(line), fp)) {
                size_t len = strlen(line);
                while (len > 0 && (line[len - 1] == '\n' || line[len - 1] == '\r')) line[--len] = '\0';

                if (strcmp(line, "WIN_DEVS_BEGIN") == 0) {
                    [incomingWin removeAllObjects];
                    readingWin = YES;
                } else if (strcmp(line, "WIN_DEVS_END") == 0) {
                    readingWin = NO;
                    pthread_mutex_lock(&g_ctrl_lock);
                    g_win_devices = [incomingWin mutableCopy];
                    pthread_mutex_unlock(&g_ctrl_lock);
                } else if (readingWin && strncmp(line, "WIN_DEV ", 8) == 0) {
                    char* sp = strchr(line + 8, ' ');
                    if (sp) {
                        *sp = '\0';
                        int64_t did = strtoll(line + 8, NULL, 10);
                        NSString* name = [NSString stringWithUTF8String:sp + 1];
                        if (name) [incomingWin addObject:@{@"id": @(did), @"name": name}];
                    }
                } else if (strncmp(line, "WIN_SEL ", 8) == 0) {
                    int64_t sel = strtoll(line + 8, NULL, 10);
                    pthread_mutex_lock(&g_ctrl_lock);
                    g_win_selected_dev = sel;
                    pthread_mutex_unlock(&g_ctrl_lock);
                } else if (strncmp(line, "SET_MODE ", 9) == 0) {
                    RouteMode m = str_to_mode(line + 9);
                    apply_route_mode(m, NO);
                } else if (strncmp(line, "MODE ", 5) == 0) {
                    RouteMode m = str_to_mode(line + 5);
                    apply_route_mode(m, NO);
                } else if (strncmp(line, "SET_MAC_DEV ", 12) == 0) {
                    AudioObjectID did = (AudioObjectID)strtoul(line + 12, NULL, 10);
                    if (set_default_output_device(did)) {
                        g_last_default_out_dev = did;
                        atomic_store(&g_route_changed, 1);
                        pthread_cond_broadcast(&g_ring_cond);
                        push_mac_state_to_win();
                    }
                }
            }

            if (fp) fclose(fp);
            pthread_mutex_lock(&g_ctrl_lock);
            g_ctrl_fd = -1;
            pthread_mutex_unlock(&g_ctrl_lock);
            close(fd);
            atomic_store(&g_win_connected, 0);
            usleep(500000);
        }
    }
    return NULL;
}

// ==================== macOS Native Menu Bar UI ====================
@interface AudioBridgeMenuDelegate : NSObject <NSApplicationDelegate, NSMenuDelegate>
@property (strong) NSStatusItem* statusItem;
@property (strong) NSMenu* menu;
@end

static BOOL g_no_menubar = NO;

@implementation AudioBridgeMenuDelegate

- (void)applicationDidFinishLaunching:(NSNotification*)notification {
    (void)notification;
    if (g_no_menubar) return;
    self.statusItem = [[NSStatusBar systemStatusBar] statusItemWithLength:NSVariableStatusItemLength];
    if (@available(macOS 11.0, *)) {
        NSImage* img = [NSImage imageWithSystemSymbolName:@"speaker.wave.2.fill" accessibilityDescription:@"Together AudioBridge"];
        if (img) {
            img.template = YES;
            self.statusItem.button.image = img;
        } else {
            self.statusItem.button.title = @"🔊";
        }
    } else {
        self.statusItem.button.title = @"🔊";
    }
    self.statusItem.button.toolTip = @"Together AudioBridge (点击切换 Mac / Windows 播放设备)";

    self.menu = [[NSMenu alloc] init];
    self.menu.delegate = self;
    self.statusItem.menu = self.menu;
}

- (void)menuWillOpen:(NSMenu*)menu {
    [menu removeAllItems];
    BOOL winConn = atomic_load(&g_win_connected) != 0;
    RouteMode mode = (RouteMode)atomic_load(&g_route_mode);

    NSMenuItem* hdr = [[NSMenuItem alloc] initWithTitle:(winConn ? @"Together 音频桥 · Windows 已连接" : @"Together 音频桥 · 等待 Windows 连接") action:nil keyEquivalent:@""];
    hdr.enabled = NO;
    [menu addItem:hdr];
    [menu addItem:[NSMenuItem separatorItem]];

    // 1. Routing mode
    NSMenuItem* s1 = [[NSMenuItem alloc] initWithTitle:@"── 声音播放位置 ──" action:nil keyEquivalent:@""];
    s1.enabled = NO;
    [menu addItem:s1];

    NSArray* modes = @[
        @{@"title": @"Mac + Windows 同时播放", @"tag": @(ROUTE_BOTH)},
        @{@"title": @"仅 Windows 播放（静音 Mac）", @"tag": @(ROUTE_WIN)},
        @{@"title": @"仅 Mac 本地播放（暂停转发）", @"tag": @(ROUTE_MAC)},
    ];
    for (NSDictionary* m in modes) {
        NSMenuItem* it = [[NSMenuItem alloc] initWithTitle:m[@"title"] action:@selector(onSelectMode:) keyEquivalent:@""];
        it.target = self;
        it.tag = [m[@"tag"] integerValue];
        it.state = (mode == (RouteMode)it.tag) ? NSControlStateValueOn : NSControlStateValueOff;
        [menu addItem:it];
    }

    // 2. Mac output devices
    [menu addItem:[NSMenuItem separatorItem]];
    NSMenuItem* s2 = [[NSMenuItem alloc] initWithTitle:@"── Mac 播放设备 ──" action:nil keyEquivalent:@""];
    s2.enabled = NO;
    [menu addItem:s2];

    NSArray<NSDictionary*>* macDevs = enumerate_mac_output_devices();
    for (NSDictionary* d in macDevs) {
        NSMenuItem* it = [[NSMenuItem alloc] initWithTitle:d[@"name"] action:@selector(onSelectMacDev:) keyEquivalent:@""];
        it.target = self;
        it.tag = [d[@"id"] integerValue];
        it.state = [d[@"default"] boolValue] ? NSControlStateValueOn : NSControlStateValueOff;
        [menu addItem:it];
    }

    // 3. Windows output devices
    [menu addItem:[NSMenuItem separatorItem]];
    NSMenuItem* s3 = [[NSMenuItem alloc] initWithTitle:@"── Windows 播放设备 ──" action:nil keyEquivalent:@""];
    s3.enabled = NO;
    [menu addItem:s3];

    pthread_mutex_lock(&g_ctrl_lock);
    NSArray<NSDictionary*>* winDevs = [g_win_devices copy];
    int64_t winSel = g_win_selected_dev;
    pthread_mutex_unlock(&g_ctrl_lock);

    if (!winConn || winDevs.count == 0) {
        NSMenuItem* none = [[NSMenuItem alloc] initWithTitle:@"（未获取到 Windows 设备）" action:nil keyEquivalent:@""];
        none.enabled = NO;
        [menu addItem:none];
    } else {
        for (NSDictionary* d in winDevs) {
            int64_t did = [d[@"id"] longLongValue];
            NSMenuItem* it = [[NSMenuItem alloc] initWithTitle:d[@"name"] action:@selector(onSelectWinDev:) keyEquivalent:@""];
            it.target = self;
            it.representedObject = @(did);
            it.state = (did == winSel) ? NSControlStateValueOn : NSControlStateValueOff;
            [menu addItem:it];
        }
    }

    [menu addItem:[NSMenuItem separatorItem]];
    NSMenuItem* quit = [[NSMenuItem alloc] initWithTitle:@"退出 MacAudioBridge" action:@selector(onQuit:) keyEquivalent:@"q"];
    quit.target = self;
    [menu addItem:quit];
}

- (void)onSelectMode:(NSMenuItem*)sender {
    apply_route_mode((RouteMode)sender.tag, YES);
}

- (void)onSelectMacDev:(NSMenuItem*)sender {
    AudioObjectID did = (AudioObjectID)sender.tag;
    if (set_default_output_device(did)) {
        atomic_store(&g_route_changed, 1);
        pthread_cond_broadcast(&g_ring_cond);
        push_mac_state_to_win();
    }
}

- (void)onSelectWinDev:(NSMenuItem*)sender {
    int64_t did = [sender.representedObject longLongValue];
    char buf[64];
    snprintf(buf, sizeof(buf), "SET_WIN_DEV %lld", (long long)did);
    ctrl_send_line(buf);
}

- (void)onQuit:(id)sender {
    (void)sender;
    g_running = 0;
    pthread_cond_broadcast(&g_ring_cond);
    [NSApp terminate:nil];
}

@end

static void on_signal(int sig) {
    if (sig == SIGUSR1) {
        RouteMode cur = (RouteMode)atomic_load(&g_route_mode);
        apply_route_mode(cur == ROUTE_WIN ? ROUTE_BOTH : ROUTE_WIN, YES);
        return;
    }
    g_running = 0;
    pthread_cond_broadcast(&g_ring_cond);
    dispatch_async(dispatch_get_main_queue(), ^{
        [NSApp terminate:nil];
    });
}

int main(int argc, char** argv) {
    @autoreleasepool {
        signal(SIGINT, on_signal);
        signal(SIGTERM, on_signal);
        signal(SIGUSR1, on_signal);
        signal(SIGPIPE, SIG_IGN);

        g_win_devices = [NSMutableArray array];

        RouteMode initMode = ROUTE_BOTH;
        const char* env_mute = getenv("MAC_AUDIO_MUTE_LOCAL");
        if (env_mute && strcmp(env_mute, "1") == 0) initMode = ROUTE_WIN;

        int posArg = 0;
        for (int i = 1; i < argc; i++) {
            if (strcmp(argv[i], "--mute-local") == 0) initMode = ROUTE_WIN;
            else if (strcmp(argv[i], "--keep-local") == 0 || strcmp(argv[i], "--unmute-local") == 0) initMode = ROUTE_BOTH;
            else if (strcmp(argv[i], "--mac-only") == 0) initMode = ROUTE_MAC;
            else if (strcmp(argv[i], "--no-menubar") == 0) g_no_menubar = YES;
            else if (argv[i][0] != '-') {
                if (posArg == 0) strncpy(g_target_host, argv[i], sizeof(g_target_host) - 1);
                else if (posArg == 1) g_audio_port = atoi(argv[i]);
                else if (posArg == 2) g_ctrl_port = atoi(argv[i]);
                posArg++;
            }
        }
        atomic_store(&g_route_mode, initMode);

        // Listen for output device changes & plug/unplug events
        g_last_default_out_dev = get_default_output_device();
        AudioObjectPropertyAddress defAddr = { kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
        AudioObjectPropertyAddress devAddr = { kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
        AudioObjectAddPropertyListener(kAudioObjectSystemObject, &defAddr, on_audio_hardware_changed, NULL);
        AudioObjectAddPropertyListener(kAudioObjectSystemObject, &devAddr, on_audio_hardware_changed, NULL);

        pthread_t th_audio, th_ctrl;
        pthread_create(&th_audio, NULL, audio_worker_thread, NULL);
        pthread_create(&th_ctrl, NULL, ctrl_worker_thread, NULL);

        NSApplication* app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
        AudioBridgeMenuDelegate* del = [[AudioBridgeMenuDelegate alloc] init];
        [app setDelegate:del];
        [app run];

        g_running = 0;
        pthread_cond_broadcast(&g_ring_cond);
        pthread_join(th_audio, NULL);
        pthread_join(th_ctrl, NULL);
        AudioObjectRemovePropertyListener(kAudioObjectSystemObject, &defAddr, on_audio_hardware_changed, NULL);
        AudioObjectRemovePropertyListener(kAudioObjectSystemObject, &devAddr, on_audio_hardware_changed, NULL);
        return 0;
    }
}

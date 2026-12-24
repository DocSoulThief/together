#import <Foundation/Foundation.h>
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

static volatile sig_atomic_t g_running = 1;
static atomic_int g_mute_local = 0;       // Default 0 = CATapUnmuted (keep Mac local audio!)
static atomic_int g_route_changed = 0;    // Set when default output device or mute mode changes

static void on_signal(int sig) {
    if (sig == SIGUSR1) {
        // Toggle local mute behavior at runtime without stopping forwarding
        int prev = atomic_load(&g_mute_local);
        atomic_store(&g_mute_local, prev ? 0 : 1);
        atomic_store(&g_route_changed, 1);
        return;
    }
    g_running = 0;
}

// Lock-protected ring buffer (48kHz stereo i16, ~200ms capacity)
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
        if (g_count < RING_CAP) {
            g_count++;
        } else {
            g_rpos = (g_rpos + 1) % RING_CAP;
        }
    }
    pthread_cond_signal(&g_ring_cond);
    pthread_mutex_unlock(&g_ring_lock);
}

static size_t ring_pop_blocking(int16_t* dst, size_t want) {
    pthread_mutex_lock(&g_ring_lock);
    while (g_count < want && g_running && !atomic_load(&g_route_changed)) {
        struct timespec ts;
        clock_gettime(CLOCK_REALTIME, &ts);
        ts.tv_nsec += 50000000; // 50ms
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

    float inL[4096];
    float inR[4096];
    size_t frames = 0;

    if (inInputData->mNumberBuffers >= 2 && g_is_non_interleaved) {
        const float* c0 = (const float*)inInputData->mBuffers[0].mData;
        const float* c1 = (const float*)inInputData->mBuffers[1].mData;
        if (!c0) return noErr;
        if (!c1) c1 = c0;
        frames = inInputData->mBuffers[0].mDataByteSize / sizeof(float);
        if (frames > 4096) frames = 4096;
        for (size_t i = 0; i < frames; i++) {
            inL[i] = c0[i];
            inR[i] = c1[i];
        }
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
        // Linear resampling to 48kHz (handles 44.1kHz Bluetooth headphones like MOMENTUM TW 4)
        double step = g_src_rate / TARGET_RATE;
        double pos = g_resamp_phase;
        while (pos < (double)frames) {
            int idx = (int)pos;
            double frac = pos - (double)idx;
            float l0 = (idx == 0) ? g_prev_l : inL[idx - 1];
            float r0 = (idx == 0) ? g_prev_r : inR[idx - 1];
            float l1 = inL[idx];
            float r1 = inR[idx];
            tmp[outIdx++] = f32_to_i16((float)(l0 + (l1 - l0) * frac));
            tmp[outIdx++] = f32_to_i16((float)(r0 + (r1 - r0) * frac));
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

// CoreAudio default output device change listener (Bluetooth <-> Speakers <-> USB DAC)
static OSStatus on_default_output_changed(
    AudioObjectID inObjectID,
    UInt32 inNumberAddresses,
    const AudioObjectPropertyAddress* inAddresses,
    void* inClientData
) {
    (void)inObjectID; (void)inNumberAddresses; (void)inAddresses; (void)inClientData;
    fprintf(stderr, "MacAudioBridge: default output device changed, refreshing tap...\n");
    fflush(stderr);
    atomic_store(&g_route_changed, 1);
    pthread_cond_broadcast(&g_ring_cond);
    return noErr;
}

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
    if (s->aggID != kAudioObjectUnknown) {
        AudioHardwareDestroyAggregateDevice(s->aggID);
    }
    if (s->tapID != kAudioObjectUnknown) {
        AudioHardwareDestroyProcessTap(s->tapID);
    }
    s->tapID = kAudioObjectUnknown;
    s->aggID = kAudioObjectUnknown;
    s->procID = NULL;
    s->active = 0;
    fprintf(stderr, "MacAudioBridge: tap destroyed, Mac local audio routing fully released.\n");
    fflush(stderr);
}

static int tap_start(TapSession* s, int mute_local) {
    memset(s, 0, sizeof(*s));
    s->tapID = kAudioObjectUnknown;
    s->aggID = kAudioObjectUnknown;

    CATapDescription* tapDesc = [[CATapDescription alloc] initStereoGlobalTapButExcludeProcesses:@[]];
    tapDesc.name = @"MacAudioBridge System Tap";
    tapDesc.privateTap = YES;
    // Requirement 1, 2, 3: Default CATapUnmuted so Mac local audio (Bluetooth/speakers) plays normally.
    // Only mute Mac local output when explicitly opted in via --mute-local (or SIGUSR1 toggle).
    tapDesc.muteBehavior = mute_local ? CATapMutedWhenTapped : CATapUnmuted;

    OSStatus st = AudioHardwareCreateProcessTap(tapDesc, &s->tapID);
    if (st != noErr || s->tapID == kAudioObjectUnknown) {
        fprintf(stderr, "AudioHardwareCreateProcessTap failed: %d\n", (int)st);
        fflush(stderr);
        return -1;
    }

    CFStringRef tapUUID = NULL;
    UInt32 propSize = sizeof(tapUUID);
    AudioObjectPropertyAddress uuidAddr = { kAudioTapPropertyUID, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain };
    st = AudioObjectGetPropertyData(s->tapID, &uuidAddr, 0, NULL, &propSize, &tapUUID);
    if (st != noErr || !tapUUID) {
        fprintf(stderr, "Failed to get tap UID: %d\n", (int)st);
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
        g_resamp_phase = 0.0;
        g_prev_l = 0.0f;
        g_prev_r = 0.0f;
        fprintf(stderr, "Tap format: %.0f Hz, %u ch, nonInterleaved=%d, muteLocal=%d\n",
                g_src_rate, g_channels, g_is_non_interleaved, mute_local);
        fflush(stderr);
    }

    NSDictionary* aggDesc = @{
        @kAudioAggregateDeviceNameKey: @"MacAudioBridge Tap Device",
        @kAudioAggregateDeviceUIDKey: @"org.together.macaudiobridge.agg",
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

    st = AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)aggDesc, &s->aggID);
    if (st != noErr || s->aggID == kAudioObjectUnknown) {
        fprintf(stderr, "AudioHardwareCreateAggregateDevice failed: %d\n", (int)st);
        AudioHardwareDestroyProcessTap(s->tapID);
        s->tapID = kAudioObjectUnknown;
        return -3;
    }

    st = AudioDeviceCreateIOProcID(s->aggID, io_proc, NULL, &s->procID);
    if (st != noErr || !s->procID) {
        fprintf(stderr, "AudioDeviceCreateIOProcID failed: %d\n", (int)st);
        AudioHardwareDestroyAggregateDevice(s->aggID);
        AudioHardwareDestroyProcessTap(s->tapID);
        s->aggID = kAudioObjectUnknown;
        s->tapID = kAudioObjectUnknown;
        return -4;
    }

    ring_clear();
    st = AudioDeviceStart(s->aggID, s->procID);
    if (st != noErr) {
        fprintf(stderr, "AudioDeviceStart failed: %d\n", (int)st);
        AudioDeviceDestroyIOProcID(s->aggID, s->procID);
        AudioHardwareDestroyAggregateDevice(s->aggID);
        AudioHardwareDestroyProcessTap(s->tapID);
        s->procID = NULL;
        s->aggID = kAudioObjectUnknown;
        s->tapID = kAudioObjectUnknown;
        return -5;
    }

    s->active = 1;
    fprintf(stderr, "MacAudioBridge streaming 48kHz stereo PCM (Mac local audio %s).\n",
            mute_local ? "muted while connected" : "UNMUTED - simultaneous playback");
    fflush(stderr);
    return 0;
}

int main(int argc, char** argv) {
    @autoreleasepool {
        signal(SIGINT, on_signal);
        signal(SIGTERM, on_signal);
        signal(SIGUSR1, on_signal);
        signal(SIGPIPE, SIG_IGN);

        const char* host = "127.0.0.1";
        int port = 24801;
        int mute_local = 0; // Default: keep Mac local audio output UNMUTED

        const char* env_mute = getenv("MAC_AUDIO_MUTE_LOCAL");
        if (env_mute && strcmp(env_mute, "1") == 0) {
            mute_local = 1;
        }

        int posArg = 0;
        for (int i = 1; i < argc; i++) {
            if (strcmp(argv[i], "--mute-local") == 0) {
                mute_local = 1;
            } else if (strcmp(argv[i], "--keep-local") == 0 || strcmp(argv[i], "--unmute-local") == 0) {
                mute_local = 0;
            } else if (argv[i][0] != '-') {
                if (posArg == 0) host = argv[i];
                else if (posArg == 1) port = atoi(argv[i]);
                posArg++;
            }
        }
        atomic_store(&g_mute_local, mute_local);

        // Listen for output device switches (Bluetooth headphones <-> Built-in speakers)
        AudioObjectPropertyAddress outDevAddr = {
            kAudioHardwarePropertyDefaultOutputDevice,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain
        };
        AudioObjectAddPropertyListener(kAudioObjectSystemObject, &outDevAddr, on_default_output_changed, NULL);

        int16_t chunk[480 * 2]; // 10ms @ 48kHz stereo = 1920 bytes
        TapSession tap;
        memset(&tap, 0, sizeof(tap));

        fprintf(stderr, "MacAudioBridge v1.1 started (target=%s:%d, default muteLocal=%d). Waiting for Windows receiver...\n",
                host, port, mute_local);
        fflush(stderr);

        while (g_running) {
            int fd = socket(AF_INET, SOCK_STREAM, 0);
            if (fd < 0) { sleep(1); continue; }
            int one = 1;
            setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
            struct timeval tv = { .tv_sec = 2, .tv_usec = 0 };
            setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));

            struct sockaddr_in sa;
            memset(&sa, 0, sizeof(sa));
            sa.sin_family = AF_INET;
            sa.sin_port = htons((uint16_t)port);
            inet_pton(AF_INET, host, &sa.sin_addr);

            if (connect(fd, (struct sockaddr*)&sa, sizeof(sa)) != 0) {
                close(fd);
                // Tap is NOT created while Windows is disconnected -> Mac audio 100% untouched
                usleep(500000);
                continue;
            }

            fprintf(stderr, "MacAudioBridge connected to %s:%d\n", host, port);
            fflush(stderr);

            atomic_store(&g_route_changed, 0);
            if (tap_start(&tap, atomic_load(&g_mute_local)) != 0) {
                close(fd);
                sleep(1);
                continue;
            }

            while (g_running) {
                if (atomic_exchange(&g_route_changed, 0)) {
                    // Output device switched or mute mode toggled: cleanly recreate tap
                    tap_stop(&tap);
                    usleep(150000); // 150ms settle for CoreAudio route switch
                    if (!g_running) break;
                    if (tap_start(&tap, atomic_load(&g_mute_local)) != 0) {
                        break;
                    }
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

            // Requirement 4: Immediately destroy tap on Windows disconnect -> auto-restore Mac audio
            tap_stop(&tap);
            close(fd);
            fprintf(stderr, "MacAudioBridge disconnected from Windows, waiting for reconnect...\n");
            fflush(stderr);
            usleep(500000);
        }

        tap_stop(&tap);
        AudioObjectRemovePropertyListener(kAudioObjectSystemObject, &outDevAddr, on_default_output_changed, NULL);
        return 0;
    }
}

// Together InputBridge v3.0 — macOS Symmetric P2P Keyboard & Mouse/Trackpad Peer
// Native Objective-C + CoreGraphics (CGEventTap + CGEventPost + NSStatusItem Menu Bar)
//
// Features:
// - True symmetric peer-to-peer: Mac trackpad/mouse/KB slides across right edge to control Windows,
//   AND Windows mouse/KB slides across left edge to control Mac simultaneously!
// - Instant physical reclaim: touching Mac trackpad/KB while Windows is controlling Mac
//   immediately reclaims local Mac control with zero cursor fight.
// - Smooth mouse drag support (tracks held buttons -> CGEventLeftMouseDragged / RightMouseDragged).
// - Menu Bar icon with live status, Pause/Resume, Natural Scroll toggle, Swap Ctrl/Cmd toggle, Quit.
// - Emergency local escape: Ctrl + Option + Esc always returns control locally.

#import <Cocoa/Cocoa.h>
#import <ApplicationServices/ApplicationServices.h>
#import <Carbon/Carbon.h>
#include <arpa/inet.h>
#include <netinet/tcp.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

// --- Protocol Constants (16-byte fixed little-endian frames) ---
#define MSG_ENTER       1
#define MSG_LEAVE       2
#define MSG_RECLAIM     3
#define MSG_MOUSE_MOVE  4
#define MSG_MOUSE_BTN   5
#define MSG_MOUSE_WHEEL 6
#define MSG_KEY         7
#define MSG_PING        8
#define MSG_PONG        9
#define MSG_CONFIG      11
#define MSG_UDP_HELLO   12
#define MSG_UDP_ACK     13

// --- RFC 8439 ChaCha20 Stream Cipher + Keyed Tag ---
static inline uint32_t rotl32(uint32_t v, int c) { return (v << c) | (v >> (32 - c)); }
static inline void chacha_qr(uint32_t x[16], int a, int b, int c, int d) {
    x[a] += x[b]; x[d] ^= x[a]; x[d] = rotl32(x[d], 16);
    x[c] += x[d]; x[b] ^= x[c]; x[b] = rotl32(x[b], 12);
    x[a] += x[b]; x[d] ^= x[a]; x[d] = rotl32(x[d], 8);
    x[c] += x[d]; x[b] ^= x[c]; x[b] = rotl32(x[b], 7);
}
static void chacha20_block(const uint8_t key[32], uint32_t counter, const uint8_t nonce[12], uint8_t out[64]) {
    uint32_t st[16];
    st[0] = 0x61707865; st[1] = 0x3320646e; st[2] = 0x79622d32; st[3] = 0x6b206574;
    for (int i = 0; i < 8; i++) memcpy(&st[4 + i], key + 4 * i, 4);
    st[12] = counter;
    for (int i = 0; i < 3; i++) memcpy(&st[13 + i], nonce + 4 * i, 4);
    uint32_t w[16];
    memcpy(w, st, sizeof(w));
    for (int i = 0; i < 10; i++) {
        chacha_qr(w, 0, 4, 8, 12); chacha_qr(w, 1, 5, 9, 13); chacha_qr(w, 2, 6, 10, 14); chacha_qr(w, 3, 7, 11, 15);
        chacha_qr(w, 0, 5, 10, 15); chacha_qr(w, 1, 6, 11, 12); chacha_qr(w, 2, 7, 8, 13); chacha_qr(w, 3, 4, 9, 14);
    }
    for (int i = 0; i < 16; i++) {
        uint32_t v = w[i] + st[i];
        memcpy(out + 4 * i, &v, 4);
    }
}
static bool parse_hex_key(const char *hex, uint8_t out[32]) {
    if (!hex || strlen(hex) != 64) return false;
    for (int i = 0; i < 32; i++) {
        unsigned int byte = 0;
        if (sscanf(hex + 2 * i, "%2x", &byte) != 1) return false;
        out[i] = (uint8_t)byte;
    }
    return true;
}
static void udp_encrypt_frame(const uint8_t key[32], uint32_t dir, uint32_t seq, const uint8_t plain16[16], uint8_t out[28]) {
    uint8_t nonce[12] = {0};
    memcpy(nonce, &dir, 4);
    memcpy(nonce + 4, &seq, 4);
    uint8_t ks[64], tag_ks[64];
    chacha20_block(key, 1, nonce, ks);
    memcpy(out, &seq, 4);
    for (int i = 0; i < 16; i++) out[4 + i] = plain16[i] ^ ks[i];
    chacha20_block(key, 0, nonce, tag_ks);
    for (int i = 0; i < 8; i++) out[20 + i] = tag_ks[i] ^ out[4 + i] ^ out[12 + i] ^ tag_ks[8 + i];
}
static bool udp_decrypt_frame(const uint8_t key[32], uint32_t dir, const uint8_t pkt[28], uint32_t *seq_out, uint8_t plain16[16]) {
    uint32_t seq = 0;
    memcpy(&seq, pkt, 4);
    uint8_t nonce[12] = {0};
    memcpy(nonce, &dir, 4);
    memcpy(nonce + 4, &seq, 4);
    uint8_t tag_ks[64], ks[64];
    chacha20_block(key, 0, nonce, tag_ks);
    uint8_t diff = 0;
    for (int i = 0; i < 8; i++) {
        uint8_t expected = tag_ks[i] ^ pkt[4 + i] ^ pkt[12 + i] ^ tag_ks[8 + i];
        diff |= (uint8_t)(expected ^ pkt[20 + i]);
    }
    if (diff != 0) return false;
    chacha20_block(key, 1, nonce, ks);
    for (int i = 0; i < 16; i++) plain16[i] = pkt[4 + i] ^ ks[i];
    *seq_out = seq;
    return true;
}

#define CFG_CROSS_DEVICE    1
#define CFG_MAC_KB_ROUTE    2
#define CFG_WIN_KB_ROUTE    3
#define CFG_SWAP_MODS       4
#define CFG_NATURAL_SCROLL  5
#define CFG_PAUSED          6
#define CFG_MAC_AX_TRUSTED  7
#define CFG_ACTIVE_SCREEN   8 // 0=WIN, 1=MAC

#define SCREEN_WIN 0
#define SCREEN_MAC 1

#define KB_FOLLOW 0
#define KB_LOCAL  1
#define KB_PEER   2

#define EDGE_LEFT   0
#define EDGE_RIGHT  1

#define STATE_LOCAL  0
#define STATE_REMOTE 1

#define INJECT_TAG  0x544F4745LL // 'TOGE'

// --- Global State ---
static int g_peer_edge = EDGE_RIGHT; // Default: Windows is on the RIGHT of Mac
static char g_host[128] = "127.0.0.1";
static int g_port = 24803;

static atomic_int g_state = STATE_LOCAL;
static atomic_bool g_connected = false;
static atomic_bool g_paused = false;
static atomic_bool g_receiving_remote = false;
static atomic_int g_active_screen = SCREEN_WIN; // 0=WIN, 1=MAC (unified focus for both keyboards!)
static atomic_bool g_cross_device_mode = true; // true = Mac keyboard does NOT kick Windows mouse!
static atomic_int g_mac_kb_route = KB_FOLLOW;  // 0=Follow, 1=LocalOnly, 2=PinToWin
static atomic_bool g_swap_cmd_ctrl = false;
static atomic_bool g_natural_scroll = false; // false = standard wheel direction Win->Mac

static int g_sock = -1;
static int g_udp_sock = -1;
static struct sockaddr_in g_udp_addr;
static bool g_udp_configured = false;
static uint8_t g_udp_key[32];
static atomic_bool g_udp_active = false;
static atomic_uint g_udp_tx_seq = 1;
static pthread_mutex_t g_tx_mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t g_cursor_mutex = PTHREAD_MUTEX_INITIALIZER;

static double g_remote_x = 400.0;
static double g_remote_y = 400.0;
static atomic_int g_pending_rx_dx = 0;
static atomic_int g_pending_rx_dy = 0;
static int g_remote_btn_mask = 0; // bit 0 = left, 1 = right, 2 = middle
static uint64_t g_remote_mod_flags = 0;
static int g_edge_push_accum = 0;
static double g_last_transition_sec = 0.0;

// Track physical modifier state on Mac to emit clean press/release from flagsChanged
static uint64_t g_last_phys_flags = 0;

static CFMachPortRef g_event_tap = NULL;
static CGEventSourceRef g_inject_source = NULL;
static NSStatusItem *g_status_item = nil;
static NSMenuItem *g_status_menu_item = nil;
static NSMenuItem *g_pause_menu_item = nil;
static NSMenuItem *g_swap_menu_item = nil;
static NSMenuItem *g_scroll_menu_item = nil;

static double now_sec(void) {
    struct timeval tv;
    gettimeofday(&tv, NULL);
    return (double)tv.tv_sec + (double)tv.tv_usec * 1e-6;
}

static void update_menu_bar_ui(void);

static void send_packet(uint8_t msg_type, int32_t arg1, int32_t arg2, int32_t arg3) {
    uint8_t buf[16];
    memset(buf, 0, sizeof(buf));
    buf[0] = msg_type;
    memcpy(buf + 4, &arg1, 4);
    memcpy(buf + 8, &arg2, 4);
    memcpy(buf + 12, &arg3, 4);

    // Fast path: stream high-frequency pointer/wheel packets over Encrypted UDP when active!
    if ((msg_type == MSG_MOUSE_MOVE || msg_type == MSG_MOUSE_WHEEL) &&
        atomic_load(&g_udp_active) && g_udp_sock >= 0) {
        uint32_t seq = atomic_fetch_add(&g_udp_tx_seq, 1);
        uint8_t pkt[28];
        udp_encrypt_frame(g_udp_key, 2, seq, buf, pkt); // dir=2 (Mac -> Win)
        if (sendto(g_udp_sock, pkt, sizeof(pkt), 0, (struct sockaddr *)&g_udp_addr, sizeof(g_udp_addr)) == 28) {
            return;
        }
    }

    pthread_mutex_lock(&g_tx_mutex);
    if (g_sock >= 0) {
        ssize_t sent = 0;
        while (sent < 16) {
            ssize_t n = send(g_sock, buf + sent, (size_t)(16 - sent), 0);
            if (n <= 0) {
                close(g_sock);
                g_sock = -1;
                atomic_store(&g_connected, false);
                atomic_store(&g_udp_active, false);
                break;
            }
            sent += n;
        }
    }
    pthread_mutex_unlock(&g_tx_mutex);
}

static CGRect main_screen_bounds(void) {
    return CGDisplayBounds(CGMainDisplayID());
}

static void set_active_screen(int screen, bool notify_peer) {
    int prev = atomic_exchange(&g_active_screen, screen);
    if (prev != screen) {
        if (notify_peer) {
            send_packet(MSG_CONFIG, CFG_ACTIVE_SCREEN, screen, 0);
        }
        update_menu_bar_ui();
    }
}

static void enter_remote(double y_px) {
    if (!atomic_load(&g_connected) || atomic_load(&g_paused)) return;
    int expected = STATE_LOCAL;
    if (!atomic_compare_exchange_strong(&g_state, &expected, STATE_REMOTE)) return;

    g_last_transition_sec = now_sec();
    atomic_store(&g_receiving_remote, false);
    g_edge_push_accum = 0;

    CGRect b = main_screen_bounds();
    double y_norm_f = (y_px - b.origin.y) / fmax(b.size.height, 1.0);
    if (y_norm_f < 0.0) y_norm_f = 0.0;
    if (y_norm_f > 1.0) y_norm_f = 1.0;
    int32_t y_norm = (int32_t)(y_norm_f * 10000.0);

    // Park cursor at the bezel edge & detach physical cursor so we keep getting raw deltas
    double park_x = (g_peer_edge == EDGE_RIGHT) ? (b.origin.x + b.size.width - 1.0) : b.origin.x;
    CGWarpMouseCursorPosition(CGPointMake(park_x, y_px));
    CGAssociateMouseAndMouseCursorPosition(false);

    int32_t peer_entry_edge = (g_peer_edge == EDGE_RIGHT) ? EDGE_LEFT : EDGE_RIGHT;
    send_packet(MSG_ENTER, peer_entry_edge, y_norm, 0);
    set_active_screen(SCREEN_WIN, true);
    update_menu_bar_ui();
}

static void force_local(void) {
    int prev = atomic_exchange(&g_state, STATE_LOCAL);
    g_edge_push_accum = 0;
    if (prev == STATE_REMOTE) {
        g_last_transition_sec = now_sec();
        CGAssociateMouseAndMouseCursorPosition(true);
        // Release common modifiers on remote peer to avoid stuck keys
        const int32_t mods[] = {0xE0, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7};
        for (size_t i = 0; i < sizeof(mods)/sizeof(mods[0]); i++) {
            send_packet(MSG_KEY, mods[i], 0, 0);
        }
        update_menu_bar_ui();
    }
}

static void return_to_local(int32_t edge, int32_t y_norm) {
    force_local();
    set_active_screen(SCREEN_MAC, true);
    CGRect b = main_screen_bounds();
    double y = b.origin.y + (fmin(fmax((double)y_norm, 0.0), 10000.0) / 10000.0) * (b.size.height - 1.0);
    double x = (edge == EDGE_RIGHT) ? (b.origin.x + b.size.width - 6.0) : (b.origin.x + 6.0);
    CGWarpMouseCursorPosition(CGPointMake(x, y));
}

// --- USB HID Usage Page 0x07 <-> macOS CGKeyCode Mapping ---
static int32_t keycode_to_hid(CGKeyCode kc) {
    bool swap = atomic_load(&g_swap_cmd_ctrl);
    switch (kc) {
        case kVK_ANSI_A: return 0x04;
        case kVK_ANSI_B: return 0x05;
        case kVK_ANSI_C: return 0x06;
        case kVK_ANSI_D: return 0x07;
        case kVK_ANSI_E: return 0x08;
        case kVK_ANSI_F: return 0x09;
        case kVK_ANSI_G: return 0x0A;
        case kVK_ANSI_H: return 0x0B;
        case kVK_ANSI_I: return 0x0C;
        case kVK_ANSI_J: return 0x0D;
        case kVK_ANSI_K: return 0x0E;
        case kVK_ANSI_L: return 0x0F;
        case kVK_ANSI_M: return 0x10;
        case kVK_ANSI_N: return 0x11;
        case kVK_ANSI_O: return 0x12;
        case kVK_ANSI_P: return 0x13;
        case kVK_ANSI_Q: return 0x14;
        case kVK_ANSI_R: return 0x15;
        case kVK_ANSI_S: return 0x16;
        case kVK_ANSI_T: return 0x17;
        case kVK_ANSI_U: return 0x18;
        case kVK_ANSI_V: return 0x19;
        case kVK_ANSI_W: return 0x1A;
        case kVK_ANSI_X: return 0x1B;
        case kVK_ANSI_Y: return 0x1C;
        case kVK_ANSI_Z: return 0x1D;
        case kVK_ANSI_1: return 0x1E;
        case kVK_ANSI_2: return 0x1F;
        case kVK_ANSI_3: return 0x20;
        case kVK_ANSI_4: return 0x21;
        case kVK_ANSI_5: return 0x22;
        case kVK_ANSI_6: return 0x23;
        case kVK_ANSI_7: return 0x24;
        case kVK_ANSI_8: return 0x25;
        case kVK_ANSI_9: return 0x26;
        case kVK_ANSI_0: return 0x27;
        case kVK_Return: return 0x28;
        case kVK_Escape: return 0x29;
        case kVK_Delete: return 0x2A; // Backspace
        case kVK_Tab: return 0x2B;
        case kVK_Space: return 0x2C;
        case kVK_ANSI_Minus: return 0x2D;
        case kVK_ANSI_Equal: return 0x2E;
        case kVK_ANSI_LeftBracket: return 0x2F;
        case kVK_ANSI_RightBracket: return 0x30;
        case kVK_ANSI_Backslash: return 0x31;
        case kVK_ANSI_Semicolon: return 0x33;
        case kVK_ANSI_Quote: return 0x34;
        case kVK_ANSI_Grave: return 0x35;
        case kVK_ANSI_Comma: return 0x36;
        case kVK_ANSI_Period: return 0x37;
        case kVK_ANSI_Slash: return 0x38;
        case kVK_CapsLock: return 0x39;
        case kVK_F1: return 0x3A;
        case kVK_F2: return 0x3B;
        case kVK_F3: return 0x3C;
        case kVK_F4: return 0x3D;
        case kVK_F5: return 0x3E;
        case kVK_F6: return 0x3F;
        case kVK_F7: return 0x40;
        case kVK_F8: return 0x41;
        case kVK_F9: return 0x42;
        case kVK_F10: return 0x43;
        case kVK_F11: return 0x44;
        case kVK_F12: return 0x45;
        case kVK_Home: return 0x4A;
        case kVK_PageUp: return 0x4B;
        case kVK_ForwardDelete: return 0x4C;
        case kVK_End: return 0x4D;
        case kVK_PageDown: return 0x4E;
        case kVK_RightArrow: return 0x4F;
        case kVK_LeftArrow: return 0x50;
        case kVK_DownArrow: return 0x51;
        case kVK_UpArrow: return 0x52;
        case kVK_Control: return swap ? 0xE3 : 0xE0;
        case kVK_Shift: return 0xE1;
        case kVK_Option: return 0xE2;
        case kVK_Command: return swap ? 0xE0 : 0xE3;
        case kVK_RightControl: return swap ? 0xE7 : 0xE4;
        case kVK_RightShift: return 0xE5;
        case kVK_RightOption: return 0xE6;
        case kVK_RightCommand: return swap ? 0xE4 : 0xE7;
        default: return -1;
    }
}

static int hid_to_keycode(int32_t hid) {
    bool swap = atomic_load(&g_swap_cmd_ctrl);
    switch (hid) {
        case 0x04: return kVK_ANSI_A;
        case 0x05: return kVK_ANSI_B;
        case 0x06: return kVK_ANSI_C;
        case 0x07: return kVK_ANSI_D;
        case 0x08: return kVK_ANSI_E;
        case 0x09: return kVK_ANSI_F;
        case 0x0A: return kVK_ANSI_G;
        case 0x0B: return kVK_ANSI_H;
        case 0x0C: return kVK_ANSI_I;
        case 0x0D: return kVK_ANSI_J;
        case 0x0E: return kVK_ANSI_K;
        case 0x0F: return kVK_ANSI_L;
        case 0x10: return kVK_ANSI_M;
        case 0x11: return kVK_ANSI_N;
        case 0x12: return kVK_ANSI_O;
        case 0x13: return kVK_ANSI_P;
        case 0x14: return kVK_ANSI_Q;
        case 0x15: return kVK_ANSI_R;
        case 0x16: return kVK_ANSI_S;
        case 0x17: return kVK_ANSI_T;
        case 0x18: return kVK_ANSI_U;
        case 0x19: return kVK_ANSI_V;
        case 0x1A: return kVK_ANSI_W;
        case 0x1B: return kVK_ANSI_X;
        case 0x1C: return kVK_ANSI_Y;
        case 0x1D: return kVK_ANSI_Z;
        case 0x1E: return kVK_ANSI_1;
        case 0x1F: return kVK_ANSI_2;
        case 0x20: return kVK_ANSI_3;
        case 0x21: return kVK_ANSI_4;
        case 0x22: return kVK_ANSI_5;
        case 0x23: return kVK_ANSI_6;
        case 0x24: return kVK_ANSI_7;
        case 0x25: return kVK_ANSI_8;
        case 0x26: return kVK_ANSI_9;
        case 0x27: return kVK_ANSI_0;
        case 0x28: case 0x58: return kVK_Return;
        case 0x29: return kVK_Escape;
        case 0x2A: return kVK_Delete;
        case 0x2B: return kVK_Tab;
        case 0x2C: return kVK_Space;
        case 0x2D: return kVK_ANSI_Minus;
        case 0x2E: return kVK_ANSI_Equal;
        case 0x2F: return kVK_ANSI_LeftBracket;
        case 0x30: return kVK_ANSI_RightBracket;
        case 0x31: return kVK_ANSI_Backslash;
        case 0x33: return kVK_ANSI_Semicolon;
        case 0x34: return kVK_ANSI_Quote;
        case 0x35: return kVK_ANSI_Grave;
        case 0x36: return kVK_ANSI_Comma;
        case 0x37: return kVK_ANSI_Period;
        case 0x38: return kVK_ANSI_Slash;
        case 0x39: return kVK_CapsLock;
        case 0x3A: return kVK_F1;
        case 0x3B: return kVK_F2;
        case 0x3C: return kVK_F3;
        case 0x3D: return kVK_F4;
        case 0x3E: return kVK_F5;
        case 0x3F: return kVK_F6;
        case 0x40: return kVK_F7;
        case 0x41: return kVK_F8;
        case 0x42: return kVK_F9;
        case 0x43: return kVK_F10;
        case 0x44: return kVK_F11;
        case 0x45: return kVK_F12;
        case 0x4A: return kVK_Home;
        case 0x4B: return kVK_PageUp;
        case 0x4C: return kVK_ForwardDelete;
        case 0x4D: return kVK_End;
        case 0x4E: return kVK_PageDown;
        case 0x4F: return kVK_RightArrow;
        case 0x50: return kVK_LeftArrow;
        case 0x51: return kVK_DownArrow;
        case 0x52: return kVK_UpArrow;
        case 0xE0: return swap ? kVK_Command : kVK_Control;
        case 0xE1: return kVK_Shift;
        case 0xE2: return kVK_Option;
        case 0xE3: return swap ? kVK_Control : kVK_Command;
        case 0xE4: return swap ? kVK_RightCommand : kVK_RightControl;
        case 0xE5: return kVK_RightShift;
        case 0xE6: return kVK_RightOption;
        case 0xE7: return swap ? kVK_RightControl : kVK_RightCommand;
        default: return -1;
    }
}

static CGEventFlags mod_flag_for_kc(int kc) {
    switch (kc) {
        case kVK_Shift: case kVK_RightShift: return kCGEventFlagMaskShift;
        case kVK_Control: case kVK_RightControl: return kCGEventFlagMaskControl;
        case kVK_Option: case kVK_RightOption: return kCGEventFlagMaskAlternate;
        case kVK_Command: case kVK_RightCommand: return kCGEventFlagMaskCommand;
        default: return 0;
    }
}

// --- Input Injection (when Windows controls Mac) ---
static void post_tagged_event(CGEventRef ev) {
    if (!ev) return;
    CGEventSetIntegerValueField(ev, kCGEventSourceUserData, INJECT_TAG);
    CGEventPost(kCGHIDEventTap, ev);
    CFRelease(ev);
}

static void inject_mouse_move(double x, double y, int32_t dx, int32_t dy) {
    CGPoint pt = CGPointMake(x, y);
    CGEventType evType = kCGEventMouseMoved;
    CGMouseButton btn = kCGMouseButtonLeft;
    if (g_remote_btn_mask & 1) {
        evType = kCGEventLeftMouseDragged;
        btn = kCGMouseButtonLeft;
    } else if (g_remote_btn_mask & 2) {
        evType = kCGEventRightMouseDragged;
        btn = kCGMouseButtonRight;
    } else if (g_remote_btn_mask & 4) {
        evType = kCGEventOtherMouseDragged;
        btn = kCGMouseButtonCenter;
    }
    CGEventRef ev = CGEventCreateMouseEvent(g_inject_source, evType, pt, btn);
    if (ev) {
        CGEventSetIntegerValueField(ev, kCGMouseEventDeltaX, dx);
        CGEventSetIntegerValueField(ev, kCGMouseEventDeltaY, dy);
        post_tagged_event(ev);
    }
}

static void inject_mouse_btn(int32_t btn, bool pressed) {
    pthread_mutex_lock(&g_cursor_mutex);
    CGPoint pt = CGPointMake(g_remote_x, g_remote_y);
    if (btn >= 0 && btn <= 4) {
        if (pressed) g_remote_btn_mask |= (1 << btn);
        else g_remote_btn_mask &= ~(1 << btn);
    }
    pthread_mutex_unlock(&g_cursor_mutex);

    CGEventType evType;
    CGMouseButton cgBtn;
    if (btn == 0) {
        evType = pressed ? kCGEventLeftMouseDown : kCGEventLeftMouseUp;
        cgBtn = kCGMouseButtonLeft;
    } else if (btn == 1) {
        evType = pressed ? kCGEventRightMouseDown : kCGEventRightMouseUp;
        cgBtn = kCGMouseButtonRight;
    } else {
        evType = pressed ? kCGEventOtherMouseDown : kCGEventOtherMouseUp;
        cgBtn = (CGMouseButton)btn;
    }
    CGEventRef ev = CGEventCreateMouseEvent(g_inject_source, evType, pt, cgBtn);
    if (ev) {
        CGEventSetFlags(ev, (CGEventFlags)g_remote_mod_flags);
        post_tagged_event(ev);
    }
}

static void inject_mouse_wheel(int32_t dy_win, int32_t dx_win) {
    // Windows wheel sends ±120 per notch. Scale cleanly to Mac pixel scroll.
    int32_t py = (dy_win * 28) / 120;
    int32_t px = (-dx_win * 28) / 120;
    if (atomic_load(&g_natural_scroll)) {
        py = -py;
        px = -px;
    }
    if (py == 0 && dy_win != 0) py = (dy_win > 0 ? 1 : -1) * (atomic_load(&g_natural_scroll) ? -1 : 1);
    CGEventRef ev = CGEventCreateScrollWheelEvent(g_inject_source, kCGScrollEventUnitPixel, 2, py, px);
    post_tagged_event(ev);
}

static void inject_key(int32_t hid, bool pressed) {
    int kc = hid_to_keycode(hid);
    if (kc < 0) return;

    CGEventFlags mf = mod_flag_for_kc(kc);
    if (mf != 0) {
        if (pressed) g_remote_mod_flags |= mf;
        else g_remote_mod_flags &= ~mf;
    }

    CGEventRef ev = CGEventCreateKeyboardEvent(g_inject_source, (CGKeyCode)kc, pressed);
    if (ev) {
        CGEventSetFlags(ev, (CGEventFlags)g_remote_mod_flags);
        post_tagged_event(ev);
    }
}

static void flush_remote_cursor(void) {
    if (!atomic_load(&g_receiving_remote)) {
        atomic_store(&g_pending_rx_dx, 0);
        atomic_store(&g_pending_rx_dy, 0);
        return;
    }
    int32_t dx = atomic_exchange(&g_pending_rx_dx, 0);
    int32_t dy = atomic_exchange(&g_pending_rx_dy, 0);
    if (dx == 0 && dy == 0) return;

    CGRect b = main_screen_bounds();
    pthread_mutex_lock(&g_cursor_mutex);
    double nx = g_remote_x + (double)dx;
    double ny = g_remote_y + (double)dy;
    if (ny < b.origin.y) ny = b.origin.y;
    if (ny > b.origin.y + b.size.height - 1.0) ny = b.origin.y + b.size.height - 1.0;

    bool hit_return = (g_peer_edge == EDGE_RIGHT)
        ? (nx > b.origin.x + b.size.width + 2.0)
        : (nx < b.origin.x - 2.0);

    if (hit_return) {
        pthread_mutex_unlock(&g_cursor_mutex);
        atomic_store(&g_receiving_remote, false);
        g_remote_btn_mask = 0;
        g_remote_mod_flags = 0;
        int32_t y_norm = (int32_t)(((ny - b.origin.y) / fmax(b.size.height, 1.0)) * 10000.0);
        int32_t peer_edge = (g_peer_edge == EDGE_RIGHT) ? EDGE_LEFT : EDGE_RIGHT;
        send_packet(MSG_LEAVE, peer_edge, y_norm, 0);
        update_menu_bar_ui();
        return;
    }

    if (nx < b.origin.x) nx = b.origin.x;
    if (nx > b.origin.x + b.size.width - 1.0) nx = b.origin.x + b.size.width - 1.0;
    g_remote_x = nx;
    g_remote_y = ny;
    pthread_mutex_unlock(&g_cursor_mutex);

    inject_mouse_move(nx, ny, dx, dy);
}

static void *cursor_pace_thread(void *arg) {
    (void)arg;
    for (;;) {
        usleep(7000); // ~140Hz smooth pacing matched to macOS WindowServer
        if (atomic_load(&g_receiving_remote)) {
            flush_remote_cursor();
        }
    }
    return NULL;
}

// --- Handle Incoming Packet from Windows ---
static void handle_incoming(uint8_t msg_type, int32_t arg1, int32_t arg2, int32_t arg3) {
    (void)arg3;
    switch (msg_type) {
        case MSG_ENTER: {
            if (atomic_load(&g_paused)) {
                send_packet(MSG_RECLAIM, 0, 0, 0);
                return;
            }
            force_local();
            atomic_store(&g_receiving_remote, true);
            set_active_screen(SCREEN_MAC, false);
            g_remote_btn_mask = 0;
            g_remote_mod_flags = 0;

            CGRect b = main_screen_bounds();
            double x = (arg1 == EDGE_RIGHT) ? (b.origin.x + b.size.width - 4.0) : (b.origin.x + 4.0);
            double y = b.origin.y + (fmin(fmax((double)arg2, 0.0), 10000.0) / 10000.0) * (b.size.height - 1.0);
            pthread_mutex_lock(&g_cursor_mutex);
            g_remote_x = x;
            g_remote_y = y;
            pthread_mutex_unlock(&g_cursor_mutex);

            CGWarpMouseCursorPosition(CGPointMake(x, y));
            inject_mouse_move(x, y, 0, 0);
            update_menu_bar_ui();
            break;
        }
        case MSG_LEAVE: {
            return_to_local(g_peer_edge, arg2);
            break;
        }
        case MSG_RECLAIM: {
            force_local();
            break;
        }
        case MSG_MOUSE_MOVE: {
            if (!atomic_load(&g_receiving_remote)) return;
            atomic_fetch_add(&g_pending_rx_dx, arg1);
            atomic_fetch_add(&g_pending_rx_dy, arg2);
            break;
        }
        case MSG_MOUSE_BTN: {
            if (atomic_load(&g_receiving_remote)) {
                flush_remote_cursor();
                inject_mouse_btn(arg1, arg2 != 0);
            }
            break;
        }
        case MSG_MOUSE_WHEEL: {
            if (atomic_load(&g_receiving_remote)) {
                inject_mouse_wheel(arg1, arg2);
            }
            break;
        }
        case MSG_KEY: {
            if (!atomic_load(&g_paused)) {
                inject_key(arg1, arg2 != 0);
            }
            break;
        }
        case MSG_CONFIG: {
            switch (arg1) {
                case CFG_CROSS_DEVICE:
                    atomic_store(&g_cross_device_mode, arg2 != 0);
                    break;
                case CFG_MAC_KB_ROUTE:
                    atomic_store(&g_mac_kb_route, arg2 & 3);
                    break;
                case CFG_SWAP_MODS:
                    atomic_store(&g_swap_cmd_ctrl, arg2 != 0);
                    break;
                case CFG_NATURAL_SCROLL:
                    atomic_store(&g_natural_scroll, arg2 != 0);
                    break;
                case CFG_PAUSED:
                    atomic_store(&g_paused, arg2 != 0);
                    if (arg2 != 0) force_local();
                    break;
                case CFG_ACTIVE_SCREEN:
                    atomic_store(&g_active_screen, arg2 != 0 ? SCREEN_MAC : SCREEN_WIN);
                    break;
                default:
                    break;
            }
            update_menu_bar_ui();
            break;
        }
        case MSG_PING: {
            send_packet(MSG_PONG, 0, 0, 0);
            break;
        }
        default:
            break;
    }
}

// --- Native Encrypted UDP Fast Path Thread ---
static void *udp_thread(void *arg) {
    (void)arg;
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) return NULL;
    struct timeval tv;
    tv.tv_sec = 0;
    tv.tv_usec = 500000;
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
    g_udp_sock = fd;

    uint32_t last_seq = 0;
    double last_hello = 0.0;
    uint8_t pkt[28];

    for (;;) {
        double now = now_sec();
        if (atomic_load(&g_connected) && (now - last_hello) >= (atomic_load(&g_udp_active) ? 5.0 : 0.6)) {
            uint8_t hello[16] = {0};
            hello[0] = MSG_UDP_HELLO;
            uint32_t seq = atomic_fetch_add(&g_udp_tx_seq, 1);
            uint8_t enc[28];
            udp_encrypt_frame(g_udp_key, 2, seq, hello, enc);
            sendto(fd, enc, sizeof(enc), 0, (struct sockaddr *)&g_udp_addr, sizeof(g_udp_addr));
            last_hello = now;
        }

        ssize_t n = recvfrom(fd, pkt, sizeof(pkt), 0, NULL, NULL);
        if (n != 28) continue;

        uint32_t seq = 0;
        uint8_t plain[16];
        if (!udp_decrypt_frame(g_udp_key, 1, pkt, &seq, plain)) continue; // dir=1 (Win -> Mac)

        uint8_t msg_type = plain[0];
        if (msg_type == MSG_UDP_ACK) {
            atomic_store(&g_udp_active, true);
            continue;
        }
        if ((uint32_t)(seq - last_seq) > 0x80000000U) continue;
        last_seq = seq;

        int32_t arg1, arg2, arg3;
        memcpy(&arg1, plain + 4, 4);
        memcpy(&arg2, plain + 8, 4);
        memcpy(&arg3, plain + 12, 4);
        handle_incoming(msg_type, arg1, arg2, arg3);
    }
    return NULL;
}

// --- Network Thread (Auto-Reconnects to 127.0.0.1:24803 via SSH Tunnel) ---
static void *net_thread(void *arg) {
    (void)arg;
    for (;;) {
        int fd = socket(AF_INET, SOCK_STREAM, 0);
        if (fd < 0) {
            sleep(1);
            continue;
        }
        int one = 1;
        setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one));
        struct timeval tv;
        tv.tv_sec = 6;
        tv.tv_usec = 0;
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));

        struct sockaddr_in addr;
        memset(&addr, 0, sizeof(addr));
        addr.sin_family = AF_INET;
        addr.sin_port = htons((uint16_t)g_port);
        inet_pton(AF_INET, g_host, &addr.sin_addr);

        if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
            close(fd);
            usleep(600000);
            continue;
        }

        pthread_mutex_lock(&g_tx_mutex);
        g_sock = fd;
        pthread_mutex_unlock(&g_tx_mutex);
        atomic_store(&g_connected, true);
        send_packet(MSG_CONFIG, CFG_MAC_AX_TRUSTED, AXIsProcessTrusted() ? 1 : 0, 0);
        update_menu_bar_ui();

        uint8_t buf[16];
        for (;;) {
            ssize_t got = 0;
            bool ok = true;
            while (got < 16) {
                ssize_t n = recv(fd, buf + got, (size_t)(16 - got), 0);
                if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                    send_packet(MSG_PING, 0, 0, 0);
                    continue;
                }
                if (n <= 0) {
                    ok = false;
                    break;
                }
                got += n;
            }
            if (!ok) break;
            int32_t arg1, arg2, arg3;
            memcpy(&arg1, buf + 4, 4);
            memcpy(&arg2, buf + 8, 4);
            memcpy(&arg3, buf + 12, 4);
            handle_incoming(buf[0], arg1, arg2, arg3);
        }

        pthread_mutex_lock(&g_tx_mutex);
        if (g_sock == fd) {
            close(g_sock);
            g_sock = -1;
        }
        pthread_mutex_unlock(&g_tx_mutex);
        atomic_store(&g_connected, false);
        atomic_store(&g_receiving_remote, false);
        force_local();
        update_menu_bar_ui();
        usleep(500000);
    }
    return NULL;
}

// --- CGEventTap Callback (Captures Physical Input on Mac) ---
static void emit_modifier_diff(uint64_t new_flags) {
    uint64_t diff = new_flags ^ g_last_phys_flags;
    g_last_phys_flags = new_flags;
    bool swap = atomic_load(&g_swap_cmd_ctrl);

    if (diff & kCGEventFlagMaskShift)
        send_packet(MSG_KEY, 0xE1, (new_flags & kCGEventFlagMaskShift) ? 1 : 0, 0);
    if (diff & kCGEventFlagMaskControl)
        send_packet(MSG_KEY, swap ? 0xE3 : 0xE0, (new_flags & kCGEventFlagMaskControl) ? 1 : 0, 0);
    if (diff & kCGEventFlagMaskAlternate)
        send_packet(MSG_KEY, 0xE2, (new_flags & kCGEventFlagMaskAlternate) ? 1 : 0, 0);
    if (diff & kCGEventFlagMaskCommand)
        send_packet(MSG_KEY, swap ? 0xE0 : 0xE3, (new_flags & kCGEventFlagMaskCommand) ? 1 : 0, 0);
}

static CGEventRef event_tap_cb(CGEventTapProxy proxy, CGEventType type, CGEventRef event, void *refcon) {
    (void)proxy;
    (void)refcon;

    if (type == kCGEventTapDisabledByTimeout || type == kCGEventTapDisabledByUserInput) {
        if (g_event_tap) CGEventTapEnable(g_event_tap, true);
        return event;
    }

    // Pass through our own injected events untouched!
    if (CGEventGetIntegerValueField(event, kCGEventSourceUserData) == INJECT_TAG) {
        return event;
    }

    bool is_kb_event = (type == kCGEventKeyDown || type == kCGEventKeyUp || type == kCGEventFlagsChanged);

    // Handle keyboard events with independent Cross-Device Routing!
    if (is_kb_event) {
        if (type == kCGEventKeyDown) {
            CGKeyCode kc = (CGKeyCode)CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode);
            CGEventFlags fl = CGEventGetFlags(event);
            // Emergency escape: Ctrl + Option + Esc -> return local & reset pinned keyboard
            if (kc == kVK_Escape && (fl & kCGEventFlagMaskControl) && (fl & kCGEventFlagMaskAlternate)) {
                atomic_store(&g_mac_kb_route, KB_FOLLOW);
                force_local();
                set_active_screen(SCREEN_MAC, true);
                update_menu_bar_ui();
                return NULL;
            }
        }

        int kb_route = atomic_load(&g_mac_kb_route);
        bool follow_to_win = (atomic_load(&g_state) == STATE_REMOTE) ||
            (atomic_load(&g_cross_device_mode) && atomic_load(&g_active_screen) == SCREEN_WIN);
        bool send_to_peer = atomic_load(&g_connected) && !atomic_load(&g_paused) &&
            (kb_route == KB_PEER || (kb_route == KB_FOLLOW && follow_to_win));

        if (send_to_peer) {
            if (type == kCGEventFlagsChanged) {
                emit_modifier_diff((uint64_t)CGEventGetFlags(event));
            } else {
                CGKeyCode kc = (CGKeyCode)CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode);
                int32_t hid = keycode_to_hid(kc);
                if (hid > 0) {
                    send_packet(MSG_KEY, hid, (type == kCGEventKeyDown) ? 1 : 0, 0);
                }
            }
            return NULL;
        }

        if (type == kCGEventFlagsChanged) {
            g_last_phys_flags = (uint64_t)CGEventGetFlags(event);
        }

        // Cross-device mode ON (default): Mac keyboard types locally WITHOUT kicking Windows' mouse!
        if (!atomic_load(&g_cross_device_mode) && atomic_load(&g_receiving_remote)) {
            atomic_store(&g_receiving_remote, false);
            g_remote_btn_mask = 0;
            g_remote_mod_flags = 0;
            send_packet(MSG_RECLAIM, 0, 0, 0);
            update_menu_bar_ui();
        }
        return event;
    }

    // Pointer/trackpad physical event: reclaim immediately if Windows was controlling Mac
    if (atomic_load(&g_receiving_remote)) {
        atomic_store(&g_receiving_remote, false);
        g_remote_btn_mask = 0;
        g_remote_mod_flags = 0;
        send_packet(MSG_RECLAIM, 0, 0, 0);
        set_active_screen(SCREEN_MAC, true);
        update_menu_bar_ui();
        return event;
    }

    if (atomic_load(&g_state) == STATE_LOCAL && atomic_load(&g_connected)) {
        set_active_screen(SCREEN_MAC, true);
    }

    int st = atomic_load(&g_state);

    if (st == STATE_REMOTE) {
        switch (type) {
            case kCGEventMouseMoved:
            case kCGEventLeftMouseDragged:
            case kCGEventRightMouseDragged:
            case kCGEventOtherMouseDragged: {
                int32_t dx = (int32_t)CGEventGetIntegerValueField(event, kCGMouseEventDeltaX);
                int32_t dy = (int32_t)CGEventGetIntegerValueField(event, kCGMouseEventDeltaY);
                if (dx != 0 || dy != 0) {
                    send_packet(MSG_MOUSE_MOVE, dx, dy, 0);
                }
                return NULL;
            }
            case kCGEventLeftMouseDown:   send_packet(MSG_MOUSE_BTN, 0, 1, 0); return NULL;
            case kCGEventLeftMouseUp:     send_packet(MSG_MOUSE_BTN, 0, 0, 0); return NULL;
            case kCGEventRightMouseDown:  send_packet(MSG_MOUSE_BTN, 1, 1, 0); return NULL;
            case kCGEventRightMouseUp:    send_packet(MSG_MOUSE_BTN, 1, 0, 0); return NULL;
            case kCGEventOtherMouseDown: {
                int32_t btn = (int32_t)CGEventGetIntegerValueField(event, kCGMouseEventButtonNumber);
                send_packet(MSG_MOUSE_BTN, btn, 1, 0);
                return NULL;
            }
            case kCGEventOtherMouseUp: {
                int32_t btn = (int32_t)CGEventGetIntegerValueField(event, kCGMouseEventButtonNumber);
                send_packet(MSG_MOUSE_BTN, btn, 0, 0);
                return NULL;
            }
            case kCGEventScrollWheel: {
                int32_t dy = (int32_t)CGEventGetIntegerValueField(event, kCGScrollWheelEventPointDeltaAxis1);
                int32_t dx = (int32_t)CGEventGetIntegerValueField(event, kCGScrollWheelEventPointDeltaAxis2);
                // Convert Mac pixel scroll to Windows wheel delta (120 per notch)
                int32_t win_dy = dy * 4;
                int32_t win_dx = -dx * 4;
                if (win_dy != 0 || win_dx != 0) {
                    send_packet(MSG_MOUSE_WHEEL, win_dy, win_dx, 0);
                }
                return NULL;
            }
            case kCGEventKeyDown:
            case kCGEventKeyUp: {
                CGKeyCode kc = (CGKeyCode)CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode);
                CGEventFlags fl = CGEventGetFlags(event);
                // Emergency escape: Ctrl + Option + Esc -> return local immediately
                if (type == kCGEventKeyDown && kc == kVK_Escape &&
                    (fl & kCGEventFlagMaskControl) && (fl & kCGEventFlagMaskAlternate)) {
                    force_local();
                    return NULL;
                }
                int32_t hid = keycode_to_hid(kc);
                if (hid > 0) {
                    send_packet(MSG_KEY, hid, (type == kCGEventKeyDown) ? 1 : 0, 0);
                }
                return NULL;
            }
            case kCGEventFlagsChanged: {
                emit_modifier_diff((uint64_t)CGEventGetFlags(event));
                return NULL;
            }
            default:
                return NULL;
        }
    }

    // In LOCAL state: detect Mac trackpad/mouse pushing past the peer edge toward Windows!
    if (type == kCGEventMouseMoved || type == kCGEventLeftMouseDragged || type == kCGEventRightMouseDragged) {
        if (atomic_load(&g_connected) && !atomic_load(&g_paused) &&
            (now_sec() - g_last_transition_sec) > 0.12) {
            CGPoint loc = CGEventGetLocation(event);
            int32_t dx = (int32_t)CGEventGetIntegerValueField(event, kCGMouseEventDeltaX);
            CGRect b = main_screen_bounds();

            bool pushing = (g_peer_edge == EDGE_RIGHT)
                ? (loc.x >= b.origin.x + b.size.width - 2.0 && dx > 0)
                : (loc.x <= b.origin.x + 1.0 && dx < 0);

            if (pushing) {
                g_edge_push_accum += abs(dx);
                if (g_edge_push_accum >= 4) {
                    enter_remote(loc.y);
                    return NULL;
                }
            } else {
                g_edge_push_accum = 0;
            }
        }
    } else if (type == kCGEventFlagsChanged) {
        g_last_phys_flags = (uint64_t)CGEventGetFlags(event);
    }

    return event;
}

// --- Menu Bar UI (NSStatusItem) ---
@interface InputBridgeAppDelegate : NSObject <NSApplicationDelegate>
@end

@implementation InputBridgeAppDelegate
- (void)togglePause:(id)sender {
    (void)sender;
    bool prev = atomic_load(&g_paused);
    atomic_store(&g_paused, !prev);
    if (!prev) force_local();
    update_menu_bar_ui();
}
- (void)toggleSwapMods:(id)sender {
    (void)sender;
    bool prev = atomic_load(&g_swap_cmd_ctrl);
    atomic_store(&g_swap_cmd_ctrl, !prev);
    update_menu_bar_ui();
}
- (void)toggleNaturalScroll:(id)sender {
    (void)sender;
    bool prev = atomic_load(&g_natural_scroll);
    atomic_store(&g_natural_scroll, !prev);
    update_menu_bar_ui();
}
- (void)quitApp:(id)sender {
    (void)sender;
    force_local();
    [NSApp terminate:nil];
}
@end

static void update_menu_bar_ui(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (!g_status_item) return;
        bool conn = atomic_load(&g_connected);
        bool paused = atomic_load(&g_paused);
        int st = atomic_load(&g_state);
        bool recv = atomic_load(&g_receiving_remote);

        NSString *icon = !conn ? @"⌨️" : (paused ? @"⏸️" : (st == STATE_REMOTE ? @"➡️" : (recv ? @"⬅️" : @"⇄")));
        g_status_item.button.title = icon;

        NSString *statusText;
        if (!conn) statusText = @"状态: 等待 Windows 连接...";
        else if (paused) statusText = @"状态: 已暂停";
        else if (st == STATE_REMOTE) statusText = @"状态: Mac → Win 控制中";
        else if (recv) statusText = @"状态: Win → Mac 控制中";
        else statusText = @"状态: 双向就绪 (Mac ↔ Win)";

        g_status_menu_item.title = statusText;
        g_pause_menu_item.state = paused ? NSControlStateValueOn : NSControlStateValueOff;
        g_swap_menu_item.state = atomic_load(&g_swap_cmd_ctrl) ? NSControlStateValueOn : NSControlStateValueOff;
        g_scroll_menu_item.state = atomic_load(&g_natural_scroll) ? NSControlStateValueOn : NSControlStateValueOff;
    });
}

static bool try_install_event_tap(void) {
    if (g_event_tap) return true;
    CGEventMask mask =
        CGEventMaskBit(kCGEventMouseMoved) |
        CGEventMaskBit(kCGEventLeftMouseDown) | CGEventMaskBit(kCGEventLeftMouseUp) |
        CGEventMaskBit(kCGEventRightMouseDown) | CGEventMaskBit(kCGEventRightMouseUp) |
        CGEventMaskBit(kCGEventOtherMouseDown) | CGEventMaskBit(kCGEventOtherMouseUp) |
        CGEventMaskBit(kCGEventLeftMouseDragged) | CGEventMaskBit(kCGEventRightMouseDragged) |
        CGEventMaskBit(kCGEventOtherMouseDragged) |
        CGEventMaskBit(kCGEventScrollWheel) |
        CGEventMaskBit(kCGEventKeyDown) | CGEventMaskBit(kCGEventKeyUp) |
        CGEventMaskBit(kCGEventFlagsChanged);

    g_event_tap = CGEventTapCreate(
        kCGHIDEventTap,
        kCGHeadInsertEventTap,
        kCGEventTapOptionDefault,
        mask,
        event_tap_cb,
        NULL
    );

    if (g_event_tap) {
        CFRunLoopSourceRef src = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, g_event_tap, 0);
        CFRunLoopAddSource(CFRunLoopGetMain(), src, kCFRunLoopCommonModes);
        CGEventTapEnable(g_event_tap, true);
        CFRelease(src);
        send_packet(MSG_CONFIG, CFG_MAC_AX_TRUSTED, 1, 0);
        return true;
    }
    return false;
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        for (int i = 1; i < argc; i++) {
            if (strcmp(argv[i], "--connect") == 0 && i + 1 < argc) {
                const char *hp = argv[++i];
                const char *colon = strchr(hp, ':');
                if (colon) {
                    size_t len = (size_t)(colon - hp);
                    if (len < sizeof(g_host)) {
                        memcpy(g_host, hp, len);
                        g_host[len] = '\0';
                    }
                    g_port = atoi(colon + 1);
                }
            } else if (strcmp(argv[i], "--peer-edge") == 0 && i + 1 < argc) {
                g_peer_edge = (strcasecmp(argv[++i], "left") == 0) ? EDGE_LEFT : EDGE_RIGHT;
            } else if (strcmp(argv[i], "--udp-target") == 0 && i + 1 < argc) {
                const char *hp = argv[++i];
                const char *colon = strchr(hp, ':');
                if (colon) {
                    char uhost[128] = {0};
                    size_t len = (size_t)(colon - hp);
                    if (len < sizeof(uhost)) {
                        memcpy(uhost, hp, len);
                        memset(&g_udp_addr, 0, sizeof(g_udp_addr));
                        g_udp_addr.sin_family = AF_INET;
                        g_udp_addr.sin_port = htons((uint16_t)atoi(colon + 1));
                        if (inet_pton(AF_INET, uhost, &g_udp_addr.sin_addr) == 1) {
                            g_udp_configured = true;
                        }
                    }
                }
            } else if (strcmp(argv[i], "--udp-key") == 0 && i + 1 < argc) {
                if (!parse_hex_key(argv[++i], g_udp_key)) {
                    g_udp_configured = false;
                }
            } else if (strcmp(argv[i], "--swap-cmd-ctrl") == 0) {
                atomic_store(&g_swap_cmd_ctrl, true);
            }
        }

        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];

        InputBridgeAppDelegate *delegate = [[InputBridgeAppDelegate alloc] init];
        [NSApp setDelegate:delegate];

        // Check/request Accessibility permission cleanly (needed for CGEventTap)
        NSDictionary *opts = @{(__bridge id)kAXTrustedCheckOptionPrompt: @YES};
        AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)opts);

        g_inject_source = CGEventSourceCreate(kCGEventSourceStateHIDSystemState);
        if (g_inject_source) {
            // Prevent macOS default 0.25s local event suppression after synthetic mouse moves!
            CGEventSourceSetLocalEventsSuppressionInterval(g_inject_source, 0.0);
        }

        // Setup Menu Bar Icon
        g_status_item = [[NSStatusBar systemStatusBar] statusItemWithLength:NSVariableStatusItemLength];
        g_status_item.button.title = @"⌨️";

        NSMenu *menu = [[NSMenu alloc] init];
        g_status_menu_item = [[NSMenuItem alloc] initWithTitle:@"状态: 等待 Windows 连接..." action:nil keyEquivalent:@""];
        [g_status_menu_item setEnabled:NO];
        [menu addItem:g_status_menu_item];
        [menu addItem:[NSMenuItem separatorItem]];

        g_pause_menu_item = [[NSMenuItem alloc] initWithTitle:@"暂停跨屏控制" action:@selector(togglePause:) keyEquivalent:@""];
        g_pause_menu_item.target = delegate;
        [menu addItem:g_pause_menu_item];

        g_swap_menu_item = [[NSMenuItem alloc] initWithTitle:@"互换 Ctrl 与 Cmd 键" action:@selector(toggleSwapMods:) keyEquivalent:@""];
        g_swap_menu_item.target = delegate;
        [menu addItem:g_swap_menu_item];

        g_scroll_menu_item = [[NSMenuItem alloc] initWithTitle:@"反转滚轮方向 (自然滚动)" action:@selector(toggleNaturalScroll:) keyEquivalent:@""];
        g_scroll_menu_item.target = delegate;
        [menu addItem:g_scroll_menu_item];

        [menu addItem:[NSMenuItem separatorItem]];
        NSMenuItem *quitItem = [[NSMenuItem alloc] initWithTitle:@"退出 MacInputBridge" action:@selector(quitApp:) keyEquivalent:@"q"];
        quitItem.target = delegate;
        [menu addItem:quitItem];
        g_status_item.menu = menu;

        // Install CGEventTap (and auto-retry every 2s until Accessibility permission is granted)
        try_install_event_tap();
        [NSTimer scheduledTimerWithTimeInterval:2.0 repeats:YES block:^(NSTimer * _Nonnull timer) {
            (void)timer;
            bool trusted = AXIsProcessTrusted();
            if (trusted && !g_event_tap) {
                try_install_event_tap();
                update_menu_bar_ui();
            }
            if (atomic_load(&g_connected)) {
                send_packet(MSG_CONFIG, CFG_MAC_AX_TRUSTED, trusted ? 1 : 0, 0);
            }
        }];

        // Start 140Hz WindowServer cursor pacer + TCP + optional UDP threads
        pthread_t ptid;
        pthread_create(&ptid, NULL, cursor_pace_thread, NULL);
        pthread_detach(ptid);

        pthread_t tid;
        pthread_create(&tid, NULL, net_thread, NULL);
        pthread_detach(tid);

        if (g_udp_configured) {
            pthread_t utid;
            pthread_create(&utid, NULL, udp_thread, NULL);
            pthread_detach(utid);
        }

        update_menu_bar_ui();
        [NSApp run];
    }
    return 0;
}

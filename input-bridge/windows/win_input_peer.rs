// Together InputBridge v3.0 — Windows Symmetric P2P Keyboard & Mouse Peer
// Zero-dependency Rust (rustc -O win_input_peer.rs -o win-input-peer.exe)
//
// Features:
// - True symmetric peer-to-peer: Windows mouse/KB slides across peer edge to control Mac,
//   AND Mac trackpad/KB slides across its edge to control Windows simultaneously!
// - Instant physical reclaim: touching local physical mouse/KB immediately reclaims control.
// - Raw Input (WM_INPUT) for unclamped high-DPI mouse deltas + parked cursor at screen edge
//   (no stuck cursor in the center of the screen!).
// - System Tray icon with connection status, Pause/Resume, Swap Ctrl/Win toggle, and Quit.
// - Emergency local escape: Ctrl + Alt + Esc always returns control locally.

#![windows_subsystem = "windows"]

use std::collections::HashSet;
use std::env;
use std::ffi::c_void;
use std::io::{Read, Write};
use std::mem::{size_of, zeroed};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

// --- Protocol Constants (16-byte fixed little-endian frames) ---
const MSG_ENTER: u8 = 1;
const MSG_LEAVE: u8 = 2;
const MSG_RECLAIM: u8 = 3;
const MSG_MOUSE_MOVE: u8 = 4;
const MSG_MOUSE_BTN: u8 = 5;
const MSG_MOUSE_WHEEL: u8 = 6;
const MSG_KEY: u8 = 7;
const MSG_PING: u8 = 8;
const MSG_PONG: u8 = 9;
const MSG_CONFIG: u8 = 11;
const MSG_UDP_HELLO: u8 = 12;
const MSG_UDP_ACK: u8 = 13;

// --- RFC 8439 ChaCha20 Stream Cipher + Keyed Tag (Zero External Crates) ---
fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut state = [0u32; 16];
    state[0] = 0x6170_7865;
    state[1] = 0x3320_646e;
    state[2] = 0x7962_2d32;
    state[3] = 0x6b20_6574;
    for i in 0..8 {
        state[4 + i] = u32::from_le_bytes([
            key[4 * i],
            key[4 * i + 1],
            key[4 * i + 2],
            key[4 * i + 3],
        ]);
    }
    state[12] = counter;
    for i in 0..3 {
        state[13 + i] = u32::from_le_bytes([
            nonce[4 * i],
            nonce[4 * i + 1],
            nonce[4 * i + 2],
            nonce[4 * i + 3],
        ]);
    }
    let mut w = state;
    #[inline(always)]
    fn qr(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
        x[a] = x[a].wrapping_add(x[b]); x[d] ^= x[a]; x[d] = x[d].rotate_left(16);
        x[c] = x[c].wrapping_add(x[d]); x[b] ^= x[c]; x[b] = x[b].rotate_left(12);
        x[a] = x[a].wrapping_add(x[b]); x[d] ^= x[a]; x[d] = x[d].rotate_left(8);
        x[c] = x[c].wrapping_add(x[d]); x[b] ^= x[c]; x[b] = x[b].rotate_left(7);
    }
    for _ in 0..10 {
        qr(&mut w, 0, 4, 8, 12); qr(&mut w, 1, 5, 9, 13); qr(&mut w, 2, 6, 10, 14); qr(&mut w, 3, 7, 11, 15);
        qr(&mut w, 0, 5, 10, 15); qr(&mut w, 1, 6, 11, 12); qr(&mut w, 2, 7, 8, 13); qr(&mut w, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        let v = w[i].wrapping_add(state[i]).to_le_bytes();
        out[4 * i..4 * i + 4].copy_from_slice(&v);
    }
    out
}

fn parse_hex_key(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.trim().as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut key = [0u8; 32];
    for i in 0..32 {
        let hi = (bytes[2 * i] as char).to_digit(16)?;
        let lo = (bytes[2 * i + 1] as char).to_digit(16)?;
        key[i] = ((hi << 4) | lo) as u8;
    }
    Some(key)
}

fn udp_encrypt_frame(key: &[u8; 32], dir: u32, seq: u32, plain16: &[u8; 16]) -> [u8; 28] {
    let mut nonce = [0u8; 12];
    nonce[0..4].copy_from_slice(&dir.to_le_bytes());
    nonce[4..8].copy_from_slice(&seq.to_le_bytes());
    let ks = chacha20_block(key, 1, &nonce);
    let mut out = [0u8; 28];
    out[0..4].copy_from_slice(&seq.to_le_bytes());
    for i in 0..16 {
        out[4 + i] = plain16[i] ^ ks[i];
    }
    // 8-byte authentication tag derived from keystream block 0 mixed with ciphertext
    let tag_ks = chacha20_block(key, 0, &nonce);
    for i in 0..8 {
        out[20 + i] = tag_ks[i] ^ out[4 + i] ^ out[12 + i] ^ tag_ks[8 + i];
    }
    out
}

fn udp_decrypt_frame(key: &[u8; 32], dir: u32, pkt: &[u8; 28]) -> Option<(u32, [u8; 16])> {
    let seq = u32::from_le_bytes([pkt[0], pkt[1], pkt[2], pkt[3]]);
    let mut nonce = [0u8; 12];
    nonce[0..4].copy_from_slice(&dir.to_le_bytes());
    nonce[4..8].copy_from_slice(&seq.to_le_bytes());
    let tag_ks = chacha20_block(key, 0, &nonce);
    let mut diff = 0u8;
    for i in 0..8 {
        let expected = tag_ks[i] ^ pkt[4 + i] ^ pkt[12 + i] ^ tag_ks[8 + i];
        diff |= expected ^ pkt[20 + i];
    }
    if diff != 0 {
        return None;
    }
    let ks = chacha20_block(key, 1, &nonce);
    let mut plain = [0u8; 16];
    for i in 0..16 {
        plain[i] = pkt[4 + i] ^ ks[i];
    }
    Some((seq, plain))
}

const CFG_CROSS_DEVICE: i32 = 1;
const CFG_MAC_KB_ROUTE: i32 = 2;
const CFG_WIN_KB_ROUTE: i32 = 3;
const CFG_SWAP_MODS: i32 = 4;
const CFG_NATURAL_SCROLL: i32 = 5;
const CFG_PAUSED: i32 = 6;
const CFG_MAC_AX_TRUSTED: i32 = 7;
const CFG_ACTIVE_SCREEN: i32 = 8; // 0=WIN, 1=MAC

const SCREEN_WIN: u8 = 0;
const SCREEN_MAC: u8 = 1;

// Keyboard routing modes: 0=Follow Pointer, 1=Local Only, 2=Pin to Peer
const KB_FOLLOW: u8 = 0;
#[allow(dead_code)]
const KB_LOCAL: u8 = 1;
const KB_PEER: u8 = 2;

const EDGE_LEFT: i32 = 0;
const EDGE_RIGHT: i32 = 1;

const INJECT_TAG: usize = 0x544F_4745; // 'TOGE'

// Peer states
const STATE_LOCAL: u8 = 0;
const STATE_REMOTE: u8 = 1;

// --- Win32 Types & Constants ---
type HWND = *mut c_void;
type HINSTANCE = *mut c_void;
type HICON = *mut c_void;
type HMENU = *mut c_void;
type HHOOK = *mut c_void;
type HANDLE = *mut c_void;
type WPARAM = usize;
type LPARAM = isize;
type LRESULT = isize;
type BOOL = i32;
type UINT = u32;
type DWORD = u32;
type WORD = u16;
type LONG = i32;

const WH_KEYBOARD_LL: i32 = 13;
const WH_MOUSE_LL: i32 = 14;

const WM_DESTROY: UINT = 0x0002;
const WM_COMMAND: UINT = 0x0111;
const WM_INPUT: UINT = 0x00FF;
const WM_KEYDOWN: UINT = 0x0100;
const WM_KEYUP: UINT = 0x0101;
const WM_SYSKEYDOWN: UINT = 0x0104;
const WM_SYSKEYUP: UINT = 0x0105;
const WM_MOUSEMOVE: UINT = 0x0200;
const WM_LBUTTONDOWN: UINT = 0x0201;
const WM_LBUTTONUP: UINT = 0x0202;
const WM_RBUTTONDOWN: UINT = 0x0204;
const WM_RBUTTONUP: UINT = 0x0205;
const WM_MBUTTONDOWN: UINT = 0x0207;
const WM_MBUTTONUP: UINT = 0x0208;
const WM_MOUSEWHEEL: UINT = 0x020A;
const WM_XBUTTONDOWN: UINT = 0x020B;
const WM_XBUTTONUP: UINT = 0x020C;
const WM_MOUSEHWHEEL: UINT = 0x020E;
const WM_APP_TRAY: UINT = 0x8001;
const WM_APP_UPDATE_TRAY: UINT = 0x8002;

const LLMHF_INJECTED: DWORD = 0x0000_0001;
const LLKHF_INJECTED: DWORD = 0x0000_0010;
const LLKHF_EXTENDED: DWORD = 0x0000_0001;

const RID_INPUT: UINT = 0x1000_0003;
const RIDEV_INPUTSINK: DWORD = 0x0000_0100;
const RIM_TYPEMOUSE: DWORD = 0;
const MOUSE_MOVE_ABSOLUTE: WORD = 0x0001;

const INPUT_MOUSE: DWORD = 0;
const INPUT_KEYBOARD: DWORD = 1;

const MOUSEEVENTF_MOVE: DWORD = 0x0001;
const MOUSEEVENTF_LEFTDOWN: DWORD = 0x0002;
const MOUSEEVENTF_LEFTUP: DWORD = 0x0004;
const MOUSEEVENTF_RIGHTDOWN: DWORD = 0x0008;
const MOUSEEVENTF_RIGHTUP: DWORD = 0x0010;
const MOUSEEVENTF_MIDDLEDOWN: DWORD = 0x0020;
const MOUSEEVENTF_MIDDLEUP: DWORD = 0x0040;
const MOUSEEVENTF_XDOWN: DWORD = 0x0080;
const MOUSEEVENTF_XUP: DWORD = 0x0100;
const MOUSEEVENTF_WHEEL: DWORD = 0x0800;
const MOUSEEVENTF_HWHEEL: DWORD = 0x1000;
const MOUSEEVENTF_VIRTUALDESK: DWORD = 0x4000;
const MOUSEEVENTF_ABSOLUTE: DWORD = 0x8000;

const KEYEVENTF_EXTENDEDKEY: DWORD = 0x0001;
const KEYEVENTF_KEYUP: DWORD = 0x0002;

const SM_XVIRTUALSCREEN: i32 = 76;
const SM_YVIRTUALSCREEN: i32 = 77;
const SM_CXVIRTUALSCREEN: i32 = 78;
const SM_CYVIRTUALSCREEN: i32 = 79;

const NIM_ADD: DWORD = 0x0000_0000;
const NIM_MODIFY: DWORD = 0x0000_0001;
const NIM_DELETE: DWORD = 0x0000_0002;
const NIF_MESSAGE: UINT = 0x0000_0001;
const NIF_ICON: UINT = 0x0000_0002;
const NIF_TIP: UINT = 0x0000_0004;

const MF_STRING: UINT = 0x0000_0000;
const MF_CHECKED: UINT = 0x0000_0008;
const MF_GRAYED: UINT = 0x0000_0001;
const MF_SEPARATOR: UINT = 0x0000_0800;
const TPM_BOTTOMALIGN: UINT = 0x0020;
const TPM_LEFTALIGN: UINT = 0x0000;

const IDI_APPLICATION: *const u16 = 32512 as *const u16;

const CMD_TOGGLE_PAUSE: usize = 1001;
const CMD_TOGGLE_SWAP_MODS: usize = 1002;
const CMD_QUIT: usize = 1003;

#[repr(C)]
#[derive(Copy, Clone)]
struct POINT {
    x: LONG,
    y: LONG,
}

#[repr(C)]
struct MSG {
    hwnd: HWND,
    message: UINT,
    w_param: WPARAM,
    l_param: LPARAM,
    time: DWORD,
    pt: POINT,
}

#[repr(C)]
struct WNDCLASSW {
    style: UINT,
    lpfn_wnd_proc: Option<unsafe extern "system" fn(HWND, UINT, WPARAM, LPARAM) -> LRESULT>,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: HINSTANCE,
    h_icon: HICON,
    h_cursor: HICON,
    h_br_background: *mut c_void,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
}

#[repr(C)]
struct NOTIFYICONDATAW {
    cb_size: DWORD,
    hwnd: HWND,
    u_id: UINT,
    u_flags: UINT,
    u_callback_message: UINT,
    h_icon: HICON,
    sz_tip: [u16; 128],
    dw_state: DWORD,
    dw_state_mask: DWORD,
    sz_info: [u16; 256],
    u_timeout_or_version: UINT,
    sz_info_title: [u16; 64],
    dw_info_flags: DWORD,
    guid_item: [u8; 16],
    h_balloon_icon: HICON,
}

#[repr(C)]
struct MSLLHOOKSTRUCT {
    pt: POINT,
    mouse_data: DWORD,
    flags: DWORD,
    time: DWORD,
    dw_extra_info: usize,
}

#[repr(C)]
struct KBDLLHOOKSTRUCT {
    vk_code: DWORD,
    scan_code: DWORD,
    flags: DWORD,
    time: DWORD,
    dw_extra_info: usize,
}

#[repr(C)]
struct RAWINPUTDEVICE {
    us_usage_page: WORD,
    us_usage: WORD,
    dw_flags: DWORD,
    hwnd_target: HWND,
}

#[repr(C)]
struct RAWINPUTHEADER {
    dw_type: DWORD,
    dw_size: DWORD,
    h_device: HANDLE,
    w_param: WPARAM,
}

#[repr(C)]
struct RAWMOUSE {
    us_flags: WORD,
    us_pad: WORD,
    ul_buttons: DWORD,
    ul_raw_buttons: DWORD,
    l_last_x: LONG,
    l_last_y: LONG,
    ul_extra_information: DWORD,
}

#[repr(C)]
struct RAWINPUT_MOUSE {
    header: RAWINPUTHEADER,
    mouse: RAWMOUSE,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct MOUSEINPUT {
    dx: LONG,
    dy: LONG,
    mouse_data: DWORD,
    dw_flags: DWORD,
    time: DWORD,
    dw_extra_info: usize,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KEYBDINPUT {
    w_vk: WORD,
    w_scan: WORD,
    dw_flags: DWORD,
    time: DWORD,
    dw_extra_info: usize,
}

#[repr(C)]
#[derive(Copy, Clone)]
union INPUT_UNION {
    mi: MOUSEINPUT,
    ki: KEYBDINPUT,
    pad: [u8; 32],
}

#[repr(C)]
#[derive(Copy, Clone)]
struct INPUT {
    r#type: DWORD,
    u: INPUT_UNION,
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(lpWndClass: *const WNDCLASSW) -> WORD;
    fn CreateWindowExW(
        dwExStyle: DWORD,
        lpClassName: *const u16,
        lpWindowName: *const u16,
        dwStyle: DWORD,
        x: i32,
        y: i32,
        nWidth: i32,
        nHeight: i32,
        hWndParent: HWND,
        hMenu: HMENU,
        hInstance: HINSTANCE,
        lpParam: *mut c_void,
    ) -> HWND;
    fn DefWindowProcW(hWnd: HWND, msg: UINT, wParam: WPARAM, lParam: LPARAM) -> LRESULT;
    fn GetMessageW(lpMsg: *mut MSG, hWnd: HWND, wMsgFilterMin: UINT, wMsgFilterMax: UINT) -> BOOL;
    fn TranslateMessage(lpMsg: *const MSG) -> BOOL;
    fn DispatchMessageW(lpMsg: *const MSG) -> LRESULT;
    fn PostQuitMessage(nExitCode: i32);
    fn PostMessageW(hWnd: HWND, msg: UINT, wParam: WPARAM, lParam: LPARAM) -> BOOL;
    fn LoadIconW(hInstance: HINSTANCE, lpIconName: *const u16) -> HICON;
    fn CreatePopupMenu() -> HMENU;
    fn AppendMenuW(hMenu: HMENU, uFlags: UINT, uIDNewItem: usize, lpNewItem: *const u16) -> BOOL;
    fn TrackPopupMenu(
        hMenu: HMENU,
        uFlags: UINT,
        x: i32,
        y: i32,
        nReserved: i32,
        hWnd: HWND,
        prcRect: *const c_void,
    ) -> BOOL;
    fn DestroyMenu(hMenu: HMENU) -> BOOL;
    fn SetForegroundWindow(hWnd: HWND) -> BOOL;
    fn GetCursorPos(lpPoint: *mut POINT) -> BOOL;
    fn SetCursorPos(x: i32, y: i32) -> BOOL;
    fn GetSystemMetrics(nIndex: i32) -> i32;
    fn SetWindowsHookExW(
        idHook: i32,
        lpfn: unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
        hMod: HINSTANCE,
        dwThreadId: DWORD,
    ) -> HHOOK;
    fn UnhookWindowsHookEx(hhk: HHOOK) -> BOOL;
    fn CallNextHookEx(hhk: HHOOK, nCode: i32, wParam: WPARAM, lParam: LPARAM) -> LRESULT;
    fn RegisterRawInputDevices(
        pRawInputDevices: *const RAWINPUTDEVICE,
        uiNumDevices: UINT,
        cbSize: UINT,
    ) -> BOOL;
    fn GetRawInputData(
        hRawInput: HANDLE,
        uiCommand: UINT,
        pData: *mut c_void,
        pcbSize: *mut UINT,
        cbSizeHeader: UINT,
    ) -> UINT;
    fn SendInput(cInputs: UINT, pInputs: *const INPUT, cbSize: i32) -> UINT;
    fn GetAsyncKeyState(vKey: i32) -> i16;
    fn SetProcessDPIAware() -> BOOL;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(lpModuleName: *const u16) -> HINSTANCE;
}

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(dwMessage: DWORD, lpData: *const NOTIFYICONDATAW) -> BOOL;
}

// --- Global Shared State ---
struct Shared {
    peer_edge: i32, // EDGE_LEFT (default: Mac is on the left of Windows)
    state: AtomicU8,
    connected: AtomicBool,
    paused: AtomicBool,
    receiving_remote: AtomicBool,
    active_screen: AtomicU8,       // 0=WIN, 1=MAC (unified focus for both keyboards!)
    cross_device_mode: AtomicBool, // true = local keyboard does NOT kick remote pointer
    win_kb_route: AtomicU8,        // 0=Follow, 1=LocalOnly, 2=PinToMac
    mac_kb_route: AtomicU8,        // 0=Follow, 1=LocalOnly, 2=PinToWin (synced to Mac)
    swap_cmd_ctrl: AtomicBool,
    natural_scroll: AtomicBool,
    mac_ax_trusted: AtomicBool,
    raw_input_seen: AtomicBool,
    hwnd_ptr: Mutex<usize>,
    tx: Mutex<Option<TcpStream>>,
    udp_sock: Mutex<Option<UdpSocket>>,
    udp_peer: Mutex<Option<SocketAddr>>,
    udp_key: Mutex<Option<[u8; 32]>>,
    udp_active: AtomicBool,
    udp_tx_seq: AtomicU32,
    pending_dx: AtomicI32,
    pending_dy: AtomicI32,
    held_remote_keys: Mutex<HashSet<u32>>,
    held_local_injected_keys: Mutex<HashSet<u16>>,
    remote_cursor_x: Mutex<f64>,
    remote_cursor_y: Mutex<f64>,
    edge_push_accum: AtomicI32,
    last_transition: Mutex<Instant>,
    park_x: AtomicI32,
    park_y: AtomicI32,
}

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

fn shared() -> &'static Arc<Shared> {
    SHARED.get().expect("SHARED not initialized")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn send_packet(msg_type: u8, arg1: i32, arg2: i32, arg3: i32) {
    let mut buf = [0u8; 16];
    buf[0] = msg_type;
    buf[4..8].copy_from_slice(&arg1.to_le_bytes());
    buf[8..12].copy_from_slice(&arg2.to_le_bytes());
    buf[12..16].copy_from_slice(&arg3.to_le_bytes());

    // Fast path: stream high-frequency pointer/wheel packets over Encrypted UDP when active!
    if matches!(msg_type, MSG_MOUSE_MOVE | MSG_MOUSE_WHEEL) && shared().udp_active.load(Ordering::Relaxed) {
        let peer_opt = *shared().udp_peer.lock().unwrap();
        let key_opt = *shared().udp_key.lock().unwrap();
        if let (Some(peer), Some(key)) = (peer_opt, key_opt) {
            let seq = shared().udp_tx_seq.fetch_add(1, Ordering::Relaxed);
            let pkt = udp_encrypt_frame(&key, 1, seq, &buf); // dir=1 (Win -> Mac)
            if let Some(ref sock) = *shared().udp_sock.lock().unwrap() {
                if sock.send_to(&pkt, peer).is_ok() {
                    return;
                }
            }
        }
    }

    let mut guard = shared().tx.lock().unwrap();
    if let Some(ref mut stream) = *guard {
        if stream.write_all(&buf).is_err() {
            *guard = None;
            shared().connected.store(false, Ordering::SeqCst);
            shared().udp_active.store(false, Ordering::SeqCst);
            force_local();
            notify_tray_update();
        }
    }
}

fn notify_tray_update() {
    let ptr = *shared().hwnd_ptr.lock().unwrap();
    if ptr != 0 {
        unsafe {
            PostMessageW(ptr as HWND, WM_APP_UPDATE_TRAY, 0, 0);
        }
    }
}

fn screen_bounds() -> (i32, i32, i32, i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        (vx, vy, vw, vh)
    }
}

fn set_active_screen(screen: u8, notify_peer: bool) {
    let prev = shared().active_screen.swap(screen, Ordering::SeqCst);
    if prev != screen {
        if notify_peer {
            send_packet(MSG_CONFIG, CFG_ACTIVE_SCREEN, screen as i32, 0);
        }
        notify_tray_update();
    }
}

fn enter_remote(y_px: i32) {
    let s = shared();
    if !s.connected.load(Ordering::SeqCst) || s.paused.load(Ordering::SeqCst) {
        return;
    }
    if s.state.swap(STATE_REMOTE, Ordering::SeqCst) == STATE_REMOTE {
        return;
    }
    *s.last_transition.lock().unwrap() = Instant::now();
    s.receiving_remote.store(false, Ordering::SeqCst);
    s.edge_push_accum.store(0, Ordering::SeqCst);

    let (vx, vy, vw, vh) = screen_bounds();
    let y_norm = (((y_px - vy) as f64 / vh as f64).clamp(0.0, 1.0) * 10000.0) as i32;

    // Park cursor right at the bezel edge (x = vx for left edge, vx+vw-1 for right edge)
    // Raw Input gives us pure unclamped deltas even when parked at the edge!
    let px = if s.peer_edge == EDGE_LEFT { vx } else { vx + vw - 1 };
    let py = y_px.clamp(vy, vy + vh - 1);
    s.park_x.store(px, Ordering::SeqCst);
    s.park_y.store(py, Ordering::SeqCst);
    unsafe {
        SetCursorPos(px, py);
    }

    // Peer's entry edge is opposite to our peer_edge
    let peer_entry_edge = if s.peer_edge == EDGE_LEFT {
        EDGE_RIGHT
    } else {
        EDGE_LEFT
    };
    send_packet(MSG_ENTER, peer_entry_edge, y_norm, 0);
    set_active_screen(SCREEN_MAC, true);
    notify_tray_update();
}

fn flush_pending_mouse_move() {
    let s = shared();
    let dx = s.pending_dx.swap(0, Ordering::AcqRel);
    let dy = s.pending_dy.swap(0, Ordering::AcqRel);
    if dx != 0 || dy != 0 {
        send_packet(MSG_MOUSE_MOVE, dx, dy, 0);
    }
}

fn force_local() {
    let s = shared();
    s.pending_dx.store(0, Ordering::SeqCst);
    s.pending_dy.store(0, Ordering::SeqCst);
    let was_remote = s.state.swap(STATE_LOCAL, Ordering::SeqCst) == STATE_REMOTE;
    s.edge_push_accum.store(0, Ordering::SeqCst);
    if was_remote {
        *s.last_transition.lock().unwrap() = Instant::now();
        // Release any keys we held down on the remote peer
        let keys: Vec<u32> = s.held_remote_keys.lock().unwrap().drain().collect();
        for hid in keys {
            send_packet(MSG_KEY, hid as i32, 0, 0);
        }
        notify_tray_update();
    }
}

fn release_all_local_injected_keys() {
    let keys: Vec<u16> = shared()
        .held_local_injected_keys
        .lock()
        .unwrap()
        .drain()
        .collect();
    for vk in keys {
        inject_vk(vk, false);
    }
}

fn return_to_local(edge: i32, y_norm: i32) {
    force_local();
    set_active_screen(SCREEN_WIN, true);
    let (vx, vy, vw, vh) = screen_bounds();
    let y = vy + ((y_norm.clamp(0, 10000) as f64 / 10000.0) * (vh - 1) as f64) as i32;
    let x = if edge == EDGE_LEFT {
        vx + 6
    } else {
        vx + vw - 7
    };
    unsafe {
        SetCursorPos(x, y);
    }
}

// --- Input Injection (when Mac controls Windows) ---
fn inject_mouse_abs(x: i32, y: i32) {
    let (vx, vy, vw, vh) = screen_bounds();
    let ax = (((x - vx) as f64 / (vw - 1).max(1) as f64).clamp(0.0, 1.0) * 65535.0) as i32;
    let ay = (((y - vy) as f64 / (vh - 1).max(1) as f64).clamp(0.0, 1.0) * 65535.0) as i32;
    let mut inp: INPUT = unsafe { zeroed() };
    inp.r#type = INPUT_MOUSE;
    inp.u.mi = MOUSEINPUT {
        dx: ax,
        dy: ay,
        mouse_data: 0,
        dw_flags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        time: 0,
        dw_extra_info: INJECT_TAG,
    };
    unsafe {
        SendInput(1, &inp, size_of::<INPUT>() as i32);
    }
}

fn inject_mouse_btn(btn: i32, pressed: bool) {
    let (flag, data) = match (btn, pressed) {
        (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (0, false) => (MOUSEEVENTF_LEFTUP, 0),
        (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (3, true) => (MOUSEEVENTF_XDOWN, 1),
        (3, false) => (MOUSEEVENTF_XUP, 1),
        (4, true) => (MOUSEEVENTF_XDOWN, 2),
        (4, false) => (MOUSEEVENTF_XUP, 2),
        _ => return,
    };
    let mut inp: INPUT = unsafe { zeroed() };
    inp.r#type = INPUT_MOUSE;
    inp.u.mi = MOUSEINPUT {
        dx: 0,
        dy: 0,
        mouse_data: data,
        dw_flags: flag,
        time: 0,
        dw_extra_info: INJECT_TAG,
    };
    unsafe {
        SendInput(1, &inp, size_of::<INPUT>() as i32);
    }
}

fn inject_mouse_wheel(dy: i32, dx: i32) {
    if dy != 0 {
        let mut inp: INPUT = unsafe { zeroed() };
        inp.r#type = INPUT_MOUSE;
        inp.u.mi = MOUSEINPUT {
            dx: 0,
            dy: 0,
            mouse_data: dy as DWORD,
            dw_flags: MOUSEEVENTF_WHEEL,
            time: 0,
            dw_extra_info: INJECT_TAG,
        };
        unsafe {
            SendInput(1, &inp, size_of::<INPUT>() as i32);
        }
    }
    if dx != 0 {
        let mut inp: INPUT = unsafe { zeroed() };
        inp.r#type = INPUT_MOUSE;
        inp.u.mi = MOUSEINPUT {
            dx: 0,
            dy: 0,
            mouse_data: dx as DWORD,
            dw_flags: MOUSEEVENTF_HWHEEL,
            time: 0,
            dw_extra_info: INJECT_TAG,
        };
        unsafe {
            SendInput(1, &inp, size_of::<INPUT>() as i32);
        }
    }
}

fn is_extended_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0x5D | 0xA3 | 0xA5 | 0x6F
    )
}

fn inject_vk(vk: u16, pressed: bool) {
    let mut flags: DWORD = if pressed { 0 } else { KEYEVENTF_KEYUP };
    if is_extended_vk(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    let mut inp: INPUT = unsafe { zeroed() };
    inp.r#type = INPUT_KEYBOARD;
    inp.u.ki = KEYBDINPUT {
        w_vk: vk,
        w_scan: 0,
        dw_flags: flags,
        time: 0,
        dw_extra_info: INJECT_TAG,
    };
    unsafe {
        SendInput(1, &inp, size_of::<INPUT>() as i32);
    }
}

// --- USB HID Usage Page 0x07 <-> Windows VK Mapping ---
fn vk_to_hid(vk: u32, extended: bool) -> Option<u32> {
    let swap = shared().swap_cmd_ctrl.load(Ordering::Relaxed);
    match vk {
        0x41..=0x5A => Some(0x04 + (vk - 0x41)), // A-Z
        0x31..=0x39 => Some(0x1E + (vk - 0x31)), // 1-9
        0x30 => Some(0x27),                      // 0
        0x0D => Some(if extended { 0x58 } else { 0x28 }), // Enter
        0x1B => Some(0x29),                      // Esc
        0x08 => Some(0x2A),                      // Backspace
        0x09 => Some(0x2B),                      // Tab
        0x20 => Some(0x2C),                      // Space
        0xBD => Some(0x2D),                      // - _
        0xBB => Some(0x2E),                      // = +
        0xDB => Some(0x2F),                      // [ {
        0xDD => Some(0x30),                      // ] }
        0xDC => Some(0x31),                      // \ |
        0xBA => Some(0x33),                      // ; :
        0xDE => Some(0x34),                      // ' "
        0xC0 => Some(0x35),                      // ` ~
        0xBC => Some(0x36),                      // , <
        0xBE => Some(0x37),                      // . >
        0xBF => Some(0x38),                      // / ?
        0x14 => Some(0x39),                      // CapsLock
        0x70..=0x7B => Some(0x3A + (vk - 0x70)), // F1-F12
        0x2C => Some(0x46),                      // PrintScreen
        0x91 => Some(0x47),                      // ScrollLock
        0x13 => Some(0x48),                      // Pause
        0x2D => Some(0x49),                      // Insert
        0x24 => Some(0x4A),                      // Home
        0x21 => Some(0x4B),                      // PageUp
        0x2E => Some(0x4C),                      // Delete
        0x23 => Some(0x4D),                      // End
        0x22 => Some(0x4E),                      // PageDown
        0x27 => Some(0x4F),                      // Right
        0x25 => Some(0x50),                      // Left
        0x28 => Some(0x51),                      // Down
        0x26 => Some(0x52),                      // Up
        0x90 => Some(0x53),                      // NumLock
        0x6F => Some(0x54),                      // KP /
        0x6A => Some(0x55),                      // KP *
        0x6D => Some(0x56),                      // KP -
        0x6B => Some(0x57),                      // KP +
        0x61..=0x69 => Some(0x59 + (vk - 0x61)), // KP 1-9
        0x60 => Some(0x62),                      // KP 0
        0x6E => Some(0x63),                      // KP .
        0xA2 => Some(if swap { 0xE3 } else { 0xE0 }), // LCtrl
        0xA0 => Some(0xE1),                      // LShift
        0xA4 => Some(0xE2),                      // LAlt
        0x5B => Some(if swap { 0xE0 } else { 0xE3 }), // LWin
        0xA3 => Some(if swap { 0xE7 } else { 0xE4 }), // RCtrl
        0xA1 => Some(0xE5),                      // RShift
        0xA5 => Some(0xE6),                      // RAlt
        0x5C => Some(if swap { 0xE4 } else { 0xE7 }), // RWin
        _ => None,
    }
}

fn hid_to_vk(hid: u32) -> Option<u16> {
    let swap = shared().swap_cmd_ctrl.load(Ordering::Relaxed);
    match hid {
        0x04..=0x1D => Some((0x41 + (hid - 0x04)) as u16), // A-Z
        0x1E..=0x26 => Some((0x31 + (hid - 0x1E)) as u16), // 1-9
        0x27 => Some(0x30),
        0x28 | 0x58 => Some(0x0D),
        0x29 => Some(0x1B),
        0x2A => Some(0x08),
        0x2B => Some(0x09),
        0x2C => Some(0x20),
        0x2D => Some(0xBD),
        0x2E => Some(0xBB),
        0x2F => Some(0xDB),
        0x30 => Some(0xDD),
        0x31 => Some(0xDC),
        0x33 => Some(0xBA),
        0x34 => Some(0xDE),
        0x35 => Some(0xC0),
        0x36 => Some(0xBC),
        0x37 => Some(0xBE),
        0x38 => Some(0xBF),
        0x39 => Some(0x14),
        0x3A..=0x45 => Some((0x70 + (hid - 0x3A)) as u16),
        0x46 => Some(0x2C),
        0x47 => Some(0x91),
        0x48 => Some(0x13),
        0x49 => Some(0x2D),
        0x4A => Some(0x24),
        0x4B => Some(0x21),
        0x4C => Some(0x2E),
        0x4D => Some(0x23),
        0x4E => Some(0x22),
        0x4F => Some(0x27),
        0x50 => Some(0x25),
        0x51 => Some(0x28),
        0x52 => Some(0x26),
        0x53 => Some(0x90),
        0x54 => Some(0x6F),
        0x55 => Some(0x6A),
        0x56 => Some(0x6D),
        0x57 => Some(0x6B),
        0x59..=0x61 => Some((0x61 + (hid - 0x59)) as u16),
        0x62 => Some(0x60),
        0x63 => Some(0x6E),
        0xE0 => Some(if swap { 0x5B } else { 0xA2 }),
        0xE1 => Some(0xA0),
        0xE2 => Some(0xA4),
        0xE3 => Some(if swap { 0xA2 } else { 0x5B }),
        0xE4 => Some(if swap { 0x5C } else { 0xA3 }),
        0xE5 => Some(0xA1),
        0xE6 => Some(0xA5),
        0xE7 => Some(if swap { 0xA3 } else { 0x5C }),
        _ => None,
    }
}

// --- Network Receive Loop (Handles Incoming Messages from Peer) ---
fn handle_incoming(msg_type: u8, arg1: i32, arg2: i32, _arg3: i32) {
    let s = shared();
    match msg_type {
        MSG_ENTER => {
            // Peer wants to control Windows!
            if s.paused.load(Ordering::SeqCst) {
                send_packet(MSG_RECLAIM, 0, 0, 0);
                return;
            }
            force_local();
            s.receiving_remote.store(true, Ordering::SeqCst);
            set_active_screen(SCREEN_WIN, false);
            let (vx, vy, vw, vh) = screen_bounds();
            let x = if arg1 == EDGE_LEFT {
                vx + 4
            } else {
                vx + vw - 5
            };
            let y = vy + ((arg2.clamp(0, 10000) as f64 / 10000.0) * (vh - 1) as f64) as i32;
            *s.remote_cursor_x.lock().unwrap() = x as f64;
            *s.remote_cursor_y.lock().unwrap() = y as f64;
            inject_mouse_abs(x, y);
            notify_tray_update();
        }
        MSG_LEAVE => {
            // Peer pushed cursor back across the shared edge to us
            return_to_local(s.peer_edge, arg2);
        }
        MSG_RECLAIM => {
            // Peer's user touched their physical mouse/KB -> immediately release remote!
            force_local();
        }
        MSG_MOUSE_MOVE => {
            if !s.receiving_remote.load(Ordering::SeqCst) {
                return;
            }
            let (vx, vy, vw, vh) = screen_bounds();
            let mut rx = s.remote_cursor_x.lock().unwrap();
            let mut ry = s.remote_cursor_y.lock().unwrap();
            let nx = *rx + arg1 as f64;
            let ny = (*ry + arg2 as f64).clamp(vy as f64, (vy + vh - 1) as f64);

            // Did remote cursor push past our peer_edge back toward peer?
            let hit_return_edge = if s.peer_edge == EDGE_LEFT {
                nx < vx as f64 - 2.0
            } else {
                nx > (vx + vw - 1) as f64 + 2.0
            };

            if hit_return_edge {
                s.receiving_remote.store(false, Ordering::SeqCst);
                release_all_local_injected_keys();
                let y_norm = (((ny - vy as f64) / vh as f64).clamp(0.0, 1.0) * 10000.0) as i32;
                let peer_edge = if s.peer_edge == EDGE_LEFT {
                    EDGE_RIGHT
                } else {
                    EDGE_LEFT
                };
                send_packet(MSG_LEAVE, peer_edge, y_norm, 0);
                notify_tray_update();
                return;
            }

            *rx = nx.clamp(vx as f64, (vx + vw - 1) as f64);
            *ry = ny;
            inject_mouse_abs(*rx as i32, *ry as i32);
        }
        MSG_MOUSE_BTN => {
            if s.receiving_remote.load(Ordering::SeqCst) {
                inject_mouse_btn(arg1, arg2 != 0);
            }
        }
        MSG_MOUSE_WHEEL => {
            if s.receiving_remote.load(Ordering::SeqCst) {
                // arg1 = vertical wheel (Windows uses 120 per notch), arg2 = horizontal
                inject_mouse_wheel(arg1, arg2);
            }
        }
        MSG_KEY => {
            if !s.paused.load(Ordering::SeqCst) {
                if let Some(vk) = hid_to_vk(arg1 as u32) {
                    let pressed = arg2 != 0;
                    if pressed {
                        s.held_local_injected_keys.lock().unwrap().insert(vk);
                    } else {
                        s.held_local_injected_keys.lock().unwrap().remove(&vk);
                    }
                    inject_vk(vk, pressed);
                }
            }
        }
        MSG_CONFIG => {
            match arg1 {
                CFG_CROSS_DEVICE => s.cross_device_mode.store(arg2 != 0, Ordering::SeqCst),
                CFG_MAC_KB_ROUTE => s.mac_kb_route.store((arg2 & 3) as u8, Ordering::SeqCst),
                CFG_WIN_KB_ROUTE => s.win_kb_route.store((arg2 & 3) as u8, Ordering::SeqCst),
                CFG_SWAP_MODS => s.swap_cmd_ctrl.store(arg2 != 0, Ordering::SeqCst),
                CFG_NATURAL_SCROLL => s.natural_scroll.store(arg2 != 0, Ordering::SeqCst),
                CFG_PAUSED => {
                    s.paused.store(arg2 != 0, Ordering::SeqCst);
                    if arg2 != 0 {
                        force_local();
                    }
                }
                CFG_MAC_AX_TRUSTED => {
                    s.mac_ax_trusted.store(arg2 != 0, Ordering::SeqCst);
                }
                CFG_ACTIVE_SCREEN => {
                    let scr = if arg2 != 0 { SCREEN_MAC } else { SCREEN_WIN };
                    s.active_screen.store(scr, Ordering::SeqCst);
                }
                _ => {}
            }
            notify_tray_update();
        }
        MSG_PING => {
            send_packet(MSG_PONG, 0, 0, 0);
        }
        MSG_PONG => {}
        _ => {}
    }
}

fn run_tcp_session(mut stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(6)));
    let writer = match stream.try_clone() {
        Ok(w) => w,
        Err(_) => return,
    };

    {
        let mut guard = shared().tx.lock().unwrap();
        *guard = Some(writer);
    }
    shared().connected.store(true, Ordering::SeqCst);
    // Sync current cross-device config to Mac upon connect
    send_packet(MSG_CONFIG, CFG_CROSS_DEVICE, if shared().cross_device_mode.load(Ordering::SeqCst) { 1 } else { 0 }, 0);
    send_packet(MSG_CONFIG, CFG_MAC_KB_ROUTE, shared().mac_kb_route.load(Ordering::SeqCst) as i32, 0);
    send_packet(MSG_CONFIG, CFG_SWAP_MODS, if shared().swap_cmd_ctrl.load(Ordering::SeqCst) { 1 } else { 0 }, 0);
    send_packet(MSG_CONFIG, CFG_NATURAL_SCROLL, if shared().natural_scroll.load(Ordering::SeqCst) { 1 } else { 0 }, 0);
    send_packet(MSG_CONFIG, CFG_ACTIVE_SCREEN, shared().active_screen.load(Ordering::SeqCst) as i32, 0);
    notify_tray_update();

    let mut buf = [0u8; 16];
    loop {
        match stream.read_exact(&mut buf) {
            Ok(()) => {
                let msg_type = buf[0];
                let arg1 = i32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let arg2 = i32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
                let arg3 = i32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
                handle_incoming(msg_type, arg1, arg2, arg3);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {
                send_packet(MSG_PING, 0, 0, 0);
            }
            Err(_) => break,
        }
    }

    {
        let mut guard = shared().tx.lock().unwrap();
        *guard = None;
    }
    shared().connected.store(false, Ordering::SeqCst);
    shared().receiving_remote.store(false, Ordering::SeqCst);
    release_all_local_injected_keys();
    force_local();
    notify_tray_update();
}

// --- Low-Level Hooks & Raw Input ---
unsafe extern "system" fn mouse_hook_proc(code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(null_mut(), code, w_param, l_param);
    }
    let info = &*(l_param as *const MSLLHOOKSTRUCT);
    let is_injected = (info.flags & LLMHF_INJECTED) != 0 || info.dw_extra_info == INJECT_TAG;
    if is_injected {
        return CallNextHookEx(null_mut(), code, w_param, l_param);
    }

    let s = shared();

    // Instant Physical Reclaim: if Mac was controlling Windows and user uses Windows mouse
    if s.receiving_remote.load(Ordering::SeqCst) {
        s.receiving_remote.store(false, Ordering::SeqCst);
        release_all_local_injected_keys();
        send_packet(MSG_RECLAIM, 0, 0, 0);
        set_active_screen(SCREEN_WIN, true);
        notify_tray_update();
        return CallNextHookEx(null_mut(), code, w_param, l_param);
    }

    if s.state.load(Ordering::SeqCst) == STATE_LOCAL && s.connected.load(Ordering::SeqCst) {
        set_active_screen(SCREEN_WIN, true);
    }

    if s.state.load(Ordering::SeqCst) == STATE_REMOTE {
        let msg = w_param as UINT;
        match msg {
            WM_MOUSEMOVE => {
                // If Raw Input is active, WM_INPUT accumulates deltas; otherwise fallback to WH_MOUSE_LL!
                if !s.raw_input_seen.load(Ordering::Relaxed) {
                    let dx = info.pt.x - s.park_x.load(Ordering::Relaxed);
                    let dy = info.pt.y - s.park_y.load(Ordering::Relaxed);
                    if dx != 0 || dy != 0 {
                        s.pending_dx.fetch_add(dx, Ordering::Relaxed);
                        s.pending_dy.fetch_add(dy, Ordering::Relaxed);
                    }
                }
                return 1;
            }
            WM_LBUTTONDOWN => {
                flush_pending_mouse_move();
                send_packet(MSG_MOUSE_BTN, 0, 1, 0);
                return 1;
            }
            WM_LBUTTONUP => {
                flush_pending_mouse_move();
                send_packet(MSG_MOUSE_BTN, 0, 0, 0);
                return 1;
            }
            WM_RBUTTONDOWN => {
                flush_pending_mouse_move();
                send_packet(MSG_MOUSE_BTN, 1, 1, 0);
                return 1;
            }
            WM_RBUTTONUP => {
                flush_pending_mouse_move();
                send_packet(MSG_MOUSE_BTN, 1, 0, 0);
                return 1;
            }
            WM_MBUTTONDOWN => {
                send_packet(MSG_MOUSE_BTN, 2, 1, 0);
                return 1;
            }
            WM_MBUTTONUP => {
                send_packet(MSG_MOUSE_BTN, 2, 0, 0);
                return 1;
            }
            WM_XBUTTONDOWN => {
                let xbtn = ((info.mouse_data >> 16) & 0xFFFF) as i32;
                send_packet(MSG_MOUSE_BTN, if xbtn == 1 { 3 } else { 4 }, 1, 0);
                return 1;
            }
            WM_XBUTTONUP => {
                let xbtn = ((info.mouse_data >> 16) & 0xFFFF) as i32;
                send_packet(MSG_MOUSE_BTN, if xbtn == 1 { 3 } else { 4 }, 0, 0);
                return 1;
            }
            WM_MOUSEWHEEL => {
                let delta = ((info.mouse_data >> 16) as i16) as i32;
                send_packet(MSG_MOUSE_WHEEL, delta, 0, 0);
                return 1;
            }
            WM_MOUSEHWHEEL => {
                let delta = ((info.mouse_data >> 16) as i16) as i32;
                send_packet(MSG_MOUSE_WHEEL, 0, delta, 0);
                return 1;
            }
            _ => return 1,
        }
    }

    // In LOCAL state: detect edge crossing directly in WH_MOUSE_LL (unclamped info.pt.x!)
    if w_param as UINT == WM_MOUSEMOVE
        && s.connected.load(Ordering::SeqCst)
        && !s.paused.load(Ordering::SeqCst)
        && s.last_transition.lock().unwrap().elapsed() >= Duration::from_millis(120)
    {
        let (vx, _vy, vw, _vh) = screen_bounds();
        let hit = if s.peer_edge == EDGE_LEFT {
            info.pt.x <= vx
        } else {
            info.pt.x >= vx + vw - 1
        };
        if hit {
            let accum = s.edge_push_accum.fetch_add(1, Ordering::SeqCst) + 1;
            if accum >= 2 {
                enter_remote(info.pt.y);
                return 1;
            }
        } else {
            s.edge_push_accum.store(0, Ordering::SeqCst);
        }
    }

    CallNextHookEx(null_mut(), code, w_param, l_param)
}

unsafe extern "system" fn kb_hook_proc(code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(null_mut(), code, w_param, l_param);
    }
    let info = &*(l_param as *const KBDLLHOOKSTRUCT);
    let is_injected = (info.flags & LLKHF_INJECTED) != 0 || info.dw_extra_info == INJECT_TAG;
    if is_injected {
        return CallNextHookEx(null_mut(), code, w_param, l_param);
    }

    let s = shared();
    let msg = w_param as UINT;
    let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    let released = msg == WM_KEYUP || msg == WM_SYSKEYUP;

    // Emergency escape: Ctrl + Alt + Esc -> immediately return local & reset pinned keyboard
    if pressed && info.vk_code == 0x1B {
        let ctrl = (GetAsyncKeyState(0x11) as u16 & 0x8000) != 0;
        let alt = (GetAsyncKeyState(0x12) as u16 & 0x8000) != 0;
        if ctrl && alt {
            s.win_kb_route.store(KB_FOLLOW, Ordering::SeqCst);
            s.mac_kb_route.store(KB_FOLLOW, Ordering::SeqCst);
            send_packet(MSG_CONFIG, CFG_MAC_KB_ROUTE, KB_FOLLOW as i32, 0);
            force_local();
            set_active_screen(SCREEN_WIN, true);
            notify_tray_update();
            return 1;
        }
    }

    let kb_route = s.win_kb_route.load(Ordering::SeqCst);
    let follow_to_mac = s.state.load(Ordering::SeqCst) == STATE_REMOTE
        || (s.cross_device_mode.load(Ordering::SeqCst) && s.active_screen.load(Ordering::SeqCst) == SCREEN_MAC);
    let send_to_peer = s.connected.load(Ordering::SeqCst)
        && !s.paused.load(Ordering::SeqCst)
        && (kb_route == KB_PEER || (kb_route == KB_FOLLOW && follow_to_mac));

    if send_to_peer {
        if pressed || released {
            let extended = (info.flags & LLKHF_EXTENDED) != 0;
            if let Some(hid) = vk_to_hid(info.vk_code, extended) {
                if pressed {
                    s.held_remote_keys.lock().unwrap().insert(hid);
                } else {
                    s.held_remote_keys.lock().unwrap().remove(&hid);
                }
                send_packet(MSG_KEY, hid as i32, if pressed { 1 } else { 0 }, 0);
            }
        }
        return 1;
    }

    // If Cross-Device Mode is OFF, local keyboard press reclaims remote pointer;
    // when Cross-Device Mode is ON (default), local keyboard types locally WITHOUT kicking Mac's pointer!
    if !s.cross_device_mode.load(Ordering::SeqCst) && s.receiving_remote.load(Ordering::SeqCst) {
        s.receiving_remote.store(false, Ordering::SeqCst);
        release_all_local_injected_keys();
        send_packet(MSG_RECLAIM, 0, 0, 0);
        notify_tray_update();
    }

    CallNextHookEx(null_mut(), code, w_param, l_param)
}

fn handle_raw_mouse(l_param: LPARAM) {
    let mut raw_buf = [0u64; 16]; // 128-byte aligned buffer for any RAWINPUT size
    let mut size = (raw_buf.len() * size_of::<u64>()) as UINT;
    let res = unsafe {
        GetRawInputData(
            l_param as HANDLE,
            RID_INPUT,
            raw_buf.as_mut_ptr() as *mut c_void,
            &mut size,
            size_of::<RAWINPUTHEADER>() as UINT,
        )
    };
    if res == u32::MAX || (size as usize) < size_of::<RAWINPUT_MOUSE>() {
        return;
    }
    let raw = unsafe { &*(raw_buf.as_ptr() as *const RAWINPUT_MOUSE) };
    if raw.header.dw_type != RIM_TYPEMOUSE {
        return;
    }
    // Ignore software-injected mouse events (hDevice == NULL)
    if raw.header.h_device.is_null() {
        return;
    }
    if (raw.mouse.us_flags & MOUSE_MOVE_ABSOLUTE) != 0 {
        return;
    }

    let dx = raw.mouse.l_last_x;
    let dy = raw.mouse.l_last_y;
    if dx == 0 && dy == 0 {
        return;
    }

    let s = shared();
    s.raw_input_seen.store(true, Ordering::Relaxed);

    // Instant Physical Reclaim if Mac was controlling Windows
    if s.receiving_remote.load(Ordering::SeqCst) {
        s.receiving_remote.store(false, Ordering::SeqCst);
        release_all_local_injected_keys();
        send_packet(MSG_RECLAIM, 0, 0, 0);
        notify_tray_update();
        return;
    }

    if s.state.load(Ordering::SeqCst) == STATE_REMOTE {
        s.pending_dx.fetch_add(dx, Ordering::Relaxed);
        s.pending_dy.fetch_add(dy, Ordering::Relaxed);
        return;
    }

    // In LOCAL state: detect pushing past the peer edge!
    if !s.connected.load(Ordering::SeqCst) || s.paused.load(Ordering::SeqCst) {
        return;
    }
    if s.last_transition.lock().unwrap().elapsed() < Duration::from_millis(120) {
        return;
    }

    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut pt);
    }
    let (vx, _vy, vw, _vh) = screen_bounds();
    let pushing_into_peer = if s.peer_edge == EDGE_LEFT {
        pt.x <= vx + 1 && dx < 0
    } else {
        pt.x >= vx + vw - 2 && dx > 0
    };

    if pushing_into_peer {
        let accum = s.edge_push_accum.fetch_add(dx.abs(), Ordering::SeqCst) + dx.abs();
        if accum >= 4 {
            enter_remote(pt.y);
        }
    } else {
        s.edge_push_accum.store(0, Ordering::SeqCst);
    }
}

// --- Tray Icon & Window Proc ---
fn update_tray_icon(hwnd: HWND, add: bool) {
    let s = shared();
    let conn = s.connected.load(Ordering::SeqCst);
    let paused = s.paused.load(Ordering::SeqCst);
    let st = s.state.load(Ordering::SeqCst);
    let recv = s.receiving_remote.load(Ordering::SeqCst);

    let tip_str = if !conn {
        "Together InputBridge — 等待 Mac 连接..."
    } else if paused {
        "Together InputBridge — 已暂停"
    } else if st == STATE_REMOTE {
        "Together InputBridge — Win → Mac 控制中"
    } else if recv {
        "Together InputBridge — Mac → Win 控制中"
    } else {
        "Together InputBridge — 双向就绪 (Win ↔ Mac)"
    };

    let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
    nid.cb_size = size_of::<NOTIFYICONDATAW>() as DWORD;
    nid.hwnd = hwnd;
    nid.u_id = 1;
    nid.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.u_callback_message = WM_APP_TRAY;
    nid.h_icon = unsafe { LoadIconW(null_mut(), IDI_APPLICATION) };
    let tip_w = wide(tip_str);
    let len = tip_w.len().min(nid.sz_tip.len() - 1);
    nid.sz_tip[..len].copy_from_slice(&tip_w[..len]);

    unsafe {
        Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &nid);
    }
}

fn show_tray_menu(hwnd: HWND) {
    let s = shared();
    let conn = s.connected.load(Ordering::SeqCst);
    let paused = s.paused.load(Ordering::SeqCst);
    let swap = s.swap_cmd_ctrl.load(Ordering::SeqCst);
    let edge_label = if s.peer_edge == EDGE_LEFT {
        "Mac 在左侧 (双向 P2P)"
    } else {
        "Mac 在右侧 (双向 P2P)"
    };
    let status_label = if conn {
        format!("状态: 已连接 | {}", edge_label)
    } else {
        "状态: 等待 Mac 连接...".to_string()
    };

    unsafe {
        let menu = CreatePopupMenu();
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, wide(&status_label).as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(
            menu,
            MF_STRING | if paused { MF_CHECKED } else { 0 },
            CMD_TOGGLE_PAUSE,
            wide("暂停跨屏控制").as_ptr(),
        );
        AppendMenuW(
            menu,
            MF_STRING | if swap { MF_CHECKED } else { 0 },
            CMD_TOGGLE_SWAP_MODS,
            wide("互换 Ctrl 与 Win/Cmd 键").as_ptr(),
        );
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, CMD_QUIT, wide("退出 Together InputBridge").as_ptr());

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(menu, TPM_BOTTOMALIGN | TPM_LEFTALIGN, pt.x, pt.y, 0, hwnd, null());
        DestroyMenu(menu);
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: UINT, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    match msg {
        WM_INPUT => {
            handle_raw_mouse(l_param);
            0
        }
        WM_APP_TRAY => {
            let ev = (l_param & 0xFFFF) as UINT;
            if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP {
                show_tray_menu(hwnd);
            }
            0
        }
        WM_APP_UPDATE_TRAY => {
            update_tray_icon(hwnd, false);
            0
        }
        WM_COMMAND => {
            let id = w_param & 0xFFFF;
            match id {
                CMD_TOGGLE_PAUSE => {
                    let prev = shared().paused.fetch_xor(true, Ordering::SeqCst);
                    if !prev {
                        force_local();
                    }
                    update_tray_icon(hwnd, false);
                }
                CMD_TOGGLE_SWAP_MODS => {
                    shared().swap_cmd_ctrl.fetch_xor(true, Ordering::SeqCst);
                }
                CMD_QUIT => {
                    force_local();
                    let mut nid: NOTIFYICONDATAW = zeroed();
                    nid.cb_size = size_of::<NOTIFYICONDATAW>() as DWORD;
                    nid.hwnd = hwnd;
                    nid.u_id = 1;
                    Shell_NotifyIconW(NIM_DELETE, &nid);
                    PostQuitMessage(0);
                }
                _ => {}
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w_param, l_param),
    }
}

fn main() {
    unsafe {
        SetProcessDPIAware();
    }

    let args: Vec<String> = env::args().collect();
    let mut listen_addr = "127.0.0.1:24803".to_string();
    let mut peer_edge = EDGE_LEFT; // Default: Mac is on the LEFT of Windows
    let mut swap_mods = false;
    let mut no_tray = false;
    let mut udp_port: u16 = 0;
    let mut udp_key: Option<[u8; 32]> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--listen" if i + 1 < args.len() => {
                listen_addr = args[i + 1].clone();
                i += 2;
            }
            "--peer-edge" if i + 1 < args.len() => {
                peer_edge = if args[i + 1].eq_ignore_ascii_case("right") {
                    EDGE_RIGHT
                } else {
                    EDGE_LEFT
                };
                i += 2;
            }
            "--udp-port" if i + 1 < args.len() => {
                udp_port = args[i + 1].parse().unwrap_or(0);
                i += 2;
            }
            "--udp-key" if i + 1 < args.len() => {
                udp_key = parse_hex_key(&args[i + 1]);
                i += 2;
            }
            "--swap-cmd-ctrl" => {
                swap_mods = true;
                i += 1;
            }
            "--no-tray" => {
                no_tray = true;
                i += 1;
            }
            _ => i += 1,
        }
    }

    let state = Arc::new(Shared {
        peer_edge,
        state: AtomicU8::new(STATE_LOCAL),
        connected: AtomicBool::new(false),
        paused: AtomicBool::new(false),
        receiving_remote: AtomicBool::new(false),
        active_screen: AtomicU8::new(SCREEN_WIN),
        cross_device_mode: AtomicBool::new(true),
        win_kb_route: AtomicU8::new(KB_FOLLOW),
        mac_kb_route: AtomicU8::new(KB_FOLLOW),
        swap_cmd_ctrl: AtomicBool::new(swap_mods),
        natural_scroll: AtomicBool::new(false),
        mac_ax_trusted: AtomicBool::new(true),
        raw_input_seen: AtomicBool::new(false),
        hwnd_ptr: Mutex::new(0),
        tx: Mutex::new(None),
        udp_sock: Mutex::new(None),
        udp_peer: Mutex::new(None),
        udp_key: Mutex::new(udp_key),
        udp_active: AtomicBool::new(false),
        udp_tx_seq: AtomicU32::new(1),
        pending_dx: AtomicI32::new(0),
        pending_dy: AtomicI32::new(0),
        held_remote_keys: Mutex::new(HashSet::new()),
        held_local_injected_keys: Mutex::new(HashSet::new()),
        remote_cursor_x: Mutex::new(0.0),
        remote_cursor_y: Mutex::new(0.0),
        edge_push_accum: AtomicI32::new(0),
        last_transition: Mutex::new(Instant::now()),
        park_x: AtomicI32::new(0),
        park_y: AtomicI32::new(0),
    });
    let _ = SHARED.set(state);

    // 200Hz (5ms) Mouse Delta Coalescer: turns 1000Hz gaming mouse bursts into silky 200Hz packets!
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_millis(5));
            if shared().state.load(Ordering::Relaxed) == STATE_REMOTE {
                flush_pending_mouse_move();
            }
        }
    });

    // TCP listener thread (symmetric P2P once accepted)
    let addr_clone = listen_addr.clone();
    thread::spawn(move || {
        let listener = match TcpListener::bind(&addr_clone) {
            Ok(l) => l,
            Err(_) => return,
        };
        for conn in listener.incoming() {
            if let Ok(stream) = conn {
                run_tcp_session(stream);
            }
        }
    });

    // Optional Native Encrypted UDP Fast Path listener (port 24806)
    if udp_port > 0 && udp_key.is_some() {
        let key_val = udp_key.unwrap();
        if let Ok(sock) = UdpSocket::bind(format!("0.0.0.0:{udp_port}")) {
            if let Ok(rx_sock) = sock.try_clone() {
                *shared().udp_sock.lock().unwrap() = Some(sock);
                thread::spawn(move || {
                    let mut pkt = [0u8; 28];
                    let mut last_seq: u32 = 0;
                    loop {
                        if let Ok((n, src)) = rx_sock.recv_from(&mut pkt) {
                            if n != 28 {
                                continue;
                            }
                            if let Some((seq, plain)) = udp_decrypt_frame(&key_val, 2, &pkt) { // dir=2 (Mac -> Win)
                                let msg_type = plain[0];
                                if msg_type == MSG_UDP_HELLO {
                                    *shared().udp_peer.lock().unwrap() = Some(src);
                                    shared().udp_active.store(true, Ordering::SeqCst);
                                    let mut ack = [0u8; 16];
                                    ack[0] = MSG_UDP_ACK;
                                    let tx_s = shared().udp_tx_seq.fetch_add(1, Ordering::Relaxed);
                                    let enc = udp_encrypt_frame(&key_val, 1, tx_s, &ack);
                                    let _ = rx_sock.send_to(&enc, src);
                                    continue;
                                }
                                // Drop stale out-of-order mouse packets (keep sequence monotonic)
                                if seq.wrapping_sub(last_seq) > 0x8000_0000 {
                                    continue;
                                }
                                last_seq = seq;
                                let arg1 = i32::from_le_bytes([plain[4], plain[5], plain[6], plain[7]]);
                                let arg2 = i32::from_le_bytes([plain[8], plain[9], plain[10], plain[11]]);
                                let arg3 = i32::from_le_bytes([plain[12], plain[13], plain[14], plain[15]]);
                                handle_incoming(msg_type, arg1, arg2, arg3);
                            }
                        }
                    }
                });
            }
        }
    }

    // Local control API server on 127.0.0.1:24804 for Together Hub UI
    thread::spawn(move || {
        let listener = match TcpListener::bind("127.0.0.1:24804") {
            Ok(l) => l,
            Err(_) => return,
        };
        for conn in listener.incoming() {
            if let Ok(mut stream) = conn {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 512];
                if let Ok(n) = stream.read(&mut buf) {
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let s = shared();
                    for line in req.lines() {
                        let line = line.trim();
                        if let Some(val) = line.strip_prefix("SET cross_device=") {
                            let b = val == "1" || val == "true";
                            s.cross_device_mode.store(b, Ordering::SeqCst);
                            send_packet(MSG_CONFIG, CFG_CROSS_DEVICE, if b { 1 } else { 0 }, 0);
                        } else if let Some(val) = line.strip_prefix("SET win_kb=") {
                            let v: u8 = val.parse().unwrap_or(0).min(2);
                            s.win_kb_route.store(v, Ordering::SeqCst);
                        } else if let Some(val) = line.strip_prefix("SET mac_kb=") {
                            let v: u8 = val.parse().unwrap_or(0).min(2);
                            s.mac_kb_route.store(v, Ordering::SeqCst);
                            send_packet(MSG_CONFIG, CFG_MAC_KB_ROUTE, v as i32, 0);
                        } else if let Some(val) = line.strip_prefix("SET swap_mods=") {
                            let b = val == "1" || val == "true";
                            s.swap_cmd_ctrl.store(b, Ordering::SeqCst);
                            send_packet(MSG_CONFIG, CFG_SWAP_MODS, if b { 1 } else { 0 }, 0);
                        } else if let Some(val) = line.strip_prefix("SET natural_scroll=") {
                            let b = val == "1" || val == "true";
                            s.natural_scroll.store(b, Ordering::SeqCst);
                            send_packet(MSG_CONFIG, CFG_NATURAL_SCROLL, if b { 1 } else { 0 }, 0);
                        } else if let Some(val) = line.strip_prefix("SET paused=") {
                            let b = val == "1" || val == "true";
                            s.paused.store(b, Ordering::SeqCst);
                            if b {
                                force_local();
                            }
                            send_packet(MSG_CONFIG, CFG_PAUSED, if b { 1 } else { 0 }, 0);
                        }
                    }
                    notify_tray_update();
                    let ptr_state = if s.state.load(Ordering::SeqCst) == STATE_REMOTE {
                        "win_to_mac"
                    } else if s.receiving_remote.load(Ordering::SeqCst) {
                        "mac_to_win"
                    } else {
                        "idle"
                    };
                    let resp = format!(
                        "{{\"connected\":{},\"paused\":{},\"pointer\":\"{}\",\"peer_edge\":\"{}\",\"cross_device\":{},\"win_kb\":{},\"mac_kb\":{},\"swap_mods\":{},\"natural_scroll\":{},\"mac_ax_trusted\":{},\"udp_active\":{}}}\n",
                        s.connected.load(Ordering::SeqCst),
                        s.paused.load(Ordering::SeqCst),
                        ptr_state,
                        if s.peer_edge == EDGE_LEFT { "left" } else { "right" },
                        s.cross_device_mode.load(Ordering::SeqCst),
                        s.win_kb_route.load(Ordering::SeqCst),
                        s.mac_kb_route.load(Ordering::SeqCst),
                        s.swap_cmd_ctrl.load(Ordering::SeqCst),
                        s.natural_scroll.load(Ordering::SeqCst),
                        s.mac_ax_trusted.load(Ordering::SeqCst),
                        s.udp_active.load(Ordering::SeqCst),
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        }
    });

    // Create message window + Tray + Raw Input + Hooks on main thread
    unsafe {
        let hinst = GetModuleHandleW(null());
        let cls_name = wide("TogetherInputBridgeWnd");
        let wc = WNDCLASSW {
            style: 0,
            lpfn_wnd_proc: Some(wnd_proc),
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinst,
            h_icon: null_mut(),
            h_cursor: null_mut(),
            h_br_background: null_mut(),
            lpsz_menu_name: null(),
            lpsz_class_name: cls_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            cls_name.as_ptr(),
            wide("Together InputBridge").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinst,
            null_mut(),
        );
        *shared().hwnd_ptr.lock().unwrap() = if no_tray { 0 } else { hwnd as usize };
        if !no_tray {
            update_tray_icon(hwnd, true);
        }

        // Register Raw Mouse Input (RIDEV_INPUTSINK receives deltas even in background!)
        let rid = RAWINPUTDEVICE {
            us_usage_page: 0x01, // Generic Desktop Controls
            us_usage: 0x02,      // Mouse
            dw_flags: RIDEV_INPUTSINK,
            hwnd_target: hwnd,
        };
        RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as UINT);

        let h_mouse = SetWindowsHookExW(WH_MOUSE_LL, mouse_hook_proc, hinst, 0);
        let h_kb = SetWindowsHookExW(WH_KEYBOARD_LL, kb_hook_proc, hinst, 0);

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if !h_mouse.is_null() {
            UnhookWindowsHookEx(h_mouse);
        }
        if !h_kb.is_null() {
            UnhookWindowsHookEx(h_kb);
        }
    }
}

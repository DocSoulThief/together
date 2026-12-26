// Together WinAudioBridge v2.0 (Zero-dependency Rust + Win32 Tray + Multi-Device Hot-Switch)
// - TCP 127.0.0.1:24801 : 48kHz 16-bit Stereo PCM audio receiver
// - TCP 127.0.0.1:24802 : Bidirectional line-based control channel synced with MacAudioBridge
// - Windows System Tray : Switch routing mode (Both / Win Only / Mac Only), Windows output device, and Mac output device
#![windows_subsystem = "windows"]

use std::ffi::c_void;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::ptr;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

// ==================== WinMM Audio FFI ====================
#[repr(C)]
struct WaveFormatEx {
    w_format_tag: u16,
    n_channels: u16,
    n_samples_per_sec: u32,
    n_avg_bytes_per_sec: u32,
    n_block_align: u16,
    w_bits_per_sample: u16,
    cb_size: u16,
}

#[repr(C)]
struct WaveHdr {
    lp_data: *mut u8,
    dw_buffer_length: u32,
    dw_bytes_recorded: u32,
    dw_user: usize,
    dw_flags: u32,
    dw_loops: u32,
    lp_next: *mut WaveHdr,
    reserved: usize,
}

#[repr(C)]
struct WaveOutCapsW {
    w_mid: u16,
    w_pid: u16,
    v_driver_version: u32,
    sz_pname: [u16; 32],
    dw_formats: u32,
    w_channels: u16,
    w_reserved1: u16,
    dw_support: u32,
}

type HWaveOut = *mut c_void;
const WAVE_MAPPER: u32 = 0xFFFF_FFFF;
const WAVE_FORMAT_PCM: u16 = 1;
const WHDR_DONE: u32 = 0x0000_0001;
const WHDR_PREPARED: u32 = 0x0000_0002;

#[link(name = "winmm")]
extern "system" {
    fn waveOutGetNumDevs() -> u32;
    fn waveOutGetDevCapsW(u_device_id: usize, pwoc: *mut WaveOutCapsW, cbwoc: u32) -> u32;
    fn waveOutOpen(
        phwo: *mut HWaveOut,
        u_device_id: u32,
        pwfx: *const WaveFormatEx,
        dw_callback: usize,
        dw_instance: usize,
        fdw_open: u32,
    ) -> u32;
    fn waveOutPrepareHeader(hwo: HWaveOut, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutUnprepareHeader(hwo: HWaveOut, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutWrite(hwo: HWaveOut, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutReset(hwo: HWaveOut) -> u32;
    fn waveOutClose(hwo: HWaveOut) -> u32;
}

// ==================== Win32 Tray & Menu FFI ====================
type HWND = *mut c_void;
type HINSTANCE = *mut c_void;
type HICON = *mut c_void;
type HMENU = *mut c_void;
type WPARAM = usize;
type LPARAM = isize;
type LRESULT = isize;

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct Msg {
    hwnd: HWND,
    message: u32,
    w_param: WPARAM,
    l_param: LPARAM,
    time: u32,
    pt: Point,
}

#[repr(C)]
struct WndClassW {
    style: u32,
    lpfn_wnd_proc: extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: HINSTANCE,
    h_icon: HICON,
    h_cursor: *mut c_void,
    hbr_background: *mut c_void,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
}

#[repr(C)]
struct NotifyIconDataW {
    cb_size: u32,
    h_wnd: HWND,
    u_id: u32,
    u_flags: u32,
    u_callback_message: u32,
    h_icon: HICON,
    sz_tip: [u16; 128],
    dw_state: u32,
    dw_state_mask: u32,
    sz_info: [u16; 256],
    u_timeout_or_version: u32,
    sz_info_title: [u16; 64],
    dw_info_flags: u32,
    guid_item: [u8; 16],
    h_balloon_icon: HICON,
}

const WM_USER: u32 = 0x0400;
const WM_TRAY: u32 = WM_USER + 1;
const WM_DESTROY: u32 = 0x0002;
const WM_COMMAND: u32 = 0x0111;
const WM_RBUTTONUP: usize = 0x0205;
const WM_LBUTTONUP: usize = 0x0202;

const NIM_ADD: u32 = 0x0000_0000;
const NIM_DELETE: u32 = 0x0000_0002;
const NIF_MESSAGE: u32 = 0x0000_0001;
const NIF_ICON: u32 = 0x0000_0002;
const NIF_TIP: u32 = 0x0000_0004;

const MF_STRING: u32 = 0x0000_0000;
const MF_GRAYED: u32 = 0x0000_0001;
const MF_CHECKED: u32 = 0x0000_0008;
const MF_SEPARATOR: u32 = 0x0000_0800;
const TPM_BOTTOMALIGN: u32 = 0x0020;
const TPM_LEFTALIGN: u32 = 0x0000;
const IDI_APPLICATION: usize = 32512;

// Menu command IDs
const CMD_MODE_BOTH: usize = 1001;
const CMD_MODE_WIN: usize = 1002;
const CMD_MODE_MAC: usize = 1003;
const CMD_EXIT: usize = 1099;
const CMD_WIN_DEV_BASE: usize = 2000; // 2000 = Default, 2001+ = dev index 0..
const CMD_MAC_DEV_BASE: usize = 3000; // 3000+ = mac device index

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(lp_module_name: *const u16) -> HINSTANCE;
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(lp_wnd_class: *const WndClassW) -> u16;
    fn CreateWindowExW(
        dw_ex_style: u32,
        lp_class_name: *const u16,
        lp_window_name: *const u16,
        dw_style: u32,
        x: i32,
        y: i32,
        n_width: i32,
        n_height: i32,
        h_wnd_parent: HWND,
        h_menu: HMENU,
        h_instance: HINSTANCE,
        lp_param: *mut c_void,
    ) -> HWND;
    fn DefWindowProcW(h_wnd: HWND, msg: u32, w_param: WPARAM, l_param: LPARAM) -> LRESULT;
    fn GetMessageW(lp_msg: *mut Msg, h_wnd: HWND, w_msg_filter_min: u32, w_msg_filter_max: u32) -> i32;
    fn TranslateMessage(lp_msg: *const Msg) -> i32;
    fn DispatchMessageW(lp_msg: *const Msg) -> LRESULT;
    fn PostQuitMessage(n_exit_code: i32);
    fn DestroyWindow(h_wnd: HWND) -> i32;
    fn LoadIconW(h_instance: HINSTANCE, lp_icon_name: *const u16) -> HICON;
    fn CreatePopupMenu() -> HMENU;
    fn AppendMenuW(h_menu: HMENU, u_flags: u32, u_id_new_item: usize, lp_new_item: *const u16) -> i32;
    fn TrackPopupMenu(h_menu: HMENU, u_flags: u32, x: i32, y: i32, n_reserved: i32, h_wnd: HWND, prc_rect: *const c_void) -> i32;
    fn DestroyMenu(h_menu: HMENU) -> i32;
    fn GetCursorPos(lp_point: *mut Point) -> i32;
    fn SetForegroundWindow(h_wnd: HWND) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(dw_message: u32, lp_data: *const NotifyIconDataW) -> i32;
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn enumerate_win_devices() -> Vec<(u32, String)> {
    let mut list = vec![(WAVE_MAPPER, "Windows 系统默认设备".to_string())];
    let n = unsafe { waveOutGetNumDevs() };
    for i in 0..n {
        let mut caps: WaveOutCapsW = unsafe { std::mem::zeroed() };
        let rc = unsafe { waveOutGetDevCapsW(i as usize, &mut caps, std::mem::size_of::<WaveOutCapsW>() as u32) };
        if rc == 0 {
            let end = caps.sz_pname.iter().position(|&c| c == 0).unwrap_or(caps.sz_pname.len());
            let name = String::from_utf16_lossy(&caps.sz_pname[..end]).trim().to_string();
            if !name.is_empty() {
                list.push((i, name));
            }
        }
    }
    list
}

// ==================== Shared Bridge State ====================
#[derive(Clone)]
struct MacDevice {
    id: u32,
    name: String,
    is_default: bool,
}

struct BridgeState {
    route_mode: String,             // "both" | "win" | "mac"
    selected_win_dev: u32,          // WAVE_MAPPER or 0..N-1
    win_dev_dirty: bool,            // signals audio playback loop to reopen waveOut
    mac_devices: Vec<MacDevice>,    // populated by Mac over control channel
    mac_connected: bool,
    ctrl_writer: Option<TcpStream>, // active TCP control socket to Mac
}

static GLOBAL_STATE: Mutex<Option<Arc<Mutex<BridgeState>>>> = Mutex::new(None);

fn get_state() -> Option<Arc<Mutex<BridgeState>>> {
    GLOBAL_STATE.lock().ok().and_then(|g| g.clone())
}

fn send_ctrl_line(st: &mut BridgeState, line: &str) {
    if let Some(ref mut w) = st.ctrl_writer {
        let msg = format!("{line}\n");
        if w.write_all(msg.as_bytes()).is_err() {
            st.ctrl_writer = None;
            st.mac_connected = false;
        } else {
            let _ = w.flush();
        }
    }
}

fn push_win_state_to_mac(st: &mut BridgeState) {
    let devs = enumerate_win_devices();
    send_ctrl_line(st, &format!("MODE {}", st.route_mode));
    let sel_i64: i64 = if st.selected_win_dev == WAVE_MAPPER { -1 } else { st.selected_win_dev as i64 };
    send_ctrl_line(st, &format!("WIN_SEL {sel_i64}"));
    send_ctrl_line(st, "WIN_DEVS_BEGIN");
    for (id, name) in devs {
        let id_i64: i64 = if id == WAVE_MAPPER { -1 } else { id as i64 };
        let clean = name.replace(['\r', '\n'], " ");
        send_ctrl_line(st, &format!("WIN_DEV {id_i64} {clean}"));
    }
    send_ctrl_line(st, "WIN_DEVS_END");
}

// ==================== Audio Receiver ====================
const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
const BITS_PER_SAMPLE: u16 = 16;
const CHUNK_BYTES: usize = 480 * 4;
const NUM_BUFS: usize = 6;

struct WavePlayer {
    hwo: HWaveOut,
    bufs: Vec<Vec<u8>>,
    hdrs: Vec<Box<WaveHdr>>,
    next: usize,
}

impl WavePlayer {
    fn open(device_id: u32) -> Result<Self, u32> {
        let fmt = WaveFormatEx {
            w_format_tag: WAVE_FORMAT_PCM,
            n_channels: CHANNELS,
            n_samples_per_sec: SAMPLE_RATE,
            n_avg_bytes_per_sec: SAMPLE_RATE * (CHANNELS as u32) * (BITS_PER_SAMPLE as u32 / 8),
            n_block_align: CHANNELS * (BITS_PER_SAMPLE / 8),
            w_bits_per_sample: BITS_PER_SAMPLE,
            cb_size: 0,
        };
        let mut hwo: HWaveOut = ptr::null_mut();
        let rc = unsafe { waveOutOpen(&mut hwo, device_id, &fmt, 0, 0, 0) };
        if rc != 0 {
            return Err(rc);
        }
        let mut bufs = Vec::with_capacity(NUM_BUFS);
        let mut hdrs = Vec::with_capacity(NUM_BUFS);
        for _ in 0..NUM_BUFS {
            let mut b = vec![0u8; CHUNK_BYTES];
            let mut h = Box::new(WaveHdr {
                lp_data: b.as_mut_ptr(),
                dw_buffer_length: CHUNK_BYTES as u32,
                dw_bytes_recorded: 0,
                dw_user: 0,
                dw_flags: 0,
                dw_loops: 0,
                lp_next: ptr::null_mut(),
                reserved: 0,
            });
            unsafe {
                waveOutPrepareHeader(hwo, &mut *h, std::mem::size_of::<WaveHdr>() as u32);
            }
            bufs.push(b);
            hdrs.push(h);
        }
        Ok(Self { hwo, bufs, hdrs, next: 0 })
    }

    fn write_chunk(&mut self, data: &[u8]) {
        let idx = self.next;
        self.next = (self.next + 1) % NUM_BUFS;
        let hdr = &mut *self.hdrs[idx];
        while (hdr.dw_flags & WHDR_PREPARED) != 0 && (hdr.dw_flags & WHDR_DONE) == 0 && hdr.dw_user != 0 {
            thread::sleep(Duration::from_millis(2));
        }
        let len = data.len().min(CHUNK_BYTES);
        self.bufs[idx][..len].copy_from_slice(&data[..len]);
        hdr.dw_buffer_length = len as u32;
        hdr.dw_flags &= !WHDR_DONE;
        hdr.dw_user = 1;
        unsafe {
            waveOutWrite(self.hwo, hdr, std::mem::size_of::<WaveHdr>() as u32);
        }
    }
}

impl Drop for WavePlayer {
    fn drop(&mut self) {
        unsafe {
            waveOutReset(self.hwo);
            for h in &mut self.hdrs {
                waveOutUnprepareHeader(self.hwo, &mut **h, std::mem::size_of::<WaveHdr>() as u32);
            }
            waveOutClose(self.hwo);
        }
    }
}

fn run_audio_server(addr: String, state: Arc<Mutex<BridgeState>>) {
    let Ok(listener) = TcpListener::bind(&addr) else { return; };
    for conn in listener.incoming() {
        let Ok(mut stream) = conn else { continue; };
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));

        let mut dev_id = {
            let mut st = state.lock().unwrap();
            st.win_dev_dirty = false;
            st.selected_win_dev
        };
        let mut player = WavePlayer::open(dev_id).or_else(|_| WavePlayer::open(WAVE_MAPPER)).ok();
        let mut buf = [0u8; CHUNK_BYTES];

        loop {
            let need_reopen = {
                let mut st = state.lock().unwrap();
                if st.win_dev_dirty {
                    st.win_dev_dirty = false;
                    dev_id = st.selected_win_dev;
                    true
                } else {
                    false
                }
            };
            if need_reopen {
                drop(player.take());
                player = WavePlayer::open(dev_id).or_else(|_| WavePlayer::open(WAVE_MAPPER)).ok();
            }

            match stream.read_exact(&mut buf) {
                Ok(()) => {
                    if let Some(ref mut p) = player {
                        p.write_chunk(&buf);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut || e.kind() == std::io::ErrorKind::WouldBlock => {
                    continue;
                }
                Err(_) => break,
            }
        }
    }
}

// ==================== Bidirectional Control Server (Port 24802) ====================
fn run_control_server(addr: String, state: Arc<Mutex<BridgeState>>) {
    let Ok(listener) = TcpListener::bind(&addr) else { return; };
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue; };
        let _ = stream.set_nodelay(true);
        let Ok(writer) = stream.try_clone() else { continue; };

        {
            let mut st = state.lock().unwrap();
            st.ctrl_writer = Some(writer);
            st.mac_connected = true;
            push_win_state_to_mac(&mut st);
        }

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let mut incoming_mac_devs: Vec<MacDevice> = Vec::new();
        let mut reading_mac_devs = false;

        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let s = line.trim();
                    if s == "MAC_DEVS_BEGIN" {
                        incoming_mac_devs.clear();
                        reading_mac_devs = true;
                    } else if s == "MAC_DEVS_END" {
                        reading_mac_devs = false;
                        let mut st = state.lock().unwrap();
                        st.mac_devices = incoming_mac_devs.clone();
                    } else if reading_mac_devs && s.starts_with("MAC_DEV ") {
                        // Format: MAC_DEV <id> <0|1> <name...>
                        let parts: Vec<&str> = s.splitn(4, ' ').collect();
                        if parts.len() == 4 {
                            if let Ok(id) = parts[1].parse::<u32>() {
                                incoming_mac_devs.push(MacDevice {
                                    id,
                                    is_default: parts[2] == "1",
                                    name: parts[3].to_string(),
                                });
                            }
                        }
                    } else if let Some(mode) = s.strip_prefix("MODE ") {
                        let m = mode.trim();
                        if matches!(m, "both" | "win" | "mac") {
                            let mut st = state.lock().unwrap();
                            st.route_mode = m.to_string();
                        }
                    } else if let Some(id_str) = s.strip_prefix("SET_WIN_DEV ") {
                        if let Ok(id_i64) = id_str.trim().parse::<i64>() {
                            let mut st = state.lock().unwrap();
                            st.selected_win_dev = if id_i64 < 0 { WAVE_MAPPER } else { id_i64 as u32 };
                            st.win_dev_dirty = true;
                            push_win_state_to_mac(&mut st);
                        }
                    } else if s == "REQ_WIN_DEVS" {
                        let mut st = state.lock().unwrap();
                        push_win_state_to_mac(&mut st);
                    }
                }
            }
        }

        let mut st = state.lock().unwrap();
        st.ctrl_writer = None;
        st.mac_connected = false;
    }
}

// ==================== Win32 System Tray UI ====================
unsafe fn show_tray_menu(hwnd: HWND) {
    let Some(state_arc) = get_state() else { return; };
    let (mode, sel_win, mac_conn, mac_devs) = {
        let st = state_arc.lock().unwrap();
        (st.route_mode.clone(), st.selected_win_dev, st.mac_connected, st.mac_devices.clone())
    };
    let win_devs = enumerate_win_devices();

    let hmenu = CreatePopupMenu();
    if hmenu.is_null() { return; }

    let add = |flags: u32, id: usize, text: &str| {
        let w = to_wide(text);
        AppendMenuW(hmenu, flags, id, w.as_ptr());
    };

    let status = if mac_conn { "Together 音频桥 · Mac 已连接" } else { "Together 音频桥 · 等待 Mac 连接" };
    add(MF_STRING | MF_GRAYED, 0, status);
    AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());

    // 1. Playback Routing Mode
    add(MF_STRING | MF_GRAYED, 0, "── 声音播放位置 ──");
    add(MF_STRING | if mode == "both" { MF_CHECKED } else { 0 }, CMD_MODE_BOTH, "Mac + Windows 同时播放");
    add(MF_STRING | if mode == "win" { MF_CHECKED } else { 0 }, CMD_MODE_WIN, "仅 Windows 播放（静音 Mac）");
    add(MF_STRING | if mode == "mac" { MF_CHECKED } else { 0 }, CMD_MODE_MAC, "仅 Mac 本地播放（暂停转发）");

    // 2. Windows Output Devices
    AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
    add(MF_STRING | MF_GRAYED, 0, "── Windows 播放设备 ──");
    for (idx, (dev_id, name)) in win_devs.iter().enumerate() {
        let checked = if *dev_id == sel_win { MF_CHECKED } else { 0 };
        add(MF_STRING | checked, CMD_WIN_DEV_BASE + idx, name);
    }

    // 3. Mac Output Devices
    AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
    add(MF_STRING | MF_GRAYED, 0, "── Mac 播放设备 ──");
    if mac_devs.is_empty() {
        add(MF_STRING | MF_GRAYED, 0, "（未获取到 Mac 设备）");
    } else {
        for (idx, d) in mac_devs.iter().enumerate() {
            let checked = if d.is_default { MF_CHECKED } else { 0 };
            add(MF_STRING | checked, CMD_MAC_DEV_BASE + idx, &d.name);
        }
    }

    AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
    add(MF_STRING, CMD_EXIT, "退出 WinAudioBridge");

    let mut pt = Point { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    TrackPopupMenu(hmenu, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, ptr::null());
    DestroyMenu(hmenu);
}

extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_TRAY => {
                let ev = (l_param as usize) & 0xFFFF;
                if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP {
                    show_tray_menu(hwnd);
                }
                0
            }
            WM_COMMAND => {
                let cmd = w_param & 0xFFFF;
                if let Some(state_arc) = get_state() {
                    if cmd == CMD_MODE_BOTH || cmd == CMD_MODE_WIN || cmd == CMD_MODE_MAC {
                        let new_mode = match cmd {
                            CMD_MODE_WIN => "win",
                            CMD_MODE_MAC => "mac",
                            _ => "both",
                        };
                        let mut st = state_arc.lock().unwrap();
                        st.route_mode = new_mode.to_string();
                        send_ctrl_line(&mut st, &format!("SET_MODE {new_mode}"));
                    } else if cmd >= CMD_WIN_DEV_BASE && cmd < CMD_MAC_DEV_BASE {
                        let idx = cmd - CMD_WIN_DEV_BASE;
                        let devs = enumerate_win_devices();
                        if let Some((dev_id, _)) = devs.get(idx) {
                            let mut st = state_arc.lock().unwrap();
                            st.selected_win_dev = *dev_id;
                            st.win_dev_dirty = true;
                            push_win_state_to_mac(&mut st);
                        }
                    } else if cmd >= CMD_MAC_DEV_BASE && cmd < CMD_MAC_DEV_BASE + 100 {
                        let idx = cmd - CMD_MAC_DEV_BASE;
                        let mut st = state_arc.lock().unwrap();
                        if let Some(dev_id) = st.mac_devices.get(idx).map(|d| d.id) {
                            send_ctrl_line(&mut st, &format!("SET_MAC_DEV {dev_id}"));
                        }
                    } else if cmd == CMD_EXIT {
                        DestroyWindow(hwnd);
                    }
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
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

fn run_hub_api_server(addr: String, state: Arc<Mutex<BridgeState>>) {
    let Ok(listener) = TcpListener::bind(&addr) else { return; };
    for conn in listener.incoming() {
        let Ok(mut stream) = conn else { continue; };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut buf = [0u8; 512];
        if let Ok(n) = stream.read(&mut buf) {
            let req = String::from_utf8_lossy(&buf[..n]);
            let mut st = state.lock().unwrap();
            for line in req.lines() {
                let line = line.trim();
                if let Some(m) = line.strip_prefix("SET mode=") {
                    if matches!(m, "both" | "win" | "mac") {
                        st.route_mode = m.to_string();
                        send_ctrl_line(&mut st, &format!("SET_MODE {m}"));
                    }
                } else if let Some(v) = line.strip_prefix("SET win_dev=") {
                    if let Ok(id_i64) = v.parse::<i64>() {
                        st.selected_win_dev = if id_i64 < 0 { WAVE_MAPPER } else { id_i64 as u32 };
                        st.win_dev_dirty = true;
                        send_ctrl_line(&mut st, &format!("WIN_SEL {id_i64}"));
                    }
                } else if let Some(v) = line.strip_prefix("SET mac_dev=") {
                    if let Ok(id) = v.parse::<u32>() {
                        for d in &mut st.mac_devices {
                            d.is_default = d.id == id;
                        }
                        send_ctrl_line(&mut st, &format!("SET_MAC_DEV {id}"));
                    }
                }
            }
            let win_devs = enumerate_win_devices();
            let win_sel_i64: i64 = if st.selected_win_dev == WAVE_MAPPER { -1 } else { st.selected_win_dev as i64 };
            let win_devs_json: Vec<String> = win_devs
                .into_iter()
                .map(|(id, name)| {
                    let id_i64: i64 = if id == WAVE_MAPPER { -1 } else { id as i64 };
                    format!("{{\"id\":{id_i64},\"name\":\"{}\"}}", json_escape(&name))
                })
                .collect();
            let mac_devs_json: Vec<String> = st
                .mac_devices
                .iter()
                .map(|d| {
                    format!(
                        "{{\"id\":{},\"name\":\"{}\",\"is_default\":{}}}",
                        d.id,
                        json_escape(&d.name),
                        d.is_default
                    )
                })
                .collect();
            let resp = format!(
                "{{\"connected\":{},\"mode\":\"{}\",\"win_sel\":{},\"win_devs\":[{}],\"mac_devs\":[{}]}}\n",
                st.mac_connected,
                json_escape(&st.route_mode),
                win_sel_i64,
                win_devs_json.join(","),
                mac_devs_json.join(",")
            );
            drop(st);
            let _ = stream.write_all(resp.as_bytes());
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let no_tray = args.iter().any(|a| a == "--no-tray");
    let pos_args: Vec<&String> = args.iter().skip(1).filter(|a| !a.starts_with("--")).collect();
    let audio_addr = pos_args.first().map(|s| (*s).clone()).unwrap_or_else(|| "127.0.0.1:24801".to_string());
    let ctrl_addr = pos_args.get(1).map(|s| (*s).clone()).unwrap_or_else(|| "127.0.0.1:24802".to_string());

    let state = Arc::new(Mutex::new(BridgeState {
        route_mode: "both".to_string(),
        selected_win_dev: WAVE_MAPPER,
        win_dev_dirty: false,
        mac_devices: Vec::new(),
        mac_connected: false,
        ctrl_writer: None,
    }));
    *GLOBAL_STATE.lock().unwrap() = Some(state.clone());

    let st_audio = state.clone();
    thread::spawn(move || run_audio_server(audio_addr, st_audio));

    let st_ctrl = state.clone();
    thread::spawn(move || run_control_server(ctrl_addr, st_ctrl));

    let st_hub = state.clone();
    thread::spawn(move || run_hub_api_server("127.0.0.1:24805".to_string(), st_hub));

    unsafe {
        let hinst = GetModuleHandleW(ptr::null());
        let cls_name = to_wide("TogetherWinAudioBridgeTray");
        let wc = WndClassW {
            style: 0,
            lpfn_wnd_proc: wnd_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinst,
            h_icon: ptr::null_mut(),
            h_cursor: ptr::null_mut(),
            hbr_background: ptr::null_mut(),
            lpsz_menu_name: ptr::null(),
            lpsz_class_name: cls_name.as_ptr(),
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            cls_name.as_ptr(),
            cls_name.as_ptr(),
            0,
            0, 0, 0, 0,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        );

        if !no_tray {
            let mut nid: NotifyIconDataW = std::mem::zeroed();
            nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
            nid.h_wnd = hwnd;
            nid.u_id = 1;
            nid.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.u_callback_message = WM_TRAY;
            nid.h_icon = LoadIconW(ptr::null_mut(), IDI_APPLICATION as *const u16);
            let tip = to_wide("Together AudioBridge");
            let copy_len = tip.len().min(nid.sz_tip.len());
            nid.sz_tip[..copy_len].copy_from_slice(&tip[..copy_len]);
            Shell_NotifyIconW(NIM_ADD, &nid);
        }

        let mut msg: Msg = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if !no_tray {
            let mut nid: NotifyIconDataW = std::mem::zeroed();
            nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
            nid.h_wnd = hwnd;
            nid.u_id = 1;
            Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }
}

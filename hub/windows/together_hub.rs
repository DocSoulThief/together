// Together v4.0 — Unified Control Hub & Local Web UI Server (Zero external crates)
// Serves the Together Dashboard UI on http://127.0.0.1:24880 and orchestrates:
//   - Link detection (1Gbps direct Ethernet mac-eth vs Wi-Fi mac) + RTT measurement
//   - Symmetric P2P InputBridge v3.1 (Cross-Device Split, Win/Mac KB routing, pointer state)
//   - Lossless 48kHz AudioBridge v2.1 (Mode + Win/Mac device enumeration & live switching)
//   - One-click Start / Stop / Restart of all tunnels & peers

#![windows_subsystem = "windows"]

use std::env;
use std::ffi::c_void;
use std::fs;
use std::io::{Read, Write};
use std::mem::{size_of, zeroed};
use std::net::{TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const INDEX_HTML_FALLBACK: &str = include_str!("../web/index.html");

struct HubState {
    root_dir: PathBuf,
    mac_edge: String, // "left" or "right"
    link_target: String,
    link_rtt_ms: i64,
    last_action: String,
}

fn query_local_tcp(addr: &str, cmd: &str) -> Option<String> {
    let mut stream = TcpStream::connect_timeout(&addr.parse().ok()?, Duration::from_millis(250)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(600)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(400)));
    stream.write_all(cmd.as_bytes()).ok()?;
    let mut out = String::new();
    let _ = stream.read_to_string(&mut out);
    let trimmed = out.trim().to_string();
    if trimmed.is_empty() { None } else { Some(trimmed) }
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
            c => out.push(c),
        }
    }
    out
}

fn read_ssh_host_info(alias: &str) -> (Option<String>, Option<String>) {
    let profile = match env::var("USERPROFILE") {
        Ok(p) => p,
        Err(_) => return (None, None),
    };
    let path = PathBuf::from(profile).join(".ssh").join("config");
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return (None, None),
    };
    let mut in_block = false;
    let mut host = None;
    let mut bind = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let key = parts.next().unwrap_or("");
        let val = parts.next().unwrap_or("");
        if key.eq_ignore_ascii_case("Host") {
            in_block = val == alias;
        } else if in_block {
            if key.eq_ignore_ascii_case("HostName") {
                host = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("BindAddress") {
                bind = Some(val.to_string());
            }
        }
    }
    (host, bind)
}

fn measure_ping_rtt(host: &str, bind: Option<&str>) -> Option<i64> {
    let mut cmd = Command::new("ping");
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(["-n", "1", "-w", "400"]);
    if let Some(b) = bind {
        cmd.args(["-S", b]);
    }
    cmd.arg(host);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    // Match both English ("time<1ms", "time=2ms") and Chinese ("时间<1ms", "时间=2ms")
    if s.contains("<1ms") {
        return Some(0);
    }
    for marker in ["time=", "时间="] {
        if let Some(idx) = s.find(marker) {
            let rest = &s[idx + marker.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(ms) = digits.parse::<i64>() {
                return Some(ms);
            }
        }
    }
    Some(1)
}

fn probe_link(state: &Arc<Mutex<HubState>>) {
    let (eth_host, eth_bind) = read_ssh_host_info("mac-eth");
    if let Some(h) = eth_host {
        if let Some(ms) = measure_ping_rtt(&h, eth_bind.as_deref()) {
            let mut st = state.lock().unwrap();
            st.link_target = "mac-eth".to_string();
            st.link_rtt_ms = ms;
            return;
        }
    }
    let (wifi_host, wifi_bind) = read_ssh_host_info("mac");
    if let Some(h) = wifi_host {
        if let Some(ms) = measure_ping_rtt(&h, wifi_bind.as_deref()) {
            let mut st = state.lock().unwrap();
            st.link_target = "mac".to_string();
            st.link_rtt_ms = ms;
            return;
        }
    }
    let mut st = state.lock().unwrap();
    st.link_target = "offline".to_string();
    st.link_rtt_ms = -1;
}

fn run_start_script(state: &Arc<Mutex<HubState>>, mac_edge: &str) {
    let script = state.lock().unwrap().root_dir.join("scripts").join("start-together.ps1");
    {
        let mut st = state.lock().unwrap();
        st.mac_edge = mac_edge.to_string();
        st.last_action = format!("正在启动双端服务 (Mac 在{})...", if mac_edge == "left" { "左侧" } else { "右侧" });
    }
    let edge = mac_edge.to_string();
    let st_bg = state.clone();
    thread::spawn(move || {
        let mut cmd = Command::new("powershell");
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.args(["-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File"]);
        cmd.arg(&script);
        cmd.args(["-MacEdge", &edge]);
        let ok = cmd.status().map(|s| s.success()).unwrap_or(false);
        let mut st = st_bg.lock().unwrap();
        st.last_action = if ok {
            "双端服务已启动".to_string()
        } else {
            "启动完成（如首次使用请在 Mac 授权辅助功能）".to_string()
        };
    });
}

fn run_stop_script(state: &Arc<Mutex<HubState>>) {
    let script = {
        let st = state.lock().unwrap();
        st.root_dir.join("scripts").join("stop-together.ps1")
    };
    {
        let mut st = state.lock().unwrap();
        st.last_action = "正在停止双端服务...".to_string();
    }
    let st_bg = state.clone();
    thread::spawn(move || {
        let _ = Command::new("powershell")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File"])
            .arg(&script)
            .status();
        let mut st = st_bg.lock().unwrap();
        st.last_action = "双端服务已停止".to_string();
    });
}

fn extract_json_str<'a>(body: &'a str, key: &str) -> Option<String> {
    let pat = format!("\"{}\"", key);
    let idx = body.find(&pat)?;
    let rest = &body[idx + pat.len()..];
    let colon = rest.find(':')?;
    let val = rest[colon + 1..].trim_start();
    if let Some(stripped) = val.strip_prefix('"') {
        let end = stripped.find('"')?;
        Some(stripped[..end].to_string())
    } else {
        let end = val.find([',', '}', ' ', '\r', '\n']).unwrap_or(val.len());
        Some(val[..end].to_string())
    }
}

fn write_http(mut stream: TcpStream, status: &str, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
}

fn handle_http(mut stream: TcpStream, state: Arc<Mutex<HubState>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 8192];
    let n = match stream.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let first_line = req.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or("/");
    let body = req.split("\r\n\r\n").nth(1).unwrap_or("");

    if method == "OPTIONS" {
        write_http(stream, "204 No Content", "text/plain", "");
        return;
    }

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            // Prefer live file from disk during development, fallback to embedded HTML
            let disk_html = state.lock().unwrap().root_dir.join("hub").join("web").join("index.html");
            let html = fs::read_to_string(&disk_html).unwrap_or_else(|_| INDEX_HTML_FALLBACK.to_string());
            write_http(stream, "200 OK", "text/html; charset=utf-8", &html);
        }
        ("GET", "/api/status") => {
            let input_json = query_local_tcp("127.0.0.1:24804", "GET\n")
                .unwrap_or_else(|| "{\"running\":false,\"connected\":false,\"paused\":false,\"pointer\":\"idle\",\"peer_edge\":\"left\",\"cross_device\":true,\"win_kb\":0,\"mac_kb\":0,\"swap_mods\":false,\"natural_scroll\":false}".to_string());
            let input_running = !input_json.contains("\"running\":false");

            let audio_json = query_local_tcp("127.0.0.1:24805", "GET\n")
                .unwrap_or_else(|| "{\"running\":false,\"connected\":false,\"mode\":\"both\",\"win_sel\":-1,\"win_devs\":[],\"mac_devs\":[]}".to_string());
            let audio_running = !audio_json.contains("\"running\":false");

            let (link_target, link_rtt, mac_edge, last_action) = {
                let st = state.lock().unwrap();
                (
                    st.link_target.clone(),
                    st.link_rtt_ms,
                    st.mac_edge.clone(),
                    st.last_action.clone(),
                )
            };

            let out = format!(
                "{{\"link\":{{\"target\":\"{}\",\"rtt_ms\":{}}},\"mac_edge\":\"{}\",\"last_action\":\"{}\",\"input_running\":{},\"audio_running\":{},\"input\":{},\"audio\":{}}}",
                json_escape(&link_target),
                link_rtt,
                json_escape(&mac_edge),
                json_escape(&last_action),
                input_running,
                audio_running,
                input_json,
                audio_json
            );
            write_http(stream, "200 OK", "application/json; charset=utf-8", &out);
        }
        ("POST", "/api/link/probe") => {
            let st_clone = state.clone();
            thread::spawn(move || probe_link(&st_clone));
            write_http(stream, "200 OK", "application/json", "{\"ok\":true}");
        }
        ("POST", "/api/service/start") => {
            let edge = extract_json_str(body, "mac_edge").unwrap_or_else(|| "left".to_string());
            run_start_script(&state, &edge);
            write_http(stream, "200 OK", "application/json", "{\"ok\":true}");
        }
        ("POST", "/api/service/stop") => {
            run_stop_script(&state);
            write_http(stream, "200 OK", "application/json", "{\"ok\":true}");
        }
        ("POST", "/api/input/config") => {
            let mut cmds = String::new();
            for key in ["cross_device", "win_kb", "mac_kb", "swap_mods", "natural_scroll", "paused"] {
                if let Some(v) = extract_json_str(body, key) {
                    cmds.push_str(&format!("SET {key}={v}\n"));
                }
            }
            if cmds.is_empty() {
                cmds.push_str("GET\n");
            }
            let resp = query_local_tcp("127.0.0.1:24804", &cmds)
                .unwrap_or_else(|| "{\"ok\":false,\"error\":\"InputBridge not running\"}".to_string());
            write_http(stream, "200 OK", "application/json; charset=utf-8", &resp);
        }
        ("POST", "/api/audio/config") => {
            let mut cmds = String::new();
            for key in ["mode", "win_dev", "mac_dev"] {
                if let Some(v) = extract_json_str(body, key) {
                    cmds.push_str(&format!("SET {key}={v}\n"));
                }
            }
            if cmds.is_empty() {
                cmds.push_str("GET\n");
            }
            let resp = query_local_tcp("127.0.0.1:24805", &cmds)
                .unwrap_or_else(|| "{\"ok\":false,\"error\":\"AudioBridge not running\"}".to_string());
            write_http(stream, "200 OK", "application/json; charset=utf-8", &resp);
        }
        _ => {
            write_http(stream, "404 Not Found", "text/plain", "Not Found");
        }
    }
}

type HWND = *mut c_void;
type HINSTANCE = *mut c_void;
type HICON = *mut c_void;
type HMENU = *mut c_void;
type WPARAM = usize;
type LPARAM = isize;
type LRESULT = isize;
type BOOL = i32;
type UINT = u32;
type DWORD = u32;
type WORD = u16;

const SW_RESTORE: i32 = 9;
const WM_DESTROY: UINT = 0x0002;
const WM_COMMAND: UINT = 0x0111;
const WM_LBUTTONUP: UINT = 0x0202;
const WM_RBUTTONUP: UINT = 0x0205;
const WM_APP_TRAY: UINT = 0x8001;
const NIM_ADD: DWORD = 0;
const NIM_DELETE: DWORD = 2;
const NIF_MESSAGE: UINT = 1;
const NIF_ICON: UINT = 2;
const NIF_TIP: UINT = 4;
const MF_STRING: UINT = 0;
const MF_SEPARATOR: UINT = 0x0800;
const TPM_BOTTOMALIGN: UINT = 0x0020;
const TPM_LEFTALIGN: UINT = 0x0000;
const IMAGE_ICON: UINT = 1;
const LR_LOADFROMFILE: UINT = 0x0010;
const LR_DEFAULTSIZE: UINT = 0x0040;
const IDI_APPLICATION: *const u16 = 32512 as *const u16;

const CMD_OPEN: usize = 2001;
const CMD_START: usize = 2002;
const CMD_STOP: usize = 2003;
const CMD_QUIT: usize = 2004;

#[repr(C)]
struct POINT { x: i32, y: i32 }

#[repr(C)]
struct MSG { hwnd: HWND, message: UINT, w_param: WPARAM, l_param: LPARAM, time: DWORD, pt: POINT }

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

#[link(name = "user32")]
extern "system" {
    fn EnumWindows(lpEnumFunc: unsafe extern "system" fn(HWND, LPARAM) -> BOOL, lParam: LPARAM) -> BOOL;
    fn GetWindowTextW(hWnd: HWND, lpString: *mut u16, nMaxCount: i32) -> i32;
    fn IsWindowVisible(hWnd: HWND) -> BOOL;
    fn ShowWindow(hWnd: HWND, nCmdShow: i32) -> BOOL;
    fn SetForegroundWindow(hWnd: HWND) -> BOOL;
    fn RegisterClassW(lpWndClass: *const WNDCLASSW) -> WORD;
    fn CreateWindowExW(dwExStyle: DWORD, lpClassName: *const u16, lpWindowName: *const u16, dwStyle: DWORD, x: i32, y: i32, nWidth: i32, nHeight: i32, hWndParent: HWND, hMenu: HMENU, hInstance: HINSTANCE, lpParam: *mut c_void) -> HWND;
    fn DefWindowProcW(hWnd: HWND, msg: UINT, wParam: WPARAM, lParam: LPARAM) -> LRESULT;
    fn GetMessageW(lpMsg: *mut MSG, hWnd: HWND, wMsgFilterMin: UINT, wMsgFilterMax: UINT) -> BOOL;
    fn TranslateMessage(lpMsg: *const MSG) -> BOOL;
    fn DispatchMessageW(lpMsg: *const MSG) -> LRESULT;
    fn PostQuitMessage(nExitCode: i32);
    fn LoadImageW(hInst: HINSTANCE, name: *const u16, r#type: UINT, cx: i32, cy: i32, fuLoad: UINT) -> HICON;
    fn LoadIconW(hInstance: HINSTANCE, lpIconName: *const u16) -> HICON;
    fn CreatePopupMenu() -> HMENU;
    fn AppendMenuW(hMenu: HMENU, uFlags: UINT, uIDNewItem: usize, lpNewItem: *const u16) -> BOOL;
    fn TrackPopupMenu(hMenu: HMENU, uFlags: UINT, x: i32, y: i32, nReserved: i32, hWnd: HWND, prcRect: *const c_void) -> BOOL;
    fn DestroyMenu(hMenu: HMENU) -> BOOL;
    fn GetCursorPos(lpPoint: *mut POINT) -> BOOL;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(lpModuleName: *const u16) -> HINSTANCE;
}

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(dwMessage: DWORD, lpData: *const NOTIFYICONDATAW) -> BOOL;
}

static HUB_STATE: OnceLock<Arc<Mutex<HubState>>> = OnceLock::new();
static HUB_URL: OnceLock<String> = OnceLock::new();

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn tray_wnd_proc(hwnd: HWND, msg: UINT, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    match msg {
        WM_APP_TRAY => {
            let ev = (l_param & 0xFFFF) as UINT;
            if ev == WM_LBUTTONUP {
                if let Some(u) = HUB_URL.get() {
                    open_app_window(u);
                }
            } else if ev == WM_RBUTTONUP {
                let menu = CreatePopupMenu();
                AppendMenuW(menu, MF_STRING, CMD_OPEN, wide("打开 Together 协同中枢").as_ptr());
                AppendMenuW(menu, MF_SEPARATOR, 0, null());
                AppendMenuW(menu, MF_STRING, CMD_START, wide("启动双端服务").as_ptr());
                AppendMenuW(menu, MF_STRING, CMD_STOP, wide("停止双端服务").as_ptr());
                AppendMenuW(menu, MF_SEPARATOR, 0, null());
                AppendMenuW(menu, MF_STRING, CMD_QUIT, wide("退出 Together").as_ptr());
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                SetForegroundWindow(hwnd);
                TrackPopupMenu(menu, TPM_BOTTOMALIGN | TPM_LEFTALIGN, pt.x, pt.y, 0, hwnd, null());
                DestroyMenu(menu);
            }
            0
        }
        WM_COMMAND => {
            match w_param & 0xFFFF {
                CMD_OPEN => {
                    if let Some(u) = HUB_URL.get() { open_app_window(u); }
                }
                CMD_START => {
                    if let Some(st) = HUB_STATE.get() { run_start_script(st, "left"); }
                }
                CMD_STOP => {
                    if let Some(st) = HUB_STATE.get() { run_stop_script(st); }
                }
                CMD_QUIT => {
                    if let Some(st) = HUB_STATE.get() { run_stop_script(st); }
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

fn run_single_tray(ico_path: PathBuf) {
    unsafe {
        let hinst = GetModuleHandleW(null());
        let cls = wide("TogetherHubUnifiedTray");
        let wc = WNDCLASSW {
            style: 0,
            lpfn_wnd_proc: Some(tray_wnd_proc),
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinst,
            h_icon: null_mut(),
            h_cursor: null_mut(),
            h_br_background: null_mut(),
            lpsz_menu_name: null(),
            lpsz_class_name: cls.as_ptr(),
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(0, cls.as_ptr(), wide("Together").as_ptr(), 0, 0, 0, 0, 0, null_mut(), null_mut(), hinst, null_mut());
        let mut hicon = null_mut();
        if ico_path.exists() {
            let p_w = wide(&ico_path.to_string_lossy());
            hicon = LoadImageW(null_mut(), p_w.as_ptr(), IMAGE_ICON, 32, 32, LR_LOADFROMFILE | LR_DEFAULTSIZE);
        }
        if hicon.is_null() {
            hicon = LoadIconW(null_mut(), IDI_APPLICATION);
        }
        let mut nid: NOTIFYICONDATAW = zeroed();
        nid.cb_size = size_of::<NOTIFYICONDATAW>() as DWORD;
        nid.hwnd = hwnd;
        nid.u_id = 1;
        nid.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.u_callback_message = WM_APP_TRAY;
        nid.h_icon = hicon;
        let tip = wide("Together — 跨设备协同中枢 (点击打开)");
        let n = tip.len().min(nid.sz_tip.len() - 1);
        nid.sz_tip[..n].copy_from_slice(&tip[..n]);
        Shell_NotifyIconW(NIM_ADD, &nid);

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Shell_NotifyIconW(NIM_DELETE, &nid);
        std::process::exit(0);
    }
}

unsafe extern "system" fn enum_together_wnd(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if IsWindowVisible(hwnd) == 0 {
        return 1;
    }
    let mut title = [0u16; 256];
    let len = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
    if len > 0 {
        let s = String::from_utf16_lossy(&title[..len as usize]);
        if s.starts_with("Together —") || s.contains("跨设备协同中枢") {
            let out = &mut *(lparam as *mut HWND);
            *out = hwnd;
            return 0; // stop enumerating
        }
    }
    1
}

fn focus_existing_window() -> bool {
    let mut found: HWND = std::ptr::null_mut();
    unsafe {
        EnumWindows(enum_together_wnd, &mut found as *mut HWND as LPARAM);
        if !found.is_null() {
            ShowWindow(found, SW_RESTORE);
            SetForegroundWindow(found);
            return true;
        }
    }
    false
}

fn open_app_window(url: &str) {
    if focus_existing_window() {
        return;
    }
    let app_arg = format!("--app={url}");
    let edge_candidates = [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
    ];
    for bin in edge_candidates {
        if PathBuf::from(bin).exists() {
            let _ = Command::new(bin)
                .args([&app_arg, "--window-size=1100,740"])
                .spawn();
            return;
        }
    }
    let _ = Command::new("cmd").args(["/C", "start", "", url]).spawn();
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut port: u16 = 24880;
    let mut no_open = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--port" if i + 1 < args.len() => {
                port = args[i + 1].parse().unwrap_or(24880);
                i += 2;
            }
            "--no-open" => {
                no_open = true;
                i += 1;
            }
            _ => i += 1,
        }
    }

    // Locate repo root (one level up from bin/ or two levels up from hub/windows/)
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let mut root_dir = PathBuf::from(r"E:\together");
    if let Some(p1) = exe_dir.parent() {
        if p1.join("scripts").exists() {
            root_dir = p1.to_path_buf();
        } else if let Some(p2) = p1.parent() {
            if p2.join("scripts").exists() {
                root_dir = p2.to_path_buf();
            }
        }
    }

    let url = format!("http://127.0.0.1:{port}");
    let addr = format!("127.0.0.1:{port}");

    // If Hub is already running on this port, just open the App window and exit!
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(_) => {
            if !no_open {
                open_app_window(&url);
            }
            return;
        }
    };

    let ico_path = root_dir.join("assets").join("together.ico");
    let state = Arc::new(Mutex::new(HubState {
        root_dir,
        mac_edge: "left".to_string(),
        link_target: "checking".to_string(),
        link_rtt_ms: -1,
        last_action: "就绪".to_string(),
    }));
    let _ = HUB_STATE.set(state.clone());
    let _ = HUB_URL.set(url.clone());

    // Background link probe on startup + every 15s
    let st_probe = state.clone();
    thread::spawn(move || {
        loop {
            probe_link(&st_probe);
            thread::sleep(Duration::from_secs(15));
        }
    });

    // HTTP server on background thread; main thread runs the single unified Win32 Tray icon!
    let st_http = state.clone();
    thread::spawn(move || {
        for conn in listener.incoming() {
            if let Ok(stream) = conn {
                let st = st_http.clone();
                thread::spawn(move || handle_http(stream, st));
            }
        }
    });

    if !no_open {
        let u = url.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(250));
            open_app_window(&u);
        });
    }

    run_single_tray(ico_path);
}

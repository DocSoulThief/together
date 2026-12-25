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
use std::net::{TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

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
type LPARAM = isize;
type BOOL = i32;

const SW_RESTORE: i32 = 9;

#[link(name = "user32")]
extern "system" {
    fn EnumWindows(
        lpEnumFunc: unsafe extern "system" fn(HWND, LPARAM) -> BOOL,
        lParam: LPARAM,
    ) -> BOOL;
    fn GetWindowTextW(hWnd: HWND, lpString: *mut u16, nMaxCount: i32) -> i32;
    fn IsWindowVisible(hWnd: HWND) -> BOOL;
    fn ShowWindow(hWnd: HWND, nCmdShow: i32) -> BOOL;
    fn SetForegroundWindow(hWnd: HWND) -> BOOL;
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

    let state = Arc::new(Mutex::new(HubState {
        root_dir,
        mac_edge: "left".to_string(),
        link_target: "checking".to_string(),
        link_rtt_ms: -1,
        last_action: "就绪".to_string(),
    }));

    // Background link probe on startup + every 15s
    let st_probe = state.clone();
    thread::spawn(move || {
        loop {
            probe_link(&st_probe);
            thread::sleep(Duration::from_secs(15));
        }
    });

    if !no_open {
        let u = url.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(250));
            open_app_window(&u);
        });
    }

    for conn in listener.incoming() {
        if let Ok(stream) = conn {
            let st = state.clone();
            thread::spawn(move || handle_http(stream, st));
        }
    }
}

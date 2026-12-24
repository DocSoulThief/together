// Zero-dependency ultra-low-latency Windows PCM audio receiver (48kHz, 16-bit, Stereo)
// Listens on 127.0.0.1:24801 (TCP) and plays directly to Windows default audio output (headphones/speakers).
use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::ptr;
use std::thread;
use std::time::Duration;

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

type HWaveOut = *mut std::ffi::c_void;
const WAVE_MAPPER: u32 = 0xFFFF_FFFF;
const WAVE_FORMAT_PCM: u16 = 1;
const WHDR_DONE: u32 = 0x0000_0001;
const WHDR_PREPARED: u32 = 0x0000_0002;

#[link(name = "winmm")]
extern "system" {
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

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
const BITS_PER_SAMPLE: u16 = 16;
const CHUNK_BYTES: usize = 480 * 4; // 10ms @ 48kHz stereo i16 = 1920 bytes
const NUM_BUFS: usize = 6; // 60ms ring capacity; steady-state ~20ms latency

struct WavePlayer {
    hwo: HWaveOut,
    bufs: Vec<Vec<u8>>,
    hdrs: Vec<Box<WaveHdr>>,
    next: usize,
}

impl WavePlayer {
    fn open() -> Result<Self, u32> {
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
        let rc = unsafe { waveOutOpen(&mut hwo, WAVE_MAPPER, &fmt, 0, 0, 0) };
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
        Ok(Self {
            hwo,
            bufs,
            hdrs,
            next: 0,
        })
    }

    fn write_chunk(&mut self, data: &[u8]) {
        let idx = self.next;
        self.next = (self.next + 1) % NUM_BUFS;

        // Wait if this slot is still playing in hardware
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

fn handle_client(mut stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut player = match WavePlayer::open() {
        Ok(p) => p,
        Err(rc) => {
            eprintln!("waveOutOpen failed: {rc}");
            return;
        }
    };
    println!("Mac audio stream connected -> playing to Windows default output (48kHz stereo)");
    let mut buf = [0u8; CHUNK_BYTES];
    loop {
        match stream.read_exact(&mut buf) {
            Ok(()) => player.write_chunk(&buf),
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut || e.kind() == std::io::ErrorKind::WouldBlock => {
                continue;
            }
            Err(_) => {
                println!("Mac audio stream disconnected, waiting for reconnect...");
                break;
            }
        }
    }
}

fn main() {
    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:24801".to_string());
    let listener = TcpListener::bind(&addr).expect("failed to bind audio receiver TCP port");
    println!("WinAudioBridge listening on {addr} (48kHz 16-bit Stereo PCM)");
    for conn in listener.incoming() {
        if let Ok(stream) = conn {
            handle_client(stream);
        }
    }
}

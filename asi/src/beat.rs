//! Item 5: the in-car dance follows the Spotify song's real tempo.
//! One thread of ours captures Spotify's own audio (WASAPI process loopback on the Spotify process tree, so engine and
//! effects never count; Windows 10 build 20348+ / Windows 11), and turns it into:
//! - an onset envelope: spectral flux of log magnitudes, 1024-point FFT every 240 samples at 48 kHz (200 frames/s);
//! - the tempo, every 0.25 s from the last 8 s: autocorrelation at the half-beat, beat, two-beat and bar lags, weighted
//!   by a prior around 130 BPM, the period refined from the bar peak;
//! - the beat phase: a comb at that period over the 330 Hz - 3 kHz flux (snare, clap), recent beats weighted most.
//! Both are smoothed (a new tempo must hold for 1 s, an octave jump for 3 s; the beat grid follows measured beats
//! with a 0.3 gain) and published as BPM + the time of one beat on the QPC clock (seconds). dance.rs turns them into
//! the fake stream's tempo (+0x360) and beat offset (+0x364).
//! Unload: stop() waits for the thread; called from vi_link_stop before FreeLibrary.
use crate::log;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::{implement, Interface, Ref, HRESULT, IUnknown};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, IAgileObject, IAgileObject_Impl, COINIT_MULTITHREADED};
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
use windows_sys::Win32::System::Threading::{CreateEventW, OpenProcess, SetEvent, WaitForSingleObject, PROCESS_SYNCHRONIZE};

const SR: u32 = 48000;
const N: usize = 1024;           // FFT size (21 ms)
const HOP: usize = 240;          // 5 ms
const FPS: f64 = SR as f64 / HOP as f64;
const KMAX: usize = 214;         // bins used: 1..KMAX (~10 kHz)
const MID: (usize, usize) = (7, 64); // 330 Hz - 3 kHz (snare, clap): the band the beat phase is taken from
const W: usize = 1600;           // envelope kept: 8 s
const MIN_FRAMES: usize = 800;   // estimate once 4 s are in
const EVERY: u64 = 50;           // estimate every 0.25 s
const BPM_LO: f64 = 60.0;
const BPM_HI: f64 = 190.0;
const PRIOR_BPM: f64 = 130.0;
const PRIOR_OCT: f64 = 1.0;      // prior width in octaves

/// Published: tempo (f32 bits, 0 = none yet), the time of one beat (f64 bits, QPC seconds), the last update (QPC s).
pub static BPM: AtomicU32 = AtomicU32::new(0);
pub static BEAT_AT: AtomicU64 = AtomicU64::new(0);
pub static UPDATED: AtomicU64 = AtomicU64::new(0);
static STOP: AtomicBool = AtomicBool::new(false);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// Seconds on the QPC clock (the clock WASAPI stamps its packets with).
pub fn now_s() -> f64 {
    let (mut c, mut f) = (0i64, 0i64);
    unsafe {
        windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut c);
        windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut f);
    }
    c as f64 / f.max(1) as f64
}

/// (BPM, time of a beat in QPC seconds) once the tracker has a tempo.
pub fn current() -> Option<(f32, f64)> {
    let b = f32::from_bits(BPM.load(Ordering::Relaxed));
    if b <= 0.0 { return None; }
    Some((b, f64::from_bits(BEAT_AT.load(Ordering::Relaxed))))
}

pub fn start() {
    let mut t = match THREAD.lock() { Ok(t) => t, Err(_) => return };
    if t.is_some() { return; }
    STOP.store(false, Ordering::SeqCst);
    match std::thread::Builder::new().name("vi_radio beat".into()).spawn(run) {
        Ok(h) => { *t = Some(h); log("beat: thread started"); }
        Err(e) => log(&format!("beat: thread spawn failed: {e}")),
    }
}

/// Stop the thread and wait for it (up to 5 s). true = gone.
pub fn stop() -> bool {
    STOP.store(true, Ordering::SeqCst);
    let h = match THREAD.lock() { Ok(mut t) => t.take(), Err(_) => return false };
    let Some(h) = h else { return true };
    use std::os::windows::io::AsRawHandle;
    if unsafe { WaitForSingleObject(h.as_raw_handle() as _, 5000) } != WAIT_OBJECT_0 {
        log("beat: thread did not stop within 5 s");
        if let Ok(mut t) = THREAD.lock() { *t = Some(h); }
        return false;
    }
    let _ = h.join();
    log("beat: thread stopped");
    true
}

pub fn running() -> bool { THREAD.try_lock().map(|t| t.is_some()).unwrap_or(true) }

fn nap(ms: u64) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(ms) {
        if STOP.load(Ordering::SeqCst) { return false; }
        std::thread::sleep(Duration::from_millis(50));
    }
    !STOP.load(Ordering::SeqCst)
}

fn run() {
    unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
    let mut dsp = Dsp::new();
    let mut last_err = String::new();
    let mut announced = 0u32;
    while !STOP.load(Ordering::SeqCst) {
        let Some(pid) = spotify_root() else {
            if announced != 1 { log("beat: Spotify is not running; waiting"); announced = 1; }
            if !nap(2000) { break; }
            continue;
        };
        if announced != pid { log(&format!("beat: capturing Spotify's audio (process tree of pid {pid})")); announced = pid; }
        match unsafe { capture(pid, &mut dsp) } {
            Ok(()) => {}
            Err(e) => {
                if e != last_err { log(&format!("beat: capture error: {e}")); last_err = e; }
                if !nap(2000) { break; }
            }
        }
    }
    unsafe { CoUninitialize(); }
}

/// The Spotify.exe whose parent is not a Spotify.exe (its tree holds the audio).
fn spotify_root() -> Option<u32> {
    let mut procs: Vec<(u32, u32)> = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap as isize == -1 { return None; }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut e) != 0;
        while ok {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            if String::from_utf16_lossy(&e.szExeFile[..n]).eq_ignore_ascii_case("Spotify.exe") {
                procs.push((e.th32ProcessID, e.th32ParentProcessID));
            }
            ok = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    procs.iter().find(|(_, parent)| !procs.iter().any(|(p, _)| p == parent)).map(|(p, _)| *p)
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Done(usize);
impl IActivateAudioInterfaceCompletionHandler_Impl for Done_Impl {
    fn ActivateCompleted(&self, _op: Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        unsafe { SetEvent(self.0 as _); }
        Ok(())
    }
}
impl IAgileObject_Impl for Done_Impl {}

/// PROPVARIANT holding a VT_BLOB (the layout ActivateAudioInterfaceAsync reads).
#[repr(C)]
struct BlobVariant { vt: u16, r1: u16, r2: u16, r3: u16, cb: u32, _pad: u32, p: *const u8 }

/// Capture until Spotify exits, an error happens or stop() is called.
unsafe fn capture(pid: u32, dsp: &mut Dsp) -> Result<(), String> {
    let proc_h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
    if proc_h.is_null() { return Err(format!("OpenProcess({pid}) failed")); }
    let done = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
    let ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
    let r = capture_with(pid, proc_h as usize, done as usize, ev as usize, dsp);
    CloseHandle(ev); CloseHandle(done); CloseHandle(proc_h);
    r
}

unsafe fn capture_with(pid: u32, proc_h: usize, done: usize, ev: usize, dsp: &mut Dsp) -> Result<(), String> {
    if done == 0 || ev == 0 { return Err("CreateEvent failed".into()); }
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 { ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
            TargetProcessId: pid, ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE } },
    };
    let pv = BlobVariant { vt: 65 /* VT_BLOB */, r1: 0, r2: 0, r3: 0, cb: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                           _pad: 0, p: &params as *const _ as *const u8 };
    let handler: IActivateAudioInterfaceCompletionHandler = Done(done).into();
    let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID,
        Some(&pv as *const BlobVariant as *const PROPVARIANT), &handler).map_err(|e| format!("ActivateAudioInterfaceAsync: {e}"))?;
    // the completion normally comes at once; keep waiting (the handler and `op` must outlive it)
    let t0 = Instant::now();
    while WaitForSingleObject(done as _, 200) != WAIT_OBJECT_0 {
        if t0.elapsed() > Duration::from_secs(30) { return Err("audio activation did not complete in 30 s".into()); }
    }
    let mut hr = HRESULT(0);
    let mut unk: Option<IUnknown> = None;
    op.GetActivateResult(&mut hr, &mut unk).map_err(|e| format!("GetActivateResult: {e}"))?;
    hr.ok().map_err(|e| format!("process loopback activation: {e}"))?;
    let client: IAudioClient = unk.ok_or("no audio client")?.cast().map_err(|e| format!("IAudioClient: {e}"))?;
    // 32-bit float: while Spotify is lowered to -80 dB for item 3 (inject.rs) the signal is 10000x smaller, which 16 bits
    // would not hold; float keeps it exact
    let fmt = WAVEFORMATEX { wFormatTag: 3 /* WAVE_FORMAT_IEEE_FLOAT */, nChannels: 2, nSamplesPerSec: SR, nAvgBytesPerSec: SR * 8,
                             nBlockAlign: 8, wBitsPerSample: 32, cbSize: 0 };
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        2_000_000, 0, &fmt, None).map_err(|e| format!("Initialize: {e}"))?;
    client.SetEventHandle(HANDLE(ev as *mut _)).map_err(|e| format!("SetEventHandle: {e}"))?;
    let cap: IAudioCaptureClient = client.GetService().map_err(|e| format!("GetService: {e}"))?;
    client.Start().map_err(|e| format!("Start: {e}"))?;
    let mut res = Ok(());
    let mut mono: Vec<f32> = Vec::with_capacity(4096);
    while !STOP.load(Ordering::SeqCst) {
        if WaitForSingleObject(proc_h as _, 0) == WAIT_OBJECT_0 { log("beat: Spotify exited"); break; }
        WaitForSingleObject(ev as _, 100);
        loop {
            let n = match cap.GetNextPacketSize() { Ok(n) => n, Err(e) => { res = Err(format!("GetNextPacketSize: {e}")); break; } };
            if n == 0 { break; }
            let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut::<u8>(), 0u32, 0u32, 0u64);
            if let Err(e) = cap.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc)) { res = Err(format!("GetBuffer: {e}")); break; }
            mono.clear();
            let comp = crate::inject::capture_gain(); // 1, or 1/V_LOW while Spotify is lowered
            let now = now_s();
            if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                mono.resize(frames as usize, 0.0);
                crate::inject::push(None, frames as usize, now);
            } else {
                let s = std::slice::from_raw_parts(data as *const f32, frames as usize * 2);
                mono.extend(s.chunks_exact(2).map(|c| (c[0] + c[1]) * 0.5 * comp));
                crate::inject::push(Some(s), frames as usize, now);
            }
            let _ = cap.ReleaseBuffer(frames);
            dsp.push(&mono, qpc as f64 * 1e-7, flags & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32) != 0);
        }
        if res.is_err() { break; }
    }
    let _ = client.Stop();
    res
}

/// Offline check (tools/beat_probe file): the same analysis over mono 48 kHz samples. Returns (time s, BPM, beat time s)
/// after each estimate that changed the tracker.
#[allow(dead_code)]
pub fn offline(x: &[f32]) -> Vec<(f64, f64, f64)> {
    let mut d = Dsp::new();
    let mut out: Vec<(f64, f64, f64)> = Vec::new();
    for (i, c) in x.chunks(480).enumerate() {
        d.push(c, (i * 480) as f64 / SR as f64, false);
        if d.bpm > 0.0 && out.last().map(|l| l.1 != d.bpm || l.2 != d.beat).unwrap_or(true) {
            out.push(((i * 480 + c.len()) as f64 / SR as f64, d.bpm, d.beat));
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// analysis

struct Fft { cos: Vec<f32>, sin: Vec<f32>, rev: Vec<usize> }
impl Fft {
    fn new(n: usize) -> Fft {
        let bits = n.trailing_zeros();
        let rev = (0..n).map(|i| i.reverse_bits() >> (usize::BITS - bits)).collect();
        let cos = (0..n / 2).map(|i| (-2.0 * std::f64::consts::PI * i as f64 / n as f64).cos() as f32).collect();
        let sin = (0..n / 2).map(|i| (-2.0 * std::f64::consts::PI * i as f64 / n as f64).sin() as f32).collect();
        Fft { cos, sin, rev }
    }
    fn run(&self, re: &mut [f32], im: &mut [f32]) {
        let n = re.len();
        for i in 0..n { let j = self.rev[i]; if j > i { re.swap(i, j); im.swap(i, j); } }
        let mut len = 2;
        while len <= n {
            let step = n / len;
            for start in (0..n).step_by(len) {
                for k in 0..len / 2 {
                    let (wr, wi) = (self.cos[k * step], self.sin[k * step]);
                    let (a, b) = (start + k, start + k + len / 2);
                    let tr = re[b] * wr - im[b] * wi; let ti = re[b] * wi + im[b] * wr;
                    re[b] = re[a] - tr; im[b] = im[a] - ti; re[a] += tr; im[a] += ti;
                }
            }
            len <<= 1;
        }
    }
}

struct Dsp {
    fft: Fft,
    win: Vec<f32>,
    ring: Vec<f32>, pos: usize,
    since_hop: usize,
    prev: [Vec<f32>; 2],
    env: std::collections::VecDeque<f32>,
    env_mid: std::collections::VecDeque<f32>,
    samples: u64,                 // samples received since the last reset
    anchor: (u64, f64),           // (sample index, QPC seconds) of the latest packet
    frames: u64,
    rms_acc: f64, rms_n: u64, loud: f64,
    // tracker
    bpm: f64, beat: f64,          // smoothed tempo and the time of one beat (QPC s); bpm 0 = none
    cand: f64, cand_n: u32,       // a tempo that disagrees with `bpm`, and for how many estimates in a row
    miss_n: u32,                  // phase errors over a quarter beat in a row
    last_log: f64, logged_bpm: f64,
    re: Vec<f32>, im: Vec<f32>, mag: Vec<f32>,
}

/// Onset envelope -> high-passed (minus a 0.2 s moving average), half-wave rectified, unit mean; None if all zero.
fn prep(env: &std::collections::VecDeque<f32>) -> Option<Vec<f64>> {
    let m = env.len();
    let h = 20usize;
    let mut pre = vec![0f64; m + 1];
    for (i, v) in env.iter().enumerate() { pre[i + 1] = pre[i] + *v as f64; }
    let mut o: Vec<f64> = env.iter().enumerate().map(|(i, v)| {
        let (a, b) = (i.saturating_sub(h), (i + h + 1).min(m));
        (*v as f64 - (pre[b] - pre[a]) / (b - a) as f64).max(0.0)
    }).collect();
    let mean = o.iter().sum::<f64>() / m.max(1) as f64;
    if mean <= 0.0 { return None; }
    o.iter_mut().for_each(|v| *v /= mean);
    Some(o)
}

impl Dsp {
    fn new() -> Dsp {
        let win = (0..N).map(|i| (0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / N as f64).cos()) as f32).collect();
        Dsp { fft: Fft::new(N), win, ring: vec![0.0; N], pos: 0, since_hop: 0, prev: [vec![0.0; KMAX], vec![0.0; KMAX]],
              env: std::collections::VecDeque::with_capacity(W + 1), env_mid: std::collections::VecDeque::with_capacity(W + 1), samples: 0, anchor: (0, 0.0), frames: 0,
              rms_acc: 0.0, rms_n: 0, loud: 0.0, bpm: 0.0, beat: 0.0, cand: 0.0, cand_n: 0, miss_n: 0, last_log: 0.0,
              logged_bpm: 0.0, re: vec![0.0; N], im: vec![0.0; N], mag: vec![0.0; KMAX] }
    }

    fn time_of_sample(&self, s: u64) -> f64 { self.anchor.1 + (s as f64 - self.anchor.0 as f64) / SR as f64 }

    /// New samples; `t` = QPC seconds of the first one.
    fn push(&mut self, x: &[f32], t: f64, discontinuity: bool) {
        if self.samples > 0 {
            let expect = self.time_of_sample(self.samples);
            if discontinuity || (t - expect).abs() > 0.1 { self.reset_envelope(); }
        }
        self.anchor = (self.samples, t);
        for &v in x {
            self.ring[self.pos] = v; self.pos = (self.pos + 1) % N;
            self.samples += 1; self.since_hop += 1;
            self.rms_acc += (v * v) as f64; self.rms_n += 1;
            if self.since_hop >= HOP { self.since_hop = 0; self.frame(); }
        }
    }

    fn reset_envelope(&mut self) {
        self.env.clear(); self.env_mid.clear(); self.samples = 0; self.since_hop = 0; self.frames = 0;
        for p in self.prev.iter_mut() { p.iter_mut().for_each(|v| *v = 0.0); }
        self.ring.iter_mut().for_each(|v| *v = 0.0);
    }

    fn frame(&mut self) {
        for i in 0..N { self.re[i] = self.ring[(self.pos + i) % N] * self.win[i]; self.im[i] = 0.0; }
        self.fft.run(&mut self.re, &mut self.im);
        let (mut flux, mut flux_mid) = (0.0f32, 0.0f32);
        for k in 1..KMAX {
            let m = (1.0 + 100.0 * (self.re[k] * self.re[k] + self.im[k] * self.im[k]).sqrt()).ln();
            let d = m - self.prev[1][k];       // against the frame two hops back (10 ms)
            if d > 0.0 { flux += d; if k >= MID.0 && k < MID.1 { flux_mid += d; } }
            self.mag[k] = m;
        }
        // prev[0] = one frame back, prev[1] = two back: shift, then the current frame becomes "one back"
        self.prev.swap(0, 1);
        self.prev[0].copy_from_slice(&self.mag);
        self.env.push_back(flux);
        self.env_mid.push_back(flux_mid);
        if self.env.len() > W { self.env.pop_front(); self.env_mid.pop_front(); }
        self.frames += 1;
        if self.rms_n >= SR as u64 { self.loud = (self.rms_acc / self.rms_n as f64).sqrt(); self.rms_acc = 0.0; self.rms_n = 0; }
        if self.env.len() >= MIN_FRAMES && self.frames % EVERY == 0 { self.estimate(); }
    }

    fn estimate(&mut self) {
        if self.loud < 0.003 { return; } // near silence: keep the last tempo
        let m = self.env.len();
        let Some(o) = prep(&self.env) else { return };
        let Some(om) = prep(&self.env_mid) else { return };
        // tempo: autocorrelation r; a candidate period L scores r at L/2, L, 2L and 4L (eighths, beat, two beats, bar;
        // each the best value within a few frames, the peaks are 1-2 frames wide), times a prior around 130 BPM.
        // On 16 test renders (90-160 BPM) this picked the real tempo in 380 of 392 estimates; scoring
        // only L and 2L locked trap beats to 2/3 of the tempo (dotted rhythms).
        let lmin = (60.0 * FPS / BPM_HI).floor() as usize;
        let lmax = (60.0 * FPS / BPM_LO).ceil() as usize;
        let nr = (4 * lmax + 8).min(m - 1);
        let r: Vec<f64> = (0..=nr).map(|l| if l < lmin / 2 - 2 { 0.0 } else { (l..m).map(|i| o[i] * o[i - l]).sum::<f64>() / (m - l) as f64 }).collect();
        let rh = |x: f64, tol: usize| -> f64 {
            let i = x.round() as usize;
            if i + tol > nr { return 0.0; }
            r[i.saturating_sub(tol)..=i + tol].iter().cloned().fold(0.0, f64::max)
        };
        let score = |l: usize| -> f64 {
            let lf = l as f64;
            let z = (60.0 * FPS / lf / PRIOR_BPM).log2() / PRIOR_OCT;
            (rh(lf / 2.0, 1) + rh(lf, 1) + rh(2.0 * lf, 2) + rh(4.0 * lf, 3)) * (-0.5 * z * z).exp()
        };
        let mut best = lmin; let mut bs = f64::MIN;
        for l in lmin..=lmax { let s = score(l); if s > bs { bs = s; best = l; } }
        // the period between frames: the r peak near 4L (bar) divided by 4, else the peak near L
        let peak_near = |c: usize, tol: usize| -> Option<f64> {
            if c + tol + 1 > nr || c < tol + 1 { return None; }
            let i = (c - tol..=c + tol).max_by(|a, b| r[*a].partial_cmp(&r[*b]).unwrap())?;
            let (a, b, cc) = (r[i - 1], r[i], r[i + 1]);
            let d = a - 2.0 * b + cc;
            Some(if d < 0.0 { i as f64 + 0.5 * (a - cc) / d } else { i as f64 })
        };
        let mean_r = r[lmin..=lmax].iter().sum::<f64>() / (lmax - lmin + 1) as f64;
        let lf = match peak_near(4 * best, 4) {
            Some(p4) if r[p4.round() as usize] > mean_r => p4 / 4.0,
            _ => peak_near(best, 1).unwrap_or(best as f64),
        };
        let bpm_m = 60.0 * FPS / lf;
        // phase: comb at the period over the snare/clap band, newest beats weighted most (on the renders: on the beat
        // in 90% of estimates, against 84% for the full band, which locked two tracks half a beat off)
        let p = lf;
        let interp = |x: f64| -> f64 { if x < 0.0 { return 0.0; } let i = x.floor() as usize; if i + 1 >= m { return om[m - 1]; } let f = x - i as f64; om[i] * (1.0 - f) + om[i + 1] * f };
        let phase_score = |phi: f64| -> f64 {
            let mut s = 0.0; let mut w = 1.0; let mut x = (m - 1) as f64 - phi;
            while x >= 0.0 { s += w * (interp(x - 1.0) * 0.5 + interp(x) + interp(x + 1.0) * 0.5); w *= 0.85; x -= p; }
            s
        };
        let np = p.ceil() as usize;
        let ps: Vec<f64> = (0..np).map(|i| phase_score(i as f64)).collect();
        let (bi, &pb) = ps.iter().enumerate().max_by(|a, b| a.1.partial_cmp(b.1).unwrap()).unwrap();
        let pm = ps.iter().sum::<f64>() / np as f64;
        let conf = if pm > 0.0 { pb / pm } else { 0.0 };
        let (a, c) = (ps[(bi + np - 1) % np], ps[(bi + 1) % np]);
        let d = a - 2.0 * pb + c;
        let phi = bi as f64 + if d < 0.0 { 0.5 * (a - c) / d } else { 0.0 };
        // the frame (m - 1 - phi) is the newest beat; frame j ends at sample (samples - (m - 1 - j) * HOP), onset ~8 ms earlier (Hann window)
        let end_sample = self.samples as f64 - self.since_hop as f64;
        let beat_t = self.anchor.1 + (end_sample - phi * HOP as f64 - self.anchor.0 as f64) / SR as f64 - 0.008;
        self.track(bpm_m, beat_t, conf);
    }

    fn track(&mut self, bpm_m: f64, beat_t: f64, conf: f64) {
        if conf < 1.15 { return; } // no clear pulse
        if self.bpm == 0.0 {
            self.bpm = bpm_m; self.beat = beat_t;
        } else {
            let ratio = bpm_m / self.bpm;
            let near = |x: f64| (ratio / x - 1.0).abs() < 0.04;
            if near(1.0) {
                self.bpm += 0.2 * (bpm_m - self.bpm); self.cand_n = 0;
            } else {
                if self.cand_n > 0 && (bpm_m / self.cand - 1.0).abs() < 0.04 { self.cand_n += 1; } else { self.cand = bpm_m; self.cand_n = 1; }
                let octave = near(2.0) || near(0.5) || near(1.5) || near(2.0 / 3.0);
                if self.cand_n >= if octave { 12 } else { 4 } {
                    log(&format!("beat: tempo {:.1} -> {:.1} BPM", self.bpm, self.cand));
                    self.bpm = self.cand; self.beat = beat_t; self.cand_n = 0; self.miss_n = 0;
                }
            }
            // phase: pull the grid toward the measured beat when they measure the same tempo
            if near(1.0) {
                let per = 60.0 / self.bpm;
                let k = ((beat_t - self.beat) / per).round();
                let pred = self.beat + k * per;
                let e = beat_t - pred;
                if e.abs() < 0.25 * per { self.beat = pred + 0.3 * e; self.miss_n = 0; }
                else { self.miss_n += 1; if self.miss_n >= 4 { self.beat = beat_t; self.miss_n = 0; } }
            }
        }
        BPM.store((self.bpm as f32).to_bits(), Ordering::Relaxed);
        BEAT_AT.store(self.beat.to_bits(), Ordering::Relaxed);
        UPDATED.store(now_s().to_bits(), Ordering::Relaxed);
        let now = now_s();
        if (self.bpm - self.logged_bpm).abs() > 1.0 || now - self.last_log > 15.0 {
            log(&format!("beat: {:.1} BPM (measured {:.1}, pulse {:.2}, level {:.3})", self.bpm, bpm_m, conf, self.loud));
            self.logged_bpm = self.bpm; self.last_log = now;
        }
    }
}

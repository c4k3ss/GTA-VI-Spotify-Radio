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
//! The capture is 7.1 and only its front pair goes on (issues #11/#19, see CH).
//! Unload: stop() waits for the thread; called from vi_link_stop before FreeLibrary.
use crate::log;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::{implement, Interface, Ref, GUID, HRESULT, IUnknown};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, IAgileObject, IAgileObject_Impl, COINIT_MULTITHREADED};
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
use windows_sys::Win32::System::Threading::{CreateEventW, GetCurrentThreadId, OpenProcess, SetEvent, WaitForSingleObject, PROCESS_SYNCHRONIZE};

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
/// The capture's layout: 7.1 (FL FR FC LFE BL BR SL SR), of which the front pair is used. Issues #11/#19: the station
/// was 11-15 dB quiet for players whose device is 8-channel (every log posted: mask 0x63f). Asked for stereo, Windows
/// folds such a device's 8 channels down to 2 and scales them down; asked for 7.1, the front pair comes as it is. A
/// stereo device's audio lands in the front pair unchanged (on a stereo device the 7.1 front pair equals a stereo
/// capture to 0.1 dB, the other six channels silent: layout_probe).
const CH: usize = 8;
const MASK_7_1: u32 = 0x63f;
/// Channel names in CH order (for the log).
const NAMES: [&str; CH] = ["FL", "FR", "FC", "LFE", "BL", "BR", "SL", "SR"];
/// Each channel's level over the first this many seconds of sound of a capture is logged once (issues #11/#19).
const LEVELS_S: usize = 10;

/// Published: tempo (f32 bits, 0 = none yet), the time of one beat (f64 bits, QPC seconds), the last update (QPC s).
pub static BPM: AtomicU32 = AtomicU32::new(0);
pub static BEAT_AT: AtomicU64 = AtomicU64::new(0);
pub static UPDATED: AtomicU64 = AtomicU64::new(0);
static STOP: AtomicBool = AtomicBool::new(false);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
/// The capture stopped for good after bugs of ours (run): nothing feeds the game any more, so link.rs must not lower
/// Spotify (it would be heard nowhere); it is heard from the desktop instead.
static DEAD: AtomicBool = AtomicBool::new(false);
static CAPTURE_READY: AtomicBool = AtomicBool::new(false);
// An activation may finish after our 30s wait expires. Its callback owns the event and keeps unload blocked.
static ACTIVATIONS: AtomicU32 = AtomicU32::new(0);
// Once an activation is abandoned or finalized off-thread, COM cleanup may still execute DLL code after a count
// reaches zero. Conservatively keep this session loaded; only exiting the game resets this sticky guard.
static UNLOAD_BLOCKED: AtomicBool = AtomicBool::new(false);
/// Panics in the capture (lib.rs log_panics) restarted with a fresh tracker before it stops for good.
const RESTARTS: u32 = 3;

pub fn available() -> bool { CAPTURE_READY.load(Ordering::SeqCst) && !DEAD.load(Ordering::SeqCst) }

struct CaptureReady<'a>(&'a AtomicBool);
impl<'a> CaptureReady<'a> {
    fn new(ready: &'a AtomicBool) -> Self { ready.store(true, Ordering::SeqCst); Self(ready) }
}
impl Drop for CaptureReady<'_> {
    fn drop(&mut self) { self.0.store(false, Ordering::SeqCst); }
}

fn activations_idle() -> bool { ACTIVATIONS.load(Ordering::SeqCst) == 0 }
// Read the count FIRST: observing its final decrement must also observe the preceding sticky block.
fn can_unload() -> bool { activations_idle() && !UNLOAD_BLOCKED.load(Ordering::SeqCst) }

struct ActivationWait<'a> { blocked: &'a AtomicBool, completed: bool }
impl Drop for ActivationWait<'_> {
    fn drop(&mut self) { if !self.completed { self.blocked.store(true, Ordering::SeqCst); } }
}

/// Marks the capture dead when the thread unwinds past run's own catch (a panic outside capture()).
struct DeadOnPanic;
impl Drop for DeadOnPanic {
    fn drop(&mut self) { if std::thread::panicking() { DEAD.store(true, Ordering::SeqCst); } }
}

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
    DEAD.store(false, Ordering::SeqCst);
    CAPTURE_READY.store(false, Ordering::SeqCst);
    match std::thread::Builder::new().name("vi_radio beat".into()).spawn(run) {
        Ok(h) => { *t = Some(h); log("beat: thread started"); }
        Err(e) => log(&format!("beat: thread spawn failed: {e}")),
    }
}

/// Stop the thread and wait for it (up to 5 s). true = gone.
pub fn stop() -> bool {
    STOP.store(true, Ordering::SeqCst);
    let h = match THREAD.lock() { Ok(mut t) => t.take(), Err(_) => return false };
    let Some(h) = h else { return can_unload() };
    use std::os::windows::io::AsRawHandle;
    if unsafe { WaitForSingleObject(h.as_raw_handle() as _, 5000) } != WAIT_OBJECT_0 {
        log("beat: thread did not stop within 5 s");
        if let Ok(mut t) = THREAD.lock() { *t = Some(h); }
        return false;
    }
    let _ = h.join();
    log("beat: thread stopped");
    if !can_unload() { log("beat: audio activation pending or abandoned; keeping DLL loaded until game exit"); return false; }
    true
}

pub fn running() -> bool { !can_unload() || THREAD.try_lock().map(|t| t.is_some()).unwrap_or(true) }

fn nap(ms: u64) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_millis(ms) {
        if STOP.load(Ordering::SeqCst) { return false; }
        std::thread::sleep(Duration::from_millis(50));
    }
    !STOP.load(Ordering::SeqCst)
}

fn run() {
    let _dead = DeadOnPanic;
    unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
    let mut dsp = Dsp::new();
    let mut last_err = String::new();
    let mut announced = 0u32;
    let mut restarts = 0u32;
    while !STOP.load(Ordering::SeqCst) {
        let Some(pid) = spotify_root() else {
            if announced != 1 { log("beat: Spotify is not running; waiting"); announced = 1; }
            if !nap(2000) { break; }
            continue;
        };
        if announced != pid {
            let name = crate::player::PLAYERS.get(CAP_PLAYER.load(Ordering::Relaxed).wrapping_sub(1)).map(|p| p.2).unwrap_or("Spotify");
            log(&format!("beat: capturing {name}'s audio (process tree of pid {pid})")); announced = pid;
        }
        // a panic in here (logged by the hook) drops the capture's COM objects on the way out; the tracker it left
        // half-updated is replaced
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { capture(pid, &mut dsp) })) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if e != last_err { log(&format!("beat: capture error: {e}")); last_err = e; }
                if !nap(2000) { break; }
            }
            Err(_) => {
                restarts += 1;
                if restarts > RESTARTS {
                    DEAD.store(true, Ordering::SeqCst);
                    log("beat: capture stopped after repeated bugs; Spotify is heard from the desktop, not through the game");
                    break;
                }
                log(&format!("beat: capture restarted after the bug above ({restarts} of {RESTARTS})"));
                dsp = Dsp::new();
                if !nap(1000) { break; }
            }
        }
    }
    unsafe { CoUninitialize(); }
}

/// PLAYERS index (player.rs) of the app being captured, +1 (0 = none)
static CAP_PLAYER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The player app's process (Spotify.exe or spotifast.exe, the one link.rs follows once it picked one) whose parent
/// is not one of them (its tree holds the audio).
fn spotify_root() -> Option<u32> {
    let mut procs: Vec<(u32, u32)> = Vec::new();
    let mut idx: Vec<(u32, usize)> = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap as isize == -1 { return None; }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut e) != 0;
        while ok {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            let exe = String::from_utf16_lossy(&e.szExeFile[..n]);
            if crate::player::wanted_exe(&exe) {
                procs.push((e.th32ProcessID, e.th32ParentProcessID));
                if let Some(i) = crate::player::exe_index(&exe) { idx.push((e.th32ProcessID, i)); }
            }
            ok = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    let root = procs.iter().find(|(_, parent)| !procs.iter().any(|(p, _)| p == parent)).map(|(p, _)| *p)?;
    let i = idx.iter().find(|(p, _)| *p == root).map(|(_, i)| *i).unwrap_or(0);
    CAP_PLAYER.store(i + 1, Ordering::SeqCst);
    Some(root)
}

/// link.rs now follows another app than the one being captured: the capture ends and starts again on that app.
fn player_switched() -> bool {
    match (crate::player::active(), CAP_PLAYER.load(Ordering::Relaxed)) {
        (Some(a), c) if c != 0 => a + 1 != c,
        _ => false,
    }
}

/// Shared by the waiting capture thread and the COM completion handler. A late callback still owns a valid event.
struct Activation { event: usize, owner: u32 }
impl Activation {
    fn new() -> Result<Arc<Self>, String> {
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) } as usize;
        if event == 0 { return Err("CreateEvent for activation failed".into()); }
        ACTIVATIONS.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(Self { event, owner: unsafe { GetCurrentThreadId() } }))
    }
}
impl Drop for Activation {
    fn drop(&mut self) {
        // If a Windows callback drops the last Arc, its COM Release epilogue still follows this destructor.
        if unsafe { GetCurrentThreadId() } != self.owner { UNLOAD_BLOCKED.store(true, Ordering::SeqCst); }
        unsafe { CloseHandle(self.event as _); }
        ACTIVATIONS.fetch_sub(1, Ordering::SeqCst);
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Done(Arc<Activation>);
impl Drop for Done {
    fn drop(&mut self) {
        // Mark before the handler's Arc field and generated COM Release epilogue run, even if the waiter still
        // holds another Arc. A zero Activation count later must never re-enable unload after off-thread cleanup.
        if unsafe { GetCurrentThreadId() } != self.0.owner { UNLOAD_BLOCKED.store(true, Ordering::SeqCst); }
    }
}
impl IActivateAudioInterfaceCompletionHandler_Impl for Done_Impl {
    fn ActivateCompleted(&self, _op: Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        unsafe { SetEvent(self.0.event as _); }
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
    let ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
    let _close = Handles([ev, proc_h]); // also when a panic leaves capture_with (run restarts the capture)
    capture_with(pid, proc_h as usize, ev as usize, dsp)
}

/// Closes capture()'s handles on every way out of it.
struct Handles([windows_sys::Win32::Foundation::HANDLE; 2]);
impl Drop for Handles {
    fn drop(&mut self) { for &h in &self.0 { if !h.is_null() { unsafe { CloseHandle(h); } } } }
}

/// An audio client on the process loopback of `pid`'s tree (not initialized yet).
unsafe fn loopback_client(pid: u32) -> Result<IAudioClient, String> {
    let activation = Activation::new()?;
    let done = activation.event;
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 { ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
            TargetProcessId: pid, ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE } },
    };
    let pv = BlobVariant { vt: 65 /* VT_BLOB */, r1: 0, r2: 0, r3: 0, cb: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                           _pad: 0, p: &params as *const _ as *const u8 };
    let handler: IActivateAudioInterfaceCompletionHandler = Done(activation.clone()).into();
    let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID,
        Some(&pv as *const BlobVariant as *const PROPVARIANT), &handler).map_err(|e| format!("ActivateAudioInterfaceAsync: {e}"))?;
    // A timeout/panic abandons the waiter. Do not infer unload safety from a later zero callback count.
    let mut wait = ActivationWait { blocked: &UNLOAD_BLOCKED, completed: false };
    let t0 = Instant::now();
    while WaitForSingleObject(done as _, 200) != WAIT_OBJECT_0 {
        if t0.elapsed() > Duration::from_secs(30) { return Err("audio activation did not complete in 30 s".into()); }
    }
    let mut hr = HRESULT(0);
    let mut unk: Option<IUnknown> = None;
    op.GetActivateResult(&mut hr, &mut unk).map_err(|e| format!("GetActivateResult: {e}"))?;
    hr.ok().map_err(|e| format!("process loopback activation: {e}"))?;
    let client: IAudioClient = unk.ok_or("no audio client")?.cast().map_err(|e| format!("IAudioClient: {e}"))?;
    wait.completed = true;
    Ok(client)
}

/// 32-bit float at SR in `channels` channels laid out as `mask`. Float: while Spotify is lowered to -80 dB for item 3
/// (inject.rs) the signal is 10000x smaller, which 16 bits would not hold; float keeps it exact.
fn float_format(channels: u16, mask: u32) -> WAVEFORMATEXTENSIBLE {
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX { wFormatTag: 0xfffe /* WAVE_FORMAT_EXTENSIBLE */, nChannels: channels, nSamplesPerSec: SR,
            nAvgBytesPerSec: SR * 4 * channels as u32, nBlockAlign: 4 * channels, wBitsPerSample: 32, cbSize: 22 },
        Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: 32 },
        dwChannelMask: mask,
        SubFormat: GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71), // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
    }
}

unsafe fn init_capture(client: &IAudioClient, f: &WAVEFORMATEXTENSIBLE) -> windows::core::Result<()> {
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        2_000_000, 0, &f.Format, None)
}

unsafe fn capture_with(pid: u32, proc_h: usize, ev: usize, dsp: &mut Dsp) -> Result<(), String> {
    if ev == 0 { return Err("CreateEvent failed".into()); }
    let mut ch = CH;
    let mut client = loopback_client(pid)?;
    if let Err(e) = init_capture(&client, &float_format(CH as u16, MASK_7_1)) {
        // never seen; stereo is what every version before v0.3.3-rc.2 asked for. A failed client is not reused.
        log(&format!("beat: a 7.1 capture was refused ({e}); capturing in stereo"));
        ch = 2;
        client = loopback_client(pid)?;
        init_capture(&client, &float_format(2, 0x3)).map_err(|e| format!("Initialize: {e}"))?;
    }
    client.SetEventHandle(HANDLE(ev as *mut _)).map_err(|e| format!("SetEventHandle: {e}"))?;
    let cap: IAudioCaptureClient = client.GetService().map_err(|e| format!("GetService: {e}"))?;
    client.Start().map_err(|e| format!("Start: {e}"))?;
    let _ready = CaptureReady::new(&CAPTURE_READY); // cleared on errors, normal exit and panic
    let mut res = Ok(());
    let mut mono: Vec<f32> = Vec::with_capacity(4096);
    let mut stereo: Vec<f32> = Vec::with_capacity(8192);
    let mut around = Around::new(crate::inject::capture_gain(), crate::inject::volume_gen());
    let mut levels = ChannelLevels::new(ch);
    let mut center_said = false;
    while !STOP.load(Ordering::SeqCst) {
        if WaitForSingleObject(proc_h as _, 0) == WAIT_OBJECT_0 { log("beat: Spotify exited"); break; }
        if player_switched() { log("beat: switching the capture to the other player app"); break; }
        WaitForSingleObject(ev as _, 100);
        loop {
            let n = match cap.GetNextPacketSize() { Ok(n) => n, Err(e) => { res = Err(format!("GetNextPacketSize: {e}")); break; } };
            if n == 0 { break; }
            let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut::<u8>(), 0u32, 0u32, 0u64);
            if let Err(e) = cap.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc)) { res = Err(format!("GetBuffer: {e}")); break; }
            mono.clear();
            let comp = crate::inject::capture_gain(); // 1, or 1/V_LOW while Spotify is lowered
            let now = now_s();
            let around_line; // these logged after the buffer is released (the log writes a file)
            let (mut level_line, mut center) = (None, false);
            if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                mono.resize(frames as usize, 0.0);
                around_line = around.push(None, frames as usize, comp, crate::inject::volume_gen());
                crate::inject::push(None, frames as usize, now);
            } else {
                let s = std::slice::from_raw_parts(data as *const f32, frames as usize * ch);
                center = front_pair(s, ch, &mut stereo);
                level_line = levels.push(s, comp);
                mono.extend(stereo.chunks_exact(2).map(|c| (c[0] * 0.5 + c[1] * 0.5) * comp));
                around_line = around.push(Some(&stereo), frames as usize, comp, crate::inject::volume_gen());
                crate::inject::push(Some(&stereo), frames as usize, now);
            }
            let _ = cap.ReleaseBuffer(frames);
            if let Some(l) = around_line { log(&l); }
            if let Some(l) = level_line { log(&l); }
            if center && !center_said {
                center_said = true;
                log("beat: Spotify's audio has nothing in front left/right but has a center channel (a mono device?): the center goes to both sides");
            }
            dsp.push(&mono, qpc as f64 * 1e-7, flags & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32) != 0);
        }
        if res.is_err() { break; }
    }
    drop(_ready); // restore desktop output even if the client's Stop call takes time
    let _ = client.Stop();
    res
}

/// Issue #11 (Spotify quiet on some PCs): the capture's raw level (before the capture gain) for BEFORE seconds before and
/// AFTER seconds after each change of Spotify's volume by inject.rs (lowered to V_LOW, lowered again after something
/// raised it, put back: inject::volume_gen) or of the capture gain. An exact change moves the raw level by the volume
/// step (-80 dB when lowering from 1.00) and leaves the level as heard (raw x gain) where it was. The second the change
/// falls in is dropped; the first one after it holds Windows' volume ramp (and audio still on its way at the old
/// volume), so it is shown but left out of the change. inject.rs sets the volume and the gain a moment apart: changes
/// within the first second after a change are taken as part of it.
struct Around {
    acc: f64,              // the second being summed: raw stereo power, summed over its frames
    n: usize,              // its frames
    gain: f32,             // the capture gain of the seconds being summed
    gen: u32,              // inject::volume_gen at the last change
    hist: std::collections::VecDeque<f32>, // the last complete seconds at that gain, raw dBFS
    pending: Option<(f32, f32, Vec<f32>, Vec<f32>)>, // a change being logged: old gain, new gain, before, after
}

const AROUND_BEFORE: usize = 4;
const AROUND_AFTER: usize = 5;
const SILENT_DB: f32 = -150.0; // a second at or below this is silence (Spotify paused), not part of the change

impl Around {
    fn new(gain: f32, gen: u32) -> Self {
        Self { acc: 0.0, n: 0, gain, gen, hist: std::collections::VecDeque::new(), pending: None }
    }

    /// One capture packet (`None`: a silent one), the capture gain it was read with and inject::volume_gen. Returns a
    /// line to log when a change is complete (or cut short by the next one).
    fn push(&mut self, stereo: Option<&[f32]>, frames: usize, gain: f32, gen: u32) -> Option<String> {
        let mut out = None;
        if gain != self.gain || gen != self.gen {
            match &mut self.pending {
                Some(p) if p.3.is_empty() => p.1 = gain, // the same change, seen in two steps
                _ => {
                    out = self.pending.take().map(|p| Self::line(&p)); // changed again before AFTER: what there is
                    self.pending = Some((self.gain, gain, self.hist.drain(..).collect(), Vec::new()));
                }
            }
            self.gain = gain;
            self.gen = gen;
            self.acc = 0.0; // the second the change falls in is dropped
            self.n = 0;
        }
        if let Some(s) = stereo {
            self.acc += s.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>() * 0.5;
        }
        self.n += frames;
        if self.n < SR as usize { return out; }
        let db = if self.acc > 0.0 { (10.0 * (self.acc / self.n as f64).log10()) as f32 } else { -200.0 };
        self.acc = 0.0;
        self.n = 0;
        self.hist.push_back(db);
        if self.hist.len() > AROUND_BEFORE { self.hist.pop_front(); }
        if let Some(p) = &mut self.pending {
            p.3.push(db);
            if p.3.len() >= AROUND_AFTER { out = self.pending.take().map(|p| Self::line(&p)); }
        }
        out
    }

    fn line((from, to, before, after): &(f32, f32, Vec<f32>, Vec<f32>)) -> String {
        let list = |v: &[f32]| v.iter().map(|d| if *d <= SILENT_DB { "silent".to_string() } else { format!("{d:.1}") }).collect::<Vec<_>>().join(" ");
        let mean = |v: &[f32]| {
            let p: Vec<f64> = v.iter().filter(|d| **d > SILENT_DB).map(|d| 10f64.powf(*d as f64 / 10.0)).collect();
            if p.is_empty() { None } else { Some(10.0 * (p.iter().sum::<f64>() / p.len() as f64).log10()) }
        };
        let step = 20.0 * (*to as f64 / *from as f64).log10(); // the capture gain's step (+80 dB when lowering)
        let tail = after.get(1..).unwrap_or(&[]); // without the ramp
        let change = match (mean(before), mean(tail)) {
            (Some(b), Some(a)) => format!("raw change {:+.1} dB against a gain step of {step:+.1} dB: as heard {:+.1} dB", a - b, a - b + step),
            _ => "change not measured (one side silent or too short)".to_string(),
        };
        // the level reaching the game (raw x gain): still says something when one side is silence (Spotify is paused
        // at game start and when the player leaves the station, so a tune-in usually has silence before it)
        let heard = |v: &[f32], gain: f32| if v.is_empty() { "not measured".to_string() } else {
            mean(v).map_or("silent".to_string(), |m| format!("{:.1} dBFS", m + 20.0 * (gain as f64).log10()))
        };
        format!("capture: Spotify's volume changed (capture gain x{from} -> x{to}): raw dBFS per second before [{}] after [{}] \
            (the first after = the ramp); as heard: before {}, after {}; {change}", list(before), list(after),
            heard(before, *from), heard(tail, *to))
    }
}

/// The front pair of `ch`-channel frames into `out` (L R L R ...), non-finite samples as 0, finite ones unchanged:
/// sanitized before BOTH injection/loudness and mono beat analysis. A packet with nothing at all in front left/right
/// but something in the center (a mono source, which Windows may put in the center of a 7.1 capture) gives the center
/// to both sides; returns true when it did.
fn front_pair(input: &[f32], ch: usize, out: &mut Vec<f32>) -> bool {
    let fin = |x: f32| if x.is_finite() { x } else { 0.0 };
    out.clear();
    let center = ch >= 3
        && input.chunks_exact(ch).all(|f| fin(f[0]) == 0.0 && fin(f[1]) == 0.0)
        && input.chunks_exact(ch).any(|f| fin(f[2]) != 0.0);
    let (l, r) = if center { (2, 2) } else { (0, 1) };
    out.extend(input.chunks_exact(ch).flat_map(|f| [fin(f[l]), fin(f[r])]));
    center
}

/// Issues #11/#19: each channel's level as heard (raw x capture gain) over the first LEVELS_S seconds of sound of a
/// capture, logged once: shows where Spotify's audio lands on the reporters' devices.
struct ChannelLevels { ch: usize, sum: [f64; CH], frames: usize, done: bool }

impl ChannelLevels {
    fn new(ch: usize) -> Self { Self { ch: ch.min(CH), sum: [0.0; CH], frames: 0, done: false } }

    /// One packet (`ch`-channel frames) and the capture gain it was read with; a line to log once LEVELS_S seconds of
    /// packets with sound are in. Packets of only zeros don't count: Spotify paused still sends them, unflagged.
    fn push(&mut self, input: &[f32], gain: f32) -> Option<String> {
        if self.done || self.ch == 0 { return None; }
        if !input.iter().any(|x| x.is_finite() && *x != 0.0) { return None; }
        let g = gain as f64;
        for f in input.chunks_exact(self.ch) {
            for (k, &x) in f.iter().enumerate() {
                if x.is_finite() { let v = x as f64 * g; self.sum[k] += v * v; }
            }
        }
        self.frames += input.len() / self.ch;
        if self.frames < LEVELS_S * SR as usize { return None; }
        self.done = true;
        let names: &[&str] = if self.ch == CH { &NAMES } else { &NAMES[..2] };
        let list: Vec<String> = names.iter().enumerate().map(|(k, n)| {
            let ms = self.sum[k] / self.frames as f64;
            let db = if ms > 0.0 { 10.0 * ms.log10() } else { f64::NEG_INFINITY };
            if db <= SILENT_DB as f64 { format!("{n} silent") } else { format!("{n} {db:.1} dBFS") }
        }).collect();
        Some(format!("beat: Spotify's audio per channel over its first {LEVELS_S} s of sound (as heard): {}", list.join(", ")))
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn callback_retains_event_and_blocks_unload_after_waiter_leaves() {
        let activation = Activation::new().unwrap();
        let weak = Arc::downgrade(&activation);
        let handler: IActivateAudioInterfaceCompletionHandler = Done(activation.clone()).into();
        drop(activation); // the waiter timed out, but Windows still retains the handler
        assert!(weak.upgrade().is_some());
        assert!(!activations_idle());
        let owned = weak.upgrade().unwrap();
        assert_ne!(unsafe { SetEvent(owned.event as _) }, 0); // handle is still open
        drop(owned);
        drop(handler);
        assert!(weak.upgrade().is_none());
        assert!(activations_idle());
        // Cleanup on a Windows callback thread blocks unloading before any owned state can disappear.
        let activation = Activation::new().unwrap();
        let done = Done(activation.clone());
        std::thread::spawn(move || drop(done)).join().unwrap();
        assert!(UNLOAD_BLOCKED.load(Ordering::SeqCst));
        drop(activation);
        assert!(activations_idle());
        assert!(!can_unload());
    }

    #[test]
    fn abandoned_activation_blocks_unload_even_after_callback_cleanup() {
        let blocked = AtomicBool::new(false);
        { let _wait = ActivationWait { blocked: &blocked, completed: false }; }
        assert!(blocked.load(Ordering::SeqCst));
        // A subsequent successful activation/zero outstanding count must not clear the sticky safeguard.
        { let _wait = ActivationWait { blocked: &blocked, completed: true }; }
        assert!(blocked.load(Ordering::SeqCst));
        let successful = AtomicBool::new(false);
        { let _wait = ActivationWait { blocked: &successful, completed: true }; }
        assert!(!successful.load(Ordering::SeqCst));
    }

    #[test]
    fn capture_readiness_clears_on_exit_and_panic() {
        let ready = AtomicBool::new(false);
        { let _running = CaptureReady::new(&ready); assert!(ready.load(Ordering::SeqCst)); }
        assert!(!ready.load(Ordering::SeqCst));
        let _ = std::panic::catch_unwind(|| {
            let _running = CaptureReady::new(&ready);
            panic!("simulated capture failure");
        });
        assert!(!ready.load(Ordering::SeqCst));
    }

    #[test]
    fn level_around_a_volume_change() {
        // 4.5 s at -20 dBFS, lowered (x10000 gain) at the same loudness as heard, then 5 s of it in 10 ms packets
        // (the volume step counted first, the gain 3 packets later: one change)
        let mut a = Around::new(1.0, 0);
        let pkt = |amp: f32| vec![amp; 960];
        let mut lines = Vec::new();
        for _ in 0..450 { lines.extend(a.push(Some(&pkt(0.1)), 480, 1.0, 0)); }
        for _ in 0..3 { lines.extend(a.push(Some(&pkt(0.1)), 480, 1.0, 1)); }
        for _ in 0..500 { lines.extend(a.push(Some(&pkt(0.1 * 0.0001)), 480, 10000.0, 1)); }
        assert_eq!(lines.len(), 1, "{lines:?}");
        let l = &lines[0];
        assert!(l.contains("before [-20.0 -20.0 -20.0 -20.0]"), "{l}");
        assert!(l.contains("after [-100.0 -100.0 -100.0 -100.0 -100.0]"), "{l}");
        assert!(l.contains("raw change -80.0 dB against a gain step of +80.0 dB: as heard +0.0 dB"), "{l}");
        assert!(l.contains("as heard: before -20.0 dBFS, after -20.0 dBFS"), "{l}");
        // lowered again (same gain) after something raised it 6 dB above the lowered level: measured too
        let mut lines = Vec::new();
        for _ in 0..400 { lines.extend(a.push(Some(&pkt(0.2 * 0.0001)), 480, 10000.0, 1)); }
        for _ in 0..500 { lines.extend(a.push(Some(&pkt(0.1 * 0.0001)), 480, 10000.0, 2)); }
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("x10000 -> x10000") && lines[0].contains("raw change -6.0 dB against a gain step of +0.0 dB")
            && lines[0].contains("as heard: before -14.0 dBFS, after -20.0 dBFS"), "{}", lines[0]);
        // put back while paused: silence after, nothing measured; a change cut short logs what it has
        let mut lines = Vec::new();
        for _ in 0..200 { lines.extend(a.push(None, 480, 1.0, 3)); }
        for _ in 0..100 { lines.extend(a.push(Some(&pkt(0.1)), 480, 10000.0, 4)); }
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("x10000 -> x1") && lines[0].contains("before [-100.0") && lines[0].contains("after [silent silent]")
            && lines[0].contains("as heard: before -20.0 dBFS, after silent") && lines[0].contains("change not measured"), "{}", lines[0]);
    }

    #[test]
    fn stereo_is_finite_before_injection_and_measurement() {
        let mut output = vec![99.0];
        assert!(!front_pair(&[0.5, f32::NAN, f32::INFINITY, -0.5, f32::NEG_INFINITY, 0.0], 2, &mut output));
        assert_eq!(output, [0.5, 0.0, 0.0, -0.5, 0.0, 0.0]);
        assert!(output.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn front_pair_of_7_1() {
        let frame = |fl: f32, fr: f32, fc: f32, rest: f32| [fl, fr, fc, rest, rest, rest, rest, rest];
        let mut out = Vec::new();
        // the front pair as it is; the other channels (silent or not) never mixed in
        let s: Vec<f32> = [frame(0.5, -0.25, 0.0, 0.0), frame(f32::NAN, 0.1, 0.0, 0.3)].concat();
        assert!(!front_pair(&s, CH, &mut out));
        assert_eq!(out, [0.5, -0.25, 0.0, 0.1]);
        // nothing in front left/right, something in the center: the center to both sides
        let s: Vec<f32> = [frame(0.0, 0.0, 0.2, 0.0), frame(0.0, f32::NAN, -0.4, 0.0)].concat();
        assert!(front_pair(&s, CH, &mut out));
        assert_eq!(out, [0.2, 0.2, -0.4, -0.4]);
        // one sample in front left/right anywhere in the packet keeps the front pair
        let s: Vec<f32> = [frame(0.0, 0.0, 0.2, 0.0), frame(0.0, 0.01, 0.2, 0.0)].concat();
        assert!(!front_pair(&s, CH, &mut out));
        assert_eq!(out, [0.0, 0.0, 0.0, 0.01]);
        // all silent: silence, not the center path
        assert!(!front_pair(&[0.0; 16], CH, &mut out));
        assert_eq!(out, [0.0; 4]);
    }

    #[test]
    fn channel_levels_logged_once_after_ten_seconds() {
        let mut lv = ChannelLevels::new(CH);
        // packets of only zeros (Spotify paused) don't count toward the ten seconds
        assert!((0..2000).all(|_| lv.push(&[0.0; 480 * CH], 10.0).is_none()));
        // 0.1 in FL, 0.05 in FR (raw, x10 gain: -0 dB and -6 dB as heard), rest silent; 10 ms packets
        let pkt: Vec<f32> = (0..480).flat_map(|_| [0.1f32, 0.05, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]).collect();
        let lines: Vec<String> = (0..1001).filter_map(|_| lv.push(&pkt, 10.0)).collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("FL 0.0 dBFS, FR -6.0 dBFS, FC silent, LFE silent, BL silent, BR silent, SL silent, SR silent"), "{}", lines[0]);
        let mut lv = ChannelLevels::new(2);
        let pkt: Vec<f32> = (0..480).flat_map(|_| [0.1f32, 0.1]).collect();
        let lines: Vec<String> = (0..1000).filter_map(|_| lv.push(&pkt, 1.0)).collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].ends_with("FL -20.0 dBFS, FR -20.0 dBFS"), "{}", lines[0]);
    }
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
            let v = if v.is_finite() { v } else { 0.0 }; // a NaN would spread through every estimate after it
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
            let i = (c - tol..=c + tol).max_by(|a, b| r[*a].total_cmp(&r[*b]))?;
            let (a, b, cc) = (r[i - 1], r[i], r[i + 1]);
            let d = a - 2.0 * b + cc;
            // the vertex of the parabola through the three, only when b is their top, and within half a frame of i: at
            // the window's edge a neighbour can be higher, and a near-straight run (d close to 0) put the vertex
            // anywhere, thousands of frames off or below 0 (v0.3.1: an empty phase list, a panic, the game gone)
            let off = if d < 0.0 && b >= a && b >= cc { (0.5 * (a - cc) / d).clamp(-0.5, 0.5) } else { 0.0 };
            Some(i as f64 + off)
        };
        let mean_r = r[lmin..=lmax].iter().sum::<f64>() / (lmax - lmin + 1) as f64;
        let lf = match peak_near(4 * best, 4) {
            Some(p4) if r[p4.round() as usize] > mean_r => p4 / 4.0,
            _ => peak_near(best, 1).unwrap_or(best as f64),
        };
        if !lf.is_finite() || lf < (lmin / 2).max(1) as f64 || lf > (2 * lmax) as f64 { return; } // no usable period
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
        let Some((bi, &pb)) = ps.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)) else { return };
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

/// Issues #11 / #19 (the station quiet on some PCs, all of them on 8-channel devices): captures Spotify for 4 s as
/// stereo (what the mod asks for) and as 7.1 at the same time, and prints each channel's level. Run with Spotify
/// playing: `cargo test --release capture_layouts -- --ignored --nocapture`.
#[cfg(test)]
mod layout_probe {
    use super::*;

    #[test]
    #[ignore]
    fn capture_layouts() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            for l in crate::diag::sessions() { println!("{l}"); }
            let pid = spotify_root().expect("Spotify is not running");
            let layouts = [("stereo", float_format(2, 0x3)), ("7.1", float_format(CH as u16, MASK_7_1))];
            let mut open = Vec::new();
            for (name, f) in &layouts {
                let ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
                let client = loopback_client(pid).unwrap();
                init_capture(&client, f).unwrap();
                client.SetEventHandle(HANDLE(ev as *mut _)).unwrap();
                let cap: IAudioCaptureClient = client.GetService().unwrap();
                client.Start().unwrap();
                open.push((*name, f.Format.nChannels as usize, client, cap, vec![0f64; f.Format.nChannels as usize], 0usize));
            }
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_secs(4) {
                std::thread::sleep(Duration::from_millis(10));
                for (_, ch, _, cap, sum, frames_all) in open.iter_mut() {
                    while cap.GetNextPacketSize().unwrap_or(0) > 0 {
                        let (mut data, mut frames, mut flags) = (std::ptr::null_mut::<u8>(), 0u32, 0u32);
                        cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None).unwrap();
                        if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) == 0 && !data.is_null() {
                            let s = std::slice::from_raw_parts(data as *const f32, frames as usize * *ch);
                            for fr in s.chunks_exact(*ch) { for (k, x) in fr.iter().enumerate() { sum[k] += (*x as f64) * (*x as f64); } }
                        }
                        *frames_all += frames as usize;
                        let _ = cap.ReleaseBuffer(frames);
                    }
                }
            }
            for (name, ch, client, _, sum, n) in &open {
                let _ = client.Stop();
                let levels: Vec<String> = (0..*ch).map(|k| {
                    let rms = (sum[k] / (*n).max(1) as f64).sqrt();
                    format!("{} {}", NAMES[k], if rms > 0.0 { format!("{:.1} dBFS", 20.0 * rms.log10()) } else { "silent".into() })
                }).collect();
                println!("{name}: {n} frames, {}", levels.join(", "));
            }
        }
    }

    /// How much Spotify's audio really drops at each session volume the mod could set (V_LOW = 0.0001 is assumed to be
    /// exactly -80 dB): alternates 1.0 and each level in 1 s windows, 3 times each, and compares the capture's level.
    /// Spotify's session volume is back at 1.0 at the end. `cargo test --release session_volume_steps -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn session_volume_steps() {
        struct Back(Vec<windows::Win32::Media::Audio::ISimpleAudioVolume>);
        impl Drop for Back {
            fn drop(&mut self) { for v in &self.0 { unsafe { let _ = v.SetMasterVolume(1.0, std::ptr::null()); } } }
        }
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let pid = spotify_root().expect("Spotify is not running");
            let back = Back(crate::inject::spotify_sessions());
            assert!(!back.0.is_empty(), "no Spotify session");
            let ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
            let client = loopback_client(pid).unwrap();
            init_capture(&client, &float_format(2, 0x3)).unwrap();
            client.SetEventHandle(HANDLE(ev as *mut _)).unwrap();
            let cap: IAudioCaptureClient = client.GetService().unwrap();
            client.Start().unwrap();
            // mean square of the capture over `ms`, after skipping `skip` ms (the volume ramp)
            let window = |skip: u64, ms: u64| -> f64 {
                let t0 = Instant::now();
                let (mut ss, mut n) = (0f64, 0u64);
                while t0.elapsed() < Duration::from_millis(skip + ms) {
                    WaitForSingleObject(ev as _, 50);
                    while cap.GetNextPacketSize().unwrap_or(0) > 0 {
                        let (mut data, mut frames, mut flags) = (std::ptr::null_mut::<u8>(), 0u32, 0u32);
                        cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None).unwrap();
                        if t0.elapsed() >= Duration::from_millis(skip) {
                            n += frames as u64 * 2;
                            if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) == 0 && !data.is_null() {
                                let s = std::slice::from_raw_parts(data as *const f32, frames as usize * 2);
                                ss += s.iter().map(|x| (*x as f64) * (*x as f64)).sum::<f64>();
                            }
                        }
                        let _ = cap.ReleaseBuffer(frames);
                    }
                }
                if n == 0 { 0.0 } else { ss / n as f64 }
            };
            let set = |v: f32| for s in &back.0 { let _ = s.SetMasterVolume(v, std::ptr::null()); };
            let db = |x: f64| if x > 0.0 { 10.0 * x.log10() } else { f64::NEG_INFINITY };
            set(1.0);
            let _ = window(0, 500);
            for level in [0.1f32, 0.01, 0.001, 0.0001] {
                let mut drops = Vec::new();
                for _ in 0..3 {
                    set(1.0);
                    let a = window(200, 800);
                    set(level);
                    let l = window(200, 800);
                    set(1.0);
                    let b = window(200, 800);
                    drops.push(db(l) - db((a + b) / 2.0));
                }
                let expect = 20.0 * (level as f64).log10();
                let mean = drops.iter().sum::<f64>() / drops.len() as f64;
                println!("session volume {level}: expected {expect:.1} dB, measured {} (mean {mean:.1} dB, off by {:+.1} dB)",
                         drops.iter().map(|d| format!("{d:.1}")).collect::<Vec<_>>().join(" / "), mean - expect);
            }
            let _ = client.Stop();
            drop(back);
            for l in crate::diag::sessions() { println!("{l}"); }
        }
    }

    /// Spotify's loudness right now, as the mod measures songs (BS.1770, stereo capture of its process tree): one line
    /// every 3 s (that window, and everything so far). METER_S = seconds (default 120); METER_GAIN_DB = added gain
    /// (80 while the game has Spotify lowered). `cargo test --release spotify_meter -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn spotify_meter() {
        let secs: u64 = std::env::var("METER_S").ok().and_then(|v| v.parse().ok()).unwrap_or(120);
        let mut gain = 10f32.powf(std::env::var("METER_GAIN_DB").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0) / 20.0);
        struct Back(Vec<windows::Win32::Media::Audio::ISimpleAudioVolume>);
        impl Drop for Back {
            fn drop(&mut self) { for v in &self.0 { unsafe { let _ = v.SetMasterVolume(1.0, std::ptr::null()); } } }
        }
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            // METER_LOWER=1: Spotify held at V_LOW for the run (as in the game) and the capture made up by 1/V_LOW
            let _back = if std::env::var("METER_LOWER").is_ok() {
                let b = Back(crate::inject::spotify_sessions());
                for v in &b.0 { let _ = v.SetMasterVolume(crate::inject::V_LOW, std::ptr::null()); }
                gain /= crate::inject::V_LOW;
                Some(b)
            } else { None };
            for l in crate::diag::sessions() { println!("{l}"); }
            let pid = spotify_root().expect("Spotify is not running");
            let ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
            let client = loopback_client(pid).unwrap();
            init_capture(&client, &float_format(2, 0x3)).unwrap();
            client.SetEventHandle(HANDLE(ev as *mut _)).unwrap();
            let cap: IAudioCaptureClient = client.GetService().unwrap();
            client.Start().unwrap();
            let (t0, mut tw) = (Instant::now(), Instant::now());
            let (mut all, mut win) = (crate::loud::Meter::for_rate(SR), crate::loud::Meter::for_rate(SR));
            let show = |m: &crate::loud::Meter| m.integrated().map_or("silent".to_string(), |(l, s)| format!("{l:.1} LUFS ({s:.0} s)"));
            let (mut pk, mut sil, mut fr, mut ss) = (0u64, 0u64, 0u64, 0f64);
            while t0.elapsed() < Duration::from_secs(secs) {
                WaitForSingleObject(ev as _, 100);
                while cap.GetNextPacketSize().unwrap_or(0) > 0 {
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut::<u8>(), 0u32, 0u32);
                    cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None).unwrap();
                    pk += 1; fr += frames as u64;
                    if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 { sil += 1; }
                    if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) == 0 && !data.is_null() {
                        let s = std::slice::from_raw_parts(data as *const f32, frames as usize * 2);
                        ss += s.iter().map(|x| (*x as f64) * (*x as f64)).sum::<f64>();
                        all.push(s, gain);
                        win.push(s, gain);
                    }
                    let _ = cap.ReleaseBuffer(frames);
                }
                if tw.elapsed() >= Duration::from_secs(3) {
                    let raw = if fr > 0 && ss > 0.0 { format!("{:.1} dBFS", 10.0 * (ss / (fr * 2) as f64).log10()) } else { "zero".into() };
                    println!("{:>4} s  last 3 s: {:<18} so far: {:<18} ({pk} packets, {sil} flagged silent, {fr} frames, raw {raw})", t0.elapsed().as_secs(), show(&win), show(&all));
                    (pk, sil, fr, ss) = (0, 0, 0, 0.0);
                    win = crate::loud::Meter::for_rate(SR);
                    tw = Instant::now();
                }
            }
            let _ = client.Stop();
        }
    }
}

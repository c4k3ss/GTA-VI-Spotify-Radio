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
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IAgileObject, IAgileObject_Impl,
    CLSCTX_ALL, COINIT_MULTITHREADED};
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
    #[cfg(feature = "linux-proton")]
    if std::env::var_os("LARP_SPOTIFY_BRIDGE").is_none() {
        log("PipeWire: no Linux bridge; Windows WASAPI fallback is disabled");
        return;
    }
    #[cfg(feature = "linux-proton")]
    if let Some(dir) = std::env::var_os("LARP_SPOTIFY_BRIDGE") {
        let mut last_err = String::new();
        while !STOP.load(Ordering::SeqCst) {
            if let Err(e) = pipewire(std::path::Path::new(&dir)) {
                let error = e.to_string();
                if last_err != error {
                    log(&format!("PipeWire: waiting for host audio: {error}"));
                    last_err = error;
                }
                if !nap(1000) { break; }
            } else {
                break;
            }
        }
        return;
    }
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
        if announced != pid { log(&format!("beat: capturing Spotify's audio (process tree of pid {pid})")); announced = pid; }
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

#[cfg(feature = "linux-proton")]
#[path = "audio_ring.rs"]
mod audio_ring;

/// A shared view, not buffered file reads: publication and PCM reuse validation
/// require atomic loads from the same pages mapped by the native writer.
#[cfg(feature = "linux-proton")]
struct AudioView(windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS);

#[cfg(feature = "linux-proton")]
impl AudioView {
    fn open(audio: &std::fs::File) -> std::io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, PAGE_READONLY,
        };
        if audio.metadata()?.len() != audio_ring::BYTES as u64 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid audio ring size"));
        }
        unsafe {
            let mapping = CreateFileMappingW(audio.as_raw_handle(), std::ptr::null(),
                PAGE_READONLY, 0, 0, std::ptr::null());
            if mapping.is_null() { return Err(std::io::Error::last_os_error()); }
            let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, audio_ring::BYTES);
            let error = std::io::Error::last_os_error();
            CloseHandle(mapping);
            if view.Value.is_null() { return Err(error); }
            Ok(Self(view))
        }
    }
}

#[cfg(feature = "linux-proton")]
impl Drop for AudioView {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::System::Memory::UnmapViewOfFile(self.0); }
    }
}

/// Read published stereo blocks from the Linux helper's per-session ring.
#[cfg(feature = "linux-proton")]
fn pipewire(dir: &std::path::Path) -> std::io::Result<()> {
    let audio = std::fs::File::open(dir.join("audio"))?;
    let view = AudioView::open(&audio)?;
    // The view outlives the ring, and the host never truncates a live session.
    let ring = unsafe { audio_ring::Ring::from_raw(view.0.Value.cast()) };
    let _ready = CaptureReady::new(&CAPTURE_READY);
    let mut dsp = Dsp::new();
    let mut seq = 0u32;
    let mut raw = [0u8;audio_ring::BLOCK];
    let mut stereo = [0f32;1920];
    let mut mono = [0f32;960];
    let mut report = now_s();
    let mut peak = 0f32;
    let mut check = Instant::now();
    let mut feeding = false;
    log("PipeWire: ready, 48 kHz stereo");
    while !STOP.load(Ordering::SeqCst) {
        if check.elapsed() >= Duration::from_secs(2) {
            let live = std::fs::metadata(dir.join("ready"))
                .and_then(|m| m.modified())
                .and_then(|t| t.elapsed().map_err(std::io::Error::other))
                .is_ok_and(|age| age < Duration::from_secs(5));
            if !live { return Err(std::io::Error::other("host heartbeat stopped")); }
            check = Instant::now();
        }
        let end = ring.head();
        let feed = crate::inject::feeding();
        if !feed || !feeding {
            // Keep consuming the shared ring, but never replay a menu's backlog.
            seq = end;
            if feeding != feed { dsp = Dsp::new(); }
        }
        feeding = feed;
        let mut gap = end.wrapping_sub(seq)>12;
        if gap { seq=end.wrapping_sub(3); }
        let now = now_s();
        while seq != end {
            if !ring.read(seq, &mut raw) {
                // The writer lapped this copy. Drop the partial block and
                // re-anchor on the next poll; never send torn PCM to the mixer.
                seq = ring.head();
                dsp = Dsp::new();
                break;
            }
            for (out,bytes) in stereo.iter_mut().zip(raw.chunks_exact(2)) {
                *out = i16::from_le_bytes([bytes[0],bytes[1]]) as f32/32768.;
                peak=peak.max(out.abs());
            }
            for (out,pair) in mono.iter_mut().zip(stereo.chunks_exact(2)) {
                *out=(pair[0]+pair[1])*0.5;
            }
            crate::inject::push(Some(&stereo),960,now);
            dsp.push(&mono,now-f64::from(end.wrapping_sub(seq))*0.02,gap);
            gap=false;
            seq=seq.wrapping_add(1);
            if now-report>5. {
                log(&format!("PipeWire: packets={seq} peak={peak:.3} {}",crate::inject::stats()));
                report=now;
                peak=0.;
            }
        }
        std::thread::sleep(Duration::from_millis(7));
    }
    Ok(())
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

/// The audio session our capture runs in (rc.3, the game's volume in Windows' mixer). Windows scales a capture by the
/// volume of the session it runs in. In the game's own session that was the game's volume in Windows' mixer (vodka.exe
/// at 70%: -3.1 dB), and the game applied it again as it played our audio: the station came out quieter than the game's
/// own stations by that much. Measured 2026-12-17 (layout_probe::capture_session_volume / capture_session_mixer): a
/// capture in a session of its own escapes the game session's volume, but its own session's volume scales it the same
/// way, and Windows 11's volume mixer moves every session of an app together. So the capture runs in this session and
/// SessionVolume undoes whatever volume it has.
const CAPTURE_SESSION: GUID = GUID::from_u128(0x6a3c1f52_8d47_4e0b_9b1e_5f2a7c93d41e);

/// 1 / the capture session's volume (f32 bits, low half), set by SessionVolume; inject::capture_gain multiplies it in.
/// High half: the volume thread that may set it (VolumeWatch; 0 = none). A thread held up past its Drop's wait is left
/// running, and its late reads must not change the gain of the capture after it (review 2026-12-18).
static SESSION_GAIN: AtomicU64 = AtomicU64::new(0x3f80_0000);
/// The last volume thread's number (VolumeWatch::start).
static NEXT_WATCH: AtomicU32 = AtomicU32::new(0);

/// Set the gain for volume thread `id`, if the gain is still that thread's.
fn set_gain(id: u32, g: f32) {
    let _ = SESSION_GAIN.try_update(Ordering::SeqCst, Ordering::SeqCst,
                                    |c| ((c >> 32) as u32 == id).then_some((id as u64) << 32 | g.to_bits() as u64));
}
/// Give the gain to volume thread `id` (0: to none), back at 1.
fn give_gain(id: u32) { SESSION_GAIN.store((id as u64) << 32 | 1f32.to_bits() as u64, Ordering::SeqCst); }

/// What the capture's session volume takes off, given back (inject::capture_gain): 1 while no capture runs.
pub fn session_gain() -> f32 { f32::from_bits(SESSION_GAIN.load(Ordering::Relaxed) as u32) }

/// The gain that undoes a session volume `v`. Muted or (nearly) 0: the capture is silent, nothing to give back.
fn undo_volume(v: f32, muted: bool) -> f32 {
    if muted || !v.is_finite() || v < 0.001 { 1.0 } else { 1.0 / v.min(1.0) }
}

/// Does a session instance id (`...|...%b{GUID}|1%b<pid>`) name the session `guid`?
fn names_session(id: &str, guid: &GUID) -> bool {
    id.to_ascii_uppercase().contains(&format!("%B{{{guid:?}}}").to_ascii_uppercase())
}

/// The volume control of this process's audio session `guid`: on the default output device first, then on the others.
unsafe fn find_session(guid: &GUID) -> Option<ISimpleAudioVolume> {
    let me = std::process::id();
    let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
    let mut devs = Vec::new();
    if let Ok(d) = en.GetDefaultAudioEndpoint(eRender, eConsole) { devs.push(d); }
    if let Ok(col) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) {
        for i in 0..col.GetCount().unwrap_or(0) { if let Ok(d) = col.Item(i) { devs.push(d); } }
    }
    for dev in devs {
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
        let Ok(se) = mgr.GetSessionEnumerator() else { continue };
        for j in 0..se.GetCount().unwrap_or(0) {
            let Ok(c) = se.GetSession(j) else { continue };
            let Ok(c2) = c.cast::<IAudioSessionControl2>() else { continue };
            if c2.GetProcessId().unwrap_or(0) != me { continue; }
            let Ok(p) = c2.GetSessionInstanceIdentifier() else { continue };
            let id = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            if names_session(&id, guid) { return c.cast().ok(); }
        }
    }
    None
}

/// Follows the capture session's volume into SESSION_GAIN (see CAPTURE_SESSION), on a thread of its own (VolumeWatch).
/// The lookup walks every output device, so it runs when the capture starts and again only after a failed read, a
/// second apart and SESSION_TRIES times per capture at most.
struct SessionVolume {
    guid: GUID,
    id: u32,                     // the volume thread's number (set_gain)
    vol: Option<ISimpleAudioVolume>,
    tries: u32,                  // lookups left for this capture
    find_at: Option<Instant>,    // the next lookup (None: none due)
    read_at: Instant,
    last: (f32, bool),           // volume and mute as last read
    settled_at: Option<Instant>, // when it last changed (a drag in the mixer moves it in many steps): logged 1 s later
    logged: Option<(f32, bool)>,
}

const SESSION_READ: Duration = Duration::from_millis(50);
const SESSION_TRIES: u32 = 5;

impl SessionVolume {
    fn new(guid: GUID, id: u32) -> Self {
        let now = Instant::now();
        Self { guid, id, vol: None, tries: SESSION_TRIES, find_at: Some(now), read_at: now, last: (-1.0, false), settled_at: None,
               logged: None }
    }

    unsafe fn tick(&mut self) {
        let now = Instant::now();
        if now < self.read_at { return; }
        self.read_at = now + SESSION_READ;
        if self.vol.is_none() {
            match self.find_at { Some(at) if now >= at => {}, _ => return }
            let t0 = Instant::now();
            self.vol = find_session(&self.guid);
            self.tries = self.tries.saturating_sub(1);
            if self.vol.is_some() {
                self.find_at = None;
                log(&format!("beat: the capture's audio session found ({} ms)", t0.elapsed().as_millis()));
            } else if self.tries > 0 {
                self.find_at = Some(now + Duration::from_secs(1));
                return;
            } else {
                self.find_at = None;
                set_gain(self.id, 1.0);
                log(&format!("beat: the capture's audio session is not listed on any output device ({SESSION_TRIES} lookups); \
                              if the game is below 100% in Windows' volume mixer, the station comes out quieter by that much"));
                return;
            }
        }
        let read = self.vol.as_ref().and_then(|v| Some((v.GetMasterVolume().ok()?, v.GetMute().ok()?.as_bool())));
        let Some((v, muted)) = read else {
            // the session went away (its device?): looked up again in a second, while lookups are left
            self.vol = None;
            if self.tries > 0 { self.find_at = Some(now + Duration::from_secs(1)); }
            set_gain(self.id, 1.0);
            return;
        };
        set_gain(self.id, undo_volume(v, muted));
        if (v - self.last.0).abs() > 0.001 || muted != self.last.1 { self.last = (v, muted); self.settled_at = Some(now); }
        if self.settled_at.is_some_and(|t| now.duration_since(t) >= Duration::from_secs(1)) {
            self.settled_at = None;
            if self.logged.map_or(true, |(l, m)| (l - v).abs() > 0.005 || m != muted) {
                self.logged = Some((v, muted));
                log(&format!("beat: the capture's session is at {:.0}%{} in Windows' volume mixer (the game's volume there); \
                              the captured audio x{:.2} to give it back", v * 100.0, if muted { ", muted" } else { "" },
                             undo_volume(v, muted)));
            }
        }
    }
}

impl Drop for SessionVolume {
    fn drop(&mut self) { set_gain(self.id, 1.0); }
}

/// SessionVolume on a thread of its own, one per capture: its reads (GetMasterVolume and GetMute took 5 to 35 ms in the
/// game, 2026-12-18, against 0.2 ms in a test) and its lookup no longer hold up the capture thread, where the slowest
/// read of a session came with its only underrun. Stopped and waited for when the capture ends.
struct VolumeWatch { stop: Arc<AtomicBool>, thread: Option<JoinHandle<()>> }

impl VolumeWatch {
    fn start(guid: GUID) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let id = NEXT_WATCH.fetch_add(1, Ordering::SeqCst).wrapping_add(1).max(1);
        give_gain(id);
        let thread = match std::thread::Builder::new().name("vi_radio session volume".into()).spawn(move || watch_session(guid, id, &s)) {
            Ok(h) => Some(h),
            Err(e) => {
                log(&format!("beat: no thread for the capture session's volume ({e}); with the game below 100% in Windows' \
                              volume mixer, the station comes out quieter by that much"));
                None
            }
        };
        Self { stop, thread }
    }
}

impl Drop for VolumeWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let Some(h) = self.thread.take() else { return };
        use std::os::windows::io::AsRawHandle;
        if unsafe { WaitForSingleObject(h.as_raw_handle() as _, 2000) } == WAIT_OBJECT_0 { let _ = h.join(); return; }
        // held up in a call into Windows: it runs our code again when that returns, so the DLL stays loaded (can_unload)
        UNLOAD_BLOCKED.store(true, Ordering::SeqCst);
        give_gain(0); // taken from it: its late reads change nothing
        log("beat: the capture session's volume thread did not stop within 2 s; keeping the DLL loaded until game exit");
    }
}

/// The volume thread: SessionVolume read every SESSION_READ until `stop`. A panic of ours ends it (logged by the hook)
/// with the gain back at 1, as without the fix.
fn watch_session(guid: GUID, id: u32, stop: &AtomicBool) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        {
            let mut sv = SessionVolume::new(guid, id);
            while !stop.load(Ordering::SeqCst) {
                sv.tick();
                std::thread::sleep(SESSION_READ);
            }
        }
        CoUninitialize();
    }));
    set_gain(id, 1.0);
}

/// The capture thread's own timing while our audio goes through the game, per 30 s: the longest gap between packets
/// (a gap the game's queue does not cover is an underrun) and the longest packet's work. Logged only when one of them
/// is long (rc.3: underruns came with the mixer fix, 2026-12-17).
struct CaptureTiming { from: Instant, last: Option<Instant>, gap: Duration, work: Duration }

impl CaptureTiming {
    fn new() -> Self { Self { from: Instant::now(), last: None, gap: Duration::ZERO, work: Duration::ZERO } }
    fn packet(&mut self, now: Instant, feeding: bool) {
        if let (Some(l), true) = (self.last, feeding) { self.gap = self.gap.max(now.duration_since(l)); }
        self.last = Some(now);
    }
    fn line(&mut self) -> Option<String> {
        if self.from.elapsed() < Duration::from_secs(30) { return None; }
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        let out = (self.gap > Duration::from_millis(25) || self.work > Duration::from_millis(10))
            .then(|| format!("beat: capture timing over 30 s: longest gap between packets {:.0} ms, longest packet work {:.1} ms",
                             ms(self.gap), ms(self.work)));
        *self = Self { last: self.last, ..Self::new() };
        out
    }
}

/// `session`: our own audio session (CAPTURE_SESSION), or None for the process's default one.
unsafe fn init_capture(client: &IAudioClient, f: &WAVEFORMATEXTENSIBLE, session: Option<&GUID>) -> windows::core::Result<()> {
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        2_000_000, 0, &f.Format, session.map(|g| g as *const GUID))
}

/// A refused own session or 7.1 layout was logged (once per game).
static INIT_SAID: AtomicBool = AtomicBool::new(false);

unsafe fn capture_with(pid: u32, proc_h: usize, ev: usize, dsp: &mut Dsp) -> Result<(), String> {
    if ev == 0 { return Err("CreateEvent failed".into()); }
    // 7.1 in our own session, then 7.1 in the game's, then stereo the same way (stereo is what every version before
    // v0.3.3-rc.2 asked for; neither refusal has been seen). A client whose Initialize failed is not reused.
    let mut client = loopback_client(pid)?;
    let mut picked = None;
    let mut refused = Vec::new();
    for (k, (c, mask, own)) in [(CH, MASK_7_1, true), (CH, MASK_7_1, false), (2, 0x3, true), (2, 0x3, false)].into_iter().enumerate() {
        if k > 0 { client = loopback_client(pid)?; }
        match init_capture(&client, &float_format(c as u16, mask), own.then_some(&CAPTURE_SESSION)) {
            Ok(()) => { picked = Some((c, own)); break; }
            Err(e) => refused.push(format!("{} in {}: {e}", if c == 2 { "stereo" } else { "7.1" }, if own { "its own session" } else { "the game's" })),
        }
    }
    let Some((ch, own)) = picked else { return Err(format!("Initialize: {}", refused.join("; "))); };
    if !refused.is_empty() && !INIT_SAID.swap(true, Ordering::Relaxed) {
        log(&format!("beat: capture refused ({}); capturing {} in {}", refused.join("; "), if ch == 2 { "stereo" } else { "7.1" },
                     if own { "its own audio session" } else { "the game's audio session" }));
    }
    // the capture session's volume, undone in capture_gain (see CAPTURE_SESSION): followed on its own thread
    let _volume = VolumeWatch::start(if own { CAPTURE_SESSION } else { GUID::zeroed() });
    let mut timing = CaptureTiming::new();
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
        WaitForSingleObject(ev as _, 100);
        loop {
            let n = match cap.GetNextPacketSize() { Ok(n) => n, Err(e) => { res = Err(format!("GetNextPacketSize: {e}")); break; } };
            if n == 0 { break; }
            let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut::<u8>(), 0u32, 0u32, 0u64);
            if let Err(e) = cap.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc)) { res = Err(format!("GetBuffer: {e}")); break; }
            let t_packet = Instant::now();
            timing.packet(t_packet, crate::inject::feeding());
            mono.clear();
            let comp = crate::inject::capture_gain(); // 1, or 1/V_LOW while Spotify is lowered; x 1/session volume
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
            timing.work = timing.work.max(t_packet.elapsed());
        }
        if let Some(l) = timing.line() { log(&l); }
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
        format!("capture: Spotify's volume or the capture session's changed (capture gain x{from} -> x{to}): raw dBFS per second before [{}] after [{}] \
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
                init_capture(&client, f, Some(&CAPTURE_SESSION)).unwrap();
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
            init_capture(&client, &float_format(2, 0x3), Some(&CAPTURE_SESSION)).unwrap();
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
            init_capture(&client, &float_format(2, 0x3), Some(&CAPTURE_SESSION)).unwrap();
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

    /// Mixer bug probe (rc.3). In the game, Windows applied the game's volume in its mixer (vodka.exe at 70%: -3.1 dB)
    /// to our process-loopback capture of Spotify, and then again to our audio as the game played it. Does the
    /// capturing process's output volume scale its capture live, or only when a capture starts, and does a capture in a
    /// session of its own (own session GUID) escape it? This process keeps an output stream running (silence), as the
    /// game does: that session's volume is what the mixer's slider for this process sets. Needs a song playing in
    /// Spotify. `cargo test --release capture_session_volume -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn capture_session_volume() {
        use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
        const OWN: GUID = CAPTURE_SESSION;
        const QUIET: f64 = 1e-8; // mean square of -80 dBFS: below that the capture heard nothing
        type Cap = (IAudioClient, IAudioCaptureClient);
        struct Back(ISimpleAudioVolume);
        impl Drop for Back {
            fn drop(&mut self) { unsafe { let _ = self.0.SetMasterVolume(1.0, std::ptr::null()); } }
        }
        let db = |x: f64| 10.0 * x.max(1e-30).log10();
        let mean = |v: &[f64]| if v.is_empty() { f64::NAN } else { v.iter().sum::<f64>() / v.len() as f64 };
        let list = |v: &[f64]| v.iter().map(|d| format!("{d:+.1}")).collect::<Vec<_>>().join(" / ");
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let pid = spotify_root().expect("Spotify is not running");
            let me = std::process::id();
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            // this process's audio sessions on every device: state, volume, id (it holds the session GUID)
            let sessions = |when: &str| {
                println!("sessions of this process ({when}):");
                for flow in [eRender, eCapture] {
                    let Ok(col) = en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else { continue };
                    for i in 0..col.GetCount().unwrap_or(0) {
                        let Ok(dev) = col.Item(i) else { continue };
                        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
                        let Ok(se) = mgr.GetSessionEnumerator() else { continue };
                        for j in 0..se.GetCount().unwrap_or(0) {
                            let Ok(c) = se.GetSession(j) else { continue };
                            let Ok(c2) = c.cast::<IAudioSessionControl2>() else { continue };
                            if c2.GetProcessId().unwrap_or(0) != me { continue; }
                            let id = c2.GetSessionInstanceIdentifier().map(|p| {
                                let s = p.to_string().unwrap_or_default();
                                CoTaskMemFree(Some(p.0 as *const _));
                                s
                            }).unwrap_or_default();
                            let vol = c.cast::<ISimpleAudioVolume>().ok().and_then(|v| v.GetMasterVolume().ok());
                            println!("  {} state {} volume {vol:?}: {id}", if flow == eRender { "output" } else { "input" },
                                     c.GetState().map_or(-1, |s| s.0));
                        }
                    }
                }
            };
            let dev = en.GetDefaultAudioEndpoint(eRender, eConsole).unwrap();
            let out: IAudioClient = dev.Activate(CLSCTX_ALL, None).unwrap();
            let mix = out.GetMixFormat().unwrap();
            out.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 2_000_000, 0, mix, None).unwrap();
            let size = out.GetBufferSize().unwrap();
            let rc: IAudioRenderClient = out.GetService().unwrap();
            let rv: ISimpleAudioVolume = out.GetService().unwrap();
            let _back = Back(rv.clone());
            let set = |v: f32| rv.SetMasterVolume(v, std::ptr::null()).unwrap();
            set(1.0);
            // the output stream stays fed (silence): a game's never idles
            let feed = || {
                let pad = out.GetCurrentPadding().unwrap_or(size).min(size);
                let n = size - pad;
                if n > 0 && rc.GetBuffer(n).is_ok() { let _ = rc.ReleaseBuffer(n, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32); }
            };
            feed();
            out.Start().unwrap();
            // as the mod opens it (init_capture): 7.1 float, event driven (a polled capture can stay empty)
            let f = float_format(CH as u16, MASK_7_1);
            let nch = CH;
            let open = |own: bool| -> Result<Cap, String> {
                let client = loopback_client(pid)?;
                let guid: Option<*const GUID> = if own { Some(&OWN as *const GUID) } else { None };
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, 2_000_000, 0, &f.Format, guid).map_err(|e| format!("Initialize: {e}"))?;
                let ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
                client.SetEventHandle(HANDLE(ev as *mut _)).map_err(|e| format!("SetEventHandle: {e}"))?;
                let cap: IAudioCaptureClient = client.GetService().map_err(|e| format!("capture client: {e}"))?;
                client.Start().map_err(|e| format!("Start: {e}"))?;
                Ok((client, cap))
            };
            // mean square of each capture over `ms`, after 300 ms that are thrown away (the volume ramp, and audio
            // captured before a change)
            let window = |caps: &[&Cap], ms: u64| -> Vec<f64> {
                let t0 = Instant::now();
                let mut acc = vec![(0f64, 0u64); caps.len()];
                while t0.elapsed() < Duration::from_millis(300 + ms) {
                    feed();
                    std::thread::sleep(Duration::from_millis(10));
                    let take = t0.elapsed() >= Duration::from_millis(300);
                    for (k, (_, cap)) in caps.iter().enumerate() {
                        while cap.GetNextPacketSize().unwrap_or(0) > 0 {
                            let (mut data, mut frames, mut flags) = (std::ptr::null_mut::<u8>(), 0u32, 0u32);
                            if cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None).is_err() { break; }
                            if take {
                                acc[k].1 += frames as u64 * nch as u64;
                                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) == 0 && !data.is_null() {
                                    let s = std::slice::from_raw_parts(data as *const f32, frames as usize * nch);
                                    acc[k].0 += s.iter().map(|x| (*x as f64) * (*x as f64)).sum::<f64>();
                                }
                            }
                            let _ = cap.ReleaseBuffer(frames);
                        }
                    }
                }
                acc.iter().map(|(s, n)| if *n == 0 { 0.0 } else { s / *n as f64 }).collect()
            };
            let heard = |m: &[f64]| if m[0] < QUIET { panic!("the capture heard nothing ({:.1} dBFS): play a song in Spotify and run again", db(m[0])); };

            sessions("before the captures");
            let def = open(false).expect("capture in the default session");
            let own = open(true);
            match &own { Ok(_) => println!("capture in its own session: opened"), Err(e) => println!("capture in its own session: REFUSED ({e})") }
            sessions("with the captures open");
            let caps: Vec<&Cap> = match &own { Ok(o) => vec![&def, o], Err(_) => vec![&def] };
            // a capture can take a moment before its first audio: wait for it (5 s at most)
            let mut first = window(&caps[..], 1000);
            for _ in 0..4 { if first[0] >= QUIET { break; } first = window(&caps[..], 1000); }
            heard(&first);
            println!("level at 1.0: default session {:.1} dBFS{}", db(first[0]),
                     if caps.len() > 1 { format!(", own session {:.1} dBFS", db(first[1])) } else { String::new() });

            println!("\nLIVE: this process's output volume changes while the captures run (4 times 1.0 / v / 1.0)");
            for v in [0.7f32, 0.5] {
                let exp = 20.0 * (v as f64).log10();
                let (mut d_abs, mut o_abs, mut pair) = (Vec::new(), Vec::new(), Vec::new());
                for _ in 0..4 {
                    set(1.0); let a = window(&caps[..], 1000);
                    set(v); let l = window(&caps[..], 1000);
                    if v == 0.7 && d_abs.is_empty() { sessions("output at 0.7"); }
                    set(1.0); let b = window(&caps[..], 1000);
                    heard(&a); heard(&b);
                    d_abs.push(db(l[0]) - db((a[0] + b[0]) / 2.0));
                    if caps.len() > 1 {
                        o_abs.push(db(l[1]) - db((a[1] + b[1]) / 2.0));
                        // own minus default in the same windows: the music cancels out
                        let full = (db(a[1]) - db(a[0]) + db(b[1]) - db(b[0])) / 2.0;
                        pair.push(db(l[1]) - db(l[0]) - full);
                    }
                }
                println!("at {v} ({exp:+.2} dB if it applies):");
                println!("  default session: {:+.2} dB ({})", mean(&d_abs), list(&d_abs));
                if caps.len() > 1 {
                    println!("  own session:     {:+.2} dB ({})", mean(&o_abs), list(&o_abs));
                    println!("  own minus default, same windows: {:+.2} dB ({}); {:+.2} = own escapes it, 0 = both get it",
                             mean(&pair), list(&pair), -exp);
                }
            }
            set(1.0);
            for c in &caps { let _ = c.0.Stop(); }
            drop(caps);
            drop(def);
            drop(own);

            println!("\nAT START: captures opened while the output is already at 1.0 or 0.7 (3 times each)");
            let (mut lvl, mut pairs) = ([Vec::new(), Vec::new()], [Vec::new(), Vec::new()]);
            for _ in 0..3 {
                for (k, v) in [1.0f32, 0.7].into_iter().enumerate() {
                    set(v);
                    window(&[], 300);
                    let d = open(false).expect("capture in the default session");
                    let o = open(true).ok();
                    let caps: Vec<&Cap> = match &o { Some(o) => vec![&d, o], None => vec![&d] };
                    let m = window(&caps[..], 1500);
                    heard(&m);
                    lvl[k].push(db(m[0]));
                    if m.len() > 1 { pairs[k].push(db(m[1]) - db(m[0])); }
                    for c in &caps { let _ = c.0.Stop(); }
                }
            }
            set(1.0);
            println!("  default session level: at 1.0 {:.1} dBFS ({}), at 0.7 {:.1} dBFS ({}) (music varies between runs)",
                     mean(&lvl[0]), list(&lvl[0]), mean(&lvl[1]), list(&lvl[1]));
            if !pairs[0].is_empty() {
                println!("  own minus default: at 1.0 {:+.2} dB ({}), at 0.7 {:+.2} dB ({}); +3.10 more at 0.7 = own escapes it",
                         mean(&pairs[0]), list(&pairs[0]), mean(&pairs[1]), list(&pairs[1]));
            }

            // the own session has a volume of its own: does it scale the capture too?
            println!("\nOWN SESSION'S VOLUME: the own session's volume set to 0.7 (3 times 1.0 / 0.7 / 1.0)");
            let d = open(false).expect("capture in the default session");
            let o = open(true).expect("capture in its own session");
            let caps: Vec<&Cap> = vec![&d, &o];
            let ov = find_session(&OWN).expect("the own session is not listed on any output device");
            let _back2 = Back(ov.clone());
            let mut pair = Vec::new();
            for _ in 0..3 {
                ov.SetMasterVolume(1.0, std::ptr::null()).unwrap(); let a = window(&caps[..], 1000);
                ov.SetMasterVolume(0.7, std::ptr::null()).unwrap(); let l = window(&caps[..], 1000);
                ov.SetMasterVolume(1.0, std::ptr::null()).unwrap(); let b = window(&caps[..], 1000);
                heard(&a); heard(&b);
                let full = (db(a[1]) - db(a[0]) + db(b[1]) - db(b[0])) / 2.0;
                pair.push(db(l[1]) - db(l[0]) - full);
            }
            println!("  own minus default: {:+.2} dB ({}); -3.10 = its volume scales the capture, 0 = it does not", mean(&pair), list(&pair));
            for c in &caps { let _ = c.0.Stop(); }
            sessions("at the end");
            let _ = out.Stop();
        }
    }

    /// How long SessionVolume's read (GetMasterVolume + GetMute on the capture's own session) takes: it runs on the
    /// capture thread every 50 ms. `cargo test --release session_read_cost -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn session_read_cost() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let pid = spotify_root().expect("Spotify is not running");
            let client = loopback_client(pid).unwrap();
            init_capture(&client, &float_format(CH as u16, MASK_7_1), Some(&CAPTURE_SESSION)).unwrap();
            let ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
            client.SetEventHandle(HANDLE(ev as *mut _)).unwrap();
            client.Start().unwrap();
            let t0 = Instant::now();
            let v = find_session(&CAPTURE_SESSION).expect("own session not found");
            println!("lookup: {:.2} ms", t0.elapsed().as_secs_f64() * 1e3);
            let mut us: Vec<f64> = (0..400).map(|_| {
                let t = Instant::now();
                let _ = v.GetMasterVolume();
                let _ = v.GetMute();
                let d = t.elapsed().as_secs_f64() * 1e6;
                std::thread::sleep(Duration::from_millis(5));
                d
            }).collect();
            us.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!("read (volume + mute), 400 times: min {:.0} us, median {:.0} us, 99% {:.0} us, max {:.0} us",
                     us[0], us[200], us[396], us[399]);
            let _ = client.Stop();
        }
    }

    /// Packet timing of a capture in the default session, in its own session, and in its own session with
    /// SessionVolume's 50 ms reads: gaps between packets (a long one starves the game's queue). 12 s each, event driven
    /// as capture_with. `cargo test --release capture_packet_timing -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn capture_packet_timing() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let pid = spotify_root().expect("Spotify is not running");
            for (name, own, reads) in [("default session", false, false), ("own session", true, false),
                                       ("own session + 50 ms reads", true, true), ("default session again", false, false)] {
                let client = loopback_client(pid).unwrap();
                init_capture(&client, &float_format(CH as u16, MASK_7_1), own.then_some(&CAPTURE_SESSION)).unwrap();
                let ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
                client.SetEventHandle(HANDLE(ev as *mut _)).unwrap();
                let cap: IAudioCaptureClient = client.GetService().unwrap();
                client.Start().unwrap();
                let mut sv = SessionVolume::new(CAPTURE_SESSION, 0);
                let t0 = Instant::now();
                let mut last: Option<Instant> = None;
                let (mut n, mut frames_all, mut gaps) = (0u64, 0u64, Vec::new());
                let mut wakes = 0u64;
                while t0.elapsed() < Duration::from_secs(12) {
                    WaitForSingleObject(ev, 100);
                    wakes += 1;
                    if reads { sv.tick(); }
                    while cap.GetNextPacketSize().unwrap_or(0) > 0 {
                        let (mut data, mut frames, mut flags) = (std::ptr::null_mut::<u8>(), 0u32, 0u32);
                        if cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None).is_err() { break; }
                        let now = Instant::now();
                        if t0.elapsed() > Duration::from_secs(1) {
                            if let Some(l) = last { gaps.push(now.duration_since(l).as_secs_f64() * 1e3); }
                            n += 1;
                            frames_all += frames as u64;
                        }
                        last = Some(now);
                        let _ = cap.ReleaseBuffer(frames);
                    }
                }
                let _ = client.Stop();
                drop(sv);
                gaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
                let pct = |q: f64| gaps.get(((gaps.len() as f64 - 1.0) * q) as usize).copied().unwrap_or(f64::NAN);
                println!("{name:<28} {n} packets ({:.1} ms of audio each), {wakes} wakes; gap median {:.1} ms, 99% {:.1}, max {:.1}; over 30 ms: {}, over 60 ms: {}",
                         frames_all as f64 / n.max(1) as f64 / SR as f64 * 1e3, pct(0.5), pct(0.99), pct(1.0),
                         gaps.iter().filter(|g| **g > 30.0).count(), gaps.iter().filter(|g| **g > 60.0).count());
            }
        }
    }

    /// Mixer bug probe 2 (rc.3), with the user's hands: which of this process's two sessions does the volume mixer's
    /// slider move? Keeps an output stream (silence) and a capture of Spotify in its own session running for MIXER_S
    /// seconds (default 90) and prints both sessions' volumes whenever one changes. Move this test's entry
    /// (vi_radio-....exe) in the Windows volume mixer meanwhile; both go back to 1.0 at the end.
    /// `cargo test --release capture_session_mixer -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn capture_session_mixer() {
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
        const OWN: GUID = CAPTURE_SESSION;
        struct Back(Option<ISimpleAudioVolume>);
        impl Drop for Back {
            fn drop(&mut self) { if let Some(v) = &self.0 { unsafe { let _ = v.SetMasterVolume(1.0, std::ptr::null()); } } }
        }
        let secs: u64 = std::env::var("MIXER_S").ok().and_then(|v| v.parse().ok()).unwrap_or(90);
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let pid = spotify_root().expect("Spotify is not running");
            let me = std::process::id();
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let dev = en.GetDefaultAudioEndpoint(eRender, eConsole).unwrap();
            let out: IAudioClient = dev.Activate(CLSCTX_ALL, None).unwrap();
            let mix = out.GetMixFormat().unwrap();
            out.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 2_000_000, 0, mix, None).unwrap();
            let size = out.GetBufferSize().unwrap();
            let rc: IAudioRenderClient = out.GetService().unwrap();
            let feed = || {
                let pad = out.GetCurrentPadding().unwrap_or(size).min(size);
                let n = size - pad;
                if n > 0 && rc.GetBuffer(n).is_ok() { let _ = rc.ReleaseBuffer(n, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32); }
            };
            feed();
            out.Start().unwrap();
            let f = float_format(CH as u16, MASK_7_1);
            let client = loopback_client(pid).unwrap();
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, 2_000_000, 0, &f.Format, Some(&OWN as *const GUID)).unwrap();
            let ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
            client.SetEventHandle(HANDLE(ev as *mut _)).unwrap();
            let cap: IAudioCaptureClient = client.GetService().unwrap();
            client.Start().unwrap();
            let dv = find_session(&GUID::zeroed());
            let ov = find_session(&OWN);
            let (_b1, _b2) = (Back(dv.clone()), Back(ov.clone()));
            println!("this test is pid {me}: {}", std::env::current_exe().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).unwrap_or_default());
            println!("found: output session {}, capture's own session {}", dv.is_some(), ov.is_some());
            println!("move this test's entry in the volume mixer now ({secs} s)");
            let vol = |v: &Option<ISimpleAudioVolume>| v.as_ref().and_then(|v| v.GetMasterVolume().ok()).map_or("?".into(), |x| format!("{x:.2}"));
            let t0 = Instant::now();
            let mut last = String::new();
            while t0.elapsed() < Duration::from_secs(secs) {
                feed();
                while cap.GetNextPacketSize().unwrap_or(0) > 0 {
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut::<u8>(), 0u32, 0u32);
                    if cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None).is_err() { break; }
                    let _ = cap.ReleaseBuffer(frames);
                }
                let now = format!("output session {}, capture's own session {}", vol(&dv), vol(&ov));
                if now != last { println!("{:>4} s  {now}", t0.elapsed().as_secs()); last = now; }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = client.Stop();
            let _ = out.Stop();
        }
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn undo_volume_gives_back_what_the_session_takes() {
        assert_eq!(undo_volume(1.0, false), 1.0);
        assert!((undo_volume(0.7, false) - 1.0 / 0.7).abs() < 1e-6);
        assert!((20.0 * undo_volume(0.5, false).log10() - 6.02).abs() < 0.01);
        // silent capture: nothing to give back, and never an infinite gain
        assert_eq!(undo_volume(0.0, false), 1.0);
        assert_eq!(undo_volume(0.0005, false), 1.0);
        assert_eq!(undo_volume(0.7, true), 1.0);
        assert_eq!(undo_volume(f32::NAN, false), 1.0);
        assert!(undo_volume(0.001, false) <= 1000.0);
    }

    #[test]
    fn only_the_current_volume_thread_sets_the_gain() {
        give_gain(7);
        set_gain(7, 2.0);
        assert_eq!(session_gain(), 2.0);
        give_gain(8); // a new capture's thread: back at 1, and the old one's late reads change nothing
        assert_eq!(session_gain(), 1.0);
        set_gain(7, 3.0);
        assert_eq!(session_gain(), 1.0);
        set_gain(8, 1.5);
        assert_eq!(session_gain(), 1.5);
        give_gain(0); // the old thread given up on: none sets it
        set_gain(8, 4.0);
        assert_eq!(session_gain(), 1.0);
    }

    #[test]
    fn session_ids_are_matched_by_their_guid() {
        // as Windows listed them on 2026-12-17 (capture_session_volume)
        let ours = r"{0.0.0.00000000}.{16838659-4493-4f9b-a25e-1c4ca32359b6}|\Device\HarddiskVolume2\Games\vodka.exe%b{6A3C1F52-8D47-4E0B-9B1E-5F2A7C93D41E}|1%b22980";
        let default = r"{0.0.0.00000000}.{16838659-4493-4f9b-a25e-1c4ca32359b6}|\Device\HarddiskVolume2\Games\vodka.exe%b{00000000-0000-0000-0000-000000000000}|1%b22980";
        assert!(names_session(ours, &CAPTURE_SESSION));
        assert!(!names_session(default, &CAPTURE_SESSION));
        assert!(names_session(default, &GUID::zeroed()));
        assert!(!names_session(ours, &GUID::zeroed()));
        assert!(names_session(&ours.to_lowercase(), &CAPTURE_SESSION));
    }
}

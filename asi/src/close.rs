//! The game window is being closed: Spotify's volume back before the process ends (inject.rs restore_on_close).
//!
//! Up to v0.3.3 a helper process did this after the game had ended (rundll32 with this DLL); Windows Defender took it
//! for a trojan (issue #30). Now no process is started, so it has to happen while the game process is still there.
//! What there is to go on (VODKA 0.8.1, crates/larp-hle/src/modules/lifecycle.rs, and larp before it):
//! - closing the window (its close button, Alt+F4, the taskbar, Task Manager's "End task", taskkill without /F) reaches
//!   the runtime's window procedure as WM_CLOSE or WM_SYSCOMMAND/SC_CLOSE. The runtime swallows it (the window is never
//!   destroyed), runs the title's suspend routines for at most 1 s, and then ends the process with TerminateProcess:
//!   no DLL_PROCESS_DETACH, no exit code of ours. Measured from its logs: 0.09 s (the routines finished) to 1.0 s (they
//!   did not) between the close and the end.
//! - a window destroyed under the swap chain ends the title the same way at the next frame.
//! - closing the console the runtime was started in, or Ctrl+C in it, goes to the process's console handlers (the
//!   runtime's own saves its caches and passes it on) and then Windows ends the process.
//! So the message itself has to be seen. Two hooks of Windows' own kind for that, on the threads of this process that
//! own a game window only (SetWindowsHookExW with that thread's id; no other process is touched, and the window
//! procedures stay as they are: the runtime treats a subclassed window differently): WH_CALLWNDPROC for messages sent
//! to the window and WH_GETMESSAGE for posted ones. Both run before the window procedure gets the message. The hook notes
//! the time, sets an event and, only if Spotify is lowered, holds the message back (HOLD at most) until a thread of ours
//! (COM set up on it, nothing else to do) has paused Spotify, waited for its last sound and put the volume back: the
//! runtime does not start to close before that, so the volume is back when the process ends, and Spotify is not heard on
//! the PC at its full volume. The link thread sees closing() and neither lowers Spotify nor asks it to play.
//! Should the process still be there LATCH later (another runtime, a close that was refused), the station carries on.
//! For the console, a console handler of ours does the same before it passes the event on.
//!
//! Not covered, because none of our code runs or nothing tells us in time: a crash, a kill (Task Manager's "End
//! process", taskkill /F), the title ending or restarting itself (its own exit or TerminateProcess, a restart from the
//! game's menu), a lost graphics device, power loss. For those the volume file stays (inject.rs saved_line) and the
//! next game start puts the volume back.
use crate::log;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, EnumWindows, GetAncestor, GetClassNameW, GetWindowLongPtrW, GetWindowThreadProcessId, IsWindow,
    IsWindowVisible, SetWindowsHookExW, UnhookWindowsHookEx, CWPSTRUCT, GA_ROOTOWNER, GWL_EXSTYLE, HHOOK, MSG, SC_CLOSE,
    WH_CALLWNDPROC, WH_GETMESSAGE, WM_CLOSE, WM_DESTROY, WM_ENDSESSION, WM_SYSCOMMAND, WS_EX_TOOLWINDOW,
};

/// After a close was seen, Spotify is left alone this long (the runtime ends the process about 1 s after it).
const LATCH: Duration = Duration::from_secs(10);
/// The close is held back this long at most, while our thread pauses Spotify and puts the volume back (about half a
/// second; with Spotify not lowered it is not held at all). A window counts as hung after 5 s, and Windows gives a
/// closing console's handlers 5 s in all, the runtime's own after ours.
const HOLD: Duration = Duration::from_millis(1500);
/// Game windows watched (a runtime has one; a few spare).
const MAX_WINDOWS: usize = 8;

static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static STOP: AtomicBool = AtomicBool::new(false);
/// The auto-reset event the hooks set (0 = not started).
static EVENT: AtomicUsize = AtomicUsize::new(0);
/// now_ms() when a close was last seen (0 = never).
static CLOSE_AT: AtomicU64 = AtomicU64::new(0);
static WINDOWS: [AtomicUsize; MAX_WINDOWS] = [const { AtomicUsize::new(0) }; MAX_WINDOWS];
static T0: OnceLock<Instant> = OnceLock::new();
/// Closes our thread has dealt with (the volume is back, or there was nothing to put back).
static HANDLED: AtomicU64 = AtomicU64::new(0);
/// The close being dealt with is held back (hold): there is time to wait for Spotify's last sound.
static HELD: AtomicBool = AtomicBool::new(false);
/// Calls into our hook procedures and console handler that have not returned yet (on the game window's thread, on
/// Windows' console thread). An unload waits for 0 after the hooks are out: one of them can be inside hold() for up to
/// HOLD, and the DLL must not go away under it.
static IN_HOOK: AtomicUsize = AtomicUsize::new(0);
struct InHook;
impl InHook { fn enter() -> InHook { IN_HOOK.fetch_add(1, Ordering::SeqCst); InHook } }
impl Drop for InHook { fn drop(&mut self) { IN_HOOK.fetch_sub(1, Ordering::SeqCst); } }

fn now_ms() -> u64 { T0.get().map_or(1, |t| t.elapsed().as_millis() as u64 + 1) }

/// A close of the game window was seen less than LATCH ago: Spotify is not to be lowered or asked to play.
pub fn closing() -> bool { still_closing(CLOSE_AT.load(Ordering::SeqCst), now_ms()) }
fn still_closing(at_ms: u64, now_ms: u64) -> bool { at_ms != 0 && now_ms.saturating_sub(at_ms) < LATCH.as_millis() as u64 }

/// The message ends the window it is for (or the Windows session): the close itself in both forms the runtime takes
/// (larp-gpu's is_close_message), the window's destruction, and the end of the session (wparam: it really ends).
fn ends_window(message: u32, wparam: usize) -> bool {
    match message {
        WM_CLOSE | WM_DESTROY => true,
        WM_SYSCOMMAND => wparam & 0xfff0 == SC_CLOSE as usize,
        WM_ENDSESSION => wparam != 0,
        _ => false,
    }
}

fn watched(hwnd: usize) -> bool { hwnd != 0 && WINDOWS.iter().any(|w| w.load(Ordering::Relaxed) == hwnd) }

/// On the window's own thread, inside a hook.
fn seen(hwnd: HWND, message: u32, wparam: WPARAM) {
    if !ends_window(message, wparam) || !watched(hwnd as usize) { return; }
    hold();
}
/// Wake our thread and, if Spotify is lowered, wait until it has put the volume back. A close comes as several messages
/// (SC_CLOSE, WM_CLOSE, WM_DESTROY): only the first finds it lowered.
fn hold() {
    let before = HANDLED.load(Ordering::SeqCst);
    // the close noted first: a lowering that starts after this sees closing() and lowers nothing; one already under way
    // (lowering()) is waited for like a lowered Spotify (inject.rs SpotifyVolume::lower)
    CLOSE_AT.store(now_ms(), Ordering::SeqCst);
    // Read LOWERING first: if lower() has finished, its recovery file is visible to the following check.
    let lowered = crate::inject::lowering() || crate::inject::lowered();
    if lowered { HELD.store(true, Ordering::SeqCst); }
    signal();
    if !lowered { return; }
    let t0 = Instant::now();
    // an unload (stop) ends our thread without handling it: stop waiting then too
    while HANDLED.load(Ordering::SeqCst) == before && t0.elapsed() < HOLD && !STOP.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn signal() {
    CLOSE_AT.store(now_ms(), Ordering::SeqCst);
    let ev = EVENT.load(Ordering::SeqCst);
    if ev != 0 { unsafe { SetEvent(ev as _); } }
}

/// WH_CALLWNDPROC: a message sent to a window of the thread, before its window procedure gets it.
unsafe extern "system" fn on_sent(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let _in = InHook::enter();
    if code == 0 /* HC_ACTION */ && lparam != 0 {
        let m = &*(lparam as *const CWPSTRUCT);
        seen(m.hwnd, m.message, m.wParam);
    }
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

/// WH_GETMESSAGE: a posted message the thread just took from its queue.
unsafe extern "system" fn on_posted(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let _in = InHook::enter();
    if code == 0 /* HC_ACTION */ && lparam != 0 {
        let m = &*(lparam as *const MSG);
        seen(m.hwnd, m.message, m.wParam);
    }
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

/// The process's console control handler (on a thread Windows makes for it): Ctrl+C, Ctrl+Break, the console closed,
/// logoff, shutdown. The runtime handles none of them, so Windows ends the process after the handlers. Passed on (0 = not
/// handled) once the volume is back.
unsafe extern "system" fn on_console(_event: u32) -> BOOL {
    let _in = InHook::enter();
    hold();
    0
}

/// EnumWindows: the game windows of this process, as the runtime tells its own before the first frame (larp-gpu's
/// closes_game_window): visible, top-level, owned by no other window; and not a console or a tool window (the runtime's
/// black backdrop behind a borderless game window).
unsafe extern "system" fn each_window(hwnd: HWND, found: LPARAM) -> BOOL {
    let found = &mut *(found as *mut Vec<(usize, u32)>);
    let mut pid = 0u32;
    let tid = GetWindowThreadProcessId(hwnd, &mut pid);
    if tid == 0 || pid != std::process::id() || IsWindowVisible(hwnd) == 0 || GetAncestor(hwnd, GA_ROOTOWNER) != hwnd { return 1; }
    if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0 { return 1; }
    let mut class = [0u16; 64];
    let n = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
    if String::from_utf16_lossy(&class[..n.min(class.len())]) == "ConsoleWindowClass" { return 1; }
    if found.len() < MAX_WINDOWS { found.push((hwnd as usize, tid)); }
    1
}

/// Our thread's hooks: (window thread, its two hooks), and the threads that could not be hooked (not tried again).
struct Hooks(Vec<(u32, HHOOK, HHOOK)>, Vec<u32>);

impl Hooks {
    /// Look for the game windows again: new ones are watched and their threads hooked. True = a watched window is gone
    /// without a message of its end having been seen (it counts as a close).
    unsafe fn scan(&mut self) -> bool {
        let mut gone = false;
        for w in &WINDOWS {
            let h = w.load(Ordering::Relaxed);
            if h != 0 && IsWindow(h as HWND) == 0 { w.store(0, Ordering::Relaxed); gone = true; }
        }
        let mut found: Vec<(usize, u32)> = Vec::new();
        EnumWindows(Some(each_window), &mut found as *mut Vec<(usize, u32)> as LPARAM);
        for (hwnd, tid) in found {
            if watched(hwnd) || self.1.contains(&tid) { continue; }
            let Some(free) = WINDOWS.iter().find(|w| w.load(Ordering::Relaxed) == 0) else { break };
            if !self.0.iter().any(|h| h.0 == tid) {
                // this process's own thread, a procedure in this module: no module handle, nothing goes into other processes
                let sent = SetWindowsHookExW(WH_CALLWNDPROC, Some(on_sent), std::ptr::null_mut(), tid);
                let posted = SetWindowsHookExW(WH_GETMESSAGE, Some(on_posted), std::ptr::null_mut(), tid);
                if sent.is_null() || posted.is_null() {
                    log(&format!("close: the game window's thread {tid} could not be watched (error {}); closing the game will leave {app}'s volume to the next start",
                        std::io::Error::last_os_error().raw_os_error().unwrap_or(0), app = crate::player::name()));
                    if !sent.is_null() { UnhookWindowsHookEx(sent); }
                    if !posted.is_null() { UnhookWindowsHookEx(posted); }
                    self.1.push(tid);
                    continue;
                }
                self.0.push((tid, sent, posted));
                log(&format!("close: watching the game window {hwnd:#x} (thread {tid}): {app}'s volume is put back when it is closed",
                             app = crate::player::name()));
            }
            free.store(hwnd, Ordering::Relaxed);
        }
        gone
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for w in &WINDOWS { w.store(0, Ordering::Relaxed); }
        for (_, sent, posted) in self.0.drain(..) { unsafe { UnhookWindowsHookEx(sent); UnhookWindowsHookEx(posted); } }
    }
}

/// After the link starts (lib.rs): from then on Spotify can be lowered.
pub fn start() {
    let mut t = match THREAD.lock() { Ok(t) => t, Err(_) => return };
    if t.is_some() { return; }
    let _ = T0.set(Instant::now());
    STOP.store(false, Ordering::SeqCst);
    if EVENT.load(Ordering::SeqCst) == 0 {
        let ev = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if ev.is_null() { log(&format!("close: no event; closing the game will leave {app}'s volume to the next start", app = crate::player::name())); return; }
        EVENT.store(ev as usize, Ordering::SeqCst);
    }
    match std::thread::Builder::new().name("vi_radio close".into()).spawn(run) {
        Ok(h) => *t = Some(h),
        Err(e) => log(&format!("close: thread spawn failed ({e}); closing the game will leave {app}'s volume to the next start",
                             app = crate::player::name())),
    }
}

fn run() {
    // Core Audio and the media session (inject.rs) need COM on this thread
    unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
    let ev = EVENT.load(Ordering::SeqCst);
    let mut hooks = Hooks(Vec::new(), Vec::new());
    unsafe { SetConsoleCtrlHandler(Some(on_console), 1); }
    let mut n = 0u32;
    while !STOP.load(Ordering::SeqCst) {
        // the windows again every second (a window made later, or gone with no message)
        if n % 10 == 0 && unsafe { hooks.scan() } { signal(); }
        n = n.wrapping_add(1);
        if unsafe { WaitForSingleObject(ev as _, 100) } == WAIT_OBJECT_0 && !STOP.load(Ordering::SeqCst) {
            let still_playing = crate::inject::restore_on_close(HELD.swap(false, Ordering::SeqCst));
            HANDLED.fetch_add(1, Ordering::SeqCst);
            // the pause did not get through in time, so the volume went first: try it once more
            if still_playing { crate::inject::pause_playing_spotify(Duration::from_secs(2)); }
        }
    }
    unsafe { SetConsoleCtrlHandler(Some(on_console), 0); }
    drop(hooks);
    unsafe { windows::Win32::System::Com::CoUninitialize(); }
}

/// Unload (vi_link_stop): the hooks out and the thread gone. False = it still runs (do not unload).
pub fn stop() -> bool {
    STOP.store(true, Ordering::SeqCst);
    let ev = EVENT.load(Ordering::SeqCst);
    if ev != 0 { unsafe { SetEvent(ev as _); } }
    let Some(h) = THREAD.lock().ok().and_then(|mut t| t.take()) else { return IN_HOOK.load(Ordering::SeqCst) == 0 };
    let t0 = Instant::now();
    while !h.is_finished() {
        if t0.elapsed() > Duration::from_secs(5) {
            log("close: thread did not stop within 5 s");
            if let Ok(mut t) = THREAD.lock() { *t = Some(h); }
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = h.join();
    // the hooks and the console handler are out (run), but a call already in one of them may still be running (in
    // hold(), which now sees STOP): wait for it, or the DLL would go away under it
    let t0 = Instant::now();
    while IN_HOOK.load(Ordering::SeqCst) != 0 {
        if t0.elapsed() > HOLD + Duration::from_secs(1) { log("close: a hook call did not return; not unloading"); return false; }
        std::thread::sleep(Duration::from_millis(5));
    }
    // a call's last instructions after its count went down (or its first ones before it went up) are not counted:
    // give them time, then look once more (as vi_link_stop does for the link thread; unloading is a development reload)
    std::thread::sleep(Duration::from_millis(50));
    if IN_HOOK.load(Ordering::SeqCst) != 0 { log("close: a hook call is still running; not unloading"); return false; }
    // no hook of ours is left that could set it
    if EVENT.swap(0, Ordering::SeqCst) != 0 { unsafe { CloseHandle(ev as _); } }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_close_in_every_form_the_runtime_takes() {
        assert!(ends_window(WM_CLOSE, 0));
        assert!(ends_window(WM_SYSCOMMAND, SC_CLOSE as usize));
        assert!(ends_window(WM_SYSCOMMAND, SC_CLOSE as usize | 2)); // the low four bits are the system's own
        assert!(ends_window(WM_DESTROY, 0));
        assert!(ends_window(WM_ENDSESSION, 1));
        assert!(!ends_window(WM_ENDSESSION, 0)); // the session does not end after all
        assert!(!ends_window(WM_SYSCOMMAND, 0xf020)); // minimize
        assert!(!ends_window(WM_SYSCOMMAND, 0xf100)); // the window menu (Alt)
        assert!(!ends_window(0x0011, 0)); // WM_QUERYENDSESSION: only a question
        assert!(!ends_window(0x0082, 0)); // WM_NCDESTROY follows WM_DESTROY
        assert!(!ends_window(0, 0));
    }

    #[test]
    fn only_watched_windows_count() {
        assert!(!watched(0));
        assert!(!watched(0x1234));
        WINDOWS[MAX_WINDOWS - 1].store(0x1234, Ordering::Relaxed);
        assert!(watched(0x1234));
        assert!(!watched(0x1238));
        WINDOWS[MAX_WINDOWS - 1].store(0, Ordering::Relaxed);
        assert!(!watched(0x1234));
    }

    #[test]
    fn spotify_is_left_alone_for_a_while_after_a_close_and_no_longer() {
        let latch = LATCH.as_millis() as u64;
        assert!(!still_closing(0, 5_000)); // never seen
        assert!(still_closing(5_000, 5_000));
        assert!(still_closing(5_000, 5_000 + latch - 1));
        assert!(!still_closing(5_000, 5_000 + latch)); // the process is still there: the station carries on
        assert!(still_closing(5_000, 4_000)); // a later close noted between two reads of the clock
    }
}

//! Controller skip: hold d-pad left (the radio wheel) and press B for Spotify's next song, X to go back (Circle and
//! Square on a DualSense or DualShock 4). Read straight from the controller, only while the game window is in front:
//! through XInput, game-owned SDL3 gamepads, and Sony HID reports (hidpad.rs), without assuming a connected
//! XInput slot is the physical pad in use. link.rs acts on a press only while the game plays our station. `controller_skip = false` in
//! vi_radio.toml turns it off. The game sees the buttons too (with the wheel open X and B do nothing there).

use crate::log;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Threading::WaitForSingleObject;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

// XINPUT_GAMEPAD wButtons (hidpad.rs reports a DualSense or DualShock 4 in the same layout)
pub(crate) const DPAD_LEFT: u16 = 0x0004;
pub(crate) const B: u16 = 0x2000;
pub(crate) const X: u16 = 0x4000;
/// A press waits this long for link.rs (a busy tick can take a moment); older ones are dropped, never acted on late.
const FRESH: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(10);
/// An empty controller slot is slow to ask (XInput); empty ones are looked at this often.
const SCAN: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Skip { Next, Previous }

static STOP: AtomicBool = AtomicBool::new(false);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static PRESSES: Mutex<Vec<(Instant, Skip)>> = Mutex::new(Vec::new());

/// XINPUT_STATE
#[repr(C)]
#[derive(Default)]
struct State { packet: u32, buttons: u16, lt: u8, rt: u8, lx: i16, ly: i16, rx: i16, ry: i16 }
type GetState = unsafe extern "system" fn(u32, *mut State) -> u32;

fn presses() -> std::sync::MutexGuard<'static, Vec<(Instant, Skip)>> { PRESSES.lock().unwrap_or_else(|p| p.into_inner()) }

/// The presses waiting for link.rs, oldest first, with when each was made; each is handed out once.
pub fn take() -> Vec<(Instant, Skip)> {
    let queued: Vec<_> = presses().drain(..).collect();
    queued.into_iter().filter(|(t, k)| {
        if fresh(*t) {
            log(&format!("pad: {k:?} handed to link (age={}ms; station/pause gate follows)", t.elapsed().as_millis()));
            true
        } else {
            log(&format!("pad: {k:?} dropped (queue expired, age={}ms)", t.elapsed().as_millis()));
            false
        }
    }).collect()
}

/// A press made at `t` may still be acted on (link.rs checks again right before it skips).
pub fn fresh(t: Instant) -> bool { t.elapsed() < FRESH }

/// A press is waiting (link.rs then ticks at once).
pub fn pending() -> bool { presses().iter().any(|(t, _)| fresh(*t)) }

pub fn start() {
    let mut t = match THREAD.lock() { Ok(t) => t, Err(_) => return };
    // an unload has begun (vi_link_stop): nothing new starts (checked under the lock stop() takes)
    if t.is_some() || crate::QUIT.load(Ordering::SeqCst) { return; }
    STOP.store(false, Ordering::SeqCst);
    match std::thread::Builder::new().name("vi_radio pad".into()).spawn(run) {
        Ok(h) => { *t = Some(h); }
        Err(e) => log(&format!("pad: thread spawn failed: {e}")),
    }
}

/// Stop the thread and wait for it (up to 5 s). true = gone.
pub fn stop() -> bool {
    STOP.store(true, Ordering::SeqCst);
    let h = match THREAD.lock() { Ok(mut t) => t.take(), Err(_) => return false };
    let Some(h) = h else { return true };
    use std::os::windows::io::AsRawHandle;
    if unsafe { WaitForSingleObject(h.as_raw_handle() as _, 5000) } != WAIT_OBJECT_0 {
        log("pad: thread did not stop within 5 s");
        if let Ok(mut t) = THREAD.lock() { *t = Some(h); }
        return false;
    }
    let _ = h.join();
    true
}

/// XInput, loaded here (no import of ours, so no load failure where it is missing); run() frees it when it ends.
fn xinput() -> Option<(HMODULE, GetState)> {
    for name in ["xinput1_4.dll", "xinput9_1_0.dll"] {
        let w: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let m = LoadLibraryW(w.as_ptr());
            if m.is_null() { continue; }
            if let Some(f) = GetProcAddress(m, b"XInputGetState\0".as_ptr()) {
                return Some((m, std::mem::transmute::<unsafe extern "system" fn() -> isize, GetState>(f)));
            }
            FreeLibrary(m);
        }
    }
    None
}

/// The foreground window belongs to this process (the game), so a press meant for another window is not taken.
fn game_in_front() -> bool {
    unsafe {
        let w = GetForegroundWindow();
        if w.is_null() { return false; }
        let mut pid = 0u32;
        GetWindowThreadProcessId(w, &mut pid);
        pid == std::process::id()
    }
}

/// The skips a controller's new reading asks for: X / B pressed since the last one (`last`), with d-pad left held.
fn skips(last: u16, now: u16) -> impl Iterator<Item = Skip> {
    let down = now & !last;
    let held = now & DPAD_LEFT != 0;
    [(B, Skip::Next), (X, Skip::Previous)].into_iter().filter(move |&(bit, _)| held && down & bit != 0).map(|(_, s)| s)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Source { XInput(u32), Hid, Sdl(u32) }

#[derive(Default)]
struct Inputs {
    last: BTreeMap<Source, u16>,
    // No portable physical identity spans all three APIs. Coalesce same-action edges from different
    // devices/backends within 250 ms; repeated taps on the same source are never time-debounced.
    recent: [Option<(Instant, Source)>; 2],
}
impl Inputs {
    fn has_button_edge(&self, readings: &[(Source, u16)]) -> bool {
        readings.iter().any(|(source, now)| self.last.get(source)
            .is_some_and(|last| now & !last & (DPAD_LEFT | B | X) != 0))
    }

    fn accept(&mut self, source: Source, skip: Skip, now: Instant) -> bool {
        let bit = if skip == Skip::Next { B } else { X };
        let slot = &mut self.recent[if skip == Skip::Next { 0 } else { 1 }];
        // Also suppress a late mirror while the original accepted source is still holding the combo.
        if slot.is_some_and(|(at, previous)| previous != source &&
            (now.duration_since(at) < Duration::from_millis(250)
                || self.last.get(&previous).is_some_and(|b| b & (DPAD_LEFT | bit) == (DPAD_LEFT | bit)))) {
            return false;
        }
        *slot = Some((now, source));
        true
    }

    fn poll(&mut self, readings: &[(Source, u16)], front: bool) {
        for &(source, now) in readings {
            let Some(&last) = self.last.get(&source) else {
                log(&format!("pad: {source:?} readable (baseline buttons={now:#06x}, front={front})"));
                continue;
            };
            let down = now & !last & (DPAD_LEFT | B | X);
            if down != 0 {
                log(&format!("pad: {source:?} down={down:#06x} buttons={now:#06x} front={front}"));
            }
            for skip in skips(last, now) {
                let at = Instant::now();
                let reason = if !front { Some("game window not foreground") }
                    else if !self.accept(source, skip, at) { Some("duplicate device/backend edge") }
                    else { None };
                if let Some(reason) = reason {
                    log(&format!("pad: {source:?} {skip:?} dropped ({reason})"));
                } else {
                    let mut p = presses();
                    p.retain(|(t, k)| {
                        let keep = fresh(*t);
                        if !keep { log(&format!("pad: {k:?} dropped (queue expired before next press)")); }
                        keep
                    });
                    // Bound a stalled consumer's queue even during rapid input.
                    if p.len() >= 32 { log("pad: skip dropped (input queue full)"); }
                    else { p.push((at, skip)); log(&format!("pad: {source:?} {skip:?} queued")); }
                }
            }
        }
        for source in self.last.keys() {
            if !readings.iter().any(|(s, _)| s == source) { log(&format!("pad: {source:?} no longer readable")); }
        }
        self.last = readings.iter().copied().collect();
    }
}

fn run() {
    let xi = xinput();
    match xi { Some(_) => log("pad: hold d-pad left (radio wheel) and press B = next song, X = previous"),
               None => log("pad: XInput not found (a DualSense or DualShock 4 is still read over HID)") }
    log("pad: a DualSense or DualShock 4: hold d-pad left and press Circle = next song, Square = previous");
    let mut connected = [false; 4];
    // Poll all available paths: an idle/dummy XInput device must not hide the physical pad.
    let mut inputs = Inputs::default();
    let mut sdl = None;
    let mut sdl_error = String::new();
    let mut hid: Option<crate::hidpad::Hid> = None;
    let mut hid_last: Option<u16> = None;
    let mut hid_err = String::new();
    let mut next_scan = Instant::now();
    while !STOP.load(Ordering::SeqCst) {
        let sampled_at = Instant::now();
        let scan = Instant::now() >= next_scan;
        if scan { next_scan = Instant::now() + SCAN; }
        let mut readings = Vec::new();
        if let Some((_, get)) = xi {
            for i in 0..4 {
                if !connected[i] && !scan { continue; }
                let mut s = State::default();
                let ok = unsafe { get(i as u32, &mut s) } == 0;
                let now = if ok { s.buttons } else { 0 };
                if ok != connected[i] {
                    log(&format!("pad: controller {} {}", i + 1, if ok { "connected" } else { "gone" }));
                    connected[i] = ok;
                }
                if ok { readings.push((Source::XInput(i as u32), now)); }
            }
        }
        if hid.is_none() && scan {
            match crate::hidpad::Hid::open() {
                Ok(Some(h)) => { hid = Some(h); hid_last = None; hid_err.clear(); }
                Ok(None) => hid_err.clear(),
                Err(e) => if e != hid_err { log(&format!("pad: controller found but not readable: {e}")); hid_err = e; },
            }
        }
        if let Some(h) = hid.as_mut() {
            match h.poll() {
                Ok(Some(now)) => { hid_last = Some(now); }
                Ok(None) => {}
                Err(()) => { log(&format!("pad: the {} is gone", h.name())); hid = None; hid_last = None; }
            }
        }
        if let Some(now) = hid_last { readings.push((Source::Hid, now)); }
        if sdl.is_none() && scan {
            match crate::sdlpad::Sdl::loaded() {
                Ok(Some(reader)) => {
                    log("pad: observing game-owned SDL3 gamepads alongside XInput/HID (no SDL initialization or event pumping)");
                    sdl = Some(reader);
                }
                Ok(None) => {
                    if sdl_error.is_empty() { log("pad: SDL3.dll not loaded yet; will retry"); sdl_error = "not loaded".into(); }
                }
                Err(e) => if sdl_error != e { log(&format!("pad: {e}")); sdl_error = e.into(); },
            }
        }
        if let Some(reader) = sdl.as_mut() {
            for (id, buttons) in reader.poll(scan) {
                if let Some(now) = buttons { readings.push((Source::Sdl(id), now)); }
            }
        }
        let edge = inputs.has_button_edge(&readings);
        let windows_front = game_in_front();
        let sample_fresh = fresh(sampled_at);
        // Controlled in-game/Alt-Tab capture confirmed HWND ownership distinguishes foreground.
        // SDL focus remained false in both cases, so it must not override this gate.
        let front = sample_fresh && windows_front;
        if edge {
            log(&format!("pad: focus windows={windows_front} eligible={front} sample_fresh={sample_fresh}"));
            if !sample_fresh { log("pad: input sample expired during poll; no skip"); }
        }
        inputs.poll(&readings, front);
        std::thread::sleep(POLL);
    }
    drop(hid); // cancels its pending read and closes the device before the DLL can be unloaded
    if let Some((module, _)) = xi { unsafe { FreeLibrary(module); } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x_and_b_skip_only_with_dpad_left_held() {
        let v = |last, now| skips(last, now).collect::<Vec<_>>();
        assert_eq!(v(0, X), vec![]);                                   // X alone: the game's
        assert_eq!(v(DPAD_LEFT, DPAD_LEFT | X), vec![Skip::Previous]);
        assert_eq!(v(DPAD_LEFT, DPAD_LEFT | B), vec![Skip::Next]);
        assert_eq!(v(0, DPAD_LEFT | X), vec![Skip::Previous]);             // both in the same poll
        assert_eq!(v(DPAD_LEFT | X, DPAD_LEFT | X), vec![]);           // held: once, not every poll
        assert_eq!(v(X, DPAD_LEFT | X), vec![]);                       // X first, then the wheel: not a new press
        assert_eq!(v(DPAD_LEFT, DPAD_LEFT | X | B), vec![Skip::Next, Skip::Previous]);
    }

    #[test]
    fn mirrored_edges_coalesce_but_same_pad_can_tap_again() {
        let mut inputs = Inputs::default();
        let at = Instant::now();
        assert!(inputs.accept(Source::XInput(0), Skip::Next, at));
        assert!(!inputs.accept(Source::Sdl(1), Skip::Next, at + POLL));
        assert!(!inputs.accept(Source::Hid, Skip::Next, at + POLL));
        assert!(!inputs.accept(Source::XInput(1), Skip::Next, at + POLL));
        assert!(inputs.accept(Source::Sdl(1), Skip::Previous, at + POLL));
        assert!(inputs.accept(Source::XInput(0), Skip::Next, at + POLL));
        assert!(inputs.accept(Source::Sdl(1), Skip::Next, at + Duration::from_millis(300)));
    }

    #[test]
    fn late_mirror_is_suppressed_until_original_combo_releases() {
        let mut inputs = Inputs::default();
        let at = Instant::now();
        assert!(inputs.accept(Source::Hid, Skip::Next, at));
        inputs.last.insert(Source::Hid, DPAD_LEFT | B);
        assert!(!inputs.accept(Source::Sdl(1), Skip::Next, at + Duration::from_secs(1)));
        inputs.last.clear();
        assert!(inputs.accept(Source::Sdl(1), Skip::Next, at + Duration::from_secs(1)));
    }

    #[test]
    fn reconnect_and_focus_changes_do_not_replay_held_buttons() {
        let mut inputs = Inputs::default();
        presses().clear();
        let pad = Source::XInput(0);
        inputs.poll(&[(pad, DPAD_LEFT | B)], true); // connect held: baseline
        assert!(take().is_empty());
        inputs.poll(&[], true);
        inputs.poll(&[(pad, DPAD_LEFT | B)], true); // reconnect held: baseline
        assert!(take().is_empty());
        inputs.poll(&[(pad, DPAD_LEFT)], false);
        inputs.poll(&[(pad, DPAD_LEFT | B)], false); // background edge dropped
        inputs.poll(&[(pad, DPAD_LEFT | B)], true); // focus returning isn't an edge
        assert!(take().is_empty());
        inputs.poll(&[(pad, DPAD_LEFT)], true);
        inputs.poll(&[(pad, DPAD_LEFT | B)], true);
        assert_eq!(take().into_iter().map(|(_, k)| k).collect::<Vec<_>>(), vec![Skip::Next]);

        // A physical pad exposed through all three APIs still emits only one command per tap.
        let mut inputs = Inputs::default();
        let neutral = [(pad, DPAD_LEFT), (Source::Sdl(1), DPAD_LEFT), (Source::Hid, DPAD_LEFT)];
        let held = neutral.map(|(s, b)| (s, b | B));
        inputs.poll(&neutral, true);
        inputs.poll(&held, true);
        assert_eq!(take().len(), 1);
        inputs.poll(&held, true);
        assert!(take().is_empty());
        inputs.poll(&neutral, true);
        inputs.poll(&held, true);
        assert_eq!(take().len(), 1);

        presses().push((Instant::now() - FRESH - POLL, Skip::Previous));
        assert!(!pending());
        assert!(take().is_empty());

        // Controlled capture: Windows ownership is true in game and false after Alt-Tab.
        // Apply that one gate to every backend, with no replay of a background-held press.
        let mut inputs = Inputs::default();
        let native_focus = true;
        inputs.poll(&neutral, native_focus);
        inputs.poll(&held, native_focus);
        assert_eq!(take().len(), 1);
        let background = false;
        inputs.poll(&neutral, background);
        inputs.poll(&held, background);
        assert!(take().is_empty());
        inputs.poll(&held, native_focus); // returning to focus must not replay the background edge
        assert!(take().is_empty());
    }
}

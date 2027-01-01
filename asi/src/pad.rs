//! Controller skip: hold d-pad left (the radio wheel) and press B for Spotify's next song, X to go back (Circle and
//! Square on a DualSense or DualShock 4). Read straight from the controller, only while the game window is in front:
//! through XInput (as larp reads it), or, for those two, which are not XInput devices and which vodka reads over HID, from their HID
//! reports (hidpad.rs). link.rs acts on a press only while the game plays our station. `controller_skip = false` in
//! vi_radio.toml turns it off. The game sees the buttons too (with the wheel open X and B do nothing there).
//! `controller_volume = hold` (off by default): with d-pad left held, B held down makes the station louder and X
//! quieter; a short press then skips once it is let go, not when it is pressed. Other buttons would not do: on the open
//! wheel LB and RB change the station and A turns the radio off.

use crate::log;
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

/// controller_volume: B or X is held once it is down this long; from then on it is a volume step every REPEAT.
const HOLD: Duration = Duration::from_millis(400);
const REPEAT: Duration = Duration::from_millis(300);
/// One volume step (dB).
const STEP_DB: f32 = 2.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Skip { Next, Previous }

static STOP: AtomicBool = AtomicBool::new(false);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static PRESSES: Mutex<Vec<(Instant, Skip)>> = Mutex::new(Vec::new());
/// The volume steps: 1 = louder, -1 = quieter.
static STEPS: Mutex<Vec<(Instant, i32)>> = Mutex::new(Vec::new());

/// XINPUT_STATE
#[repr(C)]
#[derive(Default)]
struct State { packet: u32, buttons: u16, lt: u8, rt: u8, lx: i16, ly: i16, rx: i16, ry: i16 }
type GetState = unsafe extern "system" fn(u32, *mut State) -> u32;

fn presses() -> std::sync::MutexGuard<'static, Vec<(Instant, Skip)>> { PRESSES.lock().unwrap_or_else(|p| p.into_inner()) }
fn steps() -> std::sync::MutexGuard<'static, Vec<(Instant, i32)>> { STEPS.lock().unwrap_or_else(|p| p.into_inner()) }

/// controller_volume's value in vi_radio.toml: `hold` turns the volume buttons on.
pub fn volume_on(value: Option<&str>) -> bool {
    match value.map(|v| v.trim_matches(['"', '\''])) {
        Some("hold" | "true") => true,
        None | Some("off" | "false" | "") => false,
        Some(v) => { log(&format!("pad: `controller_volume = {v}` in vi_radio.toml is not hold or off; it is off")); false }
    }
}

/// The presses waiting for link.rs, oldest first, with when each was made; each is handed out once.
pub fn take() -> Vec<(Instant, Skip)> {
    presses().drain(..).filter(|(t, _)| fresh(*t)).collect()
}

/// The station's volume (dB) after the steps waiting for link.rs, from `db` on and within `range`; None = no change.
/// Each step is handed out once.
pub fn take_volume(db: f32, range: (f64, f64)) -> Option<f32> {
    let n: i32 = steps().drain(..).filter(|(t, _)| fresh(*t)).map(|(_, s)| s).sum();
    Some((db + STEP_DB * n as f32).clamp(range.0 as f32, range.1 as f32)).filter(|v| *v != db)
}

/// A press made at `t` may still be acted on (link.rs checks again right before it skips).
pub fn fresh(t: Instant) -> bool { t.elapsed() < FRESH }

/// A press is waiting (link.rs then ticks at once).
pub fn pending() -> bool { presses().iter().any(|(t, _)| fresh(*t)) }

/// `skip`: controller_skip; `volume`: controller_volume (volume_on). With neither no controller is read.
pub fn start(skip: bool, volume: bool) {
    if !skip && !volume { return; }
    let mut t = match THREAD.lock() { Ok(t) => t, Err(_) => return };
    // an unload has begun (vi_link_stop): nothing new starts (checked under the lock stop() takes)
    if t.is_some() || crate::QUIT.load(Ordering::SeqCst) { return; }
    STOP.store(false, Ordering::SeqCst);
    match std::thread::Builder::new().name("vi_radio pad".into()).spawn(move || run(skip, volume)) {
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

/// What a button that can be pressed short or held asks for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Did { Nothing, Tap, Step }

/// B or X with controller_volume: since when it is down, and how many steps that has made.
#[derive(Clone, Copy, Default)]
struct Press { since: Option<Instant>, steps: u32 }
impl Press {
    /// A reading at `at`: `down` = the button is down with d-pad left, `new` = pressed since the last reading.
    fn look(&mut self, down: bool, new: bool, at: Instant) -> Did {
        if new { *self = Press { since: Some(at), steps: 0 }; return Did::Nothing; }
        let Some(since) = self.since else { return Did::Nothing };
        // the steps due by now: none before HOLD, then one more every REPEAT
        let due = at.saturating_duration_since(since).checked_sub(HOLD).map_or(0, |t| 1 + (t.as_millis() / REPEAT.as_millis()) as u32);
        if !down {
            self.since = None;
            return if due == 0 { Did::Tap } else { Did::Nothing };
        }
        if due <= self.steps { return Did::Nothing; }
        self.steps = due; // more than one due (a late reading): the missed ones are not made up for
        Did::Step
    }
}

/// What one controller's buttons do (controller_skip, controller_volume), and its B and X for the latter.
#[derive(Clone, Copy, Default)]
struct Buttons { skip: bool, volume: bool, held: [Press; 2] }
impl Buttons {
    /// Queues what a new reading asks for (only while the game window is in front).
    fn note(&mut self, last: u16, now: u16, front: bool, at: Instant) {
        if !front { self.held = Default::default(); return; }
        if !self.volume { queue(skips(last, now).collect()); return; }
        let left = now & DPAD_LEFT != 0;
        for (p, (bit, skip, step)) in self.held.iter_mut().zip([(B, Skip::Next, 1), (X, Skip::Previous, -1)]) {
            match p.look(left && now & bit != 0, left && now & !last & bit != 0, at) {
                Did::Tap if self.skip => queue(vec![skip]),
                Did::Step => {
                    let mut s = steps();
                    s.retain(|(t, _)| fresh(*t)); // no pile-up, as in queue()
                    s.push((Instant::now(), step));
                }
                _ => {}
            }
        }
    }
}

/// Queues skips for link.rs.
fn queue(new: Vec<Skip>) {
    if new.is_empty() { return; }
    let mut p = presses();
    p.retain(|(t, _)| t.elapsed() < FRESH); // none taken (the link thread gone): no pile-up
    p.extend(new.into_iter().map(|s| (Instant::now(), s)));
}

fn run(skip: bool, volume: bool) {
    let xi = xinput();
    match xi { Some(_) if skip => log("pad: hold d-pad left (radio wheel) and press B = next song, X = previous"),
               Some(_) => {}
               None => log("pad: XInput not found (a DualSense or DualShock 4 is still read over HID)") }
    if skip { log("pad: a DualSense or DualShock 4: hold d-pad left and press Circle = next song, Square = previous"); }
    if volume { log("pad: controller_volume = hold: with d-pad left held, B (Circle) held down = louder, X (Square) held down = quieter"); }
    let mut last = [0u16; 4];
    let mut buttons = [Buttons { skip, volume, ..Default::default() }; 5]; // the XInput controllers', then the HID pad's
    let mut connected = [false; 4];
    // a DualSense or DualShock 4 is not an XInput device and vodka reads it over HID (hidpad.rs); read here only
    // while no XInput pad is connected, or a pad seen both ways would skip twice for one press
    let mut hid: Option<crate::hidpad::Hid> = None;
    let mut hid_last: Option<u16> = None; // None: the first reading is the baseline
    let mut hid_err = String::new();
    let mut next_scan = Instant::now();
    while !STOP.load(Ordering::SeqCst) {
        let scan = Instant::now() >= next_scan;
        if scan { next_scan = Instant::now() + SCAN; }
        let front = game_in_front();
        if let Some((_, get)) = xi {
            for i in 0..4 {
                if !connected[i] && !scan { continue; }
                let mut s = State::default();
                let ok = unsafe { get(i as u32, &mut s) } == 0;
                let now = if ok { s.buttons } else { 0 };
                if ok != connected[i] {
                    log(&format!("pad: controller {} {}", i + 1, if ok { "connected" } else { "gone" }));
                    connected[i] = ok;
                    // the first reading is the baseline: buttons already down then (held through a reconnect, or at
                    // start) are not new presses
                    last[i] = now;
                    buttons[i].held = Default::default();
                    continue;
                }
                buttons[i].note(last[i], now, front, Instant::now());
                last[i] = now;
            }
        }
        if connected.iter().any(|&c| c) {
            if let Some(h) = hid.take() { log(&format!("pad: an XInput controller is connected; the {} is no longer read over HID", h.name())); }
        } else {
            if hid.is_none() && scan {
                match crate::hidpad::Hid::open() {
                    Ok(Some(h)) => { hid = Some(h); hid_last = None; buttons[4].held = Default::default(); hid_err.clear(); }
                    Ok(None) => hid_err.clear(),
                    Err(e) => if e != hid_err { log(&format!("pad: controller found but not readable: {e}")); hid_err = e; },
                }
            }
            if let Some(h) = hid.as_mut() {
                match h.poll() {
                    Ok(Some(now)) => {
                        if let Some(prev) = hid_last { buttons[4].note(prev, now, front, Instant::now()); }
                        hid_last = Some(now);
                    }
                    // nothing new: a button held down goes on being held
                    Ok(None) => if let Some(prev) = hid_last { buttons[4].note(prev, prev, front, Instant::now()); },
                    Err(()) => { log(&format!("pad: the {} is gone", h.name())); hid = None; }
                }
            }
        }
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
    fn reads_the_volume_setting() {
        for v in ["hold", "\"hold\"", "'hold'", "true"] { assert!(volume_on(Some(v)), "{v}"); }
        for v in [None, Some("off"), Some("false"), Some("\"off\""), Some(""), Some("loud")] { assert!(!volume_on(v), "{v:?}"); }
    }

    /// Readings of one button, `ms` after the first: what each asks for.
    fn looks(readings: &[(u64, bool)]) -> Vec<Did> {
        let (mut p, t, mut was) = (Press::default(), Instant::now(), false);
        readings.iter().map(|&(ms, down)| {
            let new = down && !was;
            was = down;
            p.look(down, new, t + Duration::from_millis(ms))
        }).collect()
    }

    #[test]
    fn a_short_press_is_a_tap_once_let_go() {
        use Did::*;
        assert_eq!(looks(&[(0, true), (10, true), (390, true), (395, false), (405, false)]), [Nothing, Nothing, Nothing, Tap, Nothing]);
        assert_eq!(looks(&[(0, true), (10, false), (20, true), (30, false)]), [Nothing, Tap, Nothing, Tap]);
        assert_eq!(looks(&[(0, false), (10, false)]), [Nothing, Nothing]);
    }

    #[test]
    fn a_held_button_steps_and_is_no_tap() {
        use Did::*;
        assert_eq!(looks(&[(0, true), (399, true), (400, true), (410, true), (699, true), (700, true), (1000, true), (1010, false)]),
                   [Nothing, Nothing, Step, Nothing, Nothing, Step, Step, Nothing]);
        // a reading that comes late: one step, not the ones missed; let go past the limit unseen: neither
        assert_eq!(looks(&[(0, true), (2000, true), (2010, true), (2200, true)]), [Nothing, Step, Nothing, Step]);
        assert_eq!(looks(&[(0, true), (500, false)]), [Nothing, Nothing]);
    }

    /// A controller read as run() does it, d-pad left held at first: after each reading, the skips and steps it queued.
    /// PRESSES and STEPS are the module's: one at a time.
    struct Pad { b: Buttons, last: u16, t: Instant, _alone: std::sync::MutexGuard<'static, ()> }
    impl Pad {
        fn new(skip: bool, volume: bool) -> Pad {
            static ALONE: Mutex<()> = Mutex::new(());
            let _alone = ALONE.lock().unwrap_or_else(|p| p.into_inner());
            presses().clear();
            steps().clear();
            Pad { b: Buttons { skip, volume, ..Default::default() }, last: DPAD_LEFT, t: Instant::now(), _alone }
        }
        fn at(&mut self, ms: u64, now: u16, front: bool) -> (Vec<Skip>, Vec<i32>) {
            self.b.note(self.last, now, front, self.t + Duration::from_millis(ms));
            self.last = now;
            (take().into_iter().map(|(_, s)| s).collect(), steps().drain(..).map(|(_, s)| s).collect())
        }
    }
    const LEFT_B: u16 = DPAD_LEFT | B;
    const LEFT_X: u16 = DPAD_LEFT | X;

    #[test]
    fn without_the_volume_a_press_skips_at_once() {
        let mut p = Pad::new(true, false);
        assert_eq!(p.at(0, LEFT_B, true), (vec![Skip::Next], vec![]));
        for ms in [400, 700, 1000] { assert_eq!(p.at(ms, LEFT_B, true), (vec![], vec![])); } // held: nothing more
        assert_eq!(p.at(1100, DPAD_LEFT, true), (vec![], vec![]));                         // let go: neither
        assert_eq!(p.at(1200, LEFT_X, true), (vec![Skip::Previous], vec![]));
        assert_eq!(p.at(1300, DPAD_LEFT, true), (vec![], vec![]));
        assert_eq!(p.at(1400, LEFT_X | B, false), (vec![], vec![]));                       // another window is in front
        assert_eq!(p.at(1500, LEFT_X | B, true), (vec![], vec![]));
    }

    #[test]
    fn with_the_volume_a_short_press_skips_and_a_held_one_steps() {
        let mut p = Pad::new(true, true);
        assert_eq!(p.at(0, LEFT_B, true), (vec![], vec![]));
        assert_eq!(p.at(100, DPAD_LEFT, true), (vec![Skip::Next], vec![]));
        assert_eq!(p.at(200, LEFT_X, true), (vec![], vec![]));
        assert_eq!(p.at(300, 0, true), (vec![Skip::Previous], vec![]));      // d-pad left let go with it
        assert_eq!(p.at(1000, LEFT_X, true), (vec![], vec![]));
        assert_eq!(p.at(1390, LEFT_X, true), (vec![], vec![]));
        assert_eq!(p.at(1400, LEFT_X, true), (vec![], vec![-1]));
        assert_eq!(p.at(1700, LEFT_X, true), (vec![], vec![-1]));
        assert_eq!(p.at(2000, LEFT_X, true), (vec![], vec![-1]));
        assert_eq!(p.at(2010, DPAD_LEFT, true), (vec![], vec![]));           // no skip after it
        assert_eq!(p.at(3000, LEFT_B, true), (vec![], vec![]));
        assert_eq!(p.at(3400, LEFT_B, true), (vec![], vec![1]));
        assert_eq!(p.at(3700, B, true), (vec![], vec![]));                   // the wheel is closed: no more steps
        assert_eq!(p.at(4000, LEFT_B, true), (vec![], vec![]));              // nor when it opens again
        assert_eq!(p.at(4500, LEFT_B, true), (vec![], vec![]));
    }

    #[test]
    fn the_volume_needs_dpad_left() {
        let mut p = Pad::new(true, true);
        assert_eq!(p.at(0, 0, true), (vec![], vec![]));
        for ms in [10, 410, 710] { assert_eq!(p.at(ms, B, true), (vec![], vec![])); }      // alone: the game's
        for ms in [800, 1300] { assert_eq!(p.at(ms, LEFT_B, true), (vec![], vec![])); }    // left comes later: no press
        assert_eq!(p.at(1400, DPAD_LEFT, true), (vec![], vec![]));
    }

    #[test]
    fn a_button_held_while_another_window_comes_to_the_front_is_forgotten() {
        let mut p = Pad::new(true, true);
        assert_eq!(p.at(0, LEFT_B, true), (vec![], vec![]));
        for ms in [100, 450, 750] { assert_eq!(p.at(ms, LEFT_B, false), (vec![], vec![])); }
        assert_eq!(p.at(1100, LEFT_B, true), (vec![], vec![]));              // back, still held: no step
        assert_eq!(p.at(1110, DPAD_LEFT, true), (vec![], vec![]));           // nor a skip
        assert_eq!(p.at(1200, LEFT_B, true), (vec![], vec![]));
        assert_eq!(p.at(1300, DPAD_LEFT, true), (vec![Skip::Next], vec![])); // pressed anew
    }

    #[test]
    fn the_volume_works_with_the_skip_turned_off() {
        let mut p = Pad::new(false, true);
        assert_eq!(p.at(0, LEFT_B, true), (vec![], vec![]));
        assert_eq!(p.at(100, DPAD_LEFT, true), (vec![], vec![]));
        assert_eq!(p.at(200, LEFT_B, true), (vec![], vec![]));
        assert_eq!(p.at(600, LEFT_B, true), (vec![], vec![1]));
    }

    #[test]
    fn steps_change_the_volume_within_its_range() {
        let _alone = Pad::new(true, true);
        let range = (-20.0, 10.0);
        let step = |n: i32| steps().push((Instant::now(), n));
        assert_eq!(take_volume(3.5, range), None);
        step(1);
        assert_eq!(take_volume(3.5, range), Some(5.5));
        assert_eq!(take_volume(5.5, range), None);          // handed out once
        for n in [-1, -1, 1, -1] { step(n); }
        assert_eq!(take_volume(0.0, range), Some(-4.0));
        step(1);
        assert_eq!(take_volume(9.0, range), Some(10.0));
        step(1);
        assert_eq!(take_volume(10.0, range), None);         // at the end: no change, nothing to log
        step(-1);
        assert_eq!(take_volume(-19.0, range), Some(-20.0));
        step(-1);
        assert_eq!(take_volume(-20.0, range), None);
        step(-1);
        steps().insert(0, (Instant::now().checked_sub(FRESH).unwrap(), 1)); // nobody took it in time
        assert_eq!(take_volume(0.0, range), Some(-2.0));
    }
}

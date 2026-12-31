//! Step 5: the Spotify link in-process (replaces tools/radio_link.py). One thread of ours polls every 0.5 s:
//! - the game: our station is current (radio object +0xF60 == clone) and the radio is on (+0x1000); after that, for as
//!   long as the game goes on playing it (the car left running, a cutscene; see OWN_AT_MS); and with
//!   `world_radios = true` in vi_radio.toml (off by default: it is the player's own Spotify), whenever the game is
//!   running wave players of our station at all (a radio in the world tuned to it; see game_plays_us);
//! - Spotify desktop through the Windows media session API (GlobalSystemMediaTransportControls, the same API
//!   tools/spotify_ctl.py uses; no Spotify keys): plays while our station is on, pauses when the player leaves it
//!   (only if it was playing for us), and puts each new title/artists into the wheel's song text (songs::set_song);
//!   its play state also gates the in-car dancing (dance::MUSIC);
//! - item 3 (inject.rs): while our station plays and the wave player hook is in, Spotify's own output is lowered to
//!   -80 dB and its captured audio goes through the game. Leaving the station, Spotify keeps playing (lowered) for
//!   GRACE, so a short gap (the game briefly not playing it, scrolling away and back on the wheel) is bridged and
//!   coming back is instant; then it is paused and its volume put back. The game state is checked every 50 ms.
//! - `continuous_playback = true` in vi_radio.toml (issue #20): once the station has played, Spotify never pauses for
//!   leaving it; it plays on lowered (heard nowhere) like a live station, until the game window is closed. Then
//!   close.rs pauses it and puts its volume back, unless it is to be handed back playing (below).
//! - Spotify already playing on the PC when the game world loads: paused once (`pause_on_start`, the default), so it
//!   only plays through the station. With `pause_on_start = false` in vi_radio.toml it is left alone, and a Spotify
//!   that was playing before the station took it is handed back playing (after HANDBACK_GRACE) when the player leaves.
//! Unload: tools/inject.py calls vi_link_stop first, which waits until the thread has fully exited; DLL code must not
//! be running on any thread when FreeLibrary unmaps it.
use crate::game::*;
use crate::{log, songs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

static STOP: AtomicBool = AtomicBool::new(false);
/// pause_in_menus paused the followed app for the game's pause menu or map and has not resumed it (Link::menu_paused).
/// Read by the close thread: an app to be handed back playing at a close plays again (inject.rs restore_on_close).
static MENU_PAUSED: AtomicBool = AtomicBool::new(false);
pub(crate) fn menu_paused() -> bool { MENU_PAUSED.load(Ordering::SeqCst) }
/// After the player leaves our station Spotify plays on (lowered, inaudible) this long before it is paused. Short: the
/// song moves on unheard meanwhile (30 s skipped half a minute of a song each time the wheel passed the station).
const GRACE: Duration = Duration::from_secs(5);
/// Same, for a Spotify handed back playing (pause_on_start = false): shorter, or leaving the car would be GRACE of silence.
const HANDBACK_GRACE: Duration = Duration::from_secs(2);
/// The app gone from Windows' media controls this long at most while its processes run is taken for a song change, not
/// for the app leaving them: it stays lowered and the game stays fed. Deezer drops out at every song change (seen
/// 2026-12-26: from under a second to about two); past 600 ms without it, its volume went back and came down again.
const SESSION_GAP: Duration = Duration::from_secs(3);
/// Our station on this long with Spotify running but not in Windows' media controls: the log says why it does not play.
const NO_SESSION_TELL: Duration = Duration::from_secs(20);
/// pause_on_start: only a Spotify seen playing this soon after the link starts (the world just loaded) is paused.
const START_CHECK: Duration = Duration::from_secs(15);
/// player = auto: an app lowered early (inject.rs lower_early) and not switched to within this goes back (the switch
/// normally follows within player.rs CONFIRM; this is for a tick that could not read the media controls for a while).
const EARLY_MAX: Duration = Duration::from_secs(4);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
/// The followed app's media controls may be pressed for the station (play, pause, skip): always for an app; for a
/// browser only while they are its music tab's (look_tabs). Read by the close thread too (inject.rs pause_playing_spotify).
static CONTROL_OK: AtomicBool = AtomicBool::new(true);
pub fn control_ok() -> bool { CONTROL_OK.load(Ordering::SeqCst) }

/// The followed browser's music tab at this tick (look_tabs). App: the followed app is no browser.
enum Look {
    App,
    /// Its tabs could not be read: its media controls are used as an app's.
    Unreadable,
    /// No tab of Spotify's web player or YouTube Music: nothing for the station to play.
    NoMusic,
    Music(crate::tabs::Music),
    /// One read so far says its media controls show another tab (the worst case is two in a row): the wheel keeps the
    /// song it shows and nothing is pressed, until the next read tells.
    Unsure(crate::tabs::Music),
    /// Its media controls show another tab (a video started after the music): the song comes from the music tab's name.
    Worst(crate::tabs::Music),
}

pub fn start() {
    let mut t = match THREAD.lock() { Ok(t) => t, Err(_) => return };
    if t.is_some() { return; }
    STOP.store(false, Ordering::SeqCst);
    match std::thread::Builder::new().name("vi_radio link".into()).spawn(run) {
        Ok(h) => { *t = Some(h); log("link: thread started"); }
        Err(e) => log(&format!("link: thread spawn failed: {e}")),
    }
}

/// Stop the DLL's threads before an unload: the start-up thread (it may still be waiting for the game, see
/// lib.rs wait_ready), the beat thread (beat.rs) and the link thread; waits up to 10 s / 5 s. 0 = both gone, 1 = something still runs (do not
/// unload then).
#[no_mangle]
pub unsafe extern "system" fn vi_link_stop(_: *const u64) -> u32 {
    crate::QUIT.store(true, Ordering::SeqCst);
    let t0 = Instant::now();
    while crate::RUNNING.load(Ordering::SeqCst) {
        if t0.elapsed() > Duration::from_secs(10) { log("link: start-up thread did not stop within 10 s"); return 1; }
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(100)); // its last instructions after clearing RUNNING
    if !crate::update::stop() { return 1; }
    if !crate::close::stop() { return 1; }
    if !crate::files::stop() { return 1; }
    if !crate::pad::stop() { return 1; }
    if !crate::beat::stop() { return 1; }
    STOP.store(true, Ordering::SeqCst);
    // the link thread stops pad + files again on its way out (it may have started them); one that timed out there is
    // handed back and still runs: then no unload. Checked after the link thread is gone, here and on a retry
    let children = || if crate::pad::stop() && crate::files::stop() { 0 } else { 1 };
    let h = match THREAD.lock() { Ok(mut t) => t.take(), Err(_) => return 1 };
    let Some(h) = h else { return children() };
    use std::os::windows::io::AsRawHandle;
    if WaitForSingleObject(h.as_raw_handle() as _, 5000) != WAIT_OBJECT_0 {
        log("link: thread did not stop within 5 s");
        if let Ok(mut t) = THREAD.lock() { *t = Some(h); }
        return 1;
    }
    let _ = h.join();
    log("link: thread stopped");
    children()
}

/// DllMain detach: by now the thread must be gone (inject.py unload calls vi_link_stop first).
pub fn on_detach() {
    STOP.store(true, Ordering::SeqCst);
    if let Ok(t) = THREAD.try_lock() {
        if t.is_some() { log("link: WARNING: unloading while the link thread runs (vi_link_stop was not called)"); }
    }
}

fn status_name(s: Status) -> &'static str {
    match s.0 { 0 => "closed", 1 => "opened", 2 => "changing", 3 => "stopped", 4 => "playing", 5 => "paused", _ => "?" }
}

struct Link {
    vol: crate::inject::SpotifyVolume,
    last_stats: Instant,
    left_at: Option<Instant>, // the player left our station while Spotify played for it
    last_want: bool,
    last_playing: bool,
    mgr: Option<Manager>,
    next_mgr_try: Instant,
    ours_playing: bool,      // Spotify was playing for our station (only then do we pause it when the player leaves)
    last_state: String,
    last_song: (String, String),
    last_err: String,
    // all the song's artists (artists.rs, Spotify's accessibility tree; the media session has the first one only)
    artists: crate::artists::Artists,
    raw: (String, String, String, i32), // the media session's title + artist + album + track number the list below belongs to
    all: Option<Vec<String>>,
    read_since: Option<Instant>,    // asking since then (the song changed); None: found or given up (read_wait)
    next_read: Instant,
    last_early: u32,
    last_carrier: u32,
    last_sid: u32,
    pause_on_start: bool,           // vi_radio.toml, default true
    continuous: bool,               // vi_radio.toml continuous_playback, default false
    start_check: Option<Instant>,   // pause_on_start: the one look at Spotify at game start is still due (until then)
    was_playing: bool,              // Spotify was already playing when our station took it
    session: bool,                  // Spotify was in Windows' media controls at the last look (only then is it lowered)
    session_at: Option<Instant>,    // when it was last seen there (SESSION_GAP)
    no_session_told: bool,          // the log said once that Spotify runs without a media session
    no_session_since: Option<Instant>, // our station on and no media session of Spotify since then
    loud: crate::loud::Loud,        // local files at the loudness of streamed songs
    local: Option<bool>,            // the song is a local file (None: not known yet)
    local_until: Option<Instant>,   // look for a local file's bar until then
    art: crate::art::Art,           // the album cover as the wheel icon (vi_radio.toml album_art, default off)
    diag: crate::diag::Diag,        // issue #11's diagnostics (logging only)
    apps: crate::player::Apps,      // the apps in the media controls and what makes their sound (logging only)
    picker: crate::player::Picker,  // player = auto: which app the station follows
    peaks: [f32; crate::player::COUNT],                // the apps' sound level at the last look (inject.rs level_of; player = auto)
    actives: [bool; crate::player::COUNT],             // and whether they had a stream running then (inject.rs level_of)
    peaks_at: Option<Instant>,
    held_told: bool,                // the log said the followed app is not resumed while another plays
    early_for: Option<usize>,       // player = auto: the app lowered early (inject.rs lower_early), or tried for
    early_at: Option<Instant>,      // and when it was lowered (EARLY_MAX)
    tabs: crate::tabs::Tabs,        // the browsers' tabs (tabs.rs)
    sites: [Option<crate::tabs::Site>; crate::player::COUNT], // per browser: the music site its tabs showed last
    worst: bool,                    // the followed browser's media controls show another tab (Look::Worst)
    worst_reads: (u64, u32),        // the last tab read looked at, and how many reads in a row showed the worst case
    music_title: String,            // the followed browser's music tab's song, last seen while it played
    tabs_media: [String; crate::player::COUNT], // per browser: the media controls' song when its tabs were last read
    why_no_control: &'static str,   // why the station may not press the followed browser's media controls (log)
    no_control_told: bool,          // the log said so once
    pause_in_menus: bool,           // vi_radio.toml, default false (menus.rs)
    still: crate::menus::Still,     // the game's clock standing still: its pause menu or map is open
    clock_ok: Option<bool>,         // the clock's code checked (None: not yet)
    menu_paused: bool,              // pause_in_menus paused the app and has not resumed it yet (also MENU_PAUSED)
    menu_refused_told: bool,        // the log said the app refused a pause_in_menus pause or play (once until it works)
}

/// How long a song with no track number is looked for in Spotify's bar as a local file.
const LOCAL_LOOK: Duration = Duration::from_secs(30);

/// Asking Spotify's page again after a miss (a bar check is < 1 ms; artists.rs limits full searches to one a second).
const READ_EVERY: Duration = Duration::from_millis(250);
/// Spotify's page usually shows a new song within a second, but it can lag far longer (seen 2026-12-12 under VODKA:
/// more than 6 s after a run of quick skips, while the game was in front): after the first seconds, ask less often
/// (each full search can take up to artists.rs's 1.5 s timeout on this thread), and give up after two minutes.
const READ_FAST_FOR: Duration = Duration::from_secs(6);
const READ_SLOW_EVERY: Duration = Duration::from_secs(5);
const READ_GIVE_UP: Duration = Duration::from_secs(120);

/// `age` after the song changed: ask now, and again after the returned wait if it misses; None = stop asking.
fn read_wait(age: Duration) -> Option<Duration> {
    if age >= READ_GIVE_UP { None } else if age < READ_FAST_FOR { Some(READ_EVERY) } else { Some(READ_SLOW_EVERY) }
}

impl Link {
    fn read_due(&self) -> bool { self.read_since.is_some() && Instant::now() >= self.next_read }
}

fn run() {
    // Core Audio (inject.rs, Spotify's session volume) needs COM on this thread; WinRT works in the same MTA
    unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
    let toml = read_toml(&crate::our_dir());
    let lufs = toml_num(&toml, "local_files_lufs").filter(|v| (-30.0..=-5.0).contains(v)).unwrap_or(-14.0);
    let loud = crate::loud::Loud::new(toml_bool(&toml, "normalize_local_files").unwrap_or(true), lufs);
    if let Some(db) = volume_db(&toml) {
        crate::inject::set_volume_db(db);
        log(&format!("link: volume_db = {db:+.1}: the station plays {:.1} dB {} than the game's own stations", db.abs(),
            if db > 0.0 { "louder" } else { "quieter" }));
    }
    let mut l = Link { vol: crate::inject::SpotifyVolume::new(), last_stats: Instant::now(), left_at: None, last_want: false,
                       last_playing: false, mgr: None, next_mgr_try: Instant::now(), ours_playing: false, last_state: String::new(),
                       last_song: (String::new(), String::new()), last_err: String::new(),
                       artists: crate::artists::Artists::new(), raw: (String::new(), String::new(), String::new(), -2), all: None, read_since: None,
                       next_read: Instant::now(), last_early: 0,
                       last_carrier: f32::NAN.to_bits(), last_sid: 0x10000, pause_on_start: true, continuous: false, start_check: None,
                       was_playing: false, session: false, session_at: None, no_session_told: false, no_session_since: None, loud, local: None, local_until: None,
                       art: crate::art::Art::new(toml_bool(&toml, "album_art").unwrap_or(false)), diag: crate::diag::Diag::new(),
                       apps: crate::player::Apps::new(), picker: crate::player::Picker::new(), peaks: [0.0; crate::player::COUNT], actives: [false; crate::player::COUNT],
                       peaks_at: None, held_told: false, early_for: None, early_at: None, tabs: crate::tabs::Tabs::new(),
                       sites: [None; crate::player::COUNT], worst: false, worst_reads: (0, 0), music_title: String::new(),
                       tabs_media: std::array::from_fn(|_| String::new()), why_no_control: "", no_control_told: false,
                       pause_in_menus: false, still: crate::menus::Still::default(), clock_ok: None, menu_paused: false, menu_refused_told: false };
    // local files measured before they play (only an app with a local-file index of ours, player.rs)
    if l.loud.is_on() && crate::player::active().local_files { crate::files::start(l.loud.file_keys()); }
    l.pause_on_start = toml_bool(&toml, "pause_on_start").unwrap_or(true);
    if l.pause_on_start { l.start_check = Some(Instant::now() + START_CHECK); } else { log(&format!("link: pause_on_start = false: {app} playing outside the game is left alone", app = crate::player::name())); }
    l.continuous = toml_bool(&toml, "continuous_playback").unwrap_or(false);
    if l.continuous { log(&format!("link: continuous_playback = true: once the station has played, {app} plays on (unheard) while you are away from it",
                                      app = crate::player::name())); }
    l.pause_in_menus = toml_bool(&toml, "pause_in_menus").unwrap_or(false);
    if l.pause_in_menus { log(&format!("link: pause_in_menus = true: {app} pauses while the game's pause menu or map is open, and plays on when you're back",
                                          app = crate::player::name())); }
    if toml_bool(&toml, "controller_skip").unwrap_or(true) { crate::pad::start(); } else { log("link: controller_skip = false: no skipping from the controller"); }
    let world = toml_bool(&toml, "world_radios").unwrap_or(false);
    WORLD_RADIOS.store(world, Ordering::Relaxed);
    let app = crate::player::name();
    log(&if world { format!("link: world_radios = true: radios in the world tuned to the station play {app} too") }
        else { format!("link: only the player's own radio plays {app}, also while the game goes on playing it after they get out (world_radios = true adds radios in the world)") });
    while !STOP.load(Ordering::SeqCst) {
        if let Err(e) = l.tick() {
            let s = format!("{e}");
            if s != l.last_err { log(&format!("link: media session error: {s}")); l.last_err = s; }
            l.mgr = None; // ask for the manager again
        }
        // issue #11's diagnostics: after the tick, so a slow look into Spotify never holds up its controls (the audio
        // sessions for every app, Spotify's settings and slider only where `diagnostics` says so)
        l.diag.tick(&mut l.artists);
        // the log of the apps in Windows' media controls (player.rs): after the tick too, for the same reason
        if let Some(mgr) = l.mgr.as_ref() { l.apps.look(mgr); }
        // next full tick in 0.25 s (a new song is seen within that), or at once when the player tunes to / away from our
        // station, when a new song's artists are due to be asked for again, or when its cover is due to be read
        for _ in 0..5 {
            if STOP.load(Ordering::SeqCst) { break; }
            std::thread::sleep(Duration::from_millis(50));
            #[cfg(feature = "dev")] crate::rec::drain();
            crate::songs::report();
            if want_now() != l.last_want || l.read_due() || l.art.due() || crate::pad::pending() { break; }
        }
    }
    // unload: Spotify playing for us (lowered) would come back at full volume; pause it first (not one to hand back)
    if l.ours_playing && crate::inject::installed() && !(l.was_playing && !l.pause_on_start) {
        if let Err(e) = l.pause_spotify() { log(&format!("link: pause on exit failed: {e}")); }
    }
    #[cfg(feature = "dev")] crate::rec::shutdown();
    // vi_link_stop stopped these before this thread, but this thread may have started them after that (its own
    // start-up above, still running when the unload came); vi_link_stop waits for this thread, so for them too
    crate::pad::stop();
    crate::files::stop();
    l.loud.file_measured(crate::files::take_done()); // the scan stopped before this thread (vi_link_stop)
    l.loud.finish();
    l.mgr = None;
    l.vol.shutdown();
    drop(l);
    unsafe { windows::Win32::System::Com::CoUninitialize(); }
}

/// The game ran wave players of our station this long ago at most: some receiver is playing it.
const GAME_PLAYS_WINDOW_MS: u64 = 600;
static HITS_SEEN: AtomicU64 = AtomicU64::new(0);
static HITS_AT_MS: AtomicU64 = AtomicU64::new(0); // 0 = never
static GAME_PLAYS: AtomicBool = AtomicBool::new(false);
/// vi_radio.toml `world_radios` (default false): the game playing our station anywhere counts too, not only the
/// player's own radio. Off, a radio elsewhere (a shop, another car) plays silence: Spotify does not run on unheard for
/// it (a mission's 21 s of such plays, each 38 s or more after the player's car had stopped playing the station, moved a
/// song on by 36 s, 2026-12-12).
static WORLD_RADIOS: AtomicBool = AtomicBool::new(false);
/// uptime_ms when the game's playing of our station last counted as the player's own radio (0 = never): set while the
/// player's radio plays it, then kept up for as long as the game goes on playing it with no break over OWN_GAP_MS (the
/// car the player got out of, still running; a cutscene). Out of the car the radio flag is 0 and, in the first tick, the
/// station is no longer current while the flag is still 1 (log 95789, 96544, 96963), so the player's radio alone can't
/// tell. Once the game has stopped for longer, a radio it plays later is not the player's. Written by tick() only.
static OWN_AT_MS: AtomicU64 = AtomicU64::new(0);
/// The longest break in the game's playing that still continues the player's own radio: GRACE (past it, Spotify has
/// been paused anyway).
const OWN_GAP_MS: u64 = GRACE.as_millis() as u64;

/// uptime_ms of the last tick(): the time since then was not looked at.
static TICK_AT_MS: AtomicU64 = AtomicU64::new(0);
/// songs::WHEEL as tick() last took it.
static WHEEL_TAKEN: AtomicU64 = AtomicU64::new(0);

/// What a radio's wheel showed since `taken` (songs::WHEEL): (our station, another station), the latest only. A radio
/// in the world (the house radio) has no station of the player's to read: tuning it with its wheel to our station makes
/// it the player's own radio (the credit below), which then lasts while the game goes on playing the station, as for a
/// car the player got out of: until it is switched off or to another station, or the game stops playing it (2026-12-18
/// log: the game kept playing the house radio a block away; the song helpers ran only while its wheel was open). Only
/// on foot: a lookup made with the player's radio on (in a car: the lookups run for every station the wheel passes,
/// 2026-12-18 log: ours, VCRR's and others within a second) counts as nothing.
fn wheel_since(w: u64, taken: u64) -> (bool, bool) {
    if w >> 2 == taken >> 2 || w & 2 != 0 { (false, false) } else if w & 1 == 1 { (true, false) } else { (false, true) }
}

/// The radio last tuned with a wheel is on another station: from a wheel showing another station until one shows ours
/// or the player's radio is on ours. The car's radio on another station (`other`) says so for as long as it is on it; a
/// wheel shows it once, and a tick later a receiver still playing ours would have renewed the own radio (review
/// 2026-12-18). Written by tick() only.
static WHEEL_AWAY: AtomicBool = AtomicBool::new(false);
fn tuned_away(by_radio: bool, wheel_ours: bool, wheel_other: bool, was: bool) -> bool {
    !(by_radio || wheel_ours) && (wheel_other || was)
}
/// The own radio is one a wheel made it (a radio in the world), not the player's car radio: a wheel showing another
/// station (WHEEL_AWAY) ends only that. The car the player got out of still playing our station stays the player's,
/// as before, when another radio's wheel shows another station (review 2026-12-18). Written by tick() only.
static OWN_BY_WHEEL: AtomicBool = AtomicBool::new(false);
fn own_by_wheel(by_radio: bool, wheel_ours: bool, was: bool) -> bool { !by_radio && (wheel_ours || was) }

/// The station the player hears on the car radio (driver or passenger), 0 when the radio is off: `radio` is
/// game::player_radio (None: not in a vehicle, then the game's own answer `current`, R+0xF60, e.g. a scripted radio).
/// The radio flag R+0x1000 alone is not enough: getting into a parked car it is already 1 while the car radio is still
/// off (emitter state 0). State 2 marks the player's radio; a car the game had tuned to our station, taken from an NPC
/// with its radio playing, kept state 1 (2026-12-29 log 70030-70295: the game played our station 4 minutes, silent,
/// until a retune to VCRR and back), so our station counts at any state but off while the game plays it.
fn heard_station(radio: Option<(usize, u32)>, current: usize, clone: usize, plays: bool) -> usize {
    match radio {
        None => current,
        Some((st, 2)) => st,
        Some((st, s)) if s != 0 && plays && clone != 0 && st == clone => st,
        Some(_) => 0,
    }
}
/// The player's radio counts by heard_station's taken-car rule (state not 2): logged once each time. tick() only.
static TAKEN: AtomicBool = AtomicBool::new(false);

/// The own-radio time (OWN_AT_MS) after this check: now while the player's radio plays our station, or while the game
/// plays it and the own radio has not run out. Not while the player's radio is on another station (`other`): the wheel
/// passing ours plays it too, and must not keep the own radio going; a moment of it (a car exit's first tick) can't end
/// it either, only OWN_GAP_MS of it. Pure: tick() stores it, want_now() only uses it.
fn own_credit(by_radio: bool, other: bool, plays: bool, at_ms: u64, prev_ms: u64, now_ms: u64) -> u64 {
    if by_radio || (plays && !other && own_alive(at_ms, prev_ms, now_ms)) { now_ms } else { at_ms }
}
/// Within OWN_GAP_MS, or kept up at the last tick (prev_ms): a tick held up by Spotify (its accessibility tree, the
/// media session) is no break in the game's playing.
fn own_alive(at_ms: u64, prev_ms: u64, now_ms: u64) -> bool {
    at_ms != 0 && (at_ms == prev_ms || now_ms.saturating_sub(at_ms) <= OWN_GAP_MS)
}
/// The game playing our station counts: it is the player's own radio, or world_radios lets any radio count.
fn game_counts(plays: bool, own: bool, world: bool) -> bool { plays && (own || world) }

fn uptime_ms() -> u64 {
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// The game is running wave players of our station (inject.rs counts one hit for each, every mixer tick), so some
/// receiver is playing it: the player's car radio, the headphones or a world radio, wherever the player is. The game
/// creates the station's streams only for a receiver that is tuned to it, powered and within hearing, and the count
/// stood still while nothing played it (vi_radio.log of a session that tuned away: the same hits 45 s apart). The
/// radio object's current station (+0xF60) is only the player's own radio: a world radio never sets it. Called from the
/// link thread only.
fn game_plays_us() -> bool {
    let hits = crate::inject::HITS.load(Ordering::Relaxed);
    let now = uptime_ms();
    if HITS_SEEN.swap(hits, Ordering::Relaxed) != hits { HITS_AT_MS.store(now, Ordering::Relaxed); }
    let at = HITS_AT_MS.load(Ordering::Relaxed);
    let plays = at != 0 && now - at < GAME_PLAYS_WINDOW_MS;
    if GAME_PLAYS.swap(plays, Ordering::Relaxed) != plays {
        log(&format!("link: the game {} our station (wave player hits {hits})", if plays { "plays" } else { "stopped playing" }));
    }
    plays
}

/// Our station plays for the player (driver or passenger, or on the headphones) with the radio on, the game goes on
/// playing it after that (OWN_AT_MS), or (world_radios) the game plays it at any receiver. Same answer as tick() gives;
/// reads only (and the game's own vehicle -> emitter lookup, see game::player_radio).
fn want_now() -> bool {
    let image = crate::image_base();
    if image == 0 { return false; }
    let r = radio_object(image);
    let clone = crate::setup::CLONE.load(Ordering::Relaxed);
    if r == 0 || clone == 0 { return false; }
    let plays = game_plays_us(); // always evaluated: it follows the hit count
    let (cur, on) = (heard_station(unsafe { player_radio(image, r) }, current_station(r), clone, plays), radio_on(r));
    let by_radio = on && cur == clone;
    let other = on && cur != 0 && cur != clone;
    let (wheel_ours, wheel_other) = wheel_since(crate::songs::WHEEL.load(Ordering::Relaxed), WHEEL_TAKEN.load(Ordering::Relaxed));
    let away = tuned_away(by_radio, wheel_ours, wheel_other, WHEEL_AWAY.load(Ordering::Relaxed))
        && own_by_wheel(by_radio, wheel_ours, OWN_BY_WHEEL.load(Ordering::Relaxed));
    let (now, prev) = (uptime_ms(), TICK_AT_MS.load(Ordering::Relaxed));
    let own_at = own_credit(by_radio || wheel_ours, other || away, plays, OWN_AT_MS.load(Ordering::Relaxed), prev, now);
    let own = own_alive(own_at, prev, now);
    (by_radio || game_counts(plays, own, WORLD_RADIOS.load(Ordering::Relaxed))) && !crate::close::closing()
}

impl Link {
    /// Publish metadata before artwork or accessibility lookups can stall this tick; enrich artists later.
    fn publish_song(&mut self, title: &str, artist: &str) {
        let song = song_text(title, artist, self.all.as_deref());
        if song != self.last_song {
            unsafe { songs::set_song(&song.0, &song.1); }
            log(&format!("link: song text -> {} / {}{}", song.0, song.1, if self.all.is_some() { " (all artists)" } else { "" }));
            self.last_song = song;
        }
    }

    /// player = auto: the app to switch to now, if any (player.rs Picker), from the apps' play states in Windows' media
    /// controls; whether another app that says Playing is heard is read at most every 0.2 s (inject.rs level_of), so one
    /// the player starts is lowered early (early_step) within a tick or two of its first sound.
    fn pick(&mut self, found: &[Option<Session>; crate::player::COUNT]) -> Option<usize> {
        use crate::player::{Seen, PLAYERS};
        let cur = crate::player::index();
        let mut seen = [Seen::default(); crate::player::COUNT];
        let mut states = [None; crate::player::COUNT];
        let mut notes = [""; crate::player::COUNT];
        for (i, s) in found.iter().enumerate() {
            let Some(s) = s else { continue };
            let Ok(st) = s.GetPlaybackInfo().and_then(|p| p.PlaybackStatus()) else { continue };
            states[i] = Some(st);
            seen[i] = Seen { present: true, playing: st == Status::Playing,
                             stopped: st == Status::Paused || st == Status::Stopped || st == Status::Closed, sounding: false };
            // a browser plays for the station only with a playing tab of Spotify's web player or YouTube Music: a video
            // never takes it. Its tabs are read only while its media controls say Playing (the followed one: always)
            if PLAYERS[i].browser.is_some() {
                use crate::tabs::Found;
                let media_playing = st == Status::Playing;
                let tabs = if media_playing || i == cur { self.tabs.music(PLAYERS[i], || {
                    let media = media_of(s);
                    self.tabs_media[i] = media.as_ref().map(|(t, _)| t.clone()).unwrap_or_default();
                    media
                }) } else { Found::NoMusic };
                if let Found::Music(m) = &tabs { self.sites[i] = Some(m.site); }
                let playing = browser_playing(media_playing, &tabs, i == cur);
                seen[i].playing = playing;
                seen[i].stopped = !playing;
                // open for the station only with a music tab: a browser with videos alone is no app to fall back to
                seen[i].present = match &tabs { Found::Music(_) => true, Found::NoMusic => false, Found::Unreadable => i == cur };
                notes[i] = match &tabs {
                    Found::Music(m) if m.site == crate::tabs::Site::Spotify => if playing { " (Spotify tab playing)" } else { " (Spotify tab not playing)" },
                    Found::Music(_) => if playing { " (YouTube Music tab playing)" } else { " (YouTube Music tab not playing)" },
                    Found::NoMusic if media_playing => " (no music tab playing)",
                    Found::NoMusic => "",
                    Found::Unreadable => " (tabs not readable)",
                };
            }
        }
        let others = (0..PLAYERS.len()).any(|i| i != cur && seen[i].playing);
        if others && self.peaks_at.map_or(true, |t| t.elapsed() >= Duration::from_millis(200)) {
            self.peaks_at = Some(Instant::now());
            for i in 0..PLAYERS.len() {
                (self.peaks[i], self.actives[i]) =
                    if i != cur && seen[i].playing { unsafe { crate::inject::level_of(PLAYERS[i]) } } else { (0.0, false) };
            }
        }
        let held = crate::inject::early();
        for i in 0..PLAYERS.len() {
            seen[i].sounding = i != cur && seen[i].playing && heard(self.peaks[i], held == Some(i), self.actives[i]);
        }
        let now = Instant::now();
        let new = self.picker.decide(now, &seen, cur)?;
        // what decided it, for the log: each app's state, sound level (another app's, if playing) and start
        let what: Vec<String> = (0..PLAYERS.len()).filter(|&i| states[i].is_some() || i == cur).map(|i| {
            let st = states[i].map_or("not in the media controls", status_name);
            let peak = if i != cur && seen[i].playing { format!(", peak {:.1e}", self.peaks[i]) } else { String::new() };
            let since = self.picker.since(i).map_or(String::new(), |t| format!(", playing {:.1} s", now.saturating_duration_since(t).as_secs_f32()));
            format!("{}{} {st}{}{peak}{since}", if i == cur { "*" } else { "" }, PLAYERS[i].name, notes[i])
        }).collect();
        log(&format!("player: {}", what.join("; ")));
        Some(new)
    }

    /// player = auto, after pick() decided no switch yet: the app about to take the station (Picker::pending), heard
    /// while our station plays the followed app (`on`), is lowered now (inject.rs lower_early), not only after the switch;
    /// one that no longer is (it stopped, the followed app won back, the station went off) gets its volume back. Tried once
    /// per app while it stays the one about to take it.
    /// Also run before the media controls are read each tick (with the last look's pending app), so an app lowered early
    /// goes back when the station goes off, or after EARLY_MAX without a switch, even while they cannot be read.
    fn early_step(&mut self, on: bool) {
        let want = if on { self.picker.pending() } else { None };
        if want.is_some() && want == self.early_for {
            // held too long without the switch: back, and not lowered again while it stays the one about to take over
            if self.early_at.is_some_and(|t| t.elapsed() >= EARLY_MAX) {
                self.early_at = None;
                if crate::inject::early().is_some() { unsafe { crate::inject::early_back(); } }
            }
            return;
        }
        if want == self.early_for { return; }
        if crate::inject::early().is_some() { unsafe { crate::inject::early_back(); } }
        self.early_for = want;
        self.early_at = None;
        if let Some(j) = want { if unsafe { crate::inject::lower_early(j) } { self.early_at = Some(Instant::now()); } }
    }

    /// player = auto: the station follows app `new` from now on (`old`: the followed app's media session). The feed
    /// stops first. The app left is paused if it played for the station and is heard on this PC (one playing on another
    /// device, which it only controls, is left alone), and gets its volume back (after its last sound, if it was
    /// lowered). Then the new app, its name and logo. Its capture starts on the beat thread, and it is lowered only once
    /// that capture is live (beat::available), by a later tick.
    fn switch_to(&mut self, new: usize, old: Option<&Session>) {
        let from = crate::player::active();
        let to = crate::player::PLAYERS[new];
        // the app left's media controls may be pressed (a browser's: while they are its music tab's, looked at now: the
        // last look may be a tick old)
        let may_pause = match (from.browser.is_some(), old) {
            (false, _) => true,
            (true, None) => false,
            (true, Some(s)) => {
                let media_playing = s.GetPlaybackInfo().and_then(|p| p.PlaybackStatus()).map_or(false, |st| st == Status::Playing);
                self.tabs.forget(from.key); // its tabs read now, not a second ago
                self.look_tabs(media_of(s), media_playing);
                control_ok()
            }
        };
        log(&format!("player: {} -> {} (the app played last)", from.name, to.name));
        // an app lowered early that is not the one switched to (the one switched to is arrive()'s)
        if crate::inject::early().is_some_and(|e| e != new) { unsafe { crate::inject::early_back(); } }
        self.early_for = None;
        self.early_at = None;
        crate::inject::feed_off();
        let mut paused = false;
        // an app that only shows the song is left as it is: pausing it would pause the music where it plays. Seen
        // 2026-12-27 both ways between Spotify and Spotifast (one plays, the other shows it): the one showing it had no
        // stream of its own here. Spotify playing on another device is expected to be the same (not measured)
        if self.ours_playing && self.last_playing && !may_pause {
            log(&format!("link: {} not paused ({}): it plays on", from.name, self.why_no_control));
        } else if self.ours_playing && self.last_playing {
            if let Some(s) = old {
                // a stream of its own running on this PC, or sound: lowered, it may be all but silent between songs
                let (peak, active) = unsafe { crate::inject::level_of(from) };
                if active || peak > crate::inject::SOUNDING_PEAK {
                    match s.TryPauseAsync().and_then(|op| op.join()) {
                        Ok(true) => { paused = true; log(&format!("link: {} paused (the station follows {} now)", from.name, to.name)); }
                        Ok(false) => log(&format!("link: {} refused to pause", from.name)),
                        Err(e) => log(&format!("link: pausing {} failed: {e}", from.name)),
                    }
                } else {
                    log(&format!("link: {} is not heard on this PC (playing on another device or through another app?): left as it is", from.name));
                }
            }
        }
        // its last sound would be heard at full volume if the volume went back at once
        if paused && self.vol.lowered() { std::thread::sleep(crate::inject::PAUSE_TAIL); }
        self.vol.leave();
        crate::inject::switch_player(new);
        self.vol.arrive();
        // a browser shows the site its tabs showed (tabs.rs), else Spotify until they show one
        if to.browser.is_some() { if let Some(site) = self.sites[new] { crate::player::set_face(site.face()); } }
        let face = crate::player::face();
        songs::show_name(crate::player::face_index());
        crate::icon::show_logo(face.key, face.icon);
        CONTROL_OK.store(true, Ordering::SeqCst);
        self.worst = false;
        self.worst_reads = (0, 0);
        self.music_title.clear();
        self.why_no_control = "";
        self.no_control_told = false;
        self.set_menu_paused(false); // the app switched to was not paused for a menu
        self.picker.switched();
        self.peaks = [0.0; crate::player::COUNT];
        self.peaks_at = None;
        // the new app's song, play state and media session are looked at anew (the start-up pause, if still due, is its)
        self.raw = (String::new(), String::new(), String::new(), -2);
        self.all = None;
        self.read_since = None;
        self.local = None;
        self.local_until = None;
        self.session = false;
        self.session_at = None;
        self.no_session_told = false;
        self.no_session_since = None;
        self.ours_playing = false;
        self.was_playing = false;
        self.last_playing = false;
        self.left_at = None;
        self.held_told = false;
        crate::dance::MUSIC.store(false, Ordering::Relaxed);
        self.art.restart();
        // a cover of the app left goes until the new app's is read (it may show no song for a while): its logo meanwhile
        if crate::icon::art_target().is_some() { crate::icon::show_art(None); }
        self.loud.switched();
        unsafe { songs::set_song(face.name, ""); }
        self.last_song = (face.name.to_string(), String::new());
        // Spotify's local files measured from their files (files.rs), if the station started with another app
        if self.loud.is_on() && to.local_files { crate::files::start(self.loud.file_keys()); }
    }

    /// The followed browser at this tick (tabs.rs; `media`: its media controls' title and artist, `media_playing`: they
    /// say Playing): which tab plays its music, the wheel's face (the site), whether its media controls may be pressed
    /// (CONTROL_OK), and the worst case (its media controls show another tab: two reads in a row, so a tab name and
    /// media controls that change a moment apart at a song change don't count).
    fn look_tabs(&mut self, media: Option<(String, String)>, media_playing: bool) -> Look {
        use crate::tabs::{same, Found};
        let p = crate::player::active();
        let i = crate::player::index();
        let (media_title, _) = media.clone().unwrap_or_default();
        // the media controls show another song than at the last tab read: read the tabs again now, not up to a second
        // later (tabs.rs READ_EVERY): a video that just took the media controls showed as the song for that second,
        // with its cover, and a skip would have gone to it (Chrome, 2026-12-29)
        if let Some((title, _)) = &media {
            if !same(title, &self.tabs_media[i]) { self.tabs.forget(p.key); self.tabs_media[i] = title.clone(); }
        }
        let look = match self.tabs.music(p, || {
            self.tabs_media[i] = media_title.clone();
            media.clone()
        }) {
            Found::Unreadable => Look::Unreadable,
            Found::NoMusic => Look::NoMusic,
            Found::Music(m) => {
                self.sites[crate::player::index()] = Some(m.site);
                let face = m.site.face();
                if face != crate::player::face_index() {
                    let old = crate::player::face();
                    crate::player::set_face(face);
                    let new = crate::player::face();
                    log(&format!("link: {} plays {}: the wheel shows {}", p.name, m.site.name(), new.name));
                    songs::show_name(face);
                    crate::icon::show_logo(new.key, new.icon);
                    // no song shown yet: the station's name as the song, the new one
                    if self.last_song.0 == old.name && self.last_song.1.is_empty() {
                        unsafe { songs::set_song(new.name, ""); }
                        self.last_song = (new.name.to_string(), String::new());
                    }
                }
                let shows_other = m.shows_other(media_playing);
                if !shows_other { self.worst_reads = (m.read, 0); }
                else if self.worst_reads.0 != m.read { self.worst_reads = (m.read, self.worst_reads.1 + 1); }
                if self.worst_reads.1 >= 2 { Look::Worst(m) } else if shows_other { Look::Unsure(m) } else { Look::Music(m) }
            }
        };
        let worst = matches!(look, Look::Worst(_));
        if worst != self.worst {
            self.worst = worst;
            if worst {
                log(&format!("link: {}'s media controls show another tab (started after the music?): the song comes from the \
                              music tab's name, without its cover, and the station does not press play, pause or skip", p.name));
                // its cover (the media controls' is the other tab's) goes; read anew once they show the music tab again
                self.art.restart();
                if crate::icon::art_target().is_some() { crate::icon::show_art(None); }
            } else {
                log(&format!("link: {}'s media controls show its music tab again", p.name));
            }
        }
        // the media controls may be pressed: while the music tab plays and they are its own; paused, only once they
        // show its song (a paused Spotify page names none: the song it played last)
        let (ok, why) = match &look {
            Look::App => (true, ""),
            Look::Unreadable => (false, "its tabs could not be read"),
            Look::NoMusic => (false, "no tab of Spotify's web player or YouTube Music"),
            Look::Worst(_) => (false, "its media controls show another tab"),
            Look::Unsure(_) => (false, "its media controls may show another tab"),
            Look::Music(m) if m.plays(media_playing) => (true, ""),
            Look::Music(m) => {
                let song = if m.title.is_empty() { self.music_title.as_str() } else { m.title.as_str() };
                if !song.is_empty() && same(&media_title, song) { (true, "") }
                else { (false, "its media controls may show another tab (play the music in the browser once)") }
            }
        };
        if let Look::Music(m) = &look { if m.plays(media_playing) && !m.title.is_empty() { self.music_title = m.title.clone(); } }
        if ok { self.no_control_told = false; }
        CONTROL_OK.store(ok, Ordering::SeqCst);
        self.why_no_control = why;
        look
    }

    /// Says once why the station does not press the followed browser's media controls (`what`: what it would have done).
    fn no_control(&mut self, what: &str) {
        if self.no_control_told { return; }
        self.no_control_told = true;
        log(&format!("link: {app}: {what} not sent ({why})", app = crate::player::name(), why = self.why_no_control));
    }

    fn pause_spotify(&mut self) -> windows::core::Result<()> {
        let mgr = match self.mgr.take() { Some(m) => m, None => Manager::RequestAsync()?.join()? };
        let sessions = mgr.GetSessions()?;
        for i in 0..sessions.Size()? {
            let s = sessions.GetAt(i)?;
            if s.SourceAppUserModelId().map(|id| crate::player::active().is_session(&id.to_string())).unwrap_or(false) {
                self.ours_playing = false;
                if !control_ok() {
                    log(&format!("link: {app} not paused (unload): {why}; it plays on", app = crate::player::name(), why = self.why_no_control));
                    break;
                }
                s.TryPauseAsync()?.join()?;
                log(&format!("link: {app} paused (unload)", app = crate::player::name()));
                break;
            }
        }
        Ok(())
    }

    fn state(&mut self, s: String) {
        if s != self.last_state { log(&format!("link: {s}")); self.last_state = s; }
    }

    fn set_menu_paused(&mut self, v: bool) {
        self.menu_paused = v;
        MENU_PAUSED.store(v, Ordering::SeqCst);
        self.menu_refused_told = false;
    }

    /// pause_in_menus: the game's pause menu or map is open (menus.rs: its clock has stood still for STILL_MS). Read at
    /// every tick, so the stillness is timed from the ticks' own reads.
    fn game_paused(&mut self, image: usize) -> bool {
        if !self.pause_in_menus || image == 0 { return false; }
        let ok = *self.clock_ok.get_or_insert_with(|| {
            let ok = unsafe { crate::menus::clock_found(image) };
            if !ok { log("link: pause_in_menus: the game's clock is not where build 1.0.2.1 keeps it; menus do not pause the music"); }
            ok
        });
        ok && self.still.paused(unsafe { crate::menus::clock(image) }, uptime_ms())
    }

    fn tick(&mut self) -> windows::core::Result<()> {
        let image = crate::image_base();
        let r = if image != 0 { radio_object(image) } else { 0 };
        let clone = crate::setup::CLONE.load(Ordering::Relaxed);
        let plays = clone != 0 && game_plays_us(); // game_plays_us always runs once set up: it follows the hit count
        // the player's car radio, driver or passenger (current_station alone is 0 for a passenger)
        let radio = if r != 0 { unsafe { player_radio(image, r) } } else { None };
        let (cur, on) = if r != 0 { (heard_station(radio, current_station(r), clone, plays), radio_on(r)) } else { (0, false) };
        let by_radio = clone != 0 && cur == clone && on;
        let taken = match radio { Some((_, s)) if by_radio && s != 2 => Some(s), _ => None };
        if TAKEN.swap(taken.is_some(), Ordering::Relaxed) != taken.is_some() {
            if let Some(s) = taken {
                log(&format!("link: the car's radio plays the station without the game's mark for the player's radio (state {s}, \
                              a car the game had tuned to it): it counts as the player's radio"));
            }
        }
        let other = on && cur != 0 && cur != clone; // the player's radio on another station
        let (now, prev) = (uptime_ms(), TICK_AT_MS.load(Ordering::Relaxed));
        let w = crate::songs::WHEEL.load(Ordering::Relaxed);
        let (wheel_ours, wheel_other) = wheel_since(w, WHEEL_TAKEN.swap(w, Ordering::Relaxed));
        let away = tuned_away(by_radio, wheel_ours, wheel_other, WHEEL_AWAY.load(Ordering::Relaxed));
        let by_wheel = own_by_wheel(by_radio, wheel_ours, OWN_BY_WHEEL.load(Ordering::Relaxed));
        OWN_BY_WHEEL.store(by_wheel, Ordering::Relaxed);
        let ends = away && by_wheel; // a wheel ends only an own radio a wheel made
        let was_own = own_alive(OWN_AT_MS.load(Ordering::Relaxed), prev, now);
        let own_at = own_credit(by_radio || wheel_ours, other || ends, plays, OWN_AT_MS.load(Ordering::Relaxed), prev, now);
        if wheel_ours && !by_radio && !was_own {
            log("link: a radio's wheel shows the station: it counts as the player's own radio while the game plays the station");
        }
        if WHEEL_AWAY.swap(away, Ordering::Relaxed) != away && ends && was_own {
            log("link: a radio's wheel shows another station: the station no longer counts as the player's own radio");
        }
        OWN_AT_MS.store(own_at, Ordering::Relaxed);
        TICK_AT_MS.store(now, Ordering::Relaxed);
        let own = plays && own_alive(own_at, prev, now);
        let by_game = game_counts(plays, own, WORLD_RADIOS.load(Ordering::Relaxed));
        // the game window is closing (close.rs): the station is over, Spotify is neither lowered nor asked to play, and
        // if it plays for the station it is paused below, without the grace
        let want = (by_radio || by_game) && !crate::close::closing();
        // Lower Spotify only while a started capture can feed the game; errors/restarters restore desktop output.
        let inj = crate::inject::installed() && crate::beat::available();
        if want { self.left_at = None; } else if self.ours_playing && self.left_at.is_none() { self.left_at = Some(Instant::now()); }
        // just left our station: Spotify plays on, lowered (only through the game; without the hook it would be heard)
        let grace_len = if self.was_playing && !self.pause_on_start { HANDBACK_GRACE } else { GRACE };
        // continuous_playback: the grace never ends (only a capture that can no longer feed the game, !inj, ends it)
        // in the media controls, or gone from them only for a song change (SESSION_GAP)
        let session = session_counts(self.session, self.session_at.map(|t| t.elapsed()), || !crate::inject::player_pids().is_empty());
        let grace = inj && session && !crate::close::closing() && !want && self.ours_playing
            && (self.continuous || self.left_at.map(|t| t.elapsed() < grace_len).unwrap_or(false));
        self.last_want = want;
        // pause_in_menus: the game is paused (not while it closes: then the station's own close handling decides)
        let held = self.game_paused(image) && !crate::close::closing();
        // item 3: Spotify through the game while our station plays (lowers / restores Spotify's own output)
        // hand_back as it will be once this tick has looked at Spotify (below): a new take decides it from the last look
        let hand_back = !self.pause_on_start && if want && !self.ours_playing { self.last_playing } else { self.was_playing };
        // only with Spotify in the media controls (#30): without them nothing can play it for the station, and lowered it
        // would only be silent on the PC too
        self.vol.tick(want && inj && session, grace, self.last_playing, hand_back);
        self.loud.file_measured(crate::files::take_done()); // local files measured from their files (files.rs)
        let early = songs::EARLY.load(Ordering::Relaxed);
        if early != self.last_early {
            log(&format!("songs: {} retune frame(s) given our text (emitter state {}), {early} in all",
                early.wrapping_sub(self.last_early), songs::EARLY_STATE.load(Ordering::Relaxed)));
            self.last_early = early;
        }
        let sid = crate::inject::sound_id();
        if sid != self.last_sid {
            if sid <= 0xffff && self.last_sid <= 0xffff { log(&format!("inject: station sound id {:#x} -> {sid:#x}", self.last_sid)); }
            self.last_sid = sid;
        }
        let cdb = crate::inject::carrier_db();
        if crate::inject::feeding() && !cdb.is_nan() && cdb.to_bits() != self.last_carrier {
            self.last_carrier = cdb.to_bits();
            log(&format!("inject: carrier song headroom {cdb:+.2} dB, our audio raised by it"));
        }
        if let Some(s) = crate::inject::take_overlap() { log(&format!("inject: {s}")); }
        if crate::inject::feeding() && self.last_stats.elapsed() >= Duration::from_secs(30) {
            self.last_stats = Instant::now();
            log(&format!("inject: {}", crate::inject::stats()));
        }
        // player = auto: the app lowered early, if any, goes back when the station no longer plays the followed app for us
        // (or after EARLY_MAX), also on a tick that returns below before the media controls are read
        let early_on = want && inj && session && self.vol.lowered() && crate::player::auto() && !crate::close::closing();
        self.early_step(early_on);
        if self.mgr.is_none() {
            if Instant::now() < self.next_mgr_try { return Ok(()); }
            self.next_mgr_try = Instant::now() + Duration::from_secs(5);
            self.mgr = Some(Manager::RequestAsync()?.join()?);
        }
        let Some(mgr) = self.mgr.as_ref() else { return Ok(()) };
        let sessions = mgr.GetSessions()?;
        // every app's media session (player.rs is_session); the followed app's is the one used below
        let mut found: [Option<Session>; crate::player::COUNT] = Default::default();
        for i in 0..sessions.Size()? {
            let s = sessions.GetAt(i)?;
            let Ok(id) = s.SourceAppUserModelId() else { continue };
            let id = id.to_string();
            if let Some(k) = crate::player::PLAYERS.iter().position(|p| p.is_session(&id)) {
                if found[k].is_none() { found[k] = Some(s); }
            }
        }
        // player = auto: the app played last (player.rs Picker); a switch is the whole tick, the next one looks anew
        if crate::player::auto() && !crate::close::closing() {
            if let Some(new) = self.pick(&found) {
                let cur = crate::player::index();
                self.switch_to(new, found[cur].as_ref());
                return Ok(());
            }
            // only while the followed app plays for our station, lowered: off it, the new app is the one to hear
            self.early_step(early_on);
        }
        let spotify = found[crate::player::index()].take();
        // a browser: its music tab (tabs.rs) decides, not its media controls (they may show another tab). With no music
        // tab it counts as not in the media controls: nothing to play, not lowered (its videos are not the station's)
        let mut look = Look::App;
        let mut early_props = None;
        if crate::player::active().browser.is_none() { CONTROL_OK.store(true, Ordering::SeqCst); }
        else if let Some(s) = spotify.as_ref() {
            let media_playing = s.GetPlaybackInfo().and_then(|p| p.PlaybackStatus()).map_or(false, |st| st == Status::Playing);
            early_props = media_props(s);
            let media = early_props.as_ref().map(|p| (p.Title().map(|t| t.to_string()).unwrap_or_default(),
                                                     p.Artist().map(|a| a.to_string()).unwrap_or_default()));
            look = self.look_tabs(media, media_playing);
        }
        let present = spotify.is_some() && !matches!(look, Look::NoMusic);
        let appeared = !self.session && present;
        self.session = present;
        if self.session { self.no_session_since = None; self.session_at = Some(Instant::now()); }
        // This tick's volume step ran without the newly appeared session. Keep controller presses queued until the
        // next tick lowers it before any play or skip request. Wanting the station also finishes the startup check.
        if appeared && want { self.start_check = None; return Ok(()); }
        let skips = crate::pad::take(); // controller presses (pad.rs): acted on below, or dropped
        let Some(s) = spotify else {
            // Spotify running but not in Windows' media controls: the station can neither play it nor show its songs. A
            // Spotify that has played nothing since it started is often not there yet (it shows up with its first song);
            // one that never does has "Show desktop overlay when using media keys" off (#30). Said once, after a while
            // on our station, and only if Spotify runs (looked up again every NO_SESSION_TELL)
            if !want { self.no_session_since = None; }
            else if !self.no_session_told {
                let since = *self.no_session_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= NO_SESSION_TELL {
                    if crate::inject::player_pids().is_empty() { self.no_session_since = Some(Instant::now()); }
                    else {
                        self.no_session_told = true;
                        let app = crate::player::name();
                        log(&format!("link: {app} is running but has not shown up in Windows' media controls, so the station cannot \
                             play it ({app} is left alone). Play a song in {app} once{}", if crate::player::active().key == "spotify" {
                                 "; if that does not help, turn on Settings > Display > \"Show desktop overlay when using media keys\" in Spotify"
                             } else { "" }));
                    }
                }
            }
            if !skips.is_empty() { log(&format!("pad: skip ignored ({app} is not running)", app = crate::player::name())); }
            self.start_check = None; // not running when the game started: nothing to pause
            crate::dance::MUSIC.store(false, Ordering::Relaxed);
            self.state(format!("ours={want} radio_on={on} {}=not running", crate::player::active().key));
            return Ok(());
        };
        let status = s.GetPlaybackInfo()?.PlaybackStatus()?;
        let mut playing = match &look {
            Look::App | Look::Unreadable => status == Status::Playing,
            Look::NoMusic => false,
            Look::Music(m) | Look::Unsure(m) | Look::Worst(m) => m.plays(status == Status::Playing),
        };
        // game start (pause_on_start): Spotify playing on the PC is paused once. The first look at its play state
        // decides (before anything else here can fail); a failed or refused pause is tried again until the deadline.
        if let Some(until) = self.start_check {
            if !playing || want {
                self.start_check = None;
            } else if Instant::now() >= until {
                self.start_check = None;
                log(&format!("link: {app} was playing when the game started and could not be paused", app = crate::player::name()));
            } else if !control_ok() {
                self.start_check = None;
                log(&format!("link: {app} was playing when the game started: left playing ({why})", app = crate::player::name(),
                             why = self.why_no_control));
            } else if s.TryPauseAsync()?.join()? {
                self.start_check = None;
                playing = false;
                log(&format!("link: {app} was playing when the game started: paused (pause_on_start = false in vi_radio.toml keeps it playing)",
                             app = crate::player::name()));
            }
        }
        // controller skip (pad.rs): only while our station plays (Spotify playing for anything else is not ours to skip)
        let mut sent = false;
        for (at, k) in skips {
            let what = if k == crate::pad::Skip::Next { "next song" } else { "previous song" };
            // checked right before each skip: the calls above (or an earlier skip) take time, the player can tune away
            if !crate::pad::fresh(at) { log(&format!("pad: {what} dropped (pressed too long ago)")); continue; }
            if !want_now() { log(&format!("pad: skip ignored (the game is not playing the {app} station)", app = crate::player::name())); continue; }
            if held { log(&format!("pad: {what} ignored (the game is paused)")); continue; }
            if !control_ok() { log(&format!("pad: {what} ignored ({why})", why = self.why_no_control)); continue; }
            sent = true;
            let op = match k {
                crate::pad::Skip::Next => s.TrySkipNextAsync(),
                crate::pad::Skip::Previous => s.TrySkipPreviousAsync(),
            };
            // waited for 1 s at most (a Spotify that never answers must not hold up the volume, the station or an
            // unload); its errors stay here (the rest of the tick goes on)
            let res = op.and_then(|op| {
                let t0 = Instant::now();
                while op.Status()?.0 == 0 /* Started */ {
                    if t0.elapsed() > Duration::from_secs(1) { return Ok(None); }
                    std::thread::sleep(Duration::from_millis(20));
                }
                op.GetResults().map(Some)
            });
            match res {
                Ok(Some(true)) => log(&format!("link: {what} (controller)")),
                Ok(Some(false)) => log(&format!("link: {what} (controller): {app} refused", app = crate::player::name())),
                Ok(None) => log(&format!("link: {what} (controller): no answer from {app} within 1 s", app = crate::player::name())),
                Err(e) => log(&format!("link: {what} (controller) failed: {e}")),
            }
        }
        // a skip waited: `want` and `playing` above may be stale now (the player tuned away meanwhile); the rest is
        // decided by the next tick from fresh reads
        if sent { return Ok(()); }
        // the worst case: the song from the music tab's name (Spotify's with its artists), no cover; no music tab: none
        let (props, title, artist, album, track_no) = match &look {
            Look::Worst(m) => (None, m.title.clone(), if m.site == crate::tabs::Site::Spotify { m.artists.clone() } else { String::new() },
                               String::new(), -1),
            // unsure which tab the media controls show: no song this tick (the wheel keeps the one it shows)
            Look::NoMusic | Look::Unsure(_) => (None, String::new(), String::new(), String::new(), -1),
            // a browser whose song could not be read in time (media_props): none this tick
            Look::Unreadable | Look::Music(_) if early_props.is_none() => (None, String::new(), String::new(), String::new(), -1),
            Look::App | Look::Unreadable | Look::Music(_) => {
                let props = match early_props.take() { Some(p) => p, None => s.TryGetMediaPropertiesAsync()?.join()? };
                let title = props.Title()?.to_string();
                let artist = props.Artist()?.to_string();
                let album = props.AlbumTitle().map(|s| s.to_string()).unwrap_or_default();
                // before anything is keyed on them (the song, its text, cover and loudness)
                let (artist, album) = if crate::player::active().artist_album { split_artist_album(&artist, &album) } else { (artist, album) };
                let track_no = props.TrackNumber().unwrap_or(-1);
                (Some(props), title, artist, album, track_no)
            }
        };
        // Spotify's web player names all of a song's artists in its tab ("A, B, C"): in the game's style ("A, B & C")
        let tab_all = match &look {
            Look::Music(m) | Look::Worst(m) if m.site == crate::tabs::Site::Spotify && !m.artists.is_empty()
                && crate::tabs::same(&m.title, &title) => Some(tag_artists(&m.artists)),
            _ => None,
        };
        self.last_playing = playing;
        crate::dance::MUSIC.store(playing, Ordering::Relaxed); // Lucia and Jason only dance while there is music
        // the station takes Spotify: was it already playing? (pause_on_start = false hands it back so)
        if want && !self.ours_playing { self.was_playing = playing; }
        if want && playing { self.ours_playing = true; }
        // pause_in_menus (menus.rs): the game paused pauses the app that plays for the station, until it runs again, where
        // the station still keeps it; one to be handed back playing plays again in any case (also on a close meanwhile)
        let hand_back_now = self.was_playing && !self.pause_on_start;
        let keep = (!crate::close::closing() && (want || grace)) || hand_back_now;
        match crate::menus::step(held, self.menu_paused, playing, self.ours_playing, keep) {
            crate::menus::Step::Pause if !control_ok() => self.no_control("pause"),
            // a close since `held` was taken: the close thread decides (it may have handed the app back already)
            crate::menus::Step::Pause if crate::close::closing() => {}
            crate::menus::Step::Pause => {
                let app = crate::player::name();
                if s.TryPauseAsync()?.join()? {
                    self.set_menu_paused(true);
                    playing = false;
                    log(&format!("link: the game is paused (pause menu or map): {app} paused until it runs again"));
                    // a close during that call may have found nothing to hand back (MENU_PAUSED was not set yet)
                    if crate::close::closing() && hand_back_now && s.TryPlayAsync()?.join()? {
                        self.set_menu_paused(false);
                        playing = true;
                        log(&format!("link: the game window is closing: {app} playing again, handed back"));
                    }
                } else if !self.menu_refused_told {
                    self.menu_refused_told = true;
                    log(&format!("link: the game is paused: {app} refused to pause"));
                }
            }
            // not while another app plays and is heard (player = auto): resumed, this one would win the station back
            crate::menus::Step::Resume if self.picker.other_live() => self.set_menu_paused(false),
            // asked again at the next ticks while the station keeps it
            crate::menus::Step::Resume if !control_ok() => self.no_control("play"),
            crate::menus::Step::Resume => {
                let app = crate::player::name();
                if s.TryPlayAsync()?.join()? {
                    self.set_menu_paused(false);
                    playing = true;
                    log(&format!("link: the game runs again: {app} resumed"));
                    // a close during that call may have put the volume back with the app still paused: not handed back,
                    // it would play on after the game
                    if crate::close::closing() && !hand_back_now && s.TryPauseAsync()?.join()? {
                        playing = false;
                        log(&format!("link: the game window is closing: {app} paused again"));
                    }
                } else if !self.menu_refused_told {
                    self.menu_refused_told = true;
                    log(&format!("link: the game runs again: {app} refused to play; asked again while the station keeps it"));
                }
            }
            crate::menus::Step::Forget => self.set_menu_paused(false),
            crate::menus::Step::Nothing => {}
        }
        if playing != self.last_playing {
            self.last_playing = playing;
            crate::dance::MUSIC.store(playing, Ordering::Relaxed);
        }
        if held {
            // the game is paused: no play, no hand back, nothing made not ours until it runs again
        } else if want && !playing && !crate::close::closing() {
            // closing() again: the media calls above can take a while, and a close meanwhile has put the volume back
            // not while another app plays and is heard (player = auto): resumed, this one would win the station back
            if self.picker.other_live() {
                if !self.held_told {
                    self.held_told = true;
                    log(&format!("link: {app} is paused and another app plays: not resumed (the station follows the app played last)",
                                 app = crate::player::name()));
                }
            } else if !control_ok() {
                self.no_control("play");
            } else {
                s.TryPlayAsync()?.join()?; self.ours_playing = true; self.held_told = false;
            }
        } else if !want && playing && self.ours_playing && !grace {
            if self.was_playing && !self.pause_on_start {
                self.ours_playing = false; // keeps playing; its volume comes back (SpotifyVolume, 600 ms)
                log(&format!("link: {app} handed back playing (it was playing before the station took it)", app = crate::player::name()));
            } else if !control_ok() {
                self.ours_playing = false; // plays on; its volume comes back
                log(&format!("link: {app} not paused ({why}): it plays on", app = crate::player::name(), why = self.why_no_control));
            } else {
                s.TryPauseAsync()?.join()?; self.ours_playing = false;
            }
        } else if !want && !playing && self.ours_playing && !grace {
            self.ours_playing = false; // paused by the player after leaving: no longer ours (a later tune-in asks again)
        }
        if !title.is_empty() {
            // the track number too: a local file and the streamed song can share the rest (local is decided anew)
            let raw = (title.clone(), artist.clone(), album.clone(), track_no);
            if raw != self.raw {
                self.raw = raw;
                self.all = tab_all.clone();
                // all artists only from an app whose window artists.rs can read (player.rs)
                self.read_since = crate::player::active().all_artists.then(Instant::now);
                self.next_read = Instant::now();
                self.local = None;
                self.local_until = Some(Instant::now() + LOCAL_LOOK);
                self.publish_song(&title, &artist);
            }
            // the tab's name caught up with the media controls' song
            if self.all.is_none() && tab_all.is_some() { self.all = tab_all; }
            let key = crate::loud::key(&title, &artist, &album);
            if let Some(props) = &props {
                // a browser's picture may be left over from what played before (art.rs Check)
                // (the site from its tabs at this tick: the wheel's face can be an older one's while they cannot be read)
                let check = crate::player::active().browser.map(|_| crate::art::Check {
                    site: match &look { Look::Music(m) => Some(m.site), _ => None } });
                self.art.tick(props, &key, check);
            }
            self.loud.tick(&key, &title, None); // reset before a UI Automation search can stall this thread
            let was_local = self.local;
            // a local file? (loud.rs) A streamed song has a track number (0 for local files, seen 2026-12-10) and links
            // in Spotify's bar; a local file shows there as text. Checked before the artists: a local file has no links.
            if self.local.is_none() && !crate::player::active().local_files {
                self.local = Some(false); // no local-file index of ours for this app: streamed, as far as loudness goes
            }
            if self.local.is_none() {
                // in Spotify's list of local files (files.rs measured it from its file): with no track number, a local
                // file at once (Crashëd Dat Bitch played as streamed, 4 dB too loud, when the bar search missed it
                // after quick skips, 2026-12-12); with one, a local file tagged with one or a streamed song of the same
                // title, artist and album: the bar or the artist links tell, else the list
                let listed = self.loud.has_file(&key);
                if listed && track_no == 0 {
                    self.local = Some(true);
                } else if self.all.is_some() || (track_no != 0 && !listed) {
                    self.local = Some(false);
                } else if self.artists.local_bar(&title) == Some(true) {
                    self.local = Some(true);
                } else if self.local_until.map_or(true, |t| Instant::now() >= t) {
                    // not seen in the bar: listed, a local file; else Spotify's page unreadable: the track number decides
                    self.local = Some(listed || !self.artists.available());
                }
            }
            if self.local == Some(true) { self.read_since = None; } // no artist links to wait for
            self.loud.tick(&key, &title, self.local);
            if was_local.is_none() && self.local == Some(true) && self.loud.is_on() && !self.loud.has_file(&key) {
                crate::files::want(&key); // not measured from its file yet: next
            }
            if let Some(since) = self.read_since {
                let age = since.elapsed();
                match read_wait(age) {
                    None => {
                        self.read_since = None;
                        log(&format!("link: all artists not found for {title} in {} s (shown: {artist})", READ_GIVE_UP.as_secs()));
                    }
                    Some(wait) => if Instant::now() >= self.next_read {
                        self.next_read = Instant::now() + wait;
                        if let Some(a) = self.artists.read(&title, &artist, &album) {
                            if age >= READ_FAST_FOR { log(&format!("link: all artists of {title} found after {} s", age.as_secs())); }
                            self.all = Some(a);
                            self.read_since = None;
                        }
                    },
                }
            }
            self.publish_song(&title, &artist);
        }
        let via = if by_radio || !by_game { "" } else if own { " via=own" } else { " via=world" };
        self.state(format!("ours={want} radio_on={on}{via}{} {}={} {title}",
            if grace { " (grace)" } else { "" }, crate::player::active().key, status_name(status)));
        Ok(())
    }
}

/// An artist field of "Artist \u{2014} Album" (player.rs artist_album; from PR #15 by sebastianv66): the artist, and the
/// album when the album field is empty. Any other artist field as it is.
fn split_artist_album(artist: &str, album: &str) -> (String, String) {
    if let Some((a, rest)) = artist.split_once(" \u{2014} ") {
        let (a, rest) = (a.trim(), rest.trim());
        if !a.is_empty() && !rest.is_empty() {
            return (a.to_string(), if album.trim().is_empty() { rest.to_string() } else { album.to_string() });
        }
    }
    (artist.to_string(), album.to_string())
}

/// Immediately usable session metadata, with the full artist list substituted when it becomes available.
fn song_text(title: &str, artist: &str, all: Option<&[String]>) -> (String, String) {
    let (title, feats) = split_features(title);
    let mut artists = all.map(|a| a.to_vec()).unwrap_or_else(|| tag_artists(artist));
    add_features(&mut artists, feats, all.is_none());
    artists.retain(|a| !a.is_empty());
    (title, crate::artists::join(&artists))
}

// ---- featured artists out of the title (port of radio_link.py's FEAT_RE; byte-wise, never slices inside a char) ----

const BRACKET_WORDS: [&str; 6] = ["featuring", "feat.", "feat", "ft.", "ft", "with"];
const DASH_WORDS: [&str; 4] = ["feat.", "feat", "ft.", "ft"];
const PLAIN_WORDS: [&str; 2] = ["feat.", "ft."];

/// If `s` starts with one of `words` (ASCII, any case) followed by whitespace, the rest after that whitespace.
fn after_word<'a>(s: &'a str, words: &[&str]) -> Option<&'a str> {
    let b = s.as_bytes();
    for w in words {
        let n = w.len();
        if b.len() > n && b[..n].eq_ignore_ascii_case(w.as_bytes()) && b[n].is_ascii_whitespace() {
            return Some(s[n..].trim_start());
        }
    }
    None
}

fn is_word_char(c: Option<char>) -> bool { c.map(|c| c.is_alphanumeric() || c == '_').unwrap_or(false) }

/// "A, B & C and D" -> [A, B, C, D] (split on ',' '&' and the word "and", like re.split(r"\s*(?:,|&|\band\b)\s*")).
pub fn split_artists(who: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in who.split([',', '&']) {
        let mut start = 0;
        for (i, _) in part.match_indices("and") {
            if i < start { continue; }
            if !is_word_char(part[..i].chars().next_back()) && !is_word_char(part[i + 3..].chars().next()) {
                out.push(part[start..i].trim().to_string()); start = i + 3;
            }
        }
        out.push(part[start..].trim().to_string());
    }
    out.retain(|a| !a.is_empty());
    out
}

/// The media session's one artist string (a local file's tag) as names, so the wheel joins them like Spotify's list:
/// "Yeat, Lil Uzi Vert" -> [Yeat, Lil Uzi Vert] ("Yeat & Lil Uzi Vert"), "A; B; C" -> "A, B & C". Left whole: a string
/// that already has "&" or the word "and" (already joined, or a name like "Earth, Wind & Fire"); a part starting with
/// "The " stays with the one before (Tyler, The Creator).
fn tag_artists(tag: &str) -> Vec<String> {
    let lower = tag.to_ascii_lowercase();
    if tag.contains('&') || split_artists(&lower.replace([',', ';'], " ")).len() > 1 { return vec![tag.to_string()]; }
    let mut out: Vec<String> = Vec::new();
    for part in tag.split([',', ';']).map(str::trim).filter(|p| !p.is_empty()) {
        match out.last_mut() {
            Some(last) if part.get(..4).is_some_and(|w| w.eq_ignore_ascii_case("the ")) => { last.push_str(", "); last.push_str(part); }
            _ => out.push(part.to_string()),
        }
    }
    if out.is_empty() { vec![tag.to_string()] } else { out }
}

/// Appends the featured artists not credited yet. `whole_tag`: `artists` is the media session's one artist string (a
/// local file, whose bar has no artist links, or a song whose bar was not read yet), which can hold several names
/// ("Sheck Wes, Yeat"): its names count as credited too. Spotify's artist list (not `whole_tag`) is not split: an
/// artist with a comma in the name stays one artist.
fn add_features(artists: &mut Vec<String>, feats: Vec<String>, whole_tag: bool) {
    let mut known = artists.clone();
    if whole_tag { for a in artists.iter() { known.extend(split_artists(a)); } }
    for f in feats {
        if !known.iter().any(|a| a.eq_ignore_ascii_case(&f)) { known.push(f.clone()); artists.push(f); }
    }
}

/// "vamp city (with OsamaSon)" -> ("vamp city", [OsamaSon]); "x (feat. A & B)" -> ("x", [A, B]);
/// "x - feat. A" and "x feat. A" -> ("x", [A]).
pub fn split_features(title: &str) -> (String, Vec<String>) {
    let mut t = title.to_string();
    let mut feats = Vec::new();
    // (feat. X) / [ft X] / (with X) anywhere
    let mut search = 0;
    while search < t.len() {
        let b = t.as_bytes();
        let Some(open) = b[search..].iter().position(|&c| c == b'(' || c == b'[').map(|p| p + search) else { break };
        let Some(close) = b[open + 1..].iter().position(|&c| c == b')' || c == b']').map(|p| p + open + 1) else { break };
        if let Some(rest) = after_word(t[open + 1..close].trim_start(), &BRACKET_WORDS) {
            if !rest.is_empty() {
                feats.extend(split_artists(rest));
                let mut start = open;
                while start > 0 && t.as_bytes()[start - 1].is_ascii_whitespace() { start -= 1; }
                t.replace_range(start..close + 1, "");
                search = start;
                continue;
            }
        }
        search = open + 1;
    }
    // trailing " - feat. X" / " feat. X" / " ft. X": at the start of each whitespace run, leftmost first
    let b = t.as_bytes().to_vec();
    for i in 0..b.len() {
        if !b[i].is_ascii_whitespace() || (i > 0 && b[i - 1].is_ascii_whitespace()) { continue; }
        let rest = t[i..].trim_start();
        let hit = rest.strip_prefix('-')
            .filter(|r| r.starts_with(|c: char| c.is_ascii_whitespace()))
            .and_then(|r| after_word(r.trim_start(), &DASH_WORDS))
            .or_else(|| after_word(rest, &PLAIN_WORDS));
        if let Some(who) = hit {
            if !who.is_empty() { feats.extend(split_artists(who)); t.truncate(i); break; }
        }
    }
    let t = t.trim().to_string();
    (if t.is_empty() { title.to_string() } else { t }, feats)
}

/// The text of `dir`'s vi_radio.toml; one that cannot be read is logged and leaves every setting at its default.
fn read_toml(dir: &std::path::Path) -> String {
    crate::toml_file::read(dir).unwrap_or_else(|e| {
        log(&format!("link: vi_radio.toml cannot be read ({e}); the default settings are used"));
        String::new()
    })
}

/// `key = true` / `key = false` (any spacing and case, `#` comments) in vi_radio.toml; None = not set.
fn toml_bool(toml: &str, key: &str) -> Option<bool> {
    match toml_value(toml, key)?.as_str() { "true" => Some(true), "false" => Some(false), _ => None }
}

/// `volume_db = 4`: the station that many dB louder than the game's own stations (negative: quieter), held to
/// VOLUME_DB; None = not set (or 0, or not a number).
fn volume_db(toml: &str) -> Option<f32> {
    toml_num(toml, "volume_db").map(|v| v.clamp(VOLUME_DB.0, VOLUME_DB.1) as f32).filter(|v| *v != 0.0)
}
/// volume_db's range. The game's stations reach its output at about -23 LUFS (measured 2026-12-10), and loud songs
/// peak up to about 13 dB above their loudness: from about +10 dB the loudest would reach full scale there.
const VOLUME_DB: (f64, f64) = (-20.0, 10.0);

/// A number setting (`local_files_lufs = -14`); last line wins.
fn toml_num(toml: &str, key: &str) -> Option<f64> {
    toml_value(toml, key)?.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// The value of `key = value` (comments and whitespace dropped, lowercase; the last line with the key wins).
fn toml_value(toml: &str, key: &str) -> Option<String> {
    toml.lines().rev().find_map(|l| {
        let l: String = l.split('#').next().unwrap_or("").chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
        l.strip_prefix(&format!("{}=", key.to_ascii_lowercase())).map(str::to_string)
    })
}

/// player = auto: another app that says Playing is heard on this PC: its sound is above SOUNDING_PEAK, or it is the app
/// lowered early (`held`) and has a stream running (`active`): at V_LOW its meter is 80 dB down, so a quiet intro could
/// read as silence and hand the station back for a moment, raising it and lowering it again.
fn heard(peak: f32, held: bool, active: bool) -> bool { peak > crate::inject::SOUNDING_PEAK || (held && active) }
/// A media session's song, waited for MEDIA_WAIT at most: a browser that never answers must not hold up this thread
/// (its volume steps and controls).
fn media_props(s: &Session) -> Option<windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties> {
    let op = s.TryGetMediaPropertiesAsync().ok()?;
    let t0 = Instant::now();
    while op.Status().ok()?.0 == 0 /* Started */ {
        if t0.elapsed() > MEDIA_WAIT { return None; }
        std::thread::sleep(Duration::from_millis(5));
    }
    op.GetResults().ok()
}
const MEDIA_WAIT: Duration = Duration::from_millis(500);

/// A media session's title and artist (tabs.rs: which tab it is).
fn media_of(s: &Session) -> Option<(String, String)> {
    let p = media_props(s)?;
    Some((p.Title().ok()?.to_string(), p.Artist().map(|a| a.to_string()).unwrap_or_default()))
}

/// A browser plays for the station (player = auto's Seen, and the followed browser): only while a tab of Spotify's web
/// player or YouTube Music plays (tabs.rs Music::plays); a video never counts. Its tabs unreadable: its media controls'
/// state for the followed browser (as an app's), not playing for another (most PCs have a browser playing something).
fn browser_playing(media_playing: bool, tabs: &crate::tabs::Found, followed: bool) -> bool {
    match tabs {
        crate::tabs::Found::Music(m) => m.plays(media_playing),
        crate::tabs::Found::NoMusic => false,
        crate::tabs::Found::Unreadable => followed && media_playing,
    }
}

/// The followed app counts as in Windows' media controls: it was at the last look, or `since_seen` (when it was last
/// there) is within SESSION_GAP and its processes still run (`running`, looked up only then).
fn session_counts(seen: bool, since_seen: Option<Duration>, running: impl FnOnce() -> bool) -> bool {
    seen || (since_seen.is_some_and(|d| d < SESSION_GAP) && running())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heard_station_takes_a_car_tuned_to_ours() {
        let (ours, vcrr) = (0x1000, 0x2000);
        assert_eq!(heard_station(None, vcrr, ours, false), vcrr); // not in a vehicle: the game's own answer
        assert_eq!(heard_station(Some((ours, 2)), 0, ours, false), ours); // the player's radio
        assert_eq!(heard_station(Some((vcrr, 2)), 0, ours, true), vcrr);
        assert_eq!(heard_station(Some((ours, 1)), 0, ours, true), ours); // a taken car on ours, the game playing it
        assert_eq!(heard_station(Some((ours, 1)), 0, ours, false), 0); // not playing (yet)
        assert_eq!(heard_station(Some((vcrr, 1)), 0, ours, true), 0); // another station at state 1: as before
        assert_eq!(heard_station(Some((ours, 0)), 0, ours, true), 0); // a parked car, radio off: another radio plays ours
        assert_eq!(heard_station(Some((0, 1)), 0, 0, true), 0); // not set up
    }

    #[test]
    fn a_browser_plays_only_with_its_music_tab() {
        use crate::tabs::{Found, Music, Site};
        let m = |playing: bool, others: bool| Found::Music(Music { site: Site::Spotify, playing, title: "A".into(),
                                                                   artists: "B".into(), others_playing: others,
                                                                   media_title: "A".into(), read: 1 });
        // a video alone, or a music tab not playing: never
        for followed in [false, true] {
            assert!(!browser_playing(true, &Found::NoMusic, followed));
            assert!(!browser_playing(true, &m(false, true), followed));
            assert!(browser_playing(true, &m(true, false), followed));
            // the music behind a video holding the media controls (paused or playing)
            assert!(browser_playing(false, &m(true, true), followed));
        }
        // tabs not readable: the media controls for the followed browser only
        assert!(browser_playing(true, &Found::Unreadable, true));
        assert!(!browser_playing(true, &Found::Unreadable, false));
        assert!(!browser_playing(false, &Found::Unreadable, true));
    }

    #[test]
    fn apple_music_artist_and_album() {
        let s = |a: &str, b: &str| split_artist_album(a, b);
        let v = |a: &str, b: &str| (a.to_string(), b.to_string());
        // the same song keys the same whether the album field came empty or filled
        assert_eq!(s("The Weeknd \u{2014} After Hours", ""), v("The Weeknd", "After Hours"));
        assert_eq!(s("The Weeknd \u{2014} After Hours", "After Hours"), v("The Weeknd", "After Hours"));
        assert_eq!(s("Drake & 21 Savage \u{2014} Her Loss", ""), v("Drake & 21 Savage", "Her Loss"));
        // nothing to split: as it is
        assert_eq!(s("Daft Punk", "Discovery"), v("Daft Punk", "Discovery"));
        assert_eq!(s("Jay-Z", ""), v("Jay-Z", ""));
        assert_eq!(s("A - B", ""), v("A - B", ""));
        assert_eq!(s(" \u{2014} Album", ""), v(" \u{2014} Album", ""));
        assert_eq!(s("", ""), v("", ""));
    }

    #[test]
    fn another_app_is_heard_by_its_meter_or_held_low_by_its_stream() {
        assert!(super::heard(1e-5, false, false));
        assert!(!super::heard(0.0, false, true)); // a running stream alone: only for the app held low early
        assert!(super::heard(0.0, true, true));
        assert!(!super::heard(0.0, true, false));
    }

    #[test]
    fn a_short_gap_in_the_media_controls_is_a_song_change() {
        let never = || -> bool { panic!("the processes are looked up only within SESSION_GAP") };
        assert!(session_counts(true, None, never));
        assert!(!session_counts(false, None, never));
        // gone a moment, still running: still there; not running: gone
        assert!(session_counts(false, Some(Duration::from_millis(900)), || true));
        assert!(!session_counts(false, Some(Duration::from_millis(900)), || false));
        // gone longer: gone, whatever runs
        assert!(!session_counts(false, Some(SESSION_GAP), never));
    }
    fn f(s: &str) -> (String, Vec<String>) { split_features(s) }
    fn v(a: &[&str]) -> Vec<String> { a.iter().map(|s| s.to_string()).collect() }
    #[test]
    fn artists_asked_fast_then_slowly_then_not() {
        let s = Duration::from_secs;
        assert_eq!(read_wait(s(0)), Some(READ_EVERY));
        assert_eq!(read_wait(Duration::from_millis(5999)), Some(READ_EVERY));
        assert_eq!(read_wait(s(6)), Some(READ_SLOW_EVERY)); // past 6 s: still asked (it used to stop here)
        assert_eq!(read_wait(s(119)), Some(READ_SLOW_EVERY));
        assert_eq!(read_wait(s(120)), None);
    }
    #[test]
    fn title_is_available_before_artist_enrichment() {
        let initial = song_text("New song (feat. Guest)", "Lead", None);
        assert_eq!(initial, ("New song".into(), "Lead & Guest".into()));
        let full = v(&["Lead", "Producer", "Guest"]);
        let enriched = song_text("New song (feat. Guest)", "Lead", Some(&full));
        assert_eq!(enriched, ("New song".into(), "Lead, Producer & Guest".into()));
        assert_eq!(initial.0, enriched.0);
        assert_eq!(song_text("Next song", "Next artist", None), ("Next song".into(), "Next artist".into()));
    }

    #[test]
    fn settings() {
        assert_eq!(volume_db(""), None);
        assert_eq!(volume_db("volume_db = 4"), Some(4.0));
        assert_eq!(volume_db("volume_db=-6.5 # quieter"), Some(-6.5));
        assert_eq!(volume_db("volume_db = 30"), Some(10.0));
        assert_eq!(volume_db("volume_db = -99"), Some(-20.0));
        assert_eq!(volume_db("volume_db = 0"), None);
        assert_eq!(volume_db("volume_db = loud"), None);
        assert_eq!(toml_bool("", "pause_on_start"), None);
        assert_eq!(toml_bool("pause_on_start = false\n", "pause_on_start"), Some(false));
        assert_eq!(toml_bool("# radio\n  Pause_On_Start=TRUE  # yes\nauto_update = false", "pause_on_start"), Some(true));
        assert_eq!(toml_bool("# pause_on_start = false", "pause_on_start"), None);
        assert_eq!(toml_bool("pause_on_start = maybe", "pause_on_start"), None);
        assert_eq!(toml_bool("pause_on_start_x = false", "pause_on_start"), None);
        assert_eq!(toml_bool("pause_on_start = true\npause_on_start = false", "pause_on_start"), Some(false));
    }
    #[test]
    fn the_settings_template_sets_nothing() {
        let t = crate::toml_file::TEMPLATE;
        for k in crate::toml_file::tests::keys_read() {
            assert_eq!((toml_value(t, &k), crate::update::setting(t, &k)), (None, None), "{k}");
        }
    }
    #[test]
    fn settings_file() {
        use crate::toml_file::tests::{encodings, not_text, temp_dir};
        let dir = temp_dir("link");
        assert_eq!(read_toml(&dir), ""); // no file: the defaults
        for (what, bytes) in encodings("pause_on_start = false\nvolume_db = 4\n") {
            std::fs::write(dir.join("vi_radio.toml"), bytes).unwrap();
            let toml = read_toml(&dir);
            assert_eq!((toml_bool(&toml, "pause_on_start"), volume_db(&toml)), (Some(false), Some(4.0)), "{what}");
        }
        for (what, bytes) in not_text() {
            std::fs::write(dir.join("vi_radio.toml"), bytes).unwrap();
            assert_eq!(read_toml(&dir), "", "{what}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn features() {
        assert_eq!(f("vamp city (with OsamaSon)"), ("vamp city".into(), v(&["OsamaSon"])));
        assert_eq!(f("x (feat. A & B)"), ("x".into(), v(&["A", "B"])));
        assert_eq!(f("FRANCHISE (feat. Young Thug & M.I.A.)"), ("FRANCHISE".into(), v(&["Young Thug", "M.I.A."])));
        assert_eq!(f("Dum, Dumb, and Dumber (with Young Thug & Future)"), ("Dum, Dumb, and Dumber".into(), v(&["Young Thug", "Future"])));
        assert_eq!(f("Song [ft. X, Y and Z]"), ("Song".into(), v(&["X", "Y", "Z"])));
        assert_eq!(f("Song - feat. X"), ("Song".into(), v(&["X"])));
        assert_eq!(f("Song - Feat X & Y"), ("Song".into(), v(&["X", "Y"])));
        assert_eq!(f("Song feat. X and Y"), ("Song".into(), v(&["X", "Y"])));
        assert_eq!(f("Song feat X"), ("Song feat X".into(), v(&[])));          // plain form needs the dot
        assert_eq!(f("Notfeat. X"), ("Notfeat. X".into(), v(&[])));
        assert_eq!(f("(with)"), ("(with)".into(), v(&[])));
        assert_eq!(f("Señorita (feat. Ñandú)"), ("Señorita".into(), v(&["Ñandú"])));
        assert_eq!(f("日本語 (feat. 名前) リミックス"), ("日本語 リミックス".into(), v(&["名前"])));
        assert_eq!(f("(feat. X)"), ("(feat. X)".into(), v(&["X"])));
        assert_eq!(f("Brandy (You're a Fine Girl)"), ("Brandy (You're a Fine Girl)".into(), v(&[])));
        assert_eq!(f("A (feat. Sand Man & Andy)"), ("A".into(), v(&["Sand Man", "Andy"])));
        assert_eq!(f("Remix (with X) - feat. Y"), ("Remix".into(), v(&["X", "Y"])));
        assert_eq!(f("Weird ( unclosed feat. X"), ("Weird ( unclosed".into(), v(&["X"])));
    }
    // one tick: (ms, player's radio on our station, on another station, game plays it) -> Spotify wanted (world_radios
    // off), as tick() does it: the credit stored and the tick time kept
    #[derive(Default)]
    struct Ticks { at: u64, prev: u64, away: bool, by_wheel: bool }
    impl Ticks {
        fn tick(&mut self, ms: u64, by_radio: bool, other: bool, w_ours: bool, w_other: bool, plays: bool) -> bool {
            self.away = tuned_away(by_radio, w_ours, w_other, self.away);
            self.by_wheel = own_by_wheel(by_radio, w_ours, self.by_wheel);
            self.at = own_credit(by_radio || w_ours, other || (self.away && self.by_wheel), plays, self.at, self.prev, ms);
            let own = own_alive(self.at, self.prev, ms);
            self.prev = ms;
            by_radio || game_counts(plays, own, false)
        }
        fn step(&mut self, ms: u64, by_radio: bool, other: bool, plays: bool) -> bool {
            self.tick(ms, by_radio, other, false, false, plays)
        }
        // the same tick on foot: what a radio's wheel showed (wheel_since) instead of the car radio
        fn wheel(&mut self, ms: u64, ours: bool, other: bool, plays: bool) -> bool {
            self.tick(ms, false, false, ours, other, plays)
        }
    }
    #[test]
    fn house_radio_tuned_with_its_wheel_is_own() {
        assert_eq!(wheel_since(0, 0), (false, false));
        assert_eq!(wheel_since(1 << 2 | 1, 0), (true, false));
        assert_eq!(wheel_since(2 << 2, 1 << 2 | 1), (false, true));
        assert_eq!(wheel_since(2 << 2, 2 << 2), (false, false)); // nothing new since the last tick
        // looked up in a car (the player's radio on): nothing, even when a delayed tick takes it after getting out
        assert_eq!(wheel_since(3 << 2 | 2 | 1, 2 << 2), (false, false));
        assert_eq!(wheel_since(3 << 2 | 2, 2 << 2), (false, false));
        let mut t = Ticks::default();
        assert!(!t.wheel(1_000, false, false, true)); // a radio in the world plays it, never tuned by the player
        assert!(!t.wheel(2_000, true, false, false)); // its wheel shows our station: nothing plays yet
        assert!(t.wheel(2_250, false, false, true)); // the game plays it: the player's own
        for ms in (2_500..=600_000).step_by(250) { assert!(t.wheel(ms, false, false, true)); } // walked away, plays on
        assert!(!t.wheel(600_250, false, false, false)); // the game stops it (far away): Spotify only in GRACE
        assert!(!t.wheel(600_000 + OWN_GAP_MS + 250, false, false, true)); // later plays are not continued
        assert!(t.wheel(700_000, true, false, true)); // its wheel opened again on our station
        assert!(t.wheel(700_250, false, true, true)); // switched to another station: the game's last plays
        assert!(!t.wheel(700_500, false, false, false));
        assert!(!t.wheel(700_000 + OWN_GAP_MS + 250, false, false, true)); // and it is gone
        // switched away once (the wheel shows it once) while another receiver goes on playing ours: no renewal after it
        let mut t = Ticks::default();
        assert!(t.wheel(1_000, true, false, true));
        assert!(t.wheel(1_250, false, true, true));
        for ms in (1_500..=1_000 + OWN_GAP_MS).step_by(250) { assert!(t.wheel(ms, false, false, true)); }
        assert!(!t.wheel(1_000 + OWN_GAP_MS + 250, false, false, true));
        assert!(!t.wheel(60_000, false, false, true)); // and later plays don't bring it back
        assert!(t.wheel(60_250, true, false, true)); // until a wheel shows ours again
        assert!(!tuned_away(true, false, false, true)); // or the player's radio is on ours
        // the car got out of, still playing ours: another radio's wheel on another station doesn't end it
        let mut t = Ticks::default();
        assert!(t.step(1_000, true, false, true));
        for ms in (1_250..=60_000).step_by(250) { assert!(t.step(ms, false, false, true)); }
        assert!(t.wheel(60_250, false, true, true));
        for ms in (60_500..=120_000).step_by(250) { assert!(t.step(ms, false, false, true)); }
        assert!(!t.step(120_250, false, false, false)); // the game stops it: as before
        // a wheel's own radio, then the car on ours: the car's again, a wheel no longer ends it
        let mut t = Ticks::default();
        assert!(t.wheel(1_000, true, false, true));
        assert!(t.step(2_000, true, false, true));
        assert!(t.wheel(2_250, false, true, true));
        for ms in (2_500..=30_000).step_by(250) { assert!(t.step(ms, false, false, true)); }
        // the wheel landing on another station after passing ours: at most OWN_GAP_MS of the station
        let mut t = Ticks::default();
        assert!(t.wheel(1_000, true, false, true));
        for ms in (1_250..=1_000 + OWN_GAP_MS).step_by(250) { assert!(t.wheel(ms, false, true, true)); }
        assert!(!t.wheel(1_000 + OWN_GAP_MS + 250, false, false, true));
    }
    #[test]
    fn own_radio_plays_until_the_game_stops_it() {
        let mut t = Ticks::default();
        assert!(!t.step(1_000, false, false, true)); // never on our station: a shop, another car
        assert!(t.step(10_000, true, false, true)); // in the car on our station
        // out of the car: radio flag still 1 but another station current (log 95789), then 0; the car plays on
        assert!(t.step(10_250, false, true, true));
        for ms in (10_500..=70_000).step_by(250) { assert!(t.step(ms, false, false, true)); } // last play seen at 70_000
        assert!(!t.step(70_250, false, false, false)); // the game stops it: Spotify only in GRACE
        assert!(t.step(70_000 + OWN_GAP_MS, false, false, true)); // plays again within GRACE: still the same radio
        assert!(!t.step(80_000, false, false, false));
        // the game plays it again 38 s later (a mission, log 96157): not the player's radio
        assert!(!t.step(118_000, false, false, true));
        assert!(!t.step(118_250, false, false, true)); // and plays going on don't make it one
        assert!(t.step(120_000, true, false, true)); // tuned to it again
        assert!(!t.step(120_250, false, false, false));
        assert!(!t.step(120_000 + OWN_GAP_MS + 1, false, false, true)); // just over the gap: not continued
    }
    #[test]
    fn wheel_passing_ours_does_not_keep_it() {
        let mut t = Ticks::default();
        assert!(t.step(1_000, true, false, true)); // on our station
        // tuned to another station; the wheel passes ours, the game keeps playing it: at most OWN_GAP_MS more
        for ms in (1_250..=1_000 + OWN_GAP_MS).step_by(250) { assert!(t.step(ms, false, true, true)); }
        assert!(!t.step(1_000 + OWN_GAP_MS + 250, false, true, true));
        assert!(!t.step(1_000 + OWN_GAP_MS + 500, false, false, true)); // and it is gone for good
        // never on ours, on another station: the wheel passing ours (log 78596) plays nothing
        let mut t = Ticks::default();
        assert!(!t.step(1_000, false, true, true));
    }
    #[test]
    fn a_held_up_tick_is_no_break() {
        let mut t = Ticks::default();
        assert!(t.step(1_000, true, false, true));
        assert!(t.step(1_250, false, false, true)); // out of the car, the car plays on
        assert!(t.step(9_250, false, false, true)); // the next tick 8 s later (Spotify held it up): still playing
        assert!(t.step(9_500, false, false, true));
        // but time looked at counts: played at 9_500, stopped, nothing for over GRACE, plays again: not continued
        assert!(!t.step(9_750, false, false, false));
        for ms in (10_000..=9_500 + OWN_GAP_MS).step_by(250) { assert!(!t.step(ms, false, false, false)); }
        assert!(!t.step(9_500 + OWN_GAP_MS + 250, false, false, true));
    }
    #[test]
    fn world_radios_count_any_play() {
        assert!(game_counts(true, false, true));
        assert!(!game_counts(false, true, true)); // nothing playing: nothing to count
        assert!(game_counts(true, true, false));
        assert!(!game_counts(true, false, false));
        assert!(!own_alive(0, 0, 1)); // never set
    }
    #[test]
    fn local_file_tags_joined_like_spotify() {
        let s = |artist: &str| song_text("Song", artist, None).1;
        assert_eq!(s("Yeat, Lil Uzi Vert"), "Yeat & Lil Uzi Vert");
        assert_eq!(s("A; B; C"), "A, B & C");
        assert_eq!(s(" A ,, B "), "A & B");
        assert_eq!(s("Yeat"), "Yeat");
        assert_eq!(s("Tyler, The Creator"), "Tyler, The Creator");
        assert_eq!(s("Tyler, The Creator, Kali Uchis"), "Tyler, The Creator & Kali Uchis");
        assert_eq!(s("Earth, Wind & Fire"), "Earth, Wind & Fire");
        assert_eq!(s("Peter, Paul and Mary"), "Peter, Paul and Mary");
        assert_eq!(s("Yeat, Andy"), "Yeat & Andy"); // "and" inside a word
        assert_eq!(s("Señor, Ñandú"), "Señor & Ñandú");
        // with a feature in the title: credited once (was "Sheck Wes, Yeat" + nothing; now joined)
        assert_eq!(song_text("Song (feat. Yeat)", "Sheck Wes, Yeat", None).1, "Sheck Wes & Yeat");
        assert_eq!(song_text("Song (feat. Future)", "Yeat, Lil Uzi Vert", None).1, "Yeat, Lil Uzi Vert & Future");
        // Spotify's own list is never split
        assert_eq!(song_text("Song", "x", Some(&v(&["Tyler, The Creator", "Yeat"]))).1, "Tyler, The Creator & Yeat");
    }
    #[test]
    fn credited_once() {
        let add = |a: &[&str], feats: &[&str], whole: bool| { let mut a = v(a); add_features(&mut a, v(feats), whole); a };
        // a local file: the media session's tag already names them (was "Sheck Wes, Yeat, Sheck Wes & Yeat")
        assert_eq!(add(&["Sheck Wes, Yeat"], &["Sheck Wes", "Yeat"], true), v(&["Sheck Wes, Yeat"]));
        assert_eq!(add(&["Sheck Wes & yeat"], &["Yeat", "Travis Scott"], true), v(&["Sheck Wes & yeat", "Travis Scott"]));
        // Spotify's list: whole names only, each feature once
        assert_eq!(add(&["Tyler, The Creator"], &["Tyler", "Kali Uchis", "Kali Uchis"], false), v(&["Tyler, The Creator", "Tyler", "Kali Uchis"]));
        assert_eq!(add(&["Yeat", "Lyfestyle Corporation"], &["yeat"], false), v(&["Yeat", "Lyfestyle Corporation"]));
    }
}

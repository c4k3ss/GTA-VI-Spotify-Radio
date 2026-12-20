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
//!   leaving it; it plays on lowered (heard nowhere) like a live station, until the game exits. The exit guard
//!   (inject.rs) pauses it then, before its volume comes back, unless it is to be handed back playing (below).
//! - Spotify already playing on the PC when the game world loads: paused once (`pause_on_start`, the default), so it
//!   only plays through the station. With `pause_on_start = false` in vi_radio.toml it is left alone, and a Spotify
//!   that was playing before the station took it is handed back playing (after HANDBACK_GRACE) when the player leaves.
//! Unload: tools/inject.py calls vi_link_stop first, which waits until the thread has fully exited; DLL code must not
//! be running on any thread when FreeLibrary unmaps it.
use crate::game::*;
use crate::player::{Player, PlayerMode};
use crate::{log, songs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Media::MediaPlaybackAutoRepeatMode;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

static STOP: AtomicBool = AtomicBool::new(false);
/// After the player leaves our station Spotify plays on (lowered, inaudible) this long before it is paused. Short: the
/// song moves on unheard meanwhile (30 s skipped half a minute of a song each time the wheel passed the station).
const GRACE: Duration = Duration::from_secs(5);
/// Same, for a Spotify handed back playing (pause_on_start = false): shorter, or leaving the car would be GRACE of silence.
const HANDBACK_GRACE: Duration = Duration::from_secs(2);
/// pause_on_start: only a Spotify seen playing this soon after the link starts (the world just loaded) is paused.
const START_CHECK: Duration = Duration::from_secs(15);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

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
    mode: PlayerMode,
    /// which player's media session was playing at the last tick (Player::index); `auto` follows the one that plays
    playing: [bool; 4],
    active_player: Option<Player>,
    station_player: Player,
    files_started: bool,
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
    user_paused: bool,              // explicitly paused via Play/Pause shortcut while tuned to our station
    last_repeat: MediaPlaybackAutoRepeatMode, // fallback repeat state when SMTC does not expose AutoRepeatMode
    next_cli_poll: Instant,         // Spotifast: its repeat mode is asked for again then (its command line)
    last_shuffle: bool,             // fallback shuffle state when SMTC does not expose IsShuffleActive
    loud: crate::loud::Loud,        // local files at the loudness of streamed songs
    local: Option<bool>,            // the song is a local file (None: not known yet)
    local_until: Option<Instant>,   // look for a local file's bar until then
    art: crate::art::Art,           // the album cover as the wheel icon (vi_radio.toml album_art, default off)
    diag: crate::diag::Diag,        // issue #11's diagnostics (logging only)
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
    let toml = std::fs::read_to_string(crate::our_dir().join("vi_radio.toml")).unwrap_or_default();
    let mode = crate::player::configured_mode();
    let initial_player = crate::player::initial_player(mode);
    let lufs = toml_num(&toml, "local_files_lufs").filter(|v| (-30.0..=-5.0).contains(v)).unwrap_or(-14.0);
    let loud = crate::loud::Loud::new(toml_bool(&toml, "normalize_local_files").unwrap_or(true), lufs);
    if let Some(db) = volume_db(&toml) {
        crate::inject::set_volume_db(db);
        log(&format!("link: volume_db = {db:+.1}: the station plays {:.1} dB {} than the game's own stations", db.abs(),
            if db > 0.0 { "louder" } else { "quieter" }));
    }
    let mut l = Link { mode, playing: [false; 4], active_player: crate::player::resolve_running(mode), station_player: initial_player,
                       files_started: false,
                       vol: crate::inject::SpotifyVolume::new(), last_stats: Instant::now(), left_at: None, last_want: false,
                       last_playing: false, mgr: None, next_mgr_try: Instant::now(), ours_playing: false, last_state: String::new(),
                       last_song: (String::new(), String::new()), last_err: String::new(),
                       artists: crate::artists::Artists::new(), raw: (String::new(), String::new(), String::new(), -2), all: None, read_since: None,
                       next_read: Instant::now(), last_early: 0,
                       last_carrier: f32::NAN.to_bits(), last_sid: 0x10000, pause_on_start: true, continuous: false, start_check: None,
                       was_playing: false, user_paused: false, last_shuffle: false, last_repeat: MediaPlaybackAutoRepeatMode::None, next_cli_poll: Instant::now(), loud, local: None, local_until: None,
                       art: crate::art::Art::new(toml_bool(&toml, "album_art").unwrap_or(false)), diag: crate::diag::Diag::new() };
    l.pause_on_start = toml_bool(&toml, "pause_on_start").unwrap_or(true);
    if l.pause_on_start { l.start_check = Some(Instant::now() + START_CHECK); } else { log("link: pause_on_start = false: music playing outside the game is left alone"); }
    l.continuous = toml_bool(&toml, "continuous_playback").unwrap_or(false);
    if l.continuous { log("link: continuous_playback = true: once the station has played, the player plays on (unheard) while you are away from it"); }
    let controller_on = toml_bool(&toml, "controller_skip").unwrap_or(true);
    let keyboard_on = toml_bool(&toml, "keyboard_controls").unwrap_or(true);
    if !controller_on { log("link: controller_skip = false: controller shortcuts off"); }
    if !keyboard_on { log("link: keyboard_controls = false: keyboard hotkeys off"); }
    crate::pad::start(controller_on, keyboard_on, crate::pad::KeyConfig::parse(&toml));
    let world = toml_bool(&toml, "world_radios").unwrap_or(false);
    WORLD_RADIOS.store(world, Ordering::Relaxed);
    log(if world { "link: world_radios = true: radios in the world tuned to the station play your music too" }
        else { "link: only the player's own radio plays your music, also while the game goes on playing it after they get out (world_radios = true adds radios in the world)" });
    while !STOP.load(Ordering::SeqCst) {
        if let Err(e) = l.tick() {
            let s = format!("{e}");
            if s != l.last_err { log(&format!("link: media session error: {s}")); l.last_err = s; }
            l.mgr = None; // ask for the manager again
        }
        // issue #11's diagnostics: Spotify-only UIA/prefs diagnostics (skip when another player is active)
        if l.active_player.map_or(true, Player::is_spotify) {
            l.diag.tick(&mut l.artists);
        }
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
    // unload: player playing for us (lowered) would come back at full volume; pause it first (not one to hand back)
    if l.ours_playing && crate::inject::installed() && !(l.was_playing && !l.pause_on_start) {
        if let Err(e) = l.pause_active() { log(&format!("link: pause on exit failed: {e}")); }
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

/// tick()'s last `want` (Spotify plays through our station; without it, the station's wave players get silence).
static WANTED: AtomicBool = AtomicBool::new(false);
/// Whether our station plays Spotify now, as tick() last found (every 50 ms or so), for songs.rs's key hooks on the
/// game's threads: a load only, no log.
pub(crate) fn spotify_plays() -> bool { WANTED.load(Ordering::Relaxed) }

/// Our station plays for the player (driver or passenger, or on the headphones) with the radio on, the game goes on
/// playing it after that (OWN_AT_MS), or (world_radios) the game plays it at any receiver. Same answer as tick() gives;
/// reads only (and the game's own vehicle -> emitter lookup, see game::player_station).
fn want_now() -> bool {
    let image = crate::image_base();
    if image == 0 { return false; }
    let r = radio_object(image);
    let clone = crate::setup::CLONE.load(Ordering::Relaxed);
    if r == 0 || clone == 0 { return false; }
    let plays = game_plays_us(); // always evaluated: it follows the hit count
    let (cur, on) = (unsafe { player_station(image, r) }, radio_on(r));
    let by_radio = on && cur == clone;
    let other = on && cur != 0 && cur != clone;
    let (wheel_ours, wheel_other) = wheel_since(crate::songs::WHEEL.load(Ordering::Relaxed), WHEEL_TAKEN.load(Ordering::Relaxed));
    let away = tuned_away(by_radio, wheel_ours, wheel_other, WHEEL_AWAY.load(Ordering::Relaxed))
        && own_by_wheel(by_radio, wheel_ours, OWN_BY_WHEEL.load(Ordering::Relaxed));
    let (now, prev) = (uptime_ms(), TICK_AT_MS.load(Ordering::Relaxed));
    let own_at = own_credit(by_radio || wheel_ours, other || away, plays, OWN_AT_MS.load(Ordering::Relaxed), prev, now);
    let own = own_alive(own_at, prev, now);
    by_radio || game_counts(plays, own, WORLD_RADIOS.load(Ordering::Relaxed))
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

    fn pause_active(&mut self) -> windows::core::Result<()> {
        let target = self.active_player.unwrap_or(self.station_player);
        let mgr = match self.mgr.take() { Some(m) => m, None => Manager::RequestAsync()?.join()? };
        let sessions = mgr.GetSessions()?;
        for i in 0..sessions.Size()? {
            let s = sessions.GetAt(i)?;
            if s.SourceAppUserModelId().map(|id| target.matches_aumid(&id.to_string())).unwrap_or(false) {
                s.TryPauseAsync()?.join()?;
                self.ours_playing = false;
                log(&format!("link: {} paused (unload)", target.display_name()));
                break;
            }
        }
        Ok(())
    }

    /// `auto`: of the running players, the one that plays (as the last tick saw); the first of ORDER if none or several.
    fn pick_auto(&self) -> Option<Player> {
        choose_auto(&crate::player::running(PlayerMode::Auto), &self.playing, self.active_player)
    }

    fn set_active_player(&mut self, r: usize, player: Player) {
        crate::player::set_active(player);
        if self.active_player != Some(player) {
            if self.active_player.is_some() {
                log(&format!("link: switching active player -> {}", player.display_name()));
                self.ours_playing = false;
                self.was_playing = false;
                self.user_paused = false;
                self.left_at = None;
                self.last_playing = false;
                self.raw = (String::new(), String::new(), String::new(), -2);
                self.all = None;
                self.read_since = None;
                self.local = None;
                self.local_until = None;
                self.last_repeat = MediaPlaybackAutoRepeatMode::None;
                self.last_shuffle = false;
            }
            self.active_player = Some(player);
        }
        if self.station_player != player {
            if unsafe { crate::setup::update_name(r, player.display_name()) } {
                if self.last_song.0.is_empty() || self.last_song.0 == self.station_player.display_name() {
                    unsafe { songs::set_song(player.display_name(), ""); }
                    self.last_song = (player.display_name().to_string(), String::new());
                }
                self.station_player = player;
            }
        }
        // Only start Spotify's local-files.bnk scanner when Spotify is actually active; never touch it for Apple Music.
        if player.is_spotify() && !self.files_started && self.loud.is_on_for(Player::Spotify) {
            self.files_started = true;
            crate::files::start(self.loud.file_keys());
        }
    }

    fn state(&mut self, s: String) {
        if s != self.last_state { log(&format!("link: {s}")); self.last_state = s; }
    }

    fn tick(&mut self) -> windows::core::Result<()> {
        let image = crate::image_base();
        let r = if image != 0 { radio_object(image) } else { 0 };
        let clone = crate::setup::CLONE.load(Ordering::Relaxed);
        // the player's car radio, driver or passenger (current_station alone is 0 for a passenger)
        let (cur, on) = if r != 0 { (unsafe { player_station(image, r) }, radio_on(r)) } else { (0, false) };
        let by_radio = clone != 0 && cur == clone && on;
        let plays = clone != 0 && game_plays_us(); // game_plays_us always runs once set up: it follows the hit count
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
        let want = by_radio || by_game;
        if !want { self.user_paused = false; }
        let events = crate::pad::take(); // controller/keyboard playback actions (pad.rs): acted on below, or dropped
        // Resolve the target player (in `auto`, the running one that plays: Spotify first when several do, or none).
        let target_player = match self.mode {
            PlayerMode::AppleMusic => Some(Player::AppleMusic),
            PlayerMode::Spotify => Some(Player::Spotify),
            PlayerMode::Spotifast => Some(Player::Spotifast),
            PlayerMode::Deezer => Some(Player::Deezer),
            PlayerMode::Auto => self.pick_auto(),
        };
        if let Some(p) = target_player { self.set_active_player(r, p); }
        let active = target_player.or(self.active_player);
        // Lower the app only while a started capture for that exact player can feed the game; errors/restarters restore desktop output.
        let inj = crate::inject::installed() && active.is_some_and(crate::beat::available_for);
        if want { self.left_at = None; } else if self.ours_playing && self.left_at.is_none() { self.left_at = Some(Instant::now()); }
        // just left our station: app plays on, lowered (only through the game; without the hook it would be heard)
        let grace_len = if self.was_playing && !self.pause_on_start { HANDBACK_GRACE } else { GRACE };
        // continuous_playback: the grace never ends (only a capture that can no longer feed the game, !inj, ends it)
        let grace = inj && !want && self.ours_playing
            && (self.continuous || self.left_at.map(|t| t.elapsed() < grace_len).unwrap_or(false));
        self.last_want = want;
        WANTED.store(want || grace, Ordering::Relaxed); // songs.rs: the station's song text follows what it plays
        // item 3: the player's audio through the game while our station plays (lowers / restores its own output)
        // hand_back as it will be once this tick has looked at the player (below): a new take decides it from the last look
        let hand_back = !self.pause_on_start && if want && !self.ours_playing { self.last_playing } else { self.was_playing };
        self.vol.tick(active, want && inj && !self.user_paused, grace, self.last_playing, hand_back);
        if self.files_started {
            self.loud.file_measured(crate::files::take_done()); // local files measured from their files (files.rs)
        }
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
        if self.mgr.is_none() {
            if Instant::now() < self.next_mgr_try { return Ok(()); }
            self.next_mgr_try = Instant::now() + Duration::from_secs(5);
            self.mgr = Some(Manager::RequestAsync()?.join()?);
        }
        let Some(mgr) = self.mgr.as_ref() else { return Ok(()) };
        let sessions = mgr.GetSessions()?;
        let current_aumid = mgr
            .GetCurrentSession()
            .ok()
            .and_then(|cs| cs.SourceAppUserModelId().ok())
            .map(|id| id.to_string());
        let find_for = |player: Player| -> windows::core::Result<Option<Session>> {
            for i in 0..sessions.Size()? {
                let s = sessions.GetAt(i)?;
                if s.SourceAppUserModelId().map(|id| player.matches_aumid(&id.to_string())).unwrap_or(false) {
                    return Ok(Some(s));
                }
            }
            Ok(None)
        };
        let mut playing = [false; 4];
        for p in crate::player::ORDER {
            if let Some(s) = find_for(p)? { playing[p.index()] = s.GetPlaybackInfo()?.PlaybackStatus()? == Status::Playing; }
        }
        self.playing = playing;
        let (player, session): (Option<Player>, Option<Session>) = match target_player {
            Some(p) => (Some(p), find_for(p)?),
            None => {
                let mut hit = (None, None);
                for p in crate::player::ORDER {
                    if let Some(s) = find_for(p)? { hit = (Some(p), Some(s)); break; }
                }
                hit
            }
        };
        if let Some(p) = player { self.set_active_player(r, p); }
        let (Some(player), Some(s)) = (player, session) else {
            let waiting = match self.mode {
                PlayerMode::Auto => target_player.map(Player::display_name).unwrap_or(PlayerMode::Auto.label()),
                m => m.label(),
            };
            if !events.is_empty() { log(&format!("pad: playback control ignored ({waiting} is not running)")); }
            self.start_check = None; // not running when the game started: nothing to pause
            crate::dance::MUSIC.store(false, Ordering::Relaxed);
            self.state(format!("ours={want} radio_on={on} player={waiting}: not running"));
            return Ok(());
        };
        let pname = player.display_name();
        let status = s.GetPlaybackInfo()?.PlaybackStatus()?;
        let mut playing = status == Status::Playing;
        // shuffle and repeat as the player reports them: shown as badges on the wheel icon
        let (repeat_on, shuffle_on) = (repeat_enabled(&s), controls(&s, |c| c.IsShuffleEnabled()));
        if player == Player::Spotifast && !(repeat_on && shuffle_on) {
            // Spotifast keeps them from Windows: asked of its command line, now and then, while the station plays
            if want && Instant::now() >= self.next_cli_poll {
                self.next_cli_poll = Instant::now() + Duration::from_secs(3);
                let (shuffle, repeat) = spotifast_modes().unwrap_or((false, MediaPlaybackAutoRepeatMode::None));
                (self.last_shuffle, self.last_repeat) = (shuffle, repeat);
            }
        } else {
            let info = s.GetPlaybackInfo().ok();
            self.last_repeat = if !repeat_on { MediaPlaybackAutoRepeatMode::None }
                else { info.as_ref().and_then(|pi| pi.AutoRepeatMode().ok()).and_then(|r| r.Value().ok()).unwrap_or(self.last_repeat) };
            self.last_shuffle = shuffle_on && info.as_ref().and_then(|pi| pi.IsShuffleActive().ok()).and_then(|r| r.Value().ok()).unwrap_or(self.last_shuffle);
        }
        // game start (pause_on_start): player already playing on the PC is paused once. The first look at its play state
        // decides (before anything else here can fail); a failed or refused pause is tried again until the deadline.
        if let Some(until) = self.start_check {
            if !playing || want {
                self.start_check = None;
            } else if Instant::now() >= until {
                self.start_check = None;
                log(&format!("link: {pname} was playing when the game started and could not be paused"));
            } else if s.TryPauseAsync()?.join()? {
                self.start_check = None;
                playing = false;
                log(&format!("link: {pname} was playing when the game started: paused (pause_on_start = false in vi_radio.toml keeps it playing)"));
            }
        }
        // controller / keyboard playback actions (pad.rs): only while our station plays
        let mut sent = false;
        let current_is_ours = current_aumid.as_deref().is_some_and(|id| player.matches_aumid(id));
        for ev in events {
            let what = ev.action.label();
            let src = ev.source.label();
            if !crate::pad::fresh(ev.at) { log(&format!("pad: {what} dropped (pressed too long ago)")); continue; }
            if !want_now() { log(&format!("pad: {what} ignored (the game is not playing the {pname} station)")); continue; }
            // Hardware OS media keys are already delivered by Windows to the current SMTC session: avoid double-firing
            // when our player already owns the global media session, while still honoring manual Play/Pause state.
            if matches!(ev.source, crate::pad::Source::Keyboard { os_media_key: true }) && current_is_ours {
                if ev.action == crate::pad::Action::PlayPause {
                    self.user_paused = playing;
                    if self.user_paused { self.ours_playing = false; }
                }
                log(&format!("link: {what} (OS media key already routed to {pname})"));
                continue;
            }
            // a player that does not offer repeat (Spotifast's Windows media session has play, pause, next, previous
            // only) still says "done" to the request: do not pretend
            let offered = match ev.action {
                crate::pad::Action::CycleRepeat => Some(repeat_enabled(&s)),
                crate::pad::Action::ToggleShuffle => Some(controls(&s, |c| c.IsShuffleEnabled())),
                _ => None,
            };
            if offered == Some(false) {
                if player == Player::Spotifast {
                    // not offered to Windows, but its command line does shuffle and repeat
                    sent = true;
                    match spotifast_press(ev.action) {
                        Some((shuffle, repeat)) => {
                            if let Some(r) = repeat { self.last_repeat = r; log(&format!("link: repeat -> {} ({src}, command line)", repeat_name(r))); }
                            if let Some(sh) = shuffle { self.last_shuffle = sh; log(&format!("link: shuffle -> {} ({src}, command line)", if sh { "on" } else { "off" })); }
                        }
                        None => log(&format!("link: {what} ({src}): {pname}'s command line refused (nothing playing?)")),
                    }
                } else {
                    log(&format!("link: {what} ({src}): {pname} does not offer it to Windows"));
                }
                continue;
            }
            sent = true;
            let mut next_shuffle_val: Option<bool> = None;
            let mut next_repeat_val: Option<MediaPlaybackAutoRepeatMode> = None;
            let op = match ev.action {
                crate::pad::Action::Next => s.TrySkipNextAsync(),
                crate::pad::Action::Previous => s.TrySkipPreviousAsync(),
                crate::pad::Action::PlayPause => {
                    if playing {
                        self.user_paused = true;
                        self.ours_playing = false;
                        s.TryPauseAsync()
                    } else {
                        self.user_paused = false;
                        self.ours_playing = true;
                        s.TryPlayAsync()
                    }
                }
                crate::pad::Action::ToggleShuffle => {
                    let cur_shuffle = s
                        .GetPlaybackInfo()
                        .ok()
                        .and_then(|pi| pi.IsShuffleActive().ok())
                        .and_then(|r| r.Value().ok())
                        .unwrap_or(self.last_shuffle);
                    let target = !cur_shuffle;
                    next_shuffle_val = Some(target);
                    s.TryChangeShuffleActiveAsync(target)
                }
                crate::pad::Action::CycleRepeat => {
                    let cur = s
                        .GetPlaybackInfo()
                        .ok()
                        .and_then(|pi| pi.AutoRepeatMode().ok())
                        .and_then(|r| r.Value().ok())
                        .unwrap_or(self.last_repeat);
                    let target = next_repeat(cur);
                    next_repeat_val = Some(target);
                    s.TryChangeAutoRepeatModeAsync(target)
                }
            };
            // waited for 1 s at most (an unresponsive app must not hold up the volume, the station or an unload);
            // its errors stay here (the rest of the tick goes on)
            let res = op.and_then(|op| {
                let t0 = Instant::now();
                while op.Status()?.0 == 0 /* Started */ {
                    if t0.elapsed() > Duration::from_secs(1) { return Ok(None); }
                    std::thread::sleep(Duration::from_millis(20));
                }
                op.GetResults().map(Some)
            });
            match res {
                Ok(Some(true)) => {
                    if let Some(shuf) = next_shuffle_val {
                        self.last_shuffle = shuf;
                        log(&format!("link: shuffle -> {} ({src})", if shuf { "on" } else { "off" }));
                    } else if let Some(rep) = next_repeat_val {
                        self.last_repeat = rep;
                        log(&format!("link: repeat -> {} ({src})", repeat_name(rep)));
                    } else if ev.action == crate::pad::Action::PlayPause {
                        log(&format!("link: {} ({src})", if self.user_paused { "paused" } else { "resumed" }));
                    } else {
                        log(&format!("link: {what} ({src})"));
                    }
                }
                Ok(Some(false)) => log(&format!("link: {what} ({src}): {pname} refused")),
                Ok(None) => log(&format!("link: {what} ({src}): no answer from {pname} within 1 s")),
                Err(e) => log(&format!("link: {what} ({src}) failed: {e}")),
            }
        }
        // an action waited: `want` and `playing` above may be stale now (the player tuned away meanwhile); the rest is
        // decided by the next tick from fresh reads
        if sent { return Ok(()); }
        let props = s.TryGetMediaPropertiesAsync()?.join()?;
        let title = props.Title()?.to_string();
        let raw_artist = props.Artist()?.to_string();
        let raw_album = props.AlbumTitle().map(|s| s.to_string()).unwrap_or_default();
        let track_no = props.TrackNumber().unwrap_or(-1);
        let (artist, album) = if player.is_apple_music() {
            clean_apple_music_metadata(&raw_artist, &raw_album)
        } else {
            (raw_artist, raw_album)
        };
        self.last_playing = playing;
        crate::dance::MUSIC.store(playing, Ordering::Relaxed); // Lucia and Jason only dance while there is music
        // the station takes the player: was it already playing? (pause_on_start = false hands it back so)
        if want && !self.ours_playing && !self.user_paused { self.was_playing = playing; }
        if want && playing { self.user_paused = false; self.ours_playing = true; }
        if want && !playing && !self.user_paused {
            s.TryPlayAsync()?.join()?; self.ours_playing = true;
        } else if !want && playing && self.ours_playing && !grace {
            if self.was_playing && !self.pause_on_start {
                self.ours_playing = false; // keeps playing; its volume comes back (SpotifyVolume, 600 ms)
                log(&format!("link: {pname} handed back playing (it was playing before the station took it)"));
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
                self.all = None;
                if player.is_apple_music() {
                    // Apple Music reads title, artist and album art directly from SMTC (no Spotify UIA / local-files.bnk)
                    self.read_since = None;
                    self.local = Some(true);
                    self.local_until = None;
                } else if !player.is_spotify() {
                    // no page to read (no artist links, no local-file bar): the media session has the artists
                    // (tag_artists splits them) and the songs count as streamed
                    self.read_since = None;
                    self.local = Some(false);
                    self.local_until = None;
                } else {
                    self.read_since = Some(Instant::now());
                    self.next_read = Instant::now();
                    self.local = None;
                    self.local_until = Some(Instant::now() + LOCAL_LOOK);
                }
                self.publish_song(&title, &artist);
            }
            let key = crate::loud::key(&title, &artist, &album);
            self.art.set_badge(match self.last_repeat { MediaPlaybackAutoRepeatMode::List => 1, MediaPlaybackAutoRepeatMode::Track => 2, _ => 0 }
                | if self.last_shuffle { 4 } else { 0 });
            self.art.tick(&props, &key);
            if player.is_apple_music() {
                self.loud.tick_player(Player::AppleMusic, &key, &title, Some(true));
            } else if !player.is_spotify() {
                self.loud.tick_player(player, &key, &title, Some(false));
            } else {
                self.loud.tick_player(Player::Spotify, &key, &title, None); // reset before a UI Automation search can stall this thread
                let was_local = self.local;
                // a local file? (loud.rs) A streamed song has a track number (0 for local files, seen 2026-12-10) and links
                // in Spotify's bar; a local file shows there as text. Checked before the artists: a local file has no links.
                if self.local.is_none() {
                    let listed = self.loud.has_file(&key);
                    if listed && track_no == 0 {
                        self.local = Some(true);
                    } else if self.all.is_some() || (track_no != 0 && !listed) {
                        self.local = Some(false);
                    } else if self.artists.local_bar(&title) == Some(true) {
                        self.local = Some(true);
                    } else if self.local_until.map_or(true, |t| Instant::now() >= t) {
                        self.local = Some(listed || !self.artists.available());
                    }
                }
                if self.local == Some(true) { self.read_since = None; } // no artist links to wait for
                self.loud.tick_player(Player::Spotify, &key, &title, self.local);
                if was_local.is_none() && self.local == Some(true) && self.loud.is_on_for(Player::Spotify) && !self.loud.has_file(&key) {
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
            }
            self.publish_song(&title, &artist);
        }
        let via = if by_radio || !by_game { "" } else if own { " via=own" } else { " via=world" };
        self.state(format!("ours={want} radio_on={on}{via}{} {}={} {title}",
            if grace { " (grace)" } else { "" }, player.id(), status_name(status)));
        Ok(())
    }
}

/// `auto`: the running player that plays (the first of ORDER if several do); with none playing (a song change, a pause)
/// the one followed so far stays, or the player that is not playing would be lowered while the other one plays on.
fn choose_auto(running: &[Player], playing: &[bool; 4], current: Option<Player>) -> Option<Player> {
    running.iter().copied().find(|p| playing[p.index()])
        .or(current.filter(|c| running.contains(c)))
        .or(running.first().copied())
}

/// Repeat goes off -> album (the list) -> song (the track) -> off, as Spotify's own button does.
fn next_repeat(cur: MediaPlaybackAutoRepeatMode) -> MediaPlaybackAutoRepeatMode {
    match cur {
        MediaPlaybackAutoRepeatMode::None => MediaPlaybackAutoRepeatMode::List,
        MediaPlaybackAutoRepeatMode::List => MediaPlaybackAutoRepeatMode::Track,
        _ => MediaPlaybackAutoRepeatMode::None,
    }
}

/// Runs Spotifast's command line (`spotifast repeat`, `shuffle`, `now-playing --raw`) against the running app: its
/// output, or None when it fails or takes over 1 s.
fn spotifast_cli(args: &[&str]) -> Option<String> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    let exe = crate::player::exe_path(Player::Spotifast)?;
    let mut c = std::process::Command::new(exe).args(args).creation_flags(0x0800_0000 /* CREATE_NO_WINDOW */)
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn().ok()?;
    let t0 = Instant::now();
    loop {
        match c.try_wait() {
            Ok(Some(st)) if st.success() => break,
            Ok(None) if t0.elapsed() < Duration::from_secs(1) => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => { let _ = c.kill(); return None; }
            _ => return None,
        }
    }
    let mut out = String::new();
    c.stdout.take()?.read_to_string(&mut out).ok()?;
    Some(out)
}

/// Spotifast's shuffle and repeat, from `now-playing --raw`: tab-separated state, title, artists, album, position_ms,
/// duration_ms, volume, shuffle (on/off), repeat (off/context/track), ...
fn parse_spotifast_modes(line: &str) -> Option<(bool, MediaPlaybackAutoRepeatMode)> {
    let f: Vec<&str> = line.trim_end().split('\t').collect();
    let repeat = match *f.get(8)? {
        "off" => MediaPlaybackAutoRepeatMode::None,
        "context" => MediaPlaybackAutoRepeatMode::List,
        "track" => MediaPlaybackAutoRepeatMode::Track,
        _ => return None,
    };
    Some((*f.get(7)? == "on", repeat))
}

fn spotifast_modes() -> Option<(bool, MediaPlaybackAutoRepeatMode)> {
    parse_spotifast_modes(&spotifast_cli(&["now-playing", "--raw"])?)
}

/// A shuffle or repeat press for Spotifast: the new (shuffle, repeat) that was set, None when it did not work.
fn spotifast_press(action: crate::pad::Action) -> Option<(Option<bool>, Option<MediaPlaybackAutoRepeatMode>)> {
    let (shuffle, repeat) = spotifast_modes()?;
    match action {
        crate::pad::Action::ToggleShuffle => {
            spotifast_cli(&["shuffle", if shuffle { "off" } else { "on" }])?;
            Some((Some(!shuffle), None))
        }
        crate::pad::Action::CycleRepeat => {
            let to = next_repeat(repeat);
            let arg = match to { MediaPlaybackAutoRepeatMode::List => "context", MediaPlaybackAutoRepeatMode::Track => "track", _ => "off" };
            spotifast_cli(&["repeat", arg])?;
            Some((None, Some(to)))
        }
        _ => None,
    }
}

/// The player offers repeat to Windows (its media session says so).
fn repeat_enabled(s: &Session) -> bool { controls(s, |c| c.IsRepeatEnabled()) }

/// One of the controls the player offers to Windows (false when it cannot be read).
fn controls(s: &Session, f: impl Fn(&windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackControls) -> windows::core::Result<bool>) -> bool {
    s.GetPlaybackInfo().ok().and_then(|pi| pi.Controls().ok()).and_then(|c| f(&c).ok()).unwrap_or(false)
}

fn repeat_name(m: MediaPlaybackAutoRepeatMode) -> &'static str {
    match m {
        MediaPlaybackAutoRepeatMode::List => "album",
        MediaPlaybackAutoRepeatMode::Track => "song",
        _ => "off",
    }
}

/// Windows Apple Music frequently puts `"Artist — Album"` (em-dash `U+2014`) in the SMTC `Artist` field while
/// leaving `AlbumTitle` empty (or repeating the album). Strip the `" — Album"` suffix so only the artist appears on
/// the radio wheel, and recover the album name for song keys when `AlbumTitle` is blank.
fn clean_apple_music_metadata(artist: &str, album: &str) -> (String, String) {
    if let Some((a, rest)) = artist.split_once(" \u{2014} ") {
        let a = a.trim();
        let rest = rest.trim();
        if !a.is_empty() {
            let out_album = if album.trim().is_empty() { rest.to_string() } else { album.to_string() };
            return (a.to_string(), out_album);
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

/// `key = true` / `key = false` (any spacing and case, `#` comments) in vi_radio.toml; None = not set.
pub(crate) fn toml_bool(toml: &str, key: &str) -> Option<bool> {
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

#[cfg(test)]
mod tests {
    #[test]
    fn spotifast_modes_are_read_from_its_now_playing() {
        use super::{parse_spotifast_modes as p, MediaPlaybackAutoRepeatMode as M};
        assert_eq!(p("playing\tSong\tBand\tAlbum\t1000\t200000\t80\ton\ttrack\thttp://x\tyes\tPC\n"), Some((true, M::Track)));
        assert_eq!(p("paused\tS\tB\tA\t0\t1\t50\toff\tcontext\t\tno\t"), Some((false, M::List)));
        assert_eq!(p("paused\tS\tB\tA\t0\t1\t50\toff\toff\t\tno\t"), Some((false, M::None)));
        assert_eq!(p("nothing playing"), None);
    }

    #[test]
    fn auto_keeps_the_player_through_a_pause() {
        use super::{choose_auto, Player::*};
        let none = [false; 4];
        let only = |p: super::Player| { let mut a = [false; 4]; a[p.index()] = true; a };
        let both = [Spotify, Spotifast];
        assert_eq!(choose_auto(&both, &none, Some(Spotifast)), Some(Spotifast)); // Spotifast between two songs
        assert_eq!(choose_auto(&both, &none, None), Some(Spotify));
        assert_eq!(choose_auto(&both, &only(Spotifast), Some(Spotify)), Some(Spotifast));
        let mut two = only(Spotifast); two[Spotify.index()] = true;
        assert_eq!(choose_auto(&both, &two, Some(Spotifast)), Some(Spotify)); // both play: Spotify wins
        assert_eq!(choose_auto(&[Spotifast], &none, Some(Spotify)), Some(Spotifast)); // the followed one closed
        assert_eq!(choose_auto(&[], &none, Some(Spotify)), None);
    }

    #[test]
    fn auto_priority_when_two_play_is_spotify_spotifast_apple_music_deezer() {
        use super::{choose_auto, Player::*};
        let order = [Spotify, Spotifast, AppleMusic, Deezer];
        for (i, &a) in order.iter().enumerate() {
            for &b in &order[i + 1..] {
                let mut playing = [false; 4];
                playing[a.index()] = true; playing[b.index()] = true;
                for current in [None, Some(a), Some(b)] { // whoever was followed before, the higher one wins
                    assert_eq!(choose_auto(&[a, b], &playing, current), Some(a), "{a:?} over {b:?}");
                }
            }
        }
    }

    #[test]
    fn repeat_cycles_off_album_song_off() {
        use super::{next_repeat, repeat_name, MediaPlaybackAutoRepeatMode as M};
        assert_eq!(next_repeat(M::None), M::List);
        assert_eq!(next_repeat(M::List), M::Track);
        assert_eq!(next_repeat(M::Track), M::None);
        assert_eq!((repeat_name(M::None), repeat_name(M::List), repeat_name(M::Track)), ("off", "album", "song"));
    }

    use super::*;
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
    #[test]
    fn apple_music_smtc_artist_album_cleanup() {
        assert_eq!(
            clean_apple_music_metadata("The Weeknd \u{2014} After Hours", ""),
            ("The Weeknd".into(), "After Hours".into())
        );
        assert_eq!(
            clean_apple_music_metadata("The Weeknd \u{2014} After Hours", "After Hours"),
            ("The Weeknd".into(), "After Hours".into())
        );
        assert_eq!(
            clean_apple_music_metadata("Drake & 21 Savage \u{2014} Her Loss", ""),
            ("Drake & 21 Savage".into(), "Her Loss".into())
        );
        assert_eq!(
            clean_apple_music_metadata("Daft Punk", "Discovery"),
            ("Daft Punk".into(), "Discovery".into())
        );
    }
}

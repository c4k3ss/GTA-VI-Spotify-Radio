//! The music apps the station can follow (v0.4.0). Each app is one entry in PLAYERS: its name on the wheel, how to find
//! it in Windows' media controls, which processes make its sound, its volume files and what it supports beyond the
//! basics. The basics work the same for every app: song, artist, cover and play/pause/skip come from Windows' media
//! controls (link.rs), the sound is captured from the app's processes (beat.rs) and put through the game (inject.rs),
//! and the dance follows that sound.
//!
//! Spotify behaves exactly as in v0.3.x: the same matches, the same processes, the same files.
//!
//! The active player is process-wide (an index into PLAYERS). It is set at start-up from `player` in vi_radio.toml before
//! the station's name is written (lib.rs); the link, beat and close threads all read it. With `player = auto` (the
//! default) the station follows the app played last (Picker): the link thread switches it (link.rs switch_to), after
//! the app it leaves has its volume back (inject.rs switch_player).
use crate::log;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Which processes make an app's sound: data in its entry, not code per app.
pub enum Sound {
    /// Every process with this exe name has its audio sessions lowered while the station plays (any parent); the capture
    /// takes the process tree of the one whose parent has another name (Spotify: Spotify.exe and its child Spotify.exe
    /// renderers).
    Exe(&'static str),
    /// The same, plus every process those started, and the ones those started in turn: each only if it started after
    /// the process above it, so a process that merely inherited a reused parent id is not taken (and none is when that
    /// start time can't be read). Spotifast: spotifast.exe plays through its own soloist.exe child processes, whose
    /// audio sessions are theirs, not spotifast.exe's. The capture takes the same tree, from the same root as Exe.
    Tree(&'static str),
}

pub struct Player {
    /// Its value for `player` in vi_radio.toml.
    pub key: &'static str,
    /// The station's name on the wheel (and its song text before the first song), and the app's name in the log.
    pub name: &'static str,
    /// Matched, lowercase, anywhere in a media session's app id (SourceAppUserModelId).
    pub session: &'static str,
    /// Also this app's: a media session whose app id is only this exe's file name (any case, a path counting by its
    /// file name). Apple Music shows up so on some PCs (#55), with no "AppleInc.AppleMusicWin" in it. Whole-name match,
    /// so another program with the app's name inside its own isn't taken for it.
    pub session_exe: Option<&'static str>,
    /// Also this app's: a media session whose whole app id this accepts (Firefox's: a code of its install folder, kept in
    /// the registry; firefox_session).
    pub session_fn: Option<fn(&str) -> bool>,
    pub sound: Sound,
    /// The volume record and the per-device journal next to the DLL (inject.rs saved_line, DEV_FILE). Spotify's are
    /// v0.3.x's names and stay so: an older version reads them after a downgrade.
    pub volume_file: &'static str,
    pub devices_file: &'static str,
    /// The wheel icon (PNG).
    pub icon: &'static [u8],
    /// All of a song's artists read from the app's own window (artists.rs; the media controls name the first only).
    pub all_artists: bool,
    /// Local files told apart from streamed songs and measured from the app's own index (loud.rs, files.rs).
    pub local_files: bool,
    /// Issue #11's diagnostics: the app's settings file and its own volume slider (diag.rs).
    pub diagnostics: bool,
    /// The media controls' artist field can hold "Artist \u{2014} Album" (Apple Music): split there, the album taken
    /// from it when the album field is empty (link.rs split_artist_album).
    pub artist_album: bool,
    /// A web browser: the station plays Spotify's web player or YouTube Music in one of its tabs (tabs.rs), and the wheel
    /// shows that site's name and logo (face), not the browser's.
    pub browser: Option<&'static Browser>,
}

/// How a browser's tabs look through Windows' accessibility interface (tabs.rs; measured 2026-12-29 in Chrome, Edge and
/// Firefox Developer Edition, normal and pinned tabs, the window minimized too). Class names and ids, not the tabs'
/// labels: they don't change with the browser's language.
pub struct Browser {
    /// A tab of the tab strip: its class names (any of them).
    pub tab_classes: &'static [&'static str],
    /// The button a tab shows while it plays sound ("Mute tab"): Chromium's has this class name...
    pub marker_class: Option<&'static str>,
    /// ... Firefox's this automation id (its class name is empty).
    pub marker_id: Option<&'static str>,
    /// Chromium adds states to a tab's name, each after " - " (" - Audio playing", " - Pinned", Edge's
    /// " - Memory usage - 231 MB"); Firefox's tab name is the page title alone.
    pub chromium: bool,
}

/// Chrome (and other Chromium browsers): a pinned tab has no close button, so the marker is told by its class.
pub static CHROMIUM: Browser = Browser { tab_classes: &["Tab"], marker_class: Some("AlertIndicatorButton"), marker_id: None, chromium: true };
/// Edge: Chromium's, but its tabs have a class of their own ("EdgeTab", Edge 159; found in game 2026-12-29, when Edge
/// was never taken: no tab of Chrome's class); Chrome's too, should a version use it.
pub static EDGE_TABS: Browser = Browser { tab_classes: &["EdgeTab", "Tab"], marker_class: Some("AlertIndicatorButton"), marker_id: None, chromium: true };
pub static GECKO: Browser = Browser { tab_classes: &["tabbrowser-tab"], marker_class: None, marker_id: Some("main-button"), chromium: false };

/// The logos (PNG) the apps' entries share: a browser shows its site's.
const SPOTIFY_ICON: &[u8] = include_bytes!("../../assets/icon.png");

pub static SPOTIFY: Player = Player {
    key: "spotify",
    name: "Spotify",
    session: "spotify",
    session_exe: None,
    session_fn: None,
    sound: Sound::Exe("Spotify.exe"),
    volume_file: "vi_radio_spotify_volume.txt",
    devices_file: "vi_radio_spotify_devices.txt",
    icon: SPOTIFY_ICON,
    all_artists: true,
    local_files: true,
    diagnostics: true,
    artist_album: false,
    browser: None,
};

/// Deezer's desktop app (from PR #16 by SrCapuchino, who tested its Microsoft Store version 8.0.10): its media session's
/// app id holds "deezer" (Deezer.62021768415AF_q7m17pa7q8kj0!Deezer.Music), its sound comes from Deezer.exe processes (a
/// Chromium app, as Spotify). None of Spotify's extras: the wheel shows the media controls' artist, and songs play as
/// Deezer gives them (measured for the log, loud.rs).
pub static DEEZER: Player = Player {
    key: "deezer",
    name: "Deezer",
    session: "deezer",
    session_exe: None,
    session_fn: None,
    sound: Sound::Exe("Deezer.exe"),
    volume_file: "vi_radio_deezer_volume.txt",
    devices_file: "vi_radio_deezer_devices.txt",
    icon: include_bytes!("../../assets/icon_deezer.png"),
    all_artists: false,
    local_files: false,
    diagnostics: false,
    artist_album: false,
    browser: None,
};

/// Spotifast (spotifast.exe, an open-source Spotify client; from PR #17 by iamRJANO): in Windows' media controls under
/// its exe (a path to spotifast.exe), its sound from the soloist.exe processes it starts (spotifast.exe -> soloist.exe
/// -> soloist.exe), so its rule takes the tree. It plays Spotify's catalogue through Spotify Connect (Premium only), so
/// with the official app open on the same account one of the two can be a remote for the other. None of Spotify's
/// extras: those read the official app's window and files.
pub static SPOTIFAST: Player = Player {
    key: "spotifast",
    name: "Spotifast",
    session: "spotifast",
    session_exe: None,
    session_fn: None,
    sound: Sound::Tree("spotifast.exe"),
    volume_file: "vi_radio_spotifast_volume.txt",
    devices_file: "vi_radio_spotifast_devices.txt",
    icon: include_bytes!("../../assets/icon_spotifast.png"),
    all_artists: false,
    local_files: false,
    diagnostics: false,
    artist_album: false,
    browser: None,
};

/// Apple Music's Windows app (Microsoft Store; PR #15 by sebastianv66): its media session's app id is
/// AppleInc.AppleMusicWin_nzyj5cx40ttqa!App, or on some PCs only AppleMusic.exe (#55, the same Store app: its helper
/// AMPLibraryAgent.exe was in the Store package), and its artist field holds "Artist \u{2014} Album" with the album field
/// empty. Its sound comes from a helper, AMPLibraryAgent.exe, which Windows starts (its parent is svchost.exe, not
/// AppleMusic.exe); the window process has no audio session (seen 2026-12-27, version 1.1795, normal and Lossless songs,
/// the same AMPLibraryAgent.exe across songs). Its rule takes AMPLibraryAgent.exe and what it starts: exactly the tree
/// the capture takes, so nothing is captured that isn't also lowered (PR #15 saw protected songs play through Windows'
/// mfpmp.exe; one started by AMPLibraryAgent.exe is in both).
pub static APPLE_MUSIC: Player = Player {
    key: "applemusic",
    name: "Apple Music",
    session: "appleinc.applemusicwin",
    session_exe: Some("AppleMusic.exe"),
    session_fn: None,
    sound: Sound::Tree("AMPLibraryAgent.exe"),
    volume_file: "vi_radio_applemusic_volume.txt",
    devices_file: "vi_radio_applemusic_devices.txt",
    icon: include_bytes!("../../assets/icon_applemusic.png"),
    all_artists: false,
    local_files: false,
    diagnostics: false,
    artist_album: true,
    browser: None,
};

/// Pear Desktop (pear-devs/pear-desktop, formerly th-ch/youtube-music; MIT), a desktop app for YouTube Music: in Windows'
/// media controls under its old project id com.github.th-ch.youtube-music (title, artist, album and cover), its sound
/// from YouTube Music.exe processes (a Chromium app: the audio comes from its AudioService helper, a child of the main
/// YouTube Music.exe). The portable version runs from a folder of its own in %TEMP%, started by YouTube-Music-<ver>.exe,
/// so the main process's parent has another name and the capture takes its tree, as with Spotify. Measured 2026-12-29
/// with the portable 3.12.1 only. The wheel shows YouTube Music's name and logo (the service it plays).
pub static PEAR: Player = Player {
    key: "pear",
    name: "YouTube Music",
    session: "com.github.th-ch.youtube-music",
    session_exe: None,
    session_fn: None,
    sound: Sound::Exe("YouTube Music.exe"),
    volume_file: "vi_radio_pear_volume.txt",
    devices_file: "vi_radio_pear_devices.txt",
    icon: include_bytes!("../../assets/icon_youtubemusic.png"),
    all_artists: false,
    local_files: false,
    diagnostics: false,
    artist_album: false,
    browser: None,
};

/// Google Chrome: Spotify's web player or YouTube Music in one of its tabs (tabs.rs tells which). In Windows' media
/// controls as "Chrome": one entry for the whole browser, describing the tab that started playing last (a video started
/// in another tab takes it over). Every tab plays through one chrome.exe helper (its AudioService, a child of the main
/// chrome.exe), so the capture and the lowering take the whole browser: another tab's sound too. Measured 2026-12-29.
pub static CHROME: Player = Player {
    key: "chrome",
    name: "Chrome",
    session: "chrome",
    session_exe: None,
    session_fn: None,
    sound: Sound::Exe("chrome.exe"),
    volume_file: "vi_radio_chrome_volume.txt",
    devices_file: "vi_radio_chrome_devices.txt",
    icon: SPOTIFY_ICON,
    all_artists: false,
    local_files: false,
    diagnostics: false,
    artist_album: false,
    browser: Some(&CHROMIUM),
};

/// Microsoft Edge: as Chrome (Chromium), in Windows' media controls as "MSEdge", its sound from msedge.exe's AudioService
/// helper. Measured 2026-12-29.
pub static EDGE: Player = Player {
    key: "edge",
    name: "Edge",
    session: "msedge",
    session_exe: None,
    session_fn: None,
    sound: Sound::Exe("msedge.exe"),
    volume_file: "vi_radio_edge_volume.txt",
    devices_file: "vi_radio_edge_devices.txt",
    icon: SPOTIFY_ICON,
    all_artists: false,
    local_files: false,
    diagnostics: false,
    artist_album: false,
    browser: Some(&EDGE_TABS),
};

/// Firefox (any edition): in Windows' media controls under a code of its install folder (firefox_session), one entry for
/// the whole browser (it stayed on the music when a video started in another tab, 2026-12-29), with no album. Every
/// tab's sound comes from the main firefox.exe, so the capture and the lowering take the whole browser. Two Firefox
/// installs running at once are not told apart (the capture takes the first main firefox.exe).
pub static FIREFOX: Player = Player {
    key: "firefox",
    name: "Firefox",
    session: "",
    session_exe: None,
    session_fn: Some(firefox_session),
    sound: Sound::Exe("firefox.exe"),
    volume_file: "vi_radio_firefox_volume.txt",
    devices_file: "vi_radio_firefox_devices.txt",
    icon: SPOTIFY_ICON,
    all_artists: false,
    local_files: false,
    diagnostics: false,
    artist_album: false,
    browser: Some(&GECKO),
};

/// Every app the station can follow. `player = auto` (the default) follows the one played last (Picker); an app named
/// in vi_radio.toml is followed alone.
pub static PLAYERS: [&Player; COUNT] = [&SPOTIFY, &DEEZER, &SPOTIFAST, &APPLE_MUSIC, &PEAR, &CHROME, &EDGE, &FIREFOX];
/// How many apps there are (the size of the per-app arrays in Picker and link.rs).
pub const COUNT: usize = 8;
/// The faces a browser shows (indices into PLAYERS): Spotify's web player as Spotify, YouTube Music as Pear (whose
/// wheel name and logo are YouTube Music's).
pub const SPOTIFY_FACE: usize = 0;
pub const YOUTUBE_MUSIC_FACE: usize = 4;
/// The automatic choice's order where nothing else decides (indices into PLAYERS): Spotify, Spotifast, Apple Music,
/// Pear (YouTube Music), Deezer, then the browsers.
const AUTO_ORDER: [usize; COUNT] = [0, 2, 3, 4, 1, 5, 6, 7];

static ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// +1 at each switch: a capture belongs to the app followed when it started (beat.rs).
static GEN: AtomicU32 = AtomicU32::new(0);
/// `player = auto`: the link thread may switch the app (Picker).
static AUTO: AtomicBool = AtomicBool::new(false);

/// What the wheel shows for the followed app, its name and logo (an index into PLAYERS): the app's own, a browser's
/// site's (SPOTIFY_FACE or YOUTUBE_MUSIC_FACE; Spotify until tabs.rs sees one). Set with the app (set_active, init)
/// and by link.rs when a browser's site changes.
static FACE: AtomicUsize = AtomicUsize::new(0);

/// The app the station follows.
pub fn active() -> &'static Player { PLAYERS[index()] }
/// What the wheel shows for it: its name and logo (a browser: its site's).
pub fn face() -> &'static Player { PLAYERS[face_index()] }
pub fn face_index() -> usize { FACE.load(Ordering::SeqCst).min(PLAYERS.len() - 1) }
/// A browser's site (link.rs): the wheel shows that face from now on.
pub(crate) fn set_face(i: usize) { FACE.store(i.min(PLAYERS.len() - 1), Ordering::SeqCst); }
/// The face an app starts with: its own, or Spotify's for a browser.
fn own_face(i: usize) -> usize { if PLAYERS[i].browser.is_some() { SPOTIFY_FACE } else { i } }
/// Its index into PLAYERS.
pub fn index() -> usize { ACTIVE.load(Ordering::SeqCst).min(PLAYERS.len() - 1) }
/// Its name, for the log lines of the parts every app shares.
pub fn name() -> &'static str { active().name }
/// How many switches there have been (read it before active() to tie something to the app followed then).
pub fn gen() -> u32 { GEN.load(Ordering::SeqCst) }
/// `player = auto`: the station switches to the app played last.
pub fn auto() -> bool { AUTO.load(Ordering::Relaxed) }

/// The station follows another app from now on. inject.rs switch_player only: with the volume lock held and the feed
/// off, once the app left has its volume back (or its record stays for later, inject.rs restore_parked).
pub(crate) fn set_active(i: usize) {
    ACTIVE.store(i.min(PLAYERS.len() - 1), Ordering::SeqCst);
    FACE.store(own_face(i.min(PLAYERS.len() - 1)), Ordering::SeqCst);
    GEN.fetch_add(1, Ordering::SeqCst);
}

/// Start-up (lib.rs), before the station's name is written: `player` in vi_radio.toml. Auto starts with the first app of
/// AUTO_ORDER that runs (Spotify if none does); the link thread's first look switches at once to one that plays.
pub fn init(toml: &str) {
    let (i, auto, msg) = choose(crate::update::setting(toml, "player").as_deref());
    log(&msg);
    let i = if auto {
        let run = first_running(&processes());
        log(&format!("player: auto starts with {}{}", PLAYERS[run.unwrap_or(i)].name,
                     if run.is_some() { "" } else { " (none of the apps runs yet)" }));
        run.unwrap_or(i)
    } else { i };
    ACTIVE.store(i, Ordering::SeqCst);
    FACE.store(own_face(i), Ordering::SeqCst);
    AUTO.store(auto, Ordering::Relaxed);
}

/// The first app of AUTO_ORDER that runs. Never a browser: one runs nearly always; the station moves to it once it is
/// heard playing Spotify's web player or YouTube Music (link.rs pick).
fn first_running(procs: &[Proc]) -> Option<usize> {
    AUTO_ORDER.iter().copied().find(|&i| PLAYERS[i].browser.is_none() && PLAYERS[i].root_in(procs).is_some())
}

/// `player = auto` or not set, `player = "spotify"`: (index into PLAYERS, auto, the log line). A value that names no
/// app here counts as auto. Spaces (setting() drops them), `_` and `-` don't count: `apple_music`, `Apple Music` and
/// `apple-music` all name Apple Music.
fn choose(v: Option<&str>) -> (usize, bool, String) {
    let v: String = v.unwrap_or("").chars().filter(|c| *c != '_' && *c != '-').collect();
    let v = v.as_str();
    if let Some(i) = PLAYERS.iter().position(|p| p.key == v) {
        return (i, false, format!("player: {} only (player = {v} in vi_radio.toml)", PLAYERS[i].name));
    }
    let names: Vec<&str> = AUTO_ORDER.iter().map(|&i| PLAYERS[i].name).collect();
    let auto = format!("the app played last: {}", names.join(", "));
    match v {
        "" | "auto" => (0, true, format!("player: auto ({auto})")),
        _ => {
            let known: Vec<&str> = PLAYERS.iter().map(|p| p.key).collect();
            (0, true, format!("player: `{v}` in vi_radio.toml is not an app this version knows ({}); auto ({auto})", known.join(", ")))
        }
    }
}

// ---- player = auto: which app the station follows ----

/// What the link thread saw of one app at a tick.
#[derive(Clone, Copy, Default, Debug)]
pub struct Seen {
    /// in Windows' media controls now
    pub present: bool,
    /// its media session says Playing
    pub playing: bool,
    /// it says Paused, Stopped or Closed (Opened and Changing say neither: a song change)
    pub stopped: bool,
    /// its audio sessions have sound (inject.rs level_of); only looked at for an app other than the followed one that
    /// says Playing
    pub sounding: bool,
}

/// Gone from the media controls this long at most, an app still counts as playing: Deezer leaves them for about a
/// second at each song change (link.rs SESSION_GAP, the same 3 s).
const GAP: Duration = Duration::from_secs(3);
/// Another app must win for this long, at two looks or more, before the station switches to it.
const CONFIRM: Duration = Duration::from_secs(1);

/// `player = auto`: which app the station follows. The app started last wins. The followed one keeps the station while
/// it plays (also through a short gap in the media controls); another takes it over by playing, heard on this PC, since
/// later than the followed one started (or with the followed one not playing). For an app other than the followed one,
/// "since" is when it was last heard starting: one that plays without being heard here for longer than GAP (a remote
/// of another device, Spotify Connect) starts anew once its sound is here (playback moved back to it). An app that is
/// paused or stopped never takes the station from a followed app that is still in the media controls (the station's own
/// pause when the player tunes away must not hand it to another paused app). Once the followed app has been gone from
/// them for longer than GAP (closed), the app playing, else the first open one of AUTO_ORDER, takes it at once (the plan:
/// one app running is picked at once). Otherwise a switch needs the same winner for CONFIRM; the first look (game
/// start, nothing lowered yet) switches at once.
pub struct Picker {
    since: [Option<Instant>; COUNT],      // playing (heard) since; cleared when paused or stopped, unheard or gone longer than GAP
    seen_at: [Option<Instant>; COUNT],    // last seen playing or between songs
    heard_at: [Option<Instant>; COUNT],   // last seen playing and heard (the followed app: playing)
    present_at: [Option<Instant>; COUNT], // last seen in the media controls
    started: Option<Instant>,         // the first look
    pending: Option<(usize, Instant, u32)>,
    first: bool,
    other_live: bool,
}

impl Picker {
    pub fn new() -> Self {
        Picker { since: [None; COUNT], seen_at: [None; COUNT], heard_at: [None; COUNT], present_at: [None; COUNT], started: None, pending: None,
                 first: true, other_live: false }
    }

    /// The app to switch to now, if any. `cur`: the followed app (index into PLAYERS).
    pub fn decide(&mut self, now: Instant, seen: &[Seen; COUNT], cur: usize) -> Option<usize> {
        let start = *self.started.get_or_insert(now);
        let gone = |t: Option<Instant>| t.map_or(true, |t| now.saturating_duration_since(t) > GAP);
        for (i, s) in seen.iter().enumerate() {
            if s.present { self.present_at[i] = Some(now); }
            // the followed app counts as heard while it plays (lowered, the meter can't tell it from silence)
            if s.playing && (i == cur || s.sounding) {
                self.since[i].get_or_insert(now);
                self.seen_at[i] = Some(now);
                self.heard_at[i] = Some(now);
            } else if s.playing {
                // playing, not heard here: its start ends after GAP of that
                self.seen_at[i] = Some(now);
                if gone(self.heard_at[i]) { self.since[i] = None; }
            }
            else if s.present && s.stopped { self.since[i] = None; }
            else if s.present { self.seen_at[i] = Some(now); } // between songs: keeps when it started
            else if gone(self.seen_at[i]) { self.since[i] = None; }
        }
        let since = self.since;
        let live: [bool; COUNT] = std::array::from_fn(|i| since[i].is_some() && (i == cur || (seen[i].playing && seen[i].sounding)));
        let rank = |i: usize| AUTO_ORDER.iter().position(|&k| k == i).unwrap_or(AUTO_ORDER.len());
        // newest start; then the followed app; then AUTO_ORDER
        let best = (0..COUNT).filter(|&i| live[i]).max_by(|&a, &b| since[a].cmp(&since[b])
            .then((a == cur).cmp(&(b == cur))).then(rank(b).cmp(&rank(a))));
        self.other_live = (0..COUNT).any(|i| i != cur && live[i]);
        let first = std::mem::replace(&mut self.first, false);
        let pick = best.filter(|&j| j != cur);
        // the followed app gone from the media controls for longer than GAP (from the first look at the latest)
        if !seen[cur].present && gone(self.present_at[cur].or(Some(start))) {
            if let Some(j) = pick.or_else(|| AUTO_ORDER.iter().copied().find(|&i| i != cur && seen[i].present)) {
                self.pending = None;
                return Some(j);
            }
        }
        let Some(j) = pick else { self.pending = None; return None };
        if first { self.pending = None; return Some(j); }
        match self.pending {
            Some((k, t0, n)) if k == j => {
                if n + 1 >= 2 && now.saturating_duration_since(t0) >= CONFIRM { self.pending = None; return Some(j); }
                self.pending = Some((k, t0, n + 1));
            }
            _ => self.pending = Some((j, now, 1)),
        }
        None
    }

    /// At the last look another app played and was heard: the station does not resume the followed one meanwhile (it
    /// would win back the station by starting anew).
    pub fn other_live(&self) -> bool { self.other_live }

    /// The app about to take the station: it won the last look and waits out CONFIRM (link.rs lowers it early). None once
    /// the followed app wins again, the winner is not heard, or the station switched.
    pub fn pending(&self) -> Option<usize> { self.pending.map(|(k, _, _)| k) }

    /// The station has switched (link.rs): nothing pending.
    pub fn switched(&mut self) { self.pending = None; self.other_live = false; }

    /// When app `i` started playing (heard), as the picker counts it (for the log).
    pub fn since(&self, i: usize) -> Option<Instant> { self.since.get(i).copied().flatten() }
}

/// One process: id, parent's id, exe name.
pub struct Proc { pub pid: u32, pub parent: u32, pub exe: String }

/// Every process now (a Toolhelp snapshot); empty if the snapshot fails.
pub fn processes() -> Vec<Proc> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap as isize == -1 { return out; }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut e) != 0;
        while ok {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            out.push(Proc { pid: e.th32ProcessID, parent: e.th32ParentProcessID, exe: String::from_utf16_lossy(&e.szExeFile[..n]) });
            ok = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    out
}

/// An open process: while it is held its id can't be given to another process.
struct Held(windows_sys::Win32::Foundation::HANDLE);
impl Drop for Held { fn drop(&mut self) { unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0); } } }

/// A process opened and held, when it started (FILETIME; 0 = unknown) and its parent's id as the process itself records
/// it (a snapshot's entry may describe an earlier process that had the id). None: gone, or not readable.
fn open_held(pid: u32) -> Option<(Held, u64, u32)> {
    use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_BASIC_INFORMATION,
                                                PROCESS_QUERY_LIMITED_INFORMATION};
    if pid == 0 { return None; }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() { return None; }
        let held = Held(h);
        let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (z, z, z, z);
        let t = if GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) != 0 { (c.dwHighDateTime as u64) << 32 | c.dwLowDateTime as u64 }
                else { 0 };
        let mut info: PROCESS_BASIC_INFORMATION = std::mem::zeroed();
        let mut n = 0u32;
        let st = NtQueryInformationProcess(h, ProcessBasicInformation, &mut info as *mut _ as *mut core::ffi::c_void,
                                           std::mem::size_of::<PROCESS_BASIC_INFORMATION>() as u32, &mut n);
        if st < 0 { return None; }
        Some((held, t, info.InheritedFromUniqueProcessId as u32))
    }
}

/// `roots` and the processes they started, and so on down (Sound::Tree; from PR #17). `open`: a process held open, its
/// start (0 = unknown) and its own record of its parent. Each one taken stays held until the walk ends, so the id a child
/// names as its parent is that process's and no later one's. A child counts only if the process itself names that parent
/// (a snapshot entry whose process ended and whose id went to another doesn't) and it started no earlier than the parent
/// (an older process whose parent had the id before), both starts known.
fn with_descendants<H>(procs: &[Proc], roots: &[u32], open: impl Fn(u32) -> Option<(H, u64, u32)>) -> Vec<u32> {
    let mut held: Vec<H> = Vec::new();
    let mut out: Vec<(u32, u64)> = Vec::new();
    for &r in roots {
        // lowered by its name whatever happens; its children only if it is open and its start known
        match open(r) { Some((h, t, _)) => { held.push(h); out.push((r, t)); } None => out.push((r, 0)) }
    }
    let mut i = 0;
    while i < out.len() {
        let (parent, born) = out[i];
        i += 1;
        if born == 0 { continue; } // when the parent started is unknown, none of its children can be told apart
        for p in procs.iter().filter(|p| p.parent == parent && p.pid != 0 && p.pid != parent) {
            if out.iter().any(|o| o.0 == p.pid) { continue; }
            let Some((h, t, own_parent)) = open(p.pid) else { continue };
            if own_parent == parent && t != 0 && t >= born { held.push(h); out.push((p.pid, t)); }
        }
    }
    drop(held);
    out.into_iter().map(|o| o.0).collect()
}

impl Player {
    /// A media session's app id is this app's. An id that is a path (an app outside the Store, Spotifast's) counts by
    /// its file name only, so a folder in it (named after the user, say) can't make it another app's.
    pub fn is_session(&self, app_id: &str) -> bool {
        let file = app_id.rsplit(['\\', '/']).next().unwrap_or(app_id);
        (!self.session.is_empty() && file.to_lowercase().contains(self.session))
            || self.session_exe.is_some_and(|exe| file.eq_ignore_ascii_case(exe))
            || self.session_fn.is_some_and(|f| f(app_id))
    }

    /// The processes whose audio sessions are lowered while the station plays it.
    pub fn lowered_in(&self, procs: &[Proc]) -> Vec<u32> { self.lowered_with(procs, open_held) }

    fn lowered_with<H>(&self, procs: &[Proc], open: impl Fn(u32) -> Option<(H, u64, u32)>) -> Vec<u32> {
        match self.sound {
            Sound::Exe(exe) => named(procs, exe),
            Sound::Tree(exe) => with_descendants(procs, &named(procs, exe), open),
        }
    }

    /// The process whose tree the capture takes.
    pub fn root_in(&self, procs: &[Proc]) -> Option<u32> {
        match self.sound {
            Sound::Exe(exe) | Sound::Tree(exe) => {
                let mine: Vec<&Proc> = procs.iter().filter(|p| p.exe.eq_ignore_ascii_case(exe)).collect();
                mine.iter().find(|p| !mine.iter().any(|q| q.pid == p.parent)).map(|p| p.pid)
            }
        }
    }

    pub fn pids(&self) -> Vec<u32> { self.lowered_in(&processes()) }
    pub fn root(&self) -> Option<u32> { self.root_in(&processes()) }
}

/// The processes with this exe name (any case).
fn named(procs: &[Proc], exe: &str) -> Vec<u32> { procs.iter().filter(|p| p.exe.eq_ignore_ascii_case(exe)).map(|p| p.pid).collect() }

/// Firefox's media session: its app id is a code of Firefox's install folder (16 hex digits, CityHash), which Firefox
/// keeps in the registry as folder -> code under Software\Mozilla\Firefox\TaskBarIDs (HKLM and HKCU; seen 2026-12-29
/// for Firefox and Firefox Developer Edition). Read again at most once a minute (an install or update meanwhile).
fn firefox_session(app_id: &str) -> bool {
    if !firefox_like(app_id) { return false; }
    static IDS: std::sync::Mutex<Option<(Instant, Vec<String>)>> = std::sync::Mutex::new(None);
    let Ok(mut ids) = IDS.lock() else { return false };
    if ids.as_ref().map_or(true, |(t, _)| t.elapsed() >= Duration::from_secs(60)) {
        *ids = Some((Instant::now(), unsafe { firefox_ids() }));
    }
    ids.as_ref().is_some_and(|(_, v)| v.iter().any(|c| c.eq_ignore_ascii_case(app_id)))
}

/// Written like Firefox's media session id: 16 hex digits.
fn firefox_like(app_id: &str) -> bool { app_id.len() == 16 && app_id.bytes().all(|b| b.is_ascii_hexdigit()) }

/// The codes under every TaskBarIDs key there is (values: install folder -> code).
unsafe fn firefox_ids() -> Vec<String> {
    use windows_sys::Win32::System::Registry::*;
    let mut out = Vec::new();
    for (root, key) in [(HKEY_CURRENT_USER, "Software\\Mozilla\\Firefox\\TaskBarIDs"), (HKEY_LOCAL_MACHINE, "Software\\Mozilla\\Firefox\\TaskBarIDs"),
                        (HKEY_LOCAL_MACHINE, "Software\\WOW6432Node\\Mozilla\\Firefox\\TaskBarIDs")] {
        let wide: Vec<u16> = key.encode_utf16().chain(Some(0)).collect();
        let mut h: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(root, wide.as_ptr(), 0, KEY_READ, &mut h) != 0 { continue; }
        for i in 0..1024 {
            let (mut name, mut data) = ([0u16; 512], [0u16; 64]);
            let (mut nlen, mut dlen, mut ty) = (name.len() as u32, (data.len() * 2) as u32, 0u32);
            let r = RegEnumValueW(h, i, name.as_mut_ptr(), &mut nlen, std::ptr::null_mut(), &mut ty, data.as_mut_ptr() as *mut u8, &mut dlen);
            if r == 259 /* ERROR_NO_MORE_ITEMS */ { break; }
            if r != 0 || ty != REG_SZ { continue; } // a value too long for these buffers is no code
            let n = (dlen as usize / 2).min(data.len());
            let code = String::from_utf16_lossy(&data[..n]).trim_end_matches('\0').to_string();
            if !out.contains(&code) { out.push(code); }
        }
        RegCloseKey(h);
    }
    out
}

// ---- which apps testers have, and which processes make their sound (logging only) ----

/// At most this many lines of it in one run.
const APPS_LINES: usize = 24;
/// After an app is first seen playing, its processes making sound are looked at this much later: its audio session
/// starts a moment after the media controls say Playing.
const SOUND_LOOK: std::time::Duration = std::time::Duration::from_secs(2);
/// How often the media sessions are looked at for it.
const LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// Every app in Windows' media controls, logged once, and once more a moment after it first plays: the processes making
/// sound then, with their parents and Store packages. That is what a player entry needs (its app id, the processes of
/// its sound rule), from testers' logs, for apps that can't be installed here. Changes nothing. No song of another app is
/// logged; an app id that is a path goes through log_path (it can hold the user's name).
pub struct Apps { seen: Vec<String>, played: Vec<String>, due: Vec<(String, std::time::Instant)>, lines: usize,
                  next: Option<std::time::Instant> }

#[derive(Debug, PartialEq)]
enum AppEvent { New(String), Sound(String), Full }

impl Apps {
    pub fn new() -> Self { Apps { seen: Vec::new(), played: Vec::new(), due: Vec::new(), lines: 0, next: None } }

    /// `now`: this tick's media sessions (app id, playing; playing is only asked for while it matters: not seen playing
    /// yet, or its sound due; else false).
    fn step(&mut self, now: &[(String, bool)], t: std::time::Instant) -> Vec<AppEvent> {
        let mut out = Vec::new();
        for (id, playing) in now {
            if !self.seen.contains(id) { self.seen.push(id.clone()); out.push(AppEvent::New(id.clone())); }
            if *playing && !self.played.contains(id) { self.played.push(id.clone()); self.due.push((id.clone(), t + SOUND_LOOK)); }
        }
        let (ready, wait): (Vec<_>, Vec<_>) = self.due.drain(..).partition(|(_, at)| t >= *at);
        self.due = wait;
        for (id, _) in ready {
            // still playing then: its sound is looked at. Stopped meanwhile (the station pauses a Spotify that played when
            // the game started) or gone: looked at again the next time it plays
            if now.iter().any(|(i, p)| *i == id && *p) { out.push(AppEvent::Sound(id)); } else { self.played.retain(|p| *p != id); }
        }
        // bounded: the line that says so is the last
        if self.lines >= APPS_LINES { return Vec::new(); }
        let room = APPS_LINES - self.lines;
        if out.len() >= room { out.truncate(room - 1); out.push(AppEvent::Full); }
        self.lines += out.len();
        out
    }

    /// The link thread (COM is up on it), after its tick (link.rs run), every LOOK_EVERY at most. Errors only skip a
    /// session, or this look.
    pub fn look(&mut self, mgr: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager) {
        use windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status;
        let t = std::time::Instant::now();
        if self.lines >= APPS_LINES || self.next.is_some_and(|n| t < n) { return; }
        self.next = Some(t + LOOK_EVERY);
        let Ok(sessions) = mgr.GetSessions() else { return };
        let mut now = Vec::new();
        for i in 0..sessions.Size().unwrap_or(0) {
            let Ok(s) = sessions.GetAt(i) else { continue };
            let Ok(id) = s.SourceAppUserModelId().map(|h| h.to_string()) else { continue };
            // its play state only until it was seen playing once
            let playing = (!self.played.contains(&id) || self.due.iter().any(|(d, _)| *d == id))
                && s.GetPlaybackInfo().and_then(|p| p.PlaybackStatus()).map_or(false, |st| st == Status::Playing);
            now.push((id, playing));
        }
        for e in self.step(&now, t) {
            match e {
                AppEvent::New(id) => log(&format!("player: in Windows' media controls: {} ({}){}", shown(&id), kind(&id),
                    if active().is_session(&id) { "; the station follows it" } else { "" })),
                AppEvent::Sound(id) => log(&format!("player: {} started playing; processes making sound {} s later: {}",
                    shown(&id), SOUND_LOOK.as_secs(), sounding(&id))),
                AppEvent::Full => log(&format!("player: {APPS_LINES} lines about media sessions in this run; no more")),
            }
        }
    }
}

/// An app id as the log shows it: a path without the user's name.
fn shown(id: &str) -> String {
    if id.contains(['\\', '/', ':']) { crate::log_path(std::path::Path::new(id)) } else { id.to_string() }
}

/// What kind of app id it is (how a player entry would find its sound).
fn kind(id: &str) -> String {
    match id.split_once('!') {
        Some((family, _)) if !family.is_empty() && !id.contains(['\\', '/']) => format!("Store app, package {family}"),
        _ if id.to_ascii_lowercase().ends_with(".exe") && !id.contains(['\\', '/']) => "exe name".into(),
        _ if id.contains(['\\', '/']) => "path".into(),
        _ => "app name".into(),
    }
}

/// The processes with an audio session making sound now, each with its parent and Store package; for the app the
/// station follows, also what its sound rule picks.
fn sounding(id: &str) -> String {
    let procs = processes();
    let exe = |pid: u32| procs.iter().find(|p| p.pid == pid).map_or("?", |p| p.exe.as_str());
    let mut list: Vec<String> = unsafe { sounding_pids() }.into_iter().map(|pid| {
        let parent = procs.iter().find(|p| p.pid == pid).map_or(0, |p| p.parent);
        let pkg = package_of(pid).map(|f| format!(", package {f}")).unwrap_or_default();
        format!("{} (pid {pid}, parent {}{pkg})", exe(pid), exe(parent))
    }).collect();
    if list.is_empty() { list.push("none".into()); }
    let mut s = list.join(", ");
    let p = active();
    if p.is_session(id) {
        let low = p.lowered_in(&procs);
        s += &format!("; {}'s rule lowers {} process(es) and captures the tree of {}", p.name, low.len(),
            p.root_in(&procs).map_or("none".to_string(), |r| format!("{} (pid {r})", exe(r))));
    }
    s
}

/// Processes with an audio session in the active state (making sound), on any output device.
unsafe fn sounding_pids() -> Vec<u32> {
    use windows::core::Interface;
    use windows::Win32::Media::Audio::*;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
    let mut out = Vec::new();
    let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return out };
    let Ok(col) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return out };
    for i in 0..col.GetCount().unwrap_or(0) {
        let Ok(dev) = col.Item(i) else { continue };
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
        let Ok(se) = mgr.GetSessionEnumerator() else { continue };
        for j in 0..se.GetCount().unwrap_or(0) {
            let Ok(c) = se.GetSession(j) else { continue };
            if c.GetState().map_or(true, |st| st != AudioSessionStateActive) { continue; }
            let Ok(c2) = c.cast::<IAudioSessionControl2>() else { continue };
            let pid = c2.GetProcessId().unwrap_or(0);
            if pid != 0 && !out.contains(&pid) { out.push(pid); }
        }
    }
    out
}

/// A process's Store package family (None: not a packaged app, or not readable).
fn package_of(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS};
    use windows_sys::Win32::Storage::Packaging::Appx::GetPackageFamilyName;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() { return None; }
        let mut buf = [0u16; 256];
        let mut n = buf.len() as u32;
        let r = GetPackageFamilyName(h, &mut n, buf.as_mut_ptr());
        CloseHandle(h);
        // n counts the terminating zero
        (r == ERROR_SUCCESS && n > 1 && n as usize <= buf.len()).then(|| String::from_utf16_lossy(&buf[..n as usize - 1]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn p(pid: u32, parent: u32, exe: &str) -> Proc { Proc { pid, parent, exe: exe.into() } }

    #[test]
    fn setting() {
        let pick = |toml: &str| choose(crate::update::setting(toml, "player").as_deref());
        assert_eq!((pick("").0, pick("").1), (0, true));
        assert_eq!(pick("").2, "player: auto (the app played last: Spotify, Spotifast, Apple Music, YouTube Music, Deezer, Chrome, Edge, Firefox)");
        assert!(pick("player = auto").1 && pick("player = auto").2.starts_with("player: auto"));
        // bare, quoted (as the roadmap writes it), any case and spacing, comments: Spotify by name
        for t in ["player = spotify", "player = \"spotify\"", "player='Spotify'", "  PLAYER=SPOTIFY # mine"] {
            assert_eq!(pick(t), (0, false, "player: Spotify only (player = spotify in vi_radio.toml)".to_string()), "{t}");
        }
        // Deezer by name only
        for t in ["player = deezer", "player = \"deezer\"", "PLAYER = Deezer # testing"] {
            assert_eq!(pick(t), (1, false, "player: Deezer only (player = deezer in vi_radio.toml)".to_string()), "{t}");
        }
        assert_eq!(pick("player = spotifast"), (2, false, "player: Spotifast only (player = spotifast in vi_radio.toml)".to_string()));
        // an app this version does not have: auto, and the log says so
        let (i, auto, msg) = pick("player = \"tidal\"");
        assert_eq!((i, auto), (0, true));
        assert!(msg.contains("`tidal`") && msg.contains("(spotify, deezer, spotifast, applemusic, pear, chrome, edge, firefox)") && msg.contains("auto (the app played last"), "{msg}");
        // Apple Music, however it is written
        for t in ["player = applemusic", "player = apple_music", "player = \"Apple Music\"", "player = apple-music", "PLAYER='Apple_Music'"] {
            assert_eq!(pick(t), (3, false, "player: Apple Music only (player = applemusic in vi_radio.toml)".to_string()), "{t}");
        }
        // Pear Desktop by its own name (the wheel says YouTube Music)
        for t in ["player = pear", "PLAYER = \"Pear\""] {
            assert_eq!(pick(t), (4, false, "player: YouTube Music only (player = pear in vi_radio.toml)".to_string()), "{t}");
        }
        // the browsers by their own names (the wheel shows the site they play)
        assert_eq!(pick("player = chrome"), (5, false, "player: Chrome only (player = chrome in vi_radio.toml)".to_string()));
        assert_eq!(pick("player = \"Edge\""), (6, false, "player: Edge only (player = edge in vi_radio.toml)".to_string()));
        assert_eq!(pick("player = firefox"), (7, false, "player: Firefox only (player = firefox in vi_radio.toml)".to_string()));
        assert_eq!(pick("# player = spotify").2, pick("").2);
        assert_eq!(pick("player = deezer\nplayer = spotify").0, 0);
    }

    // Picker: indices into PLAYERS (0 Spotify, 1 Deezer, 2 Spotifast, 3 Apple Music, 4 Pear)
    fn seen(v: &[(usize, &str)]) -> [Seen; COUNT] {
        let mut s = [Seen::default(); COUNT];
        for &(i, what) in v {
            s[i] = match what {
                "playing" => Seen { present: true, playing: true, stopped: false, sounding: true },
                "unheard" => Seen { present: true, playing: true, stopped: false, sounding: false },
                "paused" => Seen { present: true, playing: false, stopped: true, sounding: false },
                "changing" => Seen { present: true, playing: false, stopped: false, sounding: false },
                _ => unreachable!(),
            };
        }
        s
    }
    fn at(t0: Instant, ms: u64) -> Instant { t0 + Duration::from_millis(ms) }

    #[test]
    fn picker_first_look_switches_at_once_to_the_one_playing() {
        let t0 = Instant::now();
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "paused"), (1, "playing")]), 0), Some(1));
        // both playing at the first look: the followed one keeps it
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "playing"), (1, "playing")]), 0), None);
        assert!(p.other_live());
        assert_eq!(p.decide(at(t0, 5000), &seen(&[(0, "playing"), (1, "playing")]), 0), None);
        // nothing plays: stay
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "paused"), (1, "paused"), (3, "changing")]), 0), None);
    }

    #[test]
    fn picker_another_app_started_later_takes_over_after_a_second() {
        let t0 = Instant::now();
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "playing")]), 0), None);
        let both = seen(&[(0, "playing"), (1, "playing")]);
        assert_eq!(p.decide(at(t0, 10_000), &both, 0), None); // first win
        assert_eq!(p.decide(at(t0, 10_250), &both, 0), None); // two looks, not a second yet
        assert_eq!(p.decide(at(t0, 10_750), &both, 0), None);
        assert_eq!(p.decide(at(t0, 11_000), &both, 0), Some(1));
        // and back: Spotify paused by the switch, then played again
        p.switched();
        assert_eq!(p.decide(at(t0, 11_250), &seen(&[(0, "paused"), (1, "playing")]), 1), None);
        assert!(!p.other_live());
        let back = seen(&[(0, "playing"), (1, "playing")]);
        assert_eq!(p.decide(at(t0, 20_000), &back, 1), None);
        assert!(p.other_live());
        assert_eq!(p.decide(at(t0, 21_000), &back, 1), Some(0));
    }

    #[test]
    fn picker_every_app_can_take_over_and_be_taken_from() {
        // each app in PLAYERS, the last one too (a range that stops short of it: Codex, 2026-12-29), takes the station
        // from Spotify and gives it back, and counts as another one live while it plays
        for k in 1..COUNT {
            let t0 = Instant::now();
            let mut p = Picker::new();
            assert_eq!(p.decide(t0, &seen(&[(0, "playing")]), 0), None, "{k}");
            let both = seen(&[(0, "playing"), (k, "playing")]);
            assert_eq!(p.decide(at(t0, 10_000), &both, 0), None, "{k}");
            assert!(p.other_live(), "{k}");
            assert_eq!(p.decide(at(t0, 11_000), &both, 0), Some(k), "{k}");
            // Spotify paused by the switch, then played again
            p.switched();
            assert_eq!(p.decide(at(t0, 11_250), &seen(&[(0, "paused"), (k, "playing")]), k), None, "{k}");
            assert!(!p.other_live(), "{k}");
            assert_eq!(p.decide(at(t0, 20_000), &both, k), None, "{k}");
            assert!(p.other_live(), "{k}");
            assert_eq!(p.decide(at(t0, 21_000), &both, k), Some(0), "{k}");
        }
    }

    #[test]
    fn picker_a_browser_takes_over_from_its_music_start() {
        // a browser playing only a video counts as paused (link.rs browser_playing): minutes of it change nothing; its
        // music tab started, it takes the station a second later, counted from the music's start
        let t0 = Instant::now();
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "playing"), (5, "paused")]), 0), None);
        for s in (10..180).step_by(10) {
            assert_eq!(p.decide(at(t0, s * 1000), &seen(&[(0, "playing"), (5, "paused")]), 0), None);
            assert!(!p.other_live() && p.pending().is_none());
        }
        let both = seen(&[(0, "playing"), (5, "playing")]);
        assert_eq!(p.decide(at(t0, 180_000), &both, 0), None);
        assert_eq!(p.decide(at(t0, 180_500), &both, 0), None);
        assert_eq!(p.decide(at(t0, 181_000), &both, 0), Some(5));
        p.switched();
        // its music paused, the video playing on (paused for the station): Spotify played again takes it back
        assert_eq!(p.decide(at(t0, 181_250), &seen(&[(0, "paused"), (5, "playing")]), 5), None);
        assert_eq!(p.decide(at(t0, 200_000), &seen(&[(0, "playing"), (5, "paused")]), 5), None);
        assert_eq!(p.decide(at(t0, 201_000), &seen(&[(0, "playing"), (5, "paused")]), 5), Some(0));
    }

    #[test]
    fn picker_pending_is_the_app_about_to_take_over() {
        let t0 = Instant::now();
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "playing")]), 0), None);
        assert_eq!(p.pending(), None);
        let both = seen(&[(0, "playing"), (3, "playing")]);
        assert_eq!(p.decide(at(t0, 10_000), &both, 0), None);
        assert_eq!(p.pending(), Some(3)); // heard: lowered early from here
        assert_eq!(p.decide(at(t0, 10_250), &both, 0), None);
        assert_eq!(p.pending(), Some(3));
        // it stops: nothing about to take over (its volume goes back)
        assert_eq!(p.decide(at(t0, 10_500), &seen(&[(0, "playing"), (3, "paused")]), 0), None);
        assert_eq!(p.pending(), None);
        // started again and kept on: pending until the switch, then nothing
        assert_eq!(p.decide(at(t0, 20_000), &both, 0), None);
        assert_eq!(p.pending(), Some(3));
        assert_eq!(p.decide(at(t0, 21_000), &both, 0), Some(3));
        p.switched();
        assert_eq!(p.pending(), None);
        // not heard (another device), it is never about to take over
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "playing")]), 0), None);
        assert_eq!(p.decide(at(t0, 10_000), &seen(&[(0, "playing"), (3, "unheard")]), 0), None);
        assert_eq!(p.pending(), None);
    }

    #[test]
    fn picker_one_look_is_not_a_switch() {
        let t0 = Instant::now();
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "playing")]), 0), None);
        assert_eq!(p.decide(at(t0, 10_000), &seen(&[(0, "playing"), (1, "playing")]), 0), None);
        // the second look, a second after the first: switch
        assert_eq!(p.decide(at(t0, 11_000), &seen(&[(0, "playing"), (1, "playing")]), 0), Some(1));
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "playing")]), 0), None);
        assert_eq!(p.decide(at(t0, 10_000), &seen(&[(0, "playing"), (1, "playing")]), 0), None);
        // the winner stops for a look: the wait starts again
        assert_eq!(p.decide(at(t0, 10_500), &seen(&[(0, "playing"), (1, "paused")]), 0), None);
        assert_eq!(p.decide(at(t0, 11_000), &seen(&[(0, "playing"), (1, "playing")]), 0), None);
        assert_eq!(p.decide(at(t0, 11_500), &seen(&[(0, "playing"), (1, "playing")]), 0), None);
        assert_eq!(p.decide(at(t0, 12_000), &seen(&[(0, "playing"), (1, "playing")]), 0), Some(1));
    }

    #[test]
    fn picker_an_app_not_heard_does_not_take_over() {
        // Playing in the media controls but no sound on this PC (a remote of another device, a stalled stream)
        let t0 = Instant::now();
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "playing")]), 0), None);
        for ms in [5000, 5250, 6000, 9000] {
            assert_eq!(p.decide(at(t0, ms), &seen(&[(0, "playing"), (1, "unheard")]), 0), None);
            assert!(!p.other_live());
        }
        // the followed app counts without being heard (lowered, it may be all but silent)
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "unheard"), (1, "paused")]), 0), None);
    }

    #[test]
    fn picker_paused_apps_never_take_the_station() {
        // the station paused Spotify (the player tuned away); Deezer is open but paused
        let t0 = Instant::now();
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "playing"), (1, "paused")]), 0), None);
        for ms in [1000, 2000, 5000, 60_000] {
            assert_eq!(p.decide(at(t0, ms), &seen(&[(0, "paused"), (1, "paused")]), 0), None);
        }
        // until it plays
        assert_eq!(p.decide(at(t0, 90_000), &seen(&[(0, "paused"), (1, "playing")]), 0), None);
        assert_eq!(p.decide(at(t0, 91_000), &seen(&[(0, "paused"), (1, "playing")]), 0), Some(1));
    }

    #[test]
    fn picker_a_followed_app_gone_hands_the_station_to_an_open_one() {
        let t0 = Instant::now();
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "paused"), (1, "paused")]), 0), None);
        // Spotify closed: within the gap nothing happens (Deezer leaves the media controls for a second at song changes)
        assert_eq!(p.decide(at(t0, 1000), &seen(&[(1, "paused")]), 0), None);
        assert_eq!(p.decide(at(t0, 3000), &seen(&[(1, "paused")]), 0), None);
        // past it, the open app at once, playing or not
        assert_eq!(p.decide(at(t0, 3250), &seen(&[(1, "paused")]), 0), Some(1));
        // the one playing first, else AUTO_ORDER (Spotifast before Deezer)
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "paused"), (1, "paused"), (2, "paused")]), 0), None);
        assert_eq!(p.decide(at(t0, 4000), &seen(&[(1, "paused"), (2, "paused")]), 0), Some(2));
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "paused"), (1, "paused"), (2, "paused")]), 0), None);
        assert_eq!(p.decide(at(t0, 4000), &seen(&[(1, "playing"), (2, "paused")]), 0), Some(1));
        // not in the media controls at the first look (Spotify running, its session not there yet): the gap from then
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(3, "paused")]), 0), None);
        assert_eq!(p.decide(at(t0, 3500), &seen(&[(3, "paused")]), 0), Some(3));
        // nothing open: stay
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[]), 0), None);
        assert_eq!(p.decide(at(t0, 10_000), &seen(&[]), 0), None);
    }

    #[test]
    fn picker_an_app_playing_elsewhere_does_not_take_the_station() {
        // Spotifast with Spotify open plays through Spotify (measured 2026-12-27): its session shows Spotify's song as
        // playing, without a stream or sound of its own
        let t0 = Instant::now();
        let mut p = Picker::new();
        for ms in [0, 1000, 2000, 5000, 60_000] {
            assert_eq!(p.decide(at(t0, ms), &seen(&[(0, "playing"), (2, "unheard")]), 0), None);
        }
        // a remote (playing on another device) whose sound comes here after GAP unheard starts anew
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(1, "playing"), (0, "playing")]), 1), None); // both heard at the first look
        for ms in [1000, 2000, 3000, 3500] {
            assert_eq!(p.decide(at(t0, ms), &seen(&[(1, "playing"), (0, "unheard")]), 1), None);
        }
        assert_eq!(p.decide(at(t0, 10_000), &seen(&[(1, "playing"), (0, "playing")]), 1), None);
        assert_eq!(p.decide(at(t0, 11_000), &seen(&[(1, "playing"), (0, "playing")]), 1), Some(0));
        // an app heard all along but started before the followed one: no
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "paused"), (1, "playing")]), 0), Some(1));
        p.switched();
        assert_eq!(p.decide(at(t0, 1000), &seen(&[(0, "playing"), (1, "playing")]), 1), None); // Spotify started later: yes
        assert_eq!(p.decide(at(t0, 2000), &seen(&[(0, "playing"), (1, "playing")]), 1), Some(0));
        p.switched();
        // Deezer, heard all along (not paused: not the station's), keeps its old start: no flapping back
        for ms in [2250, 3000, 5000, 9000] {
            assert_eq!(p.decide(at(t0, ms), &seen(&[(0, "playing"), (1, "playing")]), 0), None);
        }
    }

    #[test]
    fn picker_keeps_the_app_through_a_song_change() {
        // Deezer followed, gone from the media controls for a second at a song change; Spotify open
        let t0 = Instant::now();
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(1, "playing"), (0, "paused")]), 1), None);
        // Spotify started earlier than Deezer and playing all along on the PC: older, so no
        let mut p2 = Picker::new();
        assert_eq!(p2.decide(t0, &seen(&[(1, "playing"), (0, "playing")]), 1), None);
        for ms in [1000, 1250, 1500, 1750, 2000, 2500, 3000] {
            assert_eq!(p.decide(at(t0, ms), &seen(&[(0, "paused")]), 1), None);
            assert_eq!(p2.decide(at(t0, ms), &seen(&[(0, "playing")]), 1), None);
        }
        // back, between songs for a look, then playing
        assert_eq!(p2.decide(at(t0, 3250), &seen(&[(1, "changing"), (0, "playing")]), 1), None);
        assert_eq!(p2.decide(at(t0, 3500), &seen(&[(1, "playing"), (0, "playing")]), 1), None);
        assert_eq!(p2.decide(at(t0, 9000), &seen(&[(1, "playing"), (0, "playing")]), 1), None);
        // gone for longer than the gap: closed, so Spotify (playing, heard) takes the station at once
        for ms in [10_000, 11_000, 12_000] {
            assert_eq!(p2.decide(at(t0, ms), &seen(&[(0, "playing")]), 1), None);
        }
        assert_eq!(p2.decide(at(t0, 13_000), &seen(&[(0, "playing")]), 1), Some(0));
    }

    #[test]
    fn picker_ties_go_to_the_auto_order() {
        // the followed app paused at the first look, Deezer and Spotifast both playing: Spotifast comes first
        let t0 = Instant::now();
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "paused"), (1, "playing"), (2, "playing")]), 0), Some(2));
        let mut p = Picker::new();
        assert_eq!(p.decide(t0, &seen(&[(0, "paused"), (1, "playing"), (3, "playing")]), 0), Some(3));
    }

    #[test]
    fn spotify_matches_as_in_v0_3() {
        // the media session: "spotify" anywhere, any case (link.rs, inject.rs up to v0.3.5)
        assert!(SPOTIFY.is_session("Spotify.exe"));
        assert!(SPOTIFY.is_session("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"));
        assert!(!SPOTIFY.is_session("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"));
        assert!(!SPOTIFY.is_session("Chrome"));
        // an id that is a path: its file name (a v0.3.x Spotify id is never a path)
        assert!(SPOTIFY.is_session(r"C:\Users\x\AppData\Roaming\Spotify\Spotify.exe"));
        assert!(!SPOTIFY.is_session(r"C:\Users\spotifyfan\AppData\Local\Programs\Spotifast\spotifast.exe"));
        let procs = [
            p(4, 0, "System"),
            p(100, 50, "explorer.exe"),
            p(200, 100, "Spotify.exe"),   // the app
            p(201, 200, "Spotify.exe"),   // its renderers and audio
            p(202, 200, "spotify.EXE"),
            p(203, 200, "crashpad_handler.exe"),
            p(300, 1, "Spotify.exe"),     // a stray one, its parent gone: lowered too, as before
            p(400, 100, "Spotifast.exe"), // not Spotify
        ];
        // lowered: every Spotify.exe, whatever its parent, and nothing else (not the tree's other children)
        assert_eq!(SPOTIFY.lowered_in(&procs), vec![200, 201, 202, 300]);
        // captured: the first Spotify.exe whose parent is not a Spotify.exe (its tree holds the audio)
        assert_eq!(SPOTIFY.root_in(&procs), Some(200));
        assert_eq!(SPOTIFY.root_in(&procs[..1]), None);
        assert!(SPOTIFY.lowered_in(&procs[..2]).is_empty());
    }

    #[test]
    fn spotify_keeps_its_files() {
        assert_eq!(SPOTIFY.volume_file, "vi_radio_spotify_volume.txt");
        assert_eq!(SPOTIFY.devices_file, "vi_radio_spotify_devices.txt");
        assert_eq!(active().key, "spotify");
    }

    #[test]
    fn deezer_matches() {
        // the Microsoft Store app's media session (PR #16), and only Deezer's
        assert!(DEEZER.is_session("Deezer.62021768415AF_q7m17pa7q8kj0!Deezer.Music"));
        assert!(!DEEZER.is_session("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"));
        assert!(!SPOTIFY.is_session("Deezer.62021768415AF_q7m17pa7q8kj0!Deezer.Music"));
        let procs = [p(100, 50, "explorer.exe"), p(500, 100, "Deezer.exe"), p(501, 500, "Deezer.exe"), p(502, 501, "deezer.exe"),
                     p(503, 500, "crashpad_handler.exe"), p(200, 100, "Spotify.exe")];
        assert_eq!(DEEZER.lowered_in(&procs), vec![500, 501, 502]);
        assert_eq!(DEEZER.root_in(&procs), Some(500));
        assert_eq!(SPOTIFY.lowered_in(&procs), vec![200]);
    }

    #[test]
    fn spotifast_matches_and_takes_its_tree() {
        // in the media controls under its exe's path (PR #17), whatever the folders are called
        assert!(SPOTIFAST.is_session(r"C:\Users\x\AppData\Local\Programs\Spotifast\spotifast.exe"));
        assert!(SPOTIFAST.is_session("spotifast.exe"));
        assert!(!SPOTIFAST.is_session("Spotify.exe") && !SPOTIFAST.is_session("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"));
        assert!(!SPOTIFAST.is_session(r"C:\Spotifast\tools\other.exe"));
        // the 2026-12-17 tree from PR #17: spotifast.exe -> soloist.exe -> conhost.exe, soloist.exe
        let procs = [p(10944, 4, "explorer.exe"), p(8704, 10944, "spotifast.exe"), p(24648, 8704, "soloist.exe"),
                     p(18744, 24648, "conhost.exe"), p(23672, 24648, "soloist.exe"),
                     p(600, 8704, "old.exe"),     // started before spotifast.exe: its parent id was reused
                     p(601, 600, "oldchild.exe"), // started later, but under a process that isn't ours
                     p(700, 8704, "unknown.exe"), // a child whose start can't be read
                     p(200, 10944, "Spotify.exe")];
        let t = |pid: u32| -> u64 { match pid { 8704 => 1000, 24648 => 1010, 18744 => 1011, 23672 => 1012, 600 => 500,
                                                601 => 2000, 700 => 0, _ => 1 } };
        // each process as it is now: its start and its own record of its parent (the snapshot's here)
        let live = |pid: u32| procs.iter().find(|p| p.pid == pid).map(|p| ((), t(pid), p.parent));
        let mut got = SPOTIFAST.lowered_with(&procs, live); got.sort();
        assert_eq!(got, vec![8704, 18744, 23672, 24648], "children started after their parent only");
        assert_eq!(SPOTIFAST.root_in(&procs), Some(8704));
        // its own start unknown, or it can't be opened: itself only
        assert_eq!(SPOTIFAST.lowered_with(&procs, |pid| live(pid).map(|(h, t, pp)| (h, if pid == 8704 { 0 } else { t }, pp))), vec![8704]);
        assert_eq!(SPOTIFAST.lowered_with(&procs, |pid| if pid == 8704 { None } else { live(pid) }), vec![8704]);
        // soloist.exe 24648 ended after the snapshot and its id went to another process (started later, so its start
        // alone would pass): that one names another parent, so neither it nor what the snapshot lists under it is taken
        let mut got = SPOTIFAST.lowered_with(&procs, |pid| if pid == 24648 { Some(((), 5000, 777)) } else { live(pid) }); got.sort();
        assert_eq!(got, vec![8704], "a reused id is not a child");
        // a child that can't be opened: neither it nor its children
        let mut got = SPOTIFAST.lowered_with(&procs, |pid| if pid == 24648 { None } else { live(pid) }); got.sort();
        assert_eq!(got, vec![8704]);
        // not running: nothing, even with soloist.exe around
        assert!(SPOTIFAST.lowered_with(&procs[2..5], live).is_empty());
        assert_eq!(SPOTIFAST.root_in(&procs[2..5]), None);
        // Spotify's rule is unchanged by it
        assert_eq!(SPOTIFY.lowered_with(&procs, live), vec![200]);
    }

    #[test]
    fn apple_music_matches() {
        // the Store app's media session (PR #15), and no other Apple or music app
        assert!(APPLE_MUSIC.is_session("AppleInc.AppleMusicWin_nzyj5cx40ttqa!App"));
        assert!(APPLE_MUSIC.is_session("appleinc.applemusicwin_nzyj5cx40ttqa!app"));
        assert!(!APPLE_MUSIC.is_session("AppleInc.iTunes_nzyj5cx40ttqa!iTunes"));
        assert!(!APPLE_MUSIC.is_session("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"));
        assert!(!APPLE_MUSIC.is_session("Spotify.exe"));
        for p in [&SPOTIFY, &DEEZER, &SPOTIFAST] { assert!(!p.is_session("AppleInc.AppleMusicWin_nzyj5cx40ttqa!App"), "{}", p.key); }
        // #55: on some PCs its media session's app id is only the exe's name; a path counts by its file name, and only the
        // whole name counts
        assert!(APPLE_MUSIC.is_session("AppleMusic.exe"));
        assert!(APPLE_MUSIC.is_session("applemusic.EXE"));
        assert!(APPLE_MUSIC.is_session(r"C:\Program Files\WindowsApps\AppleInc.AppleMusicWin_1.1795.0.0_x64__nzyj5cx40ttqa\AppleMusic.exe"));
        for id in ["AppleMusicRPC.exe", "NotAppleMusic.exe", "AppleMusic.exe.bak", "AppleMusic", r"C:\AppleMusic.exe\Other.exe"] {
            assert!(!APPLE_MUSIC.is_session(id), "{id}");
        }
        for p in [&SPOTIFY, &DEEZER, &SPOTIFAST] { assert!(!p.is_session("AppleMusic.exe"), "{}", p.key); }
        // its processes as seen 2026-12-27: the window under explorer.exe, the helper under svchost.exe; a protected-media
        // process the helper starts is lowered (and captured) with it, the window and anything else are not
        let procs = [p(13196, 4, "explorer.exe"), p(46952, 13196, "AppleMusic.exe"), p(1936, 800, "svchost.exe"),
                     p(7360, 1936, "AMPLibraryAgent.exe"), p(9100, 7360, "mfpmp.exe"), p(9200, 1936, "mfpmp.exe")];
        let t = |pid: u32| -> u64 { match pid { 7360 => 1000, 9100 => 2000, 9200 => 3000, _ => 1 } };
        let live = |pid: u32| procs.iter().find(|p| p.pid == pid).map(|p| ((), t(pid), p.parent));
        let mut got = APPLE_MUSIC.lowered_with(&procs, live); got.sort();
        assert_eq!(got, vec![7360, 9100]);
        assert_eq!(APPLE_MUSIC.root_in(&procs), Some(7360));
        // the window alone (the helper not started yet): nothing to lower or capture
        assert!(APPLE_MUSIC.lowered_with(&procs[..2], live).is_empty());
        assert_eq!(APPLE_MUSIC.root_in(&procs[..2]), None);
    }

    #[test]
    fn every_app_has_its_own_icon() {
        // a real logo each (the user's rule): no app shows another's. A browser shows its site's (face), never its own:
        // its entry carries Spotify's, the face it starts with
        let apps: Vec<&&Player> = PLAYERS.iter().filter(|p| p.browser.is_none()).collect();
        for (i, a) in apps.iter().enumerate() {
            for b in &apps[i + 1..] { assert!(a.icon != b.icon, "{} and {} share an icon", a.key, b.key); }
            assert!(a.icon.starts_with(b"\x89PNG"), "{}", a.key);
        }
        for b in PLAYERS.iter().filter(|p| p.browser.is_some()) { assert!(b.icon == PLAYERS[SPOTIFY_FACE].icon, "{}", b.key); }
    }

    #[test]
    fn faces_and_browsers() {
        // each browser's tab class as measured: Chrome "Tab", Edge "EdgeTab", Firefox "tabbrowser-tab"
        let classes = |key: &str| PLAYERS.iter().find(|p| p.key == key).and_then(|p| p.browser).map(|b| b.tab_classes).unwrap();
        assert!(classes("chrome").contains(&"Tab") && classes("edge").contains(&"EdgeTab") && classes("firefox").contains(&"tabbrowser-tab"));
        // the faces a browser shows: Spotify's web player as Spotify, YouTube Music as Pear (its wheel name and logo)
        assert_eq!((PLAYERS[SPOTIFY_FACE].key, PLAYERS[YOUTUBE_MUSIC_FACE].key), ("spotify", "pear"));
        assert_eq!(PLAYERS[YOUTUBE_MUSIC_FACE].name, "YouTube Music");
        for (i, p) in PLAYERS.iter().enumerate() {
            assert_eq!(own_face(i), if p.browser.is_some() { SPOTIFY_FACE } else { i }, "{}", p.key);
            assert!(PLAYERS[own_face(i)].browser.is_none());
        }
        // every app once in the automatic order, the browsers last
        let mut order = AUTO_ORDER.to_vec();
        order.sort();
        assert_eq!(order, (0..COUNT).collect::<Vec<_>>());
        let first_browser = AUTO_ORDER.iter().position(|&i| PLAYERS[i].browser.is_some()).unwrap();
        assert!(AUTO_ORDER[first_browser..].iter().all(|&i| PLAYERS[i].browser.is_some()));
        // auto never starts with a browser (most PCs run one all day): an app, or Spotify when only browsers run
        let procs = [p(4, 0, "System"), p(100, 4, "chrome.exe"), p(101, 100, "chrome.exe"), p(200, 4, "firefox.exe"),
                     p(300, 4, "msedge.exe")];
        assert_eq!(first_running(&procs), None);
        let with_deezer = [p(4, 0, "System"), p(100, 4, "chrome.exe"), p(400, 4, "Deezer.exe")];
        assert_eq!(first_running(&with_deezer), Some(1));
        // the browsers' media sessions: Chrome "Chrome", Edge "MSEdge", Firefox a code of its install folder
        assert!(CHROME.is_session("Chrome") && !CHROME.is_session("MSEdge") && !CHROME.is_session("Spotify.exe"));
        assert!(EDGE.is_session("MSEdge") && !EDGE.is_session("Chrome"));
        assert!(!FIREFOX.is_session("Chrome") && !FIREFOX.is_session("Spotify.exe") && !FIREFOX.is_session(""));
        assert!(firefox_like("CA9422711AE1A81C") && firefox_like("308046b0af4a39cb"));
        assert!(!firefox_like("308046B0AF4A39C") && !firefox_like("308046B0AF4A39CBX") && !firefox_like("CA9422711AE1A81G"));
        // no other app's session is a Firefox code
        for p in PLAYERS.iter().filter(|p| p.key != "firefox") { assert!(!firefox_like(p.session), "{}", p.key); }
    }

    #[test]
    fn a_process_read_as_the_tree_rule_reads_it() {
        // this test process: open, its start known, and its own record of its parent the snapshot's (the struct and the
        // call are right, else every child would be dropped)
        let me = std::process::id();
        let (_held, t, parent) = open_held(me).expect("this process opens");
        assert!(t != 0);
        let procs = processes();
        assert_eq!(Some(parent), procs.iter().find(|p| p.pid == me).map(|p| p.parent));
        assert!(open_held(0).is_none());
        // and as a tree: a rule for this test exe takes this process (and whatever it started)
        let exe: &'static str = Box::leak(procs.iter().find(|p| p.pid == me).unwrap().exe.clone().into_boxed_str());
        let rule = Player { sound: Sound::Tree(exe), ..SPOTIFAST };
        assert!(rule.lowered_in(&procs).contains(&me));
    }

    #[test]
    fn every_app_has_its_own_files_and_matches() {
        for a in PLAYERS {
            // move_other (inject.rs) keeps a fork's record as vi_radio_<key>_volume.txt: the entry's own file
            assert_eq!(a.volume_file, format!("vi_radio_{}_volume.txt", a.key));
            assert_eq!(a.devices_file, format!("vi_radio_{}_devices.txt", a.key));
            // matched by id text, or (Firefox) by a function
            assert!(!a.session.is_empty() || a.session_fn.is_some(), "{}", a.key);
            for b in PLAYERS.iter().filter(|b| b.key != a.key && !b.session.is_empty()) {
                if a.session.is_empty() { continue; }
                assert!(!a.session.contains(b.session) && !b.session.contains(a.session), "{} / {}", a.key, b.key);
            }
        }
    }

    #[test]
    fn apps_logged_once_and_their_sound_a_moment_after_they_play() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let s = |id: &str, playing: bool| (id.to_string(), playing);
        let mut a = Apps::new();
        // first look: every app there, once
        assert_eq!(a.step(&[s("Spotify.exe", false), s("Chrome", false)], t0),
                   vec![AppEvent::New("Spotify.exe".into()), AppEvent::New("Chrome".into())]);
        assert!(a.step(&[s("Spotify.exe", false), s("Chrome", false)], t0 + Duration::from_millis(250)).is_empty());
        // Spotify plays: its sound looked at SOUND_LOOK later, once
        let t1 = t0 + Duration::from_secs(10);
        assert!(a.step(&[s("Spotify.exe", true)], t1).is_empty());
        assert!(a.step(&[s("Spotify.exe", true)], t1 + Duration::from_millis(1999)).is_empty());
        assert_eq!(a.step(&[s("Spotify.exe", true)], t1 + SOUND_LOOK), vec![AppEvent::Sound("Spotify.exe".into())]);
        assert!(a.step(&[s("Spotify.exe", true)], t1 + Duration::from_secs(60)).is_empty());
        // a new app that plays at once: named now, its sound later
        let t2 = t0 + Duration::from_secs(100);
        assert_eq!(a.step(&[s("Deezer.62021768415AF_q7m17pa7q8kj0!Deezer.Music", true)], t2),
                   vec![AppEvent::New("Deezer.62021768415AF_q7m17pa7q8kj0!Deezer.Music".into())]);
        assert_eq!(a.step(&[s("Deezer.62021768415AF_q7m17pa7q8kj0!Deezer.Music", true)], t2 + SOUND_LOOK),
                   vec![AppEvent::Sound("Deezer.62021768415AF_q7m17pa7q8kj0!Deezer.Music".into())]);
        // stopped before its sound is looked at (the station pauses a Spotify that played when the game started): nothing
        // then, and looked at again the next time it plays
        let mut b = Apps::new();
        assert_eq!(b.step(&[s("Spotify.exe", true)], t0), vec![AppEvent::New("Spotify.exe".into())]);
        assert!(b.step(&[s("Spotify.exe", false)], t0 + SOUND_LOOK).is_empty());
        assert!(b.step(&[s("Spotify.exe", false)], t0 + Duration::from_secs(30)).is_empty());
        let t3 = t0 + Duration::from_secs(40);
        assert!(b.step(&[s("Spotify.exe", true)], t3).is_empty());
        assert_eq!(b.step(&[s("Spotify.exe", true)], t3 + SOUND_LOOK), vec![AppEvent::Sound("Spotify.exe".into())]);
        assert!(b.step(&[s("Spotify.exe", true)], t3 + Duration::from_secs(60)).is_empty());
        // bounded: APPS_LINES in all, the last saying so, then nothing
        let mut a = Apps::new();
        let many: Vec<(String, bool)> = (0..40).map(|i| (format!("app{i}"), false)).collect();
        let first = a.step(&many, t0);
        assert_eq!(first.len(), APPS_LINES);
        assert_eq!(first.last(), Some(&AppEvent::Full));
        assert!(a.step(&[s("another", true)], t0 + Duration::from_secs(5)).is_empty());
    }

    /// cargo test --lib player::tests::apps_now -- --ignored --nocapture: the media sessions and the processes making
    /// sound on this PC, as the log would show them (reads only).
    #[test]
    #[ignore]
    fn apps_now() {
        use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager as Manager;
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
        let ss = Manager::RequestAsync().unwrap().join().unwrap().GetSessions().unwrap();
        for i in 0..ss.Size().unwrap() {
            let id = ss.GetAt(i).unwrap().SourceAppUserModelId().unwrap().to_string();
            println!("session: {} ({}){}", shown(&id), kind(&id), if active().is_session(&id) { "; followed" } else { "" });
            println!("  sound: {}", sounding(&id));
        }
        if ss.Size().unwrap() == 0 { println!("no media sessions; sound: {}", sounding("")); }
        unsafe { audio_sessions_now(); }
        // the Store package lookup, on whatever packaged processes run (Windows' own shell hosts are packaged)
        let pk: Vec<String> = processes().iter().filter_map(|p| package_of(p.pid).map(|f| format!("{} -> {f}", p.exe))).take(3).collect();
        println!("packaged processes: {pk:?}");
    }

    /// cargo test --lib player::tests::media_now -- --ignored --nocapture: for measuring a new player (browsers: Spotify's
    /// web player, YouTube Music): every media session with its play state and what it says of the song (title, artist,
    /// album, cover), and every audio session with its process, state and sound level now (reads only).
    #[test]
    #[ignore]
    fn media_now() {
        use windows::core::Interface;
        use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager as Manager;
        use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
        use windows::Win32::Media::Audio::*;
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
        let mgr = Manager::RequestAsync().unwrap().join().unwrap();
        let ss = mgr.GetSessions().unwrap();
        let cur = mgr.GetCurrentSession().ok().and_then(|c| c.SourceAppUserModelId().ok()).map(|h| h.to_string());
        println!("media sessions: {} (Windows' current one: {})", ss.Size().unwrap(), cur.as_deref().unwrap_or("none"));
        for i in 0..ss.Size().unwrap() {
            let s = ss.GetAt(i).unwrap();
            let id = s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default();
            let st = s.GetPlaybackInfo().and_then(|p| p.PlaybackStatus())
                .map_or("?", |x| ["closed", "opened", "changing", "stopped", "playing", "paused"].get(x.0 as usize).copied().unwrap_or("?"));
            println!("  {id} ({}): {st}", kind(&id));
            match s.TryGetMediaPropertiesAsync().and_then(|op| op.join()) {
                Ok(p) => {
                    let t = |r: windows::core::Result<windows::core::HSTRING>| r.map(|h| h.to_string()).unwrap_or_default();
                    println!("    title {:?} | artist {:?} | album {:?} | album artist {:?} | track {} | cover {}", t(p.Title()), t(p.Artist()),
                             t(p.AlbumTitle()), t(p.AlbumArtist()), p.TrackNumber().unwrap_or(0), if p.Thumbnail().is_ok() { "yes" } else { "no" });
                }
                Err(e) => println!("    no song properties: {e}"),
            }
        }
        unsafe {
            let procs = processes();
            let exe = |pid: u32| procs.iter().find(|p| p.pid == pid).map_or("?".to_string(), |p| p.exe.clone());
            let parent = |pid: u32| procs.iter().find(|p| p.pid == pid).map_or(0, |p| p.parent);
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let col = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).unwrap();
            println!("audio sessions (peak = loudest sample now, 0 to 1):");
            for i in 0..col.GetCount().unwrap_or(0) {
                let Ok(dev) = col.Item(i) else { continue };
                let Ok(m) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
                let Ok(se) = m.GetSessionEnumerator() else { continue };
                for j in 0..se.GetCount().unwrap_or(0) {
                    let Ok(c) = se.GetSession(j) else { continue };
                    let Ok(c2) = c.cast::<IAudioSessionControl2>() else { continue };
                    let pid = c2.GetProcessId().unwrap_or(0);
                    if pid == 0 { continue; } // the system sounds
                    let st = c.GetState().map_or("?", |s| if s == AudioSessionStateActive { "active" } else if s == AudioSessionStateInactive { "inactive" } else { "expired" });
                    let peak = c.cast::<IAudioMeterInformation>().ok().and_then(|m| m.GetPeakValue().ok()).unwrap_or(0.0);
                    let vol = c.cast::<ISimpleAudioVolume>().ok().and_then(|v| v.GetMasterVolume().ok()).unwrap_or(-1.0);
                    let pp = parent(pid);
                    println!("  device {i}: {} pid {pid} (parent {} pid {pp}) {st}, peak {peak:.4}, volume {vol:.2}", exe(pid), exe(pp));
                }
            }
            // the browsers' windows: each one's title is its front tab's
            use windows_sys::Win32::Foundation::{BOOL, HWND as RawHwnd, LPARAM};
            use windows_sys::Win32::UI::WindowsAndMessaging::*;
            unsafe extern "system" fn each(h: RawHwnd, lp: LPARAM) -> BOOL {
                let out = &mut *(lp as *mut Vec<(u32, String)>);
                let mut pid = 0u32;
                GetWindowThreadProcessId(h, &mut pid);
                let mut buf = [0u16; 512];
                let n = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
                if n > 0 && IsWindowVisible(h) != 0 && GetWindow(h, GW_OWNER).is_null() {
                    out.push((pid, String::from_utf16_lossy(&buf[..n as usize])));
                }
                1
            }
            let mut wins: Vec<(u32, String)> = Vec::new();
            EnumWindows(Some(each), &mut wins as *mut Vec<(u32, String)> as LPARAM);
            println!("browser windows:");
            for (pid, title) in wins {
                let e = exe(pid);
                if ["firefox.exe", "chrome.exe", "msedge.exe"].iter().any(|b| e.eq_ignore_ascii_case(b)) {
                    println!("  {e} pid {pid}: {title:?}");
                }
            }
        }
    }

    /// Every audio session on every output: its process (exe, parent, Store package), state and Windows' session
    /// identifier (a packaged app's holds its app id after `#!#`, as PR #15 saw for Apple Music's mfpmp.exe).
    unsafe fn audio_sessions_now() {
        use windows::core::Interface;
        use windows::Win32::Media::Audio::*;
        use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
        let procs = processes();
        let exe = |pid: u32| procs.iter().find(|p| p.pid == pid).map_or("?".to_string(), |p| p.exe.clone());
        let parent = |pid: u32| procs.iter().find(|p| p.pid == pid).map_or(0, |p| p.parent);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
        let col = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).unwrap();
        println!("audio sessions:");
        for i in 0..col.GetCount().unwrap_or(0) {
            let Ok(dev) = col.Item(i) else { continue };
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
            let Ok(se) = mgr.GetSessionEnumerator() else { continue };
            for j in 0..se.GetCount().unwrap_or(0) {
                let Ok(c) = se.GetSession(j) else { continue };
                let Ok(c2) = c.cast::<IAudioSessionControl2>() else { continue };
                let pid = c2.GetProcessId().unwrap_or(0);
                let id = c2.GetSessionIdentifier().map(|p| { let s = p.to_string().unwrap_or_default(); CoTaskMemFree(Some(p.0 as *const _)); s })
                    .unwrap_or_default();
                let st = c.GetState().map_or("?", |s| if s == AudioSessionStateActive { "active" } else if s == AudioSessionStateInactive { "inactive" } else { "expired" });
                let pp = parent(pid);
                println!("  device {i}: {} (pid {pid}, parent {} pid {pp}, package {}) {st}: {}", exe(pid), exe(pp),
                         package_of(pid).unwrap_or_else(|| "none".into()), id.split('|').nth(1).unwrap_or(&id));
            }
        }
    }

    /// cargo test --lib heard_and_picked -- --ignored --nocapture
    /// Live, while someone plays and pauses apps: four times a second, every app's state in the media controls and the
    /// sound level of its sessions (inject.rs level_of), and what player = auto makes of it (starting with Spotify,
    /// nothing is paused or lowered). VI_RADIO_SECS sets how long (default 60).
    #[test]
    #[ignore]
    fn heard_and_picked() {
        use windows::Media::Control::{GlobalSystemMediaTransportControlsSessionManager as Manager,
                                      GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status};
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
        let secs: u64 = std::env::var("VI_RADIO_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
        let mgr = Manager::RequestAsync().unwrap().join().unwrap();
        let (mut p, mut cur, t0) = (Picker::new(), 0usize, Instant::now());
        for n in 0..secs * 4 {
            let mut seen = [Seen::default(); COUNT];
            let mut what: [String; COUNT] = std::array::from_fn(|_| String::from("-"));
            let sessions = mgr.GetSessions().unwrap();
            for i in 0..sessions.Size().unwrap() {
                let s = sessions.GetAt(i).unwrap();
                let Ok(id) = s.SourceAppUserModelId() else { continue };
                let Some(k) = PLAYERS.iter().position(|p| p.is_session(&id.to_string())) else { continue };
                if seen[k].present { continue; }
                let st = s.GetPlaybackInfo().and_then(|i| i.PlaybackStatus()).map(|s| s.0).unwrap_or(-1);
                seen[k] = Seen { present: true, playing: st == Status::Playing.0,
                                 stopped: [Status::Paused.0, Status::Stopped.0, Status::Closed.0].contains(&st), sounding: false };
                what[k] = format!("st {st}");
                if n % 4 == 0 {
                    if let Ok(t) = s.TryGetMediaPropertiesAsync().and_then(|o| o.join()).and_then(|p| p.Title()) {
                        let t: String = t.to_string().chars().take(24).collect();
                        what[k] = format!("{} \"{t}\"", what[k]);
                    }
                }
            }
            for k in 0..COUNT {
                let t = Instant::now();
                let (peak, active) = unsafe { crate::inject::level_of(PLAYERS[k]) };
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                seen[k].sounding = seen[k].playing && peak > crate::inject::SOUNDING_PEAK;
                if seen[k].present || peak > 0.0 || active {
                    what[k] = format!("{} peak {peak:.1e}{} ({ms:.0} ms)", what[k], if active { " active" } else { "" });
                }
            }
            let pick = p.decide(Instant::now(), &seen, cur);
            if n % 4 == 0 || pick.is_some() {
                let line: Vec<String> = (0..COUNT).map(|k| format!("{}{}: {}", if k == cur { "*" } else { "" }, PLAYERS[k].key, what[k])).collect();
                println!("{:6.2}s  {}{}", t0.elapsed().as_secs_f64(), line.join(" | "), if p.other_live() { "  (other live)" } else { "" });
            }
            if let Some(j) = pick { println!("        -> {}", PLAYERS[j].name); p.switched(); cur = j; }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// cargo test --lib player::tests::app_seen_and_heard -- --ignored --nocapture, outside the game, with the app open
    /// and playing a song; VI_RADIO_PLAYER=deezer for Deezer (Spotify if not set): the media session the station would
    /// follow, the processes its sound comes from and their audio sessions (volumes only read), and that sound captured (a
    /// tempo found in it means real music arrived). From PR #16 (SrCapuchino).
    #[test]
    #[ignore]
    fn app_seen_and_heard() {
        use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager as Manager;
        let want = std::env::var("VI_RADIO_PLAYER").unwrap_or_else(|_| "spotify".into());
        let i = PLAYERS.iter().position(|p| p.key == want).expect("VI_RADIO_PLAYER: the key of an app in PLAYERS");
        ACTIVE.store(i, Ordering::Relaxed);
        let p = active();
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
        let ss = Manager::RequestAsync().unwrap().join().unwrap().GetSessions().unwrap();
        let mut found = None;
        for k in 0..ss.Size().unwrap() {
            let s = ss.GetAt(k).unwrap();
            let id = s.SourceAppUserModelId().unwrap().to_string();
            println!("media session: {} ({})", shown(&id), kind(&id));
            if p.is_session(&id) { found = Some(s); }
        }
        let s = found.unwrap_or_else(|| panic!("no {} media session (is it open and playing?)", p.name));
        let props = s.TryGetMediaPropertiesAsync().unwrap().join().unwrap();
        println!("{}: {:?}, {} / {} (album {})", p.name, s.GetPlaybackInfo().unwrap().PlaybackStatus().unwrap(),
                 props.Title().unwrap(), props.Artist().unwrap(), props.AlbumTitle().unwrap());
        // the exact characters beyond ASCII in the artist field (Apple Music's separator, artist_album)
        let odd: Vec<String> = props.Artist().unwrap().to_string().chars().filter(|c| !c.is_ascii()).map(|c| format!("U+{:04X}", c as u32)).collect();
        if !odd.is_empty() { println!("non-ASCII in the artist field: {}", odd.join(" ")); }
        let (Sound::Exe(exe) | Sound::Tree(exe)) = p.sound;
        let root = p.root().unwrap_or_else(|| panic!("no {exe} process"));
        println!("{} sound from the process tree of pid {root} ({} {exe} processes)", p.name, p.pids().len());
        // the volumes inject.rs lowers while the station plays: read only here
        let vols = unsafe { crate::inject::spotify_sessions() };
        let levels: Vec<String> = vols.iter().map(|v| unsafe { v.GetMasterVolume() }.map_or("?".into(), |x| format!("{x:.2}"))).collect();
        println!("{} audio sessions with a volume: {} [{}]", p.name, vols.len(), levels.join(" "));
        assert!(!vols.is_empty(), "no audio session of {exe} to lower");
        crate::beat::start();
        let t0 = std::time::Instant::now();
        while t0.elapsed() < std::time::Duration::from_secs(30) && crate::beat::current().is_none() {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        let (ready, tempo) = (crate::beat::available(), crate::beat::current());
        crate::beat::stop();
        println!("capture ready {ready}, tempo {:?} after {:.1} s", tempo.map(|t| t.0), t0.elapsed().as_secs_f64());
        assert!(ready, "the process loopback capture did not start");
        assert!(tempo.is_some(), "no tempo in 30 s: no music captured from {} (or a song without a clear beat)", p.name);
    }

    #[test]
    fn app_id_kinds() {
        assert_eq!(kind("Spotify.exe"), "exe name");
        assert_eq!(kind("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"), "Store app, package SpotifyAB.SpotifyMusic_zpdnekdrzrea0");
        assert_eq!(kind("Chrome"), "app name");
        assert_eq!(kind(r"{6D809377-6AF0-444B-8957-A3773F02200E}\VideoLAN\VLC\vlc.exe"), "path");
        assert_eq!(kind(r"C:\Users\Bob\AppData\Local\App\app.exe"), "path");
        assert_eq!(shown("Chrome"), "Chrome");
    }
}

//! The music apps the station can follow (v0.4.0). Each app is one entry in PLAYERS: its name on the wheel, how to find
//! it in Windows' media controls, which processes make its sound, its volume files and what it supports beyond the
//! basics. The basics work the same for every app: song, artist, cover and play/pause/skip come from Windows' media
//! controls (link.rs), the sound is captured from the app's processes (beat.rs) and put through the game (inject.rs),
//! and the dance follows that sound.
//!
//! Spotify behaves exactly as in v0.3.x: the same matches, the same processes, the same files. Deezer and Spotifast
//! are the next entries; `player = auto` keeps to Spotify until automatic picking is in, so they are picked by name
//! only (`player = deezer`, `player = spotifast`). Apple Music comes next, then the automatic choice.
//!
//! The active player is process-wide (an index into PLAYERS), set once at start-up from `player` in vi_radio.toml before
//! the station's name is written (lib.rs); the link, beat and close threads all read it.
use crate::log;
use std::sync::atomic::{AtomicUsize, Ordering};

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
}

pub static SPOTIFY: Player = Player {
    key: "spotify",
    name: "Spotify",
    session: "spotify",
    sound: Sound::Exe("Spotify.exe"),
    volume_file: "vi_radio_spotify_volume.txt",
    devices_file: "vi_radio_spotify_devices.txt",
    icon: include_bytes!("../../assets/icon.png"),
    all_artists: true,
    local_files: true,
    diagnostics: true,
    artist_album: false,
};

/// Deezer's desktop app (from PR #16 by SrCapuchino, who tested its Microsoft Store version 8.0.10): its media session's
/// app id holds "deezer" (Deezer.62021768415AF_q7m17pa7q8kj0!Deezer.Music), its sound comes from Deezer.exe processes (a
/// Chromium app, as Spotify). None of Spotify's extras: the wheel shows the media controls' artist, and songs play as
/// Deezer gives them (measured for the log, loud.rs).
pub static DEEZER: Player = Player {
    key: "deezer",
    name: "Deezer",
    session: "deezer",
    sound: Sound::Exe("Deezer.exe"),
    volume_file: "vi_radio_deezer_volume.txt",
    devices_file: "vi_radio_deezer_devices.txt",
    icon: include_bytes!("../../assets/icon_deezer.png"),
    all_artists: false,
    local_files: false,
    diagnostics: false,
    artist_album: false,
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
    sound: Sound::Tree("spotifast.exe"),
    volume_file: "vi_radio_spotifast_volume.txt",
    devices_file: "vi_radio_spotifast_devices.txt",
    icon: include_bytes!("../../assets/icon_spotifast.png"),
    all_artists: false,
    local_files: false,
    diagnostics: false,
    artist_album: false,
};

/// Apple Music's Windows app (Microsoft Store; PR #15 by sebastianv66): its media session's app id is
/// AppleInc.AppleMusicWin_nzyj5cx40ttqa!App, and its artist field holds "Artist \u{2014} Album" with the album field
/// empty. Its sound comes from a helper, AMPLibraryAgent.exe, which Windows starts (its parent is svchost.exe, not
/// AppleMusic.exe); the window process has no audio session (seen 2026-12-27, version 1.1795, normal and Lossless songs,
/// the same AMPLibraryAgent.exe across songs). Its rule takes AMPLibraryAgent.exe and what it starts: exactly the tree
/// the capture takes, so nothing is captured that isn't also lowered (PR #15 saw protected songs play through Windows'
/// mfpmp.exe; one started by AMPLibraryAgent.exe is in both).
pub static APPLE_MUSIC: Player = Player {
    key: "applemusic",
    name: "Apple Music",
    session: "appleinc.applemusicwin",
    sound: Sound::Tree("AMPLibraryAgent.exe"),
    volume_file: "vi_radio_applemusic_volume.txt",
    devices_file: "vi_radio_applemusic_devices.txt",
    icon: include_bytes!("../../assets/icon_applemusic.png"),
    all_artists: false,
    local_files: false,
    diagnostics: false,
    artist_album: true,
};

/// Every app the station can follow. `player = auto` takes the first (Spotify) for now; the others are picked by name
/// while they are tested.
pub static PLAYERS: [&Player; 4] = [&SPOTIFY, &DEEZER, &SPOTIFAST, &APPLE_MUSIC];

static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// The app the station follows.
pub fn active() -> &'static Player { PLAYERS[ACTIVE.load(Ordering::Relaxed).min(PLAYERS.len() - 1)] }
/// Its name, for the log lines of the parts every app shares.
pub fn name() -> &'static str { active().name }

/// Start-up (lib.rs), before the station's name is written: `player` in vi_radio.toml.
pub fn init(toml: &str) {
    let (i, msg) = choose(crate::update::setting(toml, "player").as_deref());
    ACTIVE.store(i, Ordering::Relaxed);
    log(&msg);
}

/// `player = auto` or not set, `player = "spotify"`: (index into PLAYERS, the log line). A value that names no app
/// here counts as auto. Spaces (setting() drops them), `_` and `-` don't count: `apple_music`, `Apple Music` and
/// `apple-music` all name Apple Music.
fn choose(v: Option<&str>) -> (usize, String) {
    let v: String = v.unwrap_or("").chars().filter(|c| *c != '_' && *c != '-').collect();
    let v = v.as_str();
    if let Some(i) = PLAYERS.iter().position(|p| p.key == v) {
        return (i, format!("player: {} (player = {v} in vi_radio.toml)", PLAYERS[i].name));
    }
    // auto: the first app in PLAYERS; the others only by name for now (each until it has passed its test)
    let i = 0;
    let others: Vec<&str> = PLAYERS[1..].iter().map(|p| p.key).collect();
    let auto = if others.is_empty() { format!("{}, the only app this version plays", PLAYERS[i].name) }
               else { format!("{}; the others only by name for now: player = {}", PLAYERS[i].name, others.join(" | ")) };
    match v {
        "" | "auto" => (i, format!("player: auto ({auto})")),
        _ => {
            let known: Vec<&str> = PLAYERS.iter().map(|p| p.key).collect();
            (i, format!("player: `{v}` in vi_radio.toml is not an app this version knows ({}); auto ({auto})", known.join(", ")))
        }
    }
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
        app_id.rsplit(['\\', '/']).next().unwrap_or(app_id).to_lowercase().contains(self.session)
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
        assert_eq!(pick("").0, 0);
        assert_eq!(pick("").1, "player: auto (Spotify; the others only by name for now: player = deezer | spotifast | applemusic)");
        assert!(pick("player = auto").1.starts_with("player: auto"));
        // bare, quoted (as the roadmap writes it), any case and spacing, comments: Spotify by name
        for t in ["player = spotify", "player = \"spotify\"", "player='Spotify'", "  PLAYER=SPOTIFY # mine"] {
            assert_eq!(pick(t), (0, "player: Spotify (player = spotify in vi_radio.toml)".to_string()), "{t}");
        }
        // Deezer by name only
        for t in ["player = deezer", "player = \"deezer\"", "PLAYER = Deezer # testing"] {
            assert_eq!(pick(t), (1, "player: Deezer (player = deezer in vi_radio.toml)".to_string()), "{t}");
        }
        assert_eq!(pick("player = spotifast"), (2, "player: Spotifast (player = spotifast in vi_radio.toml)".to_string()));
        // an app this version does not have: auto, and the log says so
        let (i, msg) = pick("player = \"tidal\"");
        assert_eq!(i, 0);
        assert!(msg.contains("`tidal`") && msg.contains("(spotify, deezer, spotifast, applemusic)") && msg.contains("auto (Spotify"), "{msg}");
        // Apple Music, however it is written
        for t in ["player = applemusic", "player = apple_music", "player = \"Apple Music\"", "player = apple-music", "PLAYER='Apple_Music'"] {
            assert_eq!(pick(t), (3, "player: Apple Music (player = applemusic in vi_radio.toml)".to_string()), "{t}");
        }
        assert_eq!(pick("# player = spotify").1, pick("").1);
        assert_eq!(pick("player = deezer\nplayer = spotify").0, 0);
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
        // a real logo each (the user's rule): no app shows another's
        for (i, a) in PLAYERS.iter().enumerate() {
            for b in &PLAYERS[i + 1..] { assert!(a.icon != b.icon, "{} and {} share an icon", a.key, b.key); }
            assert!(a.icon.starts_with(b"\x89PNG"), "{}", a.key);
        }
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
            for b in PLAYERS.iter().filter(|b| b.key != a.key) {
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

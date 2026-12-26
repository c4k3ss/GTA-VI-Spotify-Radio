//! The music apps the station can follow (v0.4.0). Each app is one entry in PLAYERS: its name on the wheel, how to find
//! it in Windows' media controls, which processes make its sound, its volume files and what it supports beyond the
//! basics. The basics work the same for every app: song, artist, cover and play/pause/skip come from Windows' media
//! controls (link.rs), the sound is captured from the app's processes (beat.rs) and put through the game (inject.rs),
//! and the dance follows that sound.
//!
//! Spotify behaves exactly as in v0.3.x: the same matches, the same processes, the same files. Deezer is the second
//! entry; `player = auto` keeps to Spotify until an app has passed its test, so Deezer is picked by name only
//! (`player = deezer`). More apps come one per pre-release (the roadmap issue on GitHub).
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
};

/// Every app the station can follow. `player = auto` takes the first (Spotify) for now; the others are picked by name
/// while they are tested.
pub static PLAYERS: [&Player; 2] = [&SPOTIFY, &DEEZER];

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
/// here counts as auto.
fn choose(v: Option<&str>) -> (usize, String) {
    let v = v.unwrap_or("");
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

impl Player {
    /// A media session's app id is this app's.
    pub fn is_session(&self, app_id: &str) -> bool { app_id.to_lowercase().contains(self.session) }

    /// The processes whose audio sessions are lowered while the station plays it.
    pub fn lowered_in(&self, procs: &[Proc]) -> Vec<u32> {
        match self.sound {
            Sound::Exe(exe) => procs.iter().filter(|p| p.exe.eq_ignore_ascii_case(exe)).map(|p| p.pid).collect(),
        }
    }

    /// The process whose tree the capture takes.
    pub fn root_in(&self, procs: &[Proc]) -> Option<u32> {
        match self.sound {
            Sound::Exe(exe) => {
                let mine: Vec<&Proc> = procs.iter().filter(|p| p.exe.eq_ignore_ascii_case(exe)).collect();
                mine.iter().find(|p| !mine.iter().any(|q| q.pid == p.parent)).map(|p| p.pid)
            }
        }
    }

    pub fn pids(&self) -> Vec<u32> { self.lowered_in(&processes()) }
    pub fn root(&self) -> Option<u32> { self.root_in(&processes()) }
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
        assert_eq!(pick("").0, 0);
        assert_eq!(pick("").1, "player: auto (Spotify; the others only by name for now: player = deezer)");
        assert!(pick("player = auto").1.starts_with("player: auto"));
        // bare, quoted (as the roadmap writes it), any case and spacing, comments: Spotify by name
        for t in ["player = spotify", "player = \"spotify\"", "player='Spotify'", "  PLAYER=SPOTIFY # mine"] {
            assert_eq!(pick(t), (0, "player: Spotify (player = spotify in vi_radio.toml)".to_string()), "{t}");
        }
        // Deezer by name only
        for t in ["player = deezer", "player = \"deezer\"", "PLAYER = Deezer # testing"] {
            assert_eq!(pick(t), (1, "player: Deezer (player = deezer in vi_radio.toml)".to_string()), "{t}");
        }
        // an app this version does not have: auto, and the log says so
        let (i, msg) = pick("player = \"tidal\"");
        assert_eq!(i, 0);
        assert!(msg.contains("`tidal`") && msg.contains("(spotify, deezer)") && msg.contains("auto (Spotify"), "{msg}");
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
        // the Store package lookup, on whatever packaged processes run (Windows' own shell hosts are packaged)
        let pk: Vec<String> = processes().iter().filter_map(|p| package_of(p.pid).map(|f| format!("{} -> {f}", p.exe))).take(3).collect();
        println!("packaged processes: {pk:?}");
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
        let Sound::Exe(exe) = p.sound;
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

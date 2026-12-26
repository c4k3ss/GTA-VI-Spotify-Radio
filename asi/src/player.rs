//! The music apps the station can follow (v0.4.0). Each app is one entry in PLAYERS: its name on the wheel, how to find
//! it in Windows' media controls, which processes make its sound, its volume files and what it supports beyond the
//! basics. The basics work the same for every app: song, artist, cover and play/pause/skip come from Windows' media
//! controls (link.rs), the sound is captured from the app's processes (beat.rs) and put through the game (inject.rs),
//! and the dance follows that sound.
//!
//! v0.4.0-rc.1 has one entry, Spotify, and behaves exactly as v0.3.x: the same matches, the same processes, the same
//! files. Other apps come in later pre-releases, one at a time (the roadmap issue on GitHub).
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

/// Every app the station can follow, in the order `player = auto` prefers them.
pub static PLAYERS: [&Player; 1] = [&SPOTIFY];

static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// The app the station follows.
pub fn active() -> &'static Player { PLAYERS[ACTIVE.load(Ordering::Relaxed).min(PLAYERS.len() - 1)] }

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
    // auto: the first app in PLAYERS (with one app, always that one)
    let i = 0;
    let auto = if PLAYERS.len() == 1 { format!("{}, the only app this version plays", PLAYERS[i].name) } else { PLAYERS[i].name.to_string() };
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

#[cfg(test)]
mod tests {
    use super::*;
    fn p(pid: u32, parent: u32, exe: &str) -> Proc { Proc { pid, parent, exe: exe.into() } }

    #[test]
    fn setting() {
        let pick = |toml: &str| choose(crate::update::setting(toml, "player").as_deref());
        assert_eq!(pick("").0, 0);
        assert!(pick("").1.contains("auto (Spotify, the only app this version plays)"));
        assert!(pick("player = auto").1.starts_with("player: auto"));
        // bare, quoted (as the roadmap writes it), any case and spacing, comments: Spotify by name
        for t in ["player = spotify", "player = \"spotify\"", "player='Spotify'", "  PLAYER=SPOTIFY # mine"] {
            assert_eq!(pick(t), (0, "player: Spotify (player = spotify in vi_radio.toml)".to_string()), "{t}");
        }
        // an app this version does not have: auto, and the log says so
        let (i, msg) = pick("player = \"deezer\"");
        assert_eq!(i, 0);
        assert!(msg.contains("`deezer`") && msg.contains("(spotify)") && msg.contains("auto (Spotify"), "{msg}");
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
}

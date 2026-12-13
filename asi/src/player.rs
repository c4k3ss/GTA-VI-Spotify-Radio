//! Media player selection (`player = "auto" | "apple_music" | "spotify"` in `vi_radio.toml`) and process/SMTC matching.
//!
//! Default is `auto`: prefers Windows Apple Music (`AppleMusic.exe`) whenever it is running, otherwise falls back to
//! `Spotify.exe`. Explicit `apple_music` or `spotify` pins the mod to that player.
use crate::log;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerMode {
    Auto,
    AppleMusic,
    Spotify,
}

impl PlayerMode {
    pub fn as_str(self) -> &'static str {
        match self {
            PlayerMode::Auto => "auto",
            PlayerMode::AppleMusic => "apple_music",
            PlayerMode::Spotify => "spotify",
        }
    }

    /// Parse `player = ...` from `vi_radio.toml` (comments, whitespace and surrounding quotes dropped, last line wins).
    /// Returns `(mode, bad_value)` where `bad_value` is `Some` if an unrecognized value was configured.
    pub fn parse_with_warning(toml: &str) -> (Self, Option<String>) {
        let Some(raw) = toml_string(toml, "player") else {
            return (PlayerMode::Auto, None);
        };
        match raw.as_str() {
            "auto" => (PlayerMode::Auto, None),
            "apple_music" | "applemusic" | "apple-music" | "apple" => (PlayerMode::AppleMusic, None),
            "spotify" => (PlayerMode::Spotify, None),
            _ => (PlayerMode::Auto, Some(raw)),
        }
    }

    pub fn parse(toml: &str) -> Self {
        Self::parse_with_warning(toml).0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Player {
    AppleMusic,
    Spotify,
}

impl Player {
    pub const APPLE_MUSIC_AUMID: &'static str = "AppleInc.AppleMusicWin_nzyj5cx40ttqa!App";

    pub fn exe_name(self) -> &'static str {
        match self {
            Player::AppleMusic => "AppleMusic.exe",
            Player::Spotify => "Spotify.exe",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Player::AppleMusic => "Apple Music",
            Player::Spotify => "Spotify",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Player::AppleMusic => "apple_music",
            Player::Spotify => "spotify",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "apple_music" | "applemusic" | "apple-music" | "apple" => Some(Player::AppleMusic),
            "spotify" => Some(Player::Spotify),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            Player::AppleMusic => 1,
            Player::Spotify => 2,
        }
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Player::AppleMusic),
            2 => Some(Player::Spotify),
            _ => None,
        }
    }

    pub fn is_apple_music(self) -> bool {
        self == Player::AppleMusic
    }

    pub fn is_spotify(self) -> bool {
        self == Player::Spotify
    }

    /// Match a Windows SMTC `SourceAppUserModelId` for this player.
    pub fn matches_aumid(self, aumid: &str) -> bool {
        let lower = aumid.to_ascii_lowercase();
        match self {
            Player::AppleMusic => {
                lower == Self::APPLE_MUSIC_AUMID.to_ascii_lowercase() || lower.contains("applemusic")
            }
            Player::Spotify => lower.contains("spotify"),
        }
    }
}

/// Configured `player` mode from `vi_radio.toml` next to the DLL (cached for the lifetime of the process).
pub fn configured_mode() -> PlayerMode {
    static MODE: OnceLock<PlayerMode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let toml = std::fs::read_to_string(crate::our_dir().join("vi_radio.toml")).unwrap_or_default();
        let (mode, bad) = PlayerMode::parse_with_warning(&toml);
        if let Some(v) = bad {
            log(&format!(
                "player: unknown vi_radio.toml setting player = \"{v}\" (want auto, apple_music or spotify); using auto"
            ));
        } else {
            log(&format!("player: mode = {}", mode.as_str()));
        }
        mode
    })
}

/// Initial station identity at start-up before SMTC is polled: respects explicit mode, and in `auto` picks whichever
/// supported player is running (preferring `AppleMusic.exe` when running, otherwise keeping `"Spotify"` as default).
pub fn initial_player(mode: PlayerMode) -> Player {
    match mode {
        PlayerMode::AppleMusic => Player::AppleMusic,
        PlayerMode::Spotify => Player::Spotify,
        PlayerMode::Auto => resolve_running(PlayerMode::Auto).unwrap_or(Player::Spotify),
    }
}

/// All running PIDs for `player`.
pub fn pids_for(player: Player) -> Vec<u32> {
    let target = player.exe_name();
    snapshot_processes()
        .into_iter()
        .filter(|(exe, _, _)| exe.eq_ignore_ascii_case(target))
        .map(|(_, pid, _)| pid)
        .collect()
}

/// Root PID for `player` (the matching process whose parent is not also that executable, so its process tree holds the
/// audio for WASAPI process loopback).
pub fn root_pid_for(player: Player) -> Option<u32> {
    let target = player.exe_name();
    let procs: Vec<(u32, u32)> = snapshot_processes()
        .into_iter()
        .filter(|(exe, _, _)| exe.eq_ignore_ascii_case(target))
        .map(|(_, pid, parent)| (pid, parent))
        .collect();
    find_root(&procs)
}

/// Which configured player is currently running (`auto` prefers `AppleMusic.exe`, then falls back to `Spotify.exe`).
pub fn resolve_running(mode: PlayerMode) -> Option<Player> {
    resolve_root(mode).map(|(p, _)| p)
}

/// Active running player and its root PID from a single process snapshot.
pub fn resolve_root(mode: PlayerMode) -> Option<(Player, u32)> {
    let procs = snapshot_processes();
    let find_player = |player: Player| -> Option<(Player, u32)> {
        let target = player.exe_name();
        let matching: Vec<(u32, u32)> = procs
            .iter()
            .filter(|(exe, _, _)| exe.eq_ignore_ascii_case(target))
            .map(|&(_, pid, parent)| (pid, parent))
            .collect();
        find_root(&matching).map(|pid| (player, pid))
    };
    match mode {
        PlayerMode::AppleMusic => find_player(Player::AppleMusic),
        PlayerMode::Spotify => find_player(Player::Spotify),
        PlayerMode::Auto => find_player(Player::AppleMusic).or_else(|| find_player(Player::Spotify)),
    }
}

fn find_root(procs: &[(u32, u32)]) -> Option<u32> {
    procs
        .iter()
        .find(|(_, parent)| !procs.iter().any(|(p, _)| p == parent))
        .or_else(|| procs.first())
        .map(|(p, _)| *p)
}

fn snapshot_processes() -> Vec<(String, u32, u32)> {
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap as isize == -1 {
            return out;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut e) != 0;
        while ok {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            out.push((
                String::from_utf16_lossy(&e.szExeFile[..n]),
                e.th32ProcessID,
                e.th32ParentProcessID,
            ));
            ok = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    out
}

/// The value of `key = value` in `vi_radio.toml` (comments and whitespace dropped, lowercase, matching quotes removed;
/// the last line with the key wins).
pub(crate) fn toml_string(toml: &str, key: &str) -> Option<String> {
    let prefix = format!("{}=", key.to_ascii_lowercase());
    toml.lines().rev().find_map(|l| {
        let l: String = l
            .split('#')
            .next()
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        let v = l.strip_prefix(&prefix)?;
        let unquoted = v
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| v.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')));
        Some(unquoted.unwrap_or(v).to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_player_modes() {
        assert_eq!(PlayerMode::parse(""), PlayerMode::Auto);
        assert_eq!(PlayerMode::parse("player = \"auto\""), PlayerMode::Auto);
        assert_eq!(PlayerMode::parse("player = auto"), PlayerMode::Auto);
        assert_eq!(PlayerMode::parse("player = \"apple_music\""), PlayerMode::AppleMusic);
        assert_eq!(PlayerMode::parse("PLAYER = 'Apple_Music' # prefer Apple Music"), PlayerMode::AppleMusic);
        assert_eq!(PlayerMode::parse("player = applemusic"), PlayerMode::AppleMusic);
        assert_eq!(PlayerMode::parse("player = \"spotify\""), PlayerMode::Spotify);
        assert_eq!(PlayerMode::parse("# player = spotify\n"), PlayerMode::Auto);
        assert_eq!(PlayerMode::parse("player = spotify\nplayer = apple_music"), PlayerMode::AppleMusic);
        assert_eq!(PlayerMode::parse("player_x = spotify"), PlayerMode::Auto);
        let (mode, bad) = PlayerMode::parse_with_warning("player = \"tidal\"");
        assert_eq!(mode, PlayerMode::Auto);
        assert_eq!(bad.as_deref(), Some("tidal"));
    }

    #[test]
    fn matches_smtc_aumids() {
        assert!(Player::AppleMusic.matches_aumid("AppleInc.AppleMusicWin_nzyj5cx40ttqa!App"));
        assert!(Player::AppleMusic.matches_aumid("appleinc.applemusicwin_nzyj5cx40ttqa!app"));
        assert!(Player::AppleMusic.matches_aumid("AppleInc.AppleMusicWin_other!App"));
        assert!(Player::AppleMusic.matches_aumid("AppleMusic.exe"));
        assert!(!Player::AppleMusic.matches_aumid("Spotify.exe"));
        assert!(!Player::AppleMusic.matches_aumid("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"));

        assert!(Player::Spotify.matches_aumid("Spotify.exe"));
        assert!(Player::Spotify.matches_aumid("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"));
        assert!(!Player::Spotify.matches_aumid("AppleInc.AppleMusicWin_nzyj5cx40ttqa!App"));
    }

    #[test]
    fn root_process_selection() {
        assert_eq!(find_root(&[(100, 10), (101, 100), (102, 100)]), Some(100));
        assert_eq!(find_root(&[(200, 10)]), Some(200));
        assert_eq!(find_root(&[]), None);
    }

    #[test]
    fn player_metadata_helpers() {
        assert_eq!(Player::AppleMusic.exe_name(), "AppleMusic.exe");
        assert_eq!(Player::AppleMusic.display_name(), "Apple Music");
        assert_eq!(Player::from_id("apple_music"), Some(Player::AppleMusic));
        assert_eq!(Player::Spotify.exe_name(), "Spotify.exe");
        assert_eq!(Player::Spotify.display_name(), "Spotify");
        assert_eq!(Player::from_id("spotify"), Some(Player::Spotify));
        assert_eq!(Player::from_u8(Player::AppleMusic.as_u8()), Some(Player::AppleMusic));
        assert_eq!(Player::from_u8(Player::Spotify.as_u8()), Some(Player::Spotify));
    }
}

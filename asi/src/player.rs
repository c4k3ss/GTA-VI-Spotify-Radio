//! Media player selection (`player = "auto" | "spotify" | "spotifast" | "apple_music" | "deezer"` in `vi_radio.toml`)
//! and process/SMTC matching.
//!
//! Default is `auto`: of the running players, the one that is playing; Spotify first, then Spotifast, Apple Music and
//! Deezer (`ORDER`) when several play or none does. An explicit value pins the mod to that player.
use crate::log;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;
use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    eRender, AudioSessionStateActive, AudioSessionStateExpired, AudioSessionStateInactive,
    IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume,
    MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerMode {
    Auto,
    AppleMusic,
    Spotify,
    Spotifast,
    Deezer,
}

impl PlayerMode {
    pub fn as_str(self) -> &'static str {
        match self {
            PlayerMode::Auto => "auto",
            PlayerMode::AppleMusic => "apple_music",
            PlayerMode::Spotify => "spotify",
            PlayerMode::Spotifast => "spotifast",
            PlayerMode::Deezer => "deezer",
        }
    }

    /// For "is not running" messages.
    pub fn label(self) -> &'static str {
        match self {
            PlayerMode::Auto => "Spotify, Spotifast, Apple Music or Deezer",
            PlayerMode::AppleMusic => Player::AppleMusic.display_name(),
            PlayerMode::Spotify => Player::Spotify.display_name(),
            PlayerMode::Spotifast => Player::Spotifast.display_name(),
            PlayerMode::Deezer => Player::Deezer.display_name(),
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
            "spotifast" => (PlayerMode::Spotifast, None),
            "deezer" => (PlayerMode::Deezer, None),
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
    Spotifast,
    Deezer,
}

/// `auto` goes through the players in this order when several are running and several (or none) are playing.
pub const ORDER: [Player; 4] = [Player::Spotify, Player::Spotifast, Player::AppleMusic, Player::Deezer];

/// The player the link thread follows now (set_active; 0 = none yet): the capture (beat.rs) follows it in `auto`.
static ACTIVE: AtomicU8 = AtomicU8::new(0);
pub fn set_active(p: Player) { ACTIVE.store(p.as_u8(), Ordering::Relaxed); }
pub fn active() -> Option<Player> { Player::from_u8(ACTIVE.load(Ordering::Relaxed)) }

impl Player {
    pub const APPLE_MUSIC_AUMID: &'static str = "AppleInc.AppleMusicWin_nzyj5cx40ttqa!App";

    pub fn exe_name(self) -> &'static str {
        match self {
            Player::AppleMusic => "AppleMusic.exe",
            Player::Spotify => "Spotify.exe",
            Player::Spotifast => "spotifast.exe",
            Player::Deezer => "Deezer.exe",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Player::AppleMusic => "Apple Music",
            Player::Spotify => "Spotify",
            Player::Spotifast => "Spotifast",
            Player::Deezer => "Deezer",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Player::AppleMusic => "apple_music",
            Player::Spotify => "spotify",
            Player::Spotifast => "spotifast",
            Player::Deezer => "deezer",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "apple_music" | "applemusic" | "apple-music" | "apple" => Some(Player::AppleMusic),
            "spotify" => Some(Player::Spotify),
            "spotifast" => Some(Player::Spotifast),
            "deezer" => Some(Player::Deezer),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            Player::AppleMusic => 1,
            Player::Spotify => 2,
            Player::Spotifast => 3,
            Player::Deezer => 4,
        }
    }

    /// 0..4, the place in per-player arrays.
    pub fn index(self) -> usize { self.as_u8() as usize - 1 }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Player::AppleMusic),
            2 => Some(Player::Spotify),
            3 => Some(Player::Spotifast),
            4 => Some(Player::Deezer),
            _ => None,
        }
    }

    pub fn is_apple_music(self) -> bool {
        self == Player::AppleMusic
    }

    /// Spotify's own extras: its page (all artists, volume slider diagnostics) and its local files. Another player
    /// has only the media session's artist, and its songs play as it gives them (Apple Music is matched live).
    /// Spotify's own extras: its page (all artists, volume slider diagnostics) and its local files. Another player
    /// has only the media session's artist, and its songs play as it gives them (Apple Music is matched live).
    pub fn is_spotify(self) -> bool {
        self == Player::Spotify
    }

    /// The built-in wheel icon (an icon_rgba.bin next to the DLL still overrides it).
    pub fn icon(self) -> &'static [u8] {
        match self {
            Player::Deezer => include_bytes!("../../assets/icon_deezer.png"),
            _ => include_bytes!("../../assets/icon.png"),
        }
    }

    /// Match a Windows SMTC `SourceAppUserModelId` for this player.
    pub fn matches_aumid(self, aumid: &str) -> bool {
        let lower = aumid.to_ascii_lowercase();
        match self {
            Player::AppleMusic => {
                lower == Self::APPLE_MUSIC_AUMID.to_ascii_lowercase() || lower.contains("applemusic")
            }
            Player::Spotify => lower.contains("spotify"),
            Player::Spotifast => lower.contains("spotifast"),
            Player::Deezer => lower.contains("deezer"),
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
/// supported player is running (the first running one of ORDER, otherwise `"Spotify"` as default).
pub fn initial_player(mode: PlayerMode) -> Player {
    match mode {
        PlayerMode::AppleMusic => Player::AppleMusic,
        PlayerMode::Spotify => Player::Spotify,
        PlayerMode::Spotifast => Player::Spotifast,
        PlayerMode::Deezer => Player::Deezer,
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

/// The full path of `player`'s running exe (to run its command line).
pub fn exe_path(player: Player) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
    let pid = root_pid_for(player)?;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() { return None; }
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n);
        CloseHandle(h);
        (ok != 0).then(|| std::path::PathBuf::from(String::from_utf16_lossy(&buf[..n as usize])))
    }
}

/// Which configured player is currently running (`auto`: the first running one of ORDER).
pub fn resolve_running(mode: PlayerMode) -> Option<Player> {
    resolve_root(mode).map(|(p, _)| p)
}

/// One Core Audio session belonging to a player (found via `IAudioSessionManager2` / `IAudioSessionEnumerator`).
pub struct AudioSession {
    pub pid: u32,
    pub exe: String,
    pub active: bool,
    pub peak: f32,
    pub session_id: String,
    pub volume: ISimpleAudioVolume,
}

/// Target process to capture with WASAPI process loopback (`beat.rs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTarget {
    pub player: Player,
    pub pid: u32,
    pub exe: String,
    pub active: bool,
    pub from_session: bool,
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AudioSessionCandidate {
    pid: u32,
    exe: String,
    active: bool,
    peaking: bool,
    session_id: String,
}

const PEAK_EPS: f32 = 1e-7;

/// Does an audio session belong to `player` based on its process executable name or Core Audio session metadata
/// (`SessionIdentifier`, `SessionInstanceIdentifier`, `DisplayName`, `IconPath`)?
pub(crate) fn session_matches_player(
    player: Player,
    exe: &str,
    session_id: &str,
    instance_id: &str,
    display_name: &str,
    icon_path: &str,
) -> bool {
    let contains_any = |needles: &[&str]| {
        [session_id, instance_id, display_name, icon_path].iter().any(|field| {
            if field.is_empty() {
                return false;
            }
            let lower = field.to_ascii_lowercase();
            needles.iter().any(|n| lower.contains(n))
        })
    };
    match player {
        Player::AppleMusic => {
            exe.eq_ignore_ascii_case("AppleMusic.exe")
                || exe.eq_ignore_ascii_case("AMPLibraryAgent.exe")
                || contains_any(&["applemusic", "appleinc.applemusicwin", "amplibraryagent", "apple music"])
        }
        Player::Spotify => exe.eq_ignore_ascii_case("Spotify.exe") || contains_any(&["spotify"]),
        Player::Spotifast => exe.eq_ignore_ascii_case("spotifast.exe") || contains_any(&["spotifast"]),
        Player::Deezer => exe.eq_ignore_ascii_case("Deezer.exe") || contains_any(&["deezer"]),
    }
}

unsafe fn take_pwstr(res: windows::core::Result<PWSTR>) -> String {
    let Ok(pw) = res else { return String::new() };
    if pw.is_null() {
        return String::new();
    }
    let s = pw.to_string().unwrap_or_default();
    CoTaskMemFree(Some(pw.0 as *const _));
    s
}

/// Enumerate every non-expired Core Audio render session belonging to `player` across all active output devices.
///
/// Matches both direct UWP/MSIX session identifiers (e.g. `AppleInc.AppleMusicWin_nzyj5cx40ttqa!App`,
/// `AppleMusic.exe`, `AMPLibraryAgent.exe`) and sibling sessions grouped in the Windows Volume Mixer via the same
/// non-zero `GroupingParam` GUID (such as out-of-process Media Foundation / UWP audio hosts whose PID differs from the
/// UI `AppleMusic.exe` process). Requires COM initialized on the calling thread.
pub unsafe fn audio_sessions(player: Player) -> Vec<AudioSession> {
    let pid_map: HashMap<u32, String> = snapshot_processes()
        .into_iter()
        .map(|(exe, pid, _)| (pid, exe))
        .collect();
    audio_sessions_with_pids(player, &pid_map)
}

unsafe fn audio_sessions_with_pids(player: Player, pid_map: &HashMap<u32, String>) -> Vec<AudioSession> {
    let mut out = Vec::new();
    let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
        return out;
    };
    let Ok(col) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
        return out;
    };
    struct Raw {
        pid: u32,
        exe: String,
        active: bool,
        peak: f32,
        session_id: String,
        group: GUID,
        direct: bool,
        volume: ISimpleAudioVolume,
    }
    let zero_guid = GUID::zeroed();
    let tree = if player == Player::Spotifast { process_tree(player.exe_name()) } else { HashSet::new() };
    for i in 0..col.GetCount().unwrap_or(0) {
        let Ok(dev) = col.Item(i) else { continue };
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
        let Ok(se) = mgr.GetSessionEnumerator() else { continue };
        let mut raw = Vec::new();
        let mut matched_groups: Vec<GUID> = Vec::new();
        for j in 0..se.GetCount().unwrap_or(0) {
            let Ok(c) = se.GetSession(j) else { continue };
            let Ok(c2) = c.cast::<IAudioSessionControl2>() else { continue };
            let state = c2.GetState().unwrap_or(AudioSessionStateInactive);
            if state == AudioSessionStateExpired {
                continue;
            }
            let Ok(volume) = c.cast::<ISimpleAudioVolume>() else { continue };
            let pid = c2.GetProcessId().unwrap_or(0);
            let exe = pid_map.get(&pid).cloned().unwrap_or_default();
            let session_id = take_pwstr(c2.GetSessionIdentifier());
            let instance_id = take_pwstr(c2.GetSessionInstanceIdentifier());
            let display_name = take_pwstr(c2.GetDisplayName());
            let icon_path = take_pwstr(c2.GetIconPath());
            let group = c2.GetGroupingParam().unwrap_or(zero_guid);
            let peak = c
                .cast::<IAudioMeterInformation>()
                .ok()
                .and_then(|m| m.GetPeakValue().ok())
                .unwrap_or(0.0);
            let direct = session_matches_player(player, &exe, &session_id, &instance_id, &display_name, &icon_path)
                || (pid != 0 && tree.contains(&pid));
            if direct && group != zero_guid && !matched_groups.contains(&group) {
                matched_groups.push(group);
            }
            raw.push(Raw {
                pid,
                exe,
                active: state == AudioSessionStateActive,
                peak,
                session_id,
                group,
                direct,
                volume,
            });
        }
        for r in raw {
            if r.direct || (r.group != zero_guid && matched_groups.contains(&r.group)) {
                out.push(AudioSession {
                    pid: r.pid,
                    exe: r.exe,
                    active: r.active,
                    peak: r.peak,
                    session_id: r.session_id,
                    volume: r.volume,
                });
            }
        }
    }
    out
}

/// Choose the best WASAPI process-loopback target PID from matching audio sessions.
fn choose_capture_session<'a>(
    player: Player,
    candidates: &'a [AudioSessionCandidate],
    current_pid: Option<u32>,
    current_has_signal: bool,
) -> Option<&'a AudioSessionCandidate> {
    let valid: Vec<&AudioSessionCandidate> = candidates.iter().filter(|c| c.pid != 0).collect();
    if valid.is_empty() {
        return None;
    }
    // Never interrupt a working capture that is already receiving live audio from a matching session.
    if current_has_signal {
        if let Some(cur) = current_pid {
            if let Some(existing) = valid.iter().copied().find(|c| c.pid == cur && (c.active || c.peaking)) {
                return Some(existing);
            }
        }
    }
    valid
        .into_iter()
        .max_by_key(|c| {
            let prefer_audio_host = player.is_apple_music()
                && (c.exe.eq_ignore_ascii_case("AMPLibraryAgent.exe")
                    || (!c.exe.is_empty() && !c.exe.eq_ignore_ascii_case("AppleMusic.exe")));
            (
                c.active && c.peaking,
                c.active,
                c.peaking,
                prefer_audio_host,
                Some(c.pid) == current_pid,
                std::cmp::Reverse(c.pid),
            )
        })
}

/// Resolve the active player and the exact PID to target with WASAPI process loopback.
///
/// Prefers the live audio session PID discovered through `IAudioSessionManager2` / `IAudioSessionEnumerator` (essential
/// for sandboxed UWP Apple Music, where audio renders in a different process than the UI `AppleMusic.exe`), falling
/// back to the process tree root when no audio session exists yet. Requires COM initialized on the calling thread.
pub unsafe fn resolve_audio_target(
    mode: PlayerMode,
    current_pid: Option<u32>,
    current_has_signal: bool,
) -> Option<AudioTarget> {
    let procs = snapshot_processes();
    let pid_map: HashMap<u32, String> = procs.iter().map(|(exe, pid, _)| (*pid, exe.clone())).collect();
    let find_proc = |exe_name: &str| -> Option<(u32, String)> {
        let matching: Vec<(u32, u32)> = procs
            .iter()
            .filter(|(exe, _, _)| exe.eq_ignore_ascii_case(exe_name))
            .map(|&(_, pid, parent)| (pid, parent))
            .collect();
        find_root(&matching).map(|pid| (pid, exe_name.to_string()))
    };

    let try_player = |player: Player, require_running_or_active_session: bool| -> Option<AudioTarget> {
        let ui_proc = find_proc(player.exe_name());
        let sessions = audio_sessions_with_pids(player, &pid_map);
        let has_active_session = sessions.iter().any(|s| s.active && s.pid != 0);
        if require_running_or_active_session && ui_proc.is_none() && !has_active_session {
            return None;
        }
        let candidates: Vec<AudioSessionCandidate> = sessions
            .iter()
            .map(|s| AudioSessionCandidate {
                pid: s.pid,
                exe: s.exe.clone(),
                active: s.active,
                peaking: s.peak > PEAK_EPS,
                session_id: s.session_id.clone(),
            })
            .collect();
        if let Some(best) = choose_capture_session(player, &candidates, current_pid, current_has_signal) {
            return Some(AudioTarget {
                player,
                pid: best.pid,
                exe: best.exe.clone(),
                active: best.active,
                from_session: true,
                session_id: best.session_id.clone(),
            });
        }
        // No audio session yet (e.g. app just started and hasn't opened audio): fall back to process root.
        let fallback = if player.is_apple_music() {
            find_proc("AMPLibraryAgent.exe").or(ui_proc)
        } else {
            ui_proc
        };
        fallback.map(|(pid, exe)| AudioTarget {
            player,
            pid,
            exe,
            active: false,
            from_session: false,
            session_id: String::new(),
        })
    };

    match mode {
        PlayerMode::AppleMusic => try_player(Player::AppleMusic, false),
        PlayerMode::Spotify => try_player(Player::Spotify, false),
        PlayerMode::Spotifast => try_player(Player::Spotifast, false),
        PlayerMode::Deezer => try_player(Player::Deezer, false),
        // the player the link follows first (link.rs picked it by what plays), then the others in ORDER
        PlayerMode::Auto => active().into_iter().chain(ORDER).find_map(|p| try_player(p, true)),
    }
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
        PlayerMode::Spotifast => find_player(Player::Spotifast),
        PlayerMode::Deezer => find_player(Player::Deezer),
        PlayerMode::Auto => ORDER.into_iter().find_map(find_player),
    }
}

/// Every player of `mode` that is running, in ORDER (one process snapshot).
pub fn running(mode: PlayerMode) -> Vec<Player> {
    let procs = snapshot_processes();
    ORDER.into_iter().filter(|p| {
        let one = match mode { PlayerMode::Auto => true, PlayerMode::AppleMusic => *p == Player::AppleMusic, PlayerMode::Spotify => *p == Player::Spotify,
                               PlayerMode::Spotifast => *p == Player::Spotifast, PlayerMode::Deezer => *p == Player::Deezer };
        one && procs.iter().any(|(exe, _, _)| exe.eq_ignore_ascii_case(p.exe_name()))
    }).collect()
}

/// The pids of every process named `exe` and of all processes they started (a player Spotifast runs for its audio).
fn process_tree(exe: &str) -> HashSet<u32> {
    let procs = snapshot_processes();
    let mut tree: HashSet<u32> = procs.iter().filter(|(e, _, _)| e.eq_ignore_ascii_case(exe)).map(|&(_, pid, _)| pid).collect();
    loop {
        let before = tree.len();
        for &(_, pid, parent) in &procs { if tree.contains(&parent) { tree.insert(pid); } }
        if tree.len() == before { return tree; }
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
        assert_eq!(PlayerMode::parse("player = spotifast"), PlayerMode::Spotifast);
        assert_eq!(PlayerMode::parse("Player = \"Deezer\"  # mine"), PlayerMode::Deezer);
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
    fn spotifast_and_deezer_ids_stay_apart() {
        // Spotifast's id is not Spotify's (nor the other way round): "spotifast" does not contain "spotify"
        assert!(Player::Spotifast.matches_aumid("spotifast.exe"));
        assert!(Player::Spotifast.matches_aumid("Plenty.Spotifast"));
        assert!(!Player::Spotify.matches_aumid("spotifast.exe"));
        assert!(!Player::Spotifast.matches_aumid("Spotify.exe"));
        // the Microsoft Store app's id, as Windows' media session gives it
        assert!(Player::Deezer.matches_aumid("Deezer.62021768415AF_q7m17pa7q8kj0!Deezer.Music"));
        assert!(!Player::Deezer.matches_aumid("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"));
        assert!(!Player::Spotify.matches_aumid("Deezer.62021768415AF_q7m17pa7q8kj0!Deezer.Music"));
        // every player has its own number, id, exe and place in the per-player arrays
        for (i, p) in ORDER.iter().enumerate() {
            assert_eq!(Player::from_u8(p.as_u8()), Some(*p));
            assert_eq!(Player::from_id(p.id()), Some(*p));
            assert!(p.index() < ORDER.len());
            for q in &ORDER[i + 1..] { assert!(p.as_u8() != q.as_u8() && p.exe_name() != q.exe_name() && p.id() != q.id()); }
        }
        assert_eq!(ORDER[0], Player::Spotify); // wins when several play, or none
        assert!(Player::Spotifast.is_spotify() == false && Player::Deezer.is_spotify() == false);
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

    #[test]
    fn matches_uwp_audio_session_metadata() {
        assert!(session_matches_player(
            Player::AppleMusic,
            "AMPLibraryAgent.exe",
            r"{0.0.0.00000000}.{dev}|\Device\HarddiskVolume3\Program Files\WindowsApps\AppleInc.AppleMusicWin_1.1792.39942.0_x64__nzyj5cx40ttqa\AMPLibraryAgent.exe%b{0}",
            "",
            "",
            ""
        ));
        assert!(session_matches_player(
            Player::AppleMusic,
            "mfpmp.exe",
            r"{0.0.0.00000000}.{dev}|#!#AppleInc.AppleMusicWin_nzyj5cx40ttqa!App%b{0}",
            "",
            "",
            ""
        ));
        assert!(session_matches_player(
            Player::AppleMusic,
            "svchost.exe",
            "",
            "",
            "Apple Music",
            ""
        ));
        assert!(!session_matches_player(
            Player::AppleMusic,
            "Spotify.exe",
            r"{0.0.0.00000000}.{dev}|\Device\HarddiskVolume3\Spotify.exe%b{0}",
            "",
            "",
            ""
        ));
        assert!(session_matches_player(
            Player::Spotify,
            "Spotify.exe",
            "",
            "",
            "",
            ""
        ));
    }

    #[test]
    fn prefers_active_peaking_uwp_audio_session_over_ui_process() {
        let ui = AudioSessionCandidate {
            pid: 20248,
            exe: "AppleMusic.exe".into(),
            active: false,
            peaking: false,
            session_id: String::new(),
        };
        let agent_idle = AudioSessionCandidate {
            pid: 14120,
            exe: "AMPLibraryAgent.exe".into(),
            active: false,
            peaking: false,
            session_id: String::new(),
        };
        let agent_active = AudioSessionCandidate {
            pid: 14120,
            exe: "AMPLibraryAgent.exe".into(),
            active: true,
            peaking: true,
            session_id: String::new(),
        };
        let mf_active = AudioSessionCandidate {
            pid: 33400,
            exe: "mfpmp.exe".into(),
            active: true,
            peaking: true,
            session_id: String::new(),
        };
        // Even when paused, prefer AMPLibraryAgent.exe over the UI AppleMusic.exe session.
        assert_eq!(
            choose_capture_session(Player::AppleMusic, &[ui.clone(), agent_idle.clone()], Some(20248), false)
                .map(|c| c.pid),
            Some(14120)
        );
        // When playback starts on another PID (e.g. mfpmp.exe or AMPLibraryAgent.exe), switch to it immediately.
        assert_eq!(
            choose_capture_session(Player::AppleMusic, &[ui.clone(), mf_active.clone()], Some(20248), false)
                .map(|c| c.pid),
            Some(33400)
        );
        // Once locked onto an active session delivering live signal, stay on it without flapping.
        assert_eq!(
            choose_capture_session(Player::AppleMusic, &[agent_active.clone(), mf_active.clone()], Some(14120), true)
                .map(|c| c.pid),
            Some(14120)
        );
        // Ignore pid 0 (system sounds).
        let zero = AudioSessionCandidate { pid: 0, exe: String::new(), active: true, peaking: true, session_id: String::new() };
        assert_eq!(choose_capture_session(Player::AppleMusic, &[zero], None, false), None);
    }
}

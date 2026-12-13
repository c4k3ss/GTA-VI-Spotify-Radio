//! Which desktop music app the station follows: the official Spotify app or Spotifast (a third-party Spotify client,
//! spotifast.exe, which shows in Windows' media controls through souvlaki). Picked automatically:
//! - link.rs looks at the media sessions every tick and follows the app that is playing (else the one it followed
//!   last, else the first one found), and records it here;
//! - beat.rs (audio capture) and inject.rs (volume mixer) then only take that app's processes. Before link.rs has
//!   picked one (or with no session at all), either app's processes count.
use std::sync::atomic::{AtomicUsize, Ordering};

/// (process name, lowercase text in its media session's app ID, name for the log)
pub const PLAYERS: &[(&str, &str, &str)] = &[
    ("Spotify.exe", "spotify", "Spotify"),
    ("spotifast.exe", "spotifast", "Spotifast"),
];

/// 0 = none picked yet (either app), else 1 + index into PLAYERS
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// The PLAYERS index of a process name.
pub fn exe_index(exe: &str) -> Option<usize> {
    PLAYERS.iter().position(|(e, _, _)| exe.eq_ignore_ascii_case(e))
}

/// The PLAYERS index of a media session's app ID (SourceAppUserModelId). Spotifast first: its ID holds no "spotify",
/// but a check for the longer name first keeps the two apart whatever IDs look like.
pub fn session_index(app_id: &str) -> Option<usize> {
    let id = app_id.to_lowercase();
    let mut order: Vec<usize> = (0..PLAYERS.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(PLAYERS[i].1.len()));
    order.into_iter().find(|&i| id.contains(PLAYERS[i].1))
}

pub fn active() -> Option<usize> {
    match ACTIVE.load(Ordering::Relaxed) { 0 => None, n => Some(n - 1) }
}

/// Record the app to follow; logs a change.
pub fn set_active(i: usize) {
    if ACTIVE.swap(i + 1, Ordering::SeqCst) != i + 1 {
        crate::log(&format!("player: following {} ({})", PLAYERS[i].2, PLAYERS[i].0));
    }
}

/// A process of this name is one to capture / lower: a player app, and the followed one once one is picked.
pub fn wanted_exe(exe: &str) -> bool {
    match (exe_index(exe), active()) {
        (Some(i), Some(a)) => i == a,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// Of the media sessions that are a player app (`(index, playing)` per session, in the system's order), the one to
/// follow: a playing one (the followed app first), else the followed app's, else the first.
pub fn pick(found: &[(usize, bool)], current: Option<usize>) -> Option<usize> {
    let playing: Vec<usize> = (0..found.len()).filter(|&k| found[k].1).collect();
    if let Some(&k) = playing.iter().find(|&&k| Some(found[k].0) == current) { return Some(k); }
    if let Some(&k) = playing.first() { return Some(k); }
    if let Some(k) = (0..found.len()).find(|&k| Some(found[k].0) == current) { return Some(k); }
    if found.is_empty() { None } else { Some(0) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names() {
        assert_eq!(exe_index("SPOTIFY.EXE"), Some(0));
        assert_eq!(exe_index("spotifast.exe"), Some(1));
        assert_eq!(exe_index("chrome.exe"), None);
        assert_eq!(session_index("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"), Some(0));
        assert_eq!(session_index("Spotify.exe"), Some(0));
        assert_eq!(session_index(r"C:\Users\x\AppData\Local\Programs\Spotifast\spotifast.exe"), Some(1));
        assert_eq!(session_index("Chrome"), None);
    }
    #[test]
    fn picking() {
        assert_eq!(pick(&[], None), None);
        assert_eq!(pick(&[(0, false), (1, true)], None), Some(1), "the playing one");
        assert_eq!(pick(&[(0, true), (1, true)], Some(1)), Some(1), "both playing: the followed one");
        assert_eq!(pick(&[(0, false), (1, false)], Some(1)), Some(1), "none playing: the followed one");
        assert_eq!(pick(&[(1, false), (0, false)], None), Some(0), "none playing, none followed: the first");
    }
}

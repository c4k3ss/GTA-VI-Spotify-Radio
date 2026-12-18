//! Which desktop music app the station follows: the official Spotify app or Spotifast (a third-party Spotify client,
//! spotifast.exe, which shows in Windows' media controls through souvlaki and plays through its own soloist.exe).
//! Picked automatically:
//! - link.rs looks at the media sessions every tick and, with more than one app open, at which app's audio is really
//!   sounding (inject::sounding_players). Both apps on one Spotify account are Spotify Connect devices: pressing play
//!   in one can turn it into a remote for the other, whose media session then says Playing without a sound of its own.
//!   So sound decides first, then the media session's Playing, then the app followed so far.
//! - A change of app must win two ticks in a row (`confirm`), so a gap between songs does not flip it back and forth.
//! - beat.rs (audio capture) and inject.rs (volume mixer) then only take that app's processes. Before one is picked (or
//!   with no session at all), either app's processes count.
use std::sync::atomic::{AtomicUsize, Ordering};

/// (process name, lowercase text in its media session's app ID, name for the log)
pub const PLAYERS: &[(&str, &str, &str)] = &[
    ("Spotify.exe", "spotify", "Spotify"),
    ("spotifast.exe", "spotifast", "Spotifast"),
];

/// 0 = none picked yet (either app), else 1 + index into PLAYERS
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// the app `confirm` was last asked to switch to (1 + index, 0 = none) and how many ticks in a row
static CANDIDATE: AtomicUsize = AtomicUsize::new(0);
static CANDIDATE_TICKS: AtomicUsize = AtomicUsize::new(0);
/// ticks in a row another app must win before the station follows it
pub const SWITCH_TICKS: usize = 2;

/// The PLAYERS index of a process name.
pub fn exe_index(exe: &str) -> Option<usize> {
    PLAYERS.iter().position(|(e, _, _)| exe.eq_ignore_ascii_case(e))
}

/// The PLAYERS index of a media session's app ID (SourceAppUserModelId). The longer name is checked first: Spotifast's
/// ID holds no "spotify", but this keeps the two apart whatever IDs look like.
pub fn session_index(app_id: &str) -> Option<usize> {
    let id = app_id.to_lowercase();
    let mut order: Vec<usize> = (0..PLAYERS.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(PLAYERS[i].1.len()));
    order.into_iter().find(|&i| id.contains(PLAYERS[i].1))
}

pub fn active() -> Option<usize> {
    match ACTIVE.load(Ordering::Relaxed) { 0 => None, n => Some(n - 1) }
}

fn set_active(i: usize, why: &str) {
    let prev = ACTIVE.load(Ordering::SeqCst);
    // a switch (not the first pick): stop feeding before beat.rs can see it and capture the new app at full volume
    if prev != 0 && prev != i + 1 { crate::inject::stop_feed_for_switch(); }
    if ACTIVE.swap(i + 1, Ordering::SeqCst) != i + 1 {
        crate::log(&format!("player: following {} ({}){why}", PLAYERS[i].2, PLAYERS[i].0));
    }
}

/// `pick` chose app `i` this tick (`sounding`: because its audio is the one sounding). Returns the app to follow now:
/// the first pick at once, a change only once the same app won SWITCH_TICKS ticks in a row.
pub fn confirm(i: usize, sounding: bool) -> usize {
    let why = if sounding { ": its audio is the one sounding" } else { "" };
    let Some(cur) = active() else { set_active(i, why); return i; };
    if cur == i {
        CANDIDATE.store(0, Ordering::Relaxed);
        CANDIDATE_TICKS.store(0, Ordering::Relaxed);
        return cur;
    }
    let n = if CANDIDATE.swap(i + 1, Ordering::Relaxed) == i + 1 { CANDIDATE_TICKS.fetch_add(1, Ordering::Relaxed) + 1 } else {
        CANDIDATE_TICKS.store(1, Ordering::Relaxed); 1
    };
    if n >= SWITCH_TICKS {
        CANDIDATE.store(0, Ordering::Relaxed);
        CANDIDATE_TICKS.store(0, Ordering::Relaxed);
        set_active(i, why);
        i
    } else {
        cur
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

/// Of the media sessions that are a player app (`(index, media session Playing, audio sounding)` per session, in the
/// system's order), the one to follow. In this order, the followed app first within each step:
/// 1. one whose audio is sounding (its sound is the music, whatever the media sessions say);
/// 2. one whose media session says Playing;
/// 3. the followed app's;
/// 4. the first.
pub fn pick(found: &[(usize, bool, bool)], current: Option<usize>) -> Option<usize> {
    let best = |want: &dyn Fn(&(usize, bool, bool)) -> bool| -> Option<usize> {
        let ks: Vec<usize> = (0..found.len()).filter(|&k| want(&found[k])).collect();
        ks.iter().copied().find(|&k| Some(found[k].0) == current).or(ks.first().copied())
    };
    best(&|f| f.2).or_else(|| best(&|f| f.1)).or_else(|| best(&|_| true))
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
        assert_eq!(pick(&[(0, false, false), (1, true, false)], None), Some(1), "the playing one");
        assert_eq!(pick(&[(0, true, false), (1, true, false)], Some(1)), Some(1), "both playing: the followed one");
        assert_eq!(pick(&[(0, false, false), (1, false, false)], Some(1)), Some(1), "none playing: the followed one");
        assert_eq!(pick(&[(1, false, false), (0, false, false)], None), Some(0), "none playing, none followed: the first");
        // the 2026-12-17 run: play pressed in Spotifast, which became a remote; the sound came from Spotify.exe
        assert_eq!(pick(&[(0, true, true), (1, true, false)], Some(0)), Some(0), "sound beats a remote's Playing");
        assert_eq!(pick(&[(0, false, true), (1, true, false)], Some(1)), Some(0), "sounding beats Playing, even followed");
        assert_eq!(pick(&[(0, true, true), (1, true, true)], Some(1)), Some(1), "both sounding: the followed one");
    }
    #[test]
    fn switching_needs_two_ticks() {
        ACTIVE.store(0, Ordering::SeqCst);
        CANDIDATE.store(0, Ordering::SeqCst);
        assert_eq!(confirm(1, false), 1, "the first pick is taken at once");
        assert_eq!(confirm(0, true), 1, "one tick for the other app: not yet");
        assert_eq!(confirm(1, false), 1, "back to the followed one: the count starts over");
        assert_eq!(confirm(0, true), 1);
        assert_eq!(confirm(0, true), 0, "two ticks in a row: switched");
        assert_eq!(active(), Some(0));
        assert_eq!(confirm(0, false), 0);
        ACTIVE.store(0, Ordering::SeqCst);
    }
}

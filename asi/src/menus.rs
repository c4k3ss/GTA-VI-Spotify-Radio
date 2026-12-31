//! `pause_in_menus = true` in vi_radio.toml (default off): the music app pauses while the game's pause menu or map is
//! open, and plays on when the player is back in the game. The game's clock tells: the pause menu and the map stop it,
//! while the radio and weapon wheels only slow it (to about a tenth, moving it at least every ~1.1 s) and the phone and
//! Alt+Tab leave it running (measured 2026-12-31 on VODKA continued 1.1.4 Native, build 1.0.2.1). Reads only.
use crate::game::rd;
use crate::probe::readable;

/// The in-game clock of build 1.0.2.1: day, month (from 0), year, hour, minute, second as u32 (as GTA VI RPC reads it).
const CLOCK: usize = 0x74df88c;
/// The function that sets the clock block up: (offset in the image, length, FNV-1a 64 of its bytes in build 1.0.2.1).
/// Only the hash is kept here, not the game's bytes; a build whose clock is set up elsewhere does not pass.
const CLOCK_SETUP: (usize, usize, u64) = (0x59f4b70, 32, 0x1a21b539ab841f9e);
/// The clock standing still this long is a paused game (the wheels' slow motion moves it at least every ~1.1 s).
pub const STILL_MS: u64 = 2000;

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

/// The clock's set-up code is build 1.0.2.1's, so CLOCK is the clock.
pub unsafe fn clock_found(image: usize) -> bool {
    let (rva, len, hash) = CLOCK_SETUP;
    image != 0 && readable(image + rva, len) && fnv1a(std::slice::from_raw_parts((image + rva) as *const u8, len)) == hash
}

/// The clock; None while it holds no date (before the world has loaded) or cannot be read.
pub unsafe fn clock(image: usize) -> Option<[u32; 6]> {
    if image == 0 || !readable(image + CLOCK, 24) { return None; }
    let c: [u32; 6] = std::array::from_fn(|i| rd(image + CLOCK + 4 * i));
    plausible(&c).then_some(c)
}

fn plausible(c: &[u32; 6]) -> bool { (1..=31).contains(&c[0]) && c[1] < 12 && c[3] < 24 && c[4] < 60 && c[5] < 60 }

/// Whether the clock has stood still for STILL_MS, as seen at the ticks it was read at.
#[derive(Default)]
pub struct Still { last: Option<[u32; 6]>, since_ms: u64 }

impl Still {
    /// This tick's clock (None: no date or unreadable, which is no pause) at `now_ms`.
    pub fn paused(&mut self, c: Option<[u32; 6]>, now_ms: u64) -> bool {
        match c {
            None => { self.last = None; false }
            Some(c) if self.last != Some(c) => { self.last = Some(c); self.since_ms = now_ms; false }
            Some(_) => now_ms.saturating_sub(self.since_ms) >= STILL_MS,
        }
    }
}

/// What pause_in_menus does with the followed app at a tick.
#[derive(Debug, PartialEq, Eq)]
pub enum Step { Pause, Resume, Forget, Nothing }

/// `held`: the game is paused (and not closing); `ours_paused`: pause_in_menus paused the app and has not resumed it;
/// `playing`: the app plays now; `ours`: it plays for the station (link.rs ours_playing); `keep`: the station still has
/// it (wanted, or in its grace), or on a close, it is to be handed back playing. Paused once per pause: an app the
/// player starts again meanwhile is left alone, and one they started at the end is not started twice.
pub fn step(held: bool, ours_paused: bool, playing: bool, ours: bool, keep: bool) -> Step {
    if held {
        if !ours_paused && playing && ours && keep { Step::Pause } else { Step::Nothing }
    } else if ours_paused {
        if !playing && ours && keep { Step::Resume } else { Step::Forget }
    } else {
        Step::Nothing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const C: [u32; 6] = [18, 9, 2019, 10, 4, 36];
    fn later(s: u32) -> [u32; 6] { let mut c = C; c[5] += s; c }

    #[test]
    fn a_still_clock_is_a_pause() {
        let mut s = Still::default();
        assert!(!s.paused(Some(C), 1_000));
        assert!(!s.paused(Some(C), 2_999)); // still under STILL_MS
        assert!(s.paused(Some(C), 3_000));
        assert!(!s.paused(Some(later(1)), 3_250)); // runs again
        // the wheels' slow motion: one game second about every real second is never a pause
        for i in 1..20u32 { assert!(!s.paused(Some(later(1 + i / 4)), 3_250 + 250 * i as u64), "tick {i}"); }
        // no date (loading) is no pause, and stillness counts from the first date seen after it
        assert!(!s.paused(None, 9_000));
        assert!(!s.paused(Some(C), 9_250));
        assert!(!s.paused(Some(C), 11_000));
        assert!(s.paused(Some(C), 11_250));
    }

    #[test]
    fn dates_that_are_no_clock() {
        assert!(plausible(&C));
        assert!(!plausible(&[0; 6]));
        assert!(!plausible(&[1, 12, 2019, 0, 0, 0]));
        assert!(!plausible(&[1, 0, 2019, 24, 0, 0]));
    }

    #[test]
    fn steps() {
        use Step::*;
        // the game pauses while the app plays for the station: paused once
        assert_eq!(step(true, false, true, true, true), Pause);
        assert_eq!(step(true, true, false, true, true), Nothing);
        // started again by the player during the pause: left alone, and forgotten when the game runs
        assert_eq!(step(true, true, true, true, true), Nothing);
        assert_eq!(step(false, true, true, true, true), Forget);
        // the game runs again: resumed where the station still has it
        assert_eq!(step(false, true, false, true, true), Resume);
        // ...not where it no longer does (its grace ran out meanwhile, or on a close not handed back)
        assert_eq!(step(false, true, false, true, false), Forget);
        // not ours, not playing, or not the station's: never paused
        assert_eq!(step(true, false, true, false, true), Nothing);
        assert_eq!(step(true, false, false, true, true), Nothing);
        assert_eq!(step(true, false, true, true, false), Nothing);
        assert_eq!(step(false, false, false, true, true), Nothing);
    }
}

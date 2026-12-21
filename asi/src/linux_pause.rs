//! Pure Linux bridge pause policy. Also compiled into the native helper's tests.
use std::time::Duration;

const RADIO_GAP: Duration = Duration::from_millis(300);

#[derive(Default)]
pub struct Station {
    left: Duration,
    active: bool,
}

impl Station {
    pub fn cancel(&mut self) { *self = Self::default(); }
    /// Paused time is not a gap in a receiver's audio.
    pub fn play(&mut self, want: bool, paused: bool, elapsed: Duration) -> bool {
        if want {
            self.active = true;
            self.left = Duration::ZERO;
        } else if !paused {
            self.left += elapsed;
        }
        let play = want || (self.active && self.left < RADIO_GAP);
        if !play { self.active = false; }
        play
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action { Play, Pause }

#[derive(Default)]
pub struct Playback {
    selected: bool,
    owned: bool,
    paused: bool,
    resume: bool,
    pause_sent: bool,
    manual: bool,
}

impl Playback {
    pub fn owns(&self) -> bool { self.owned || (self.resume && self.pause_sent) }

    /// Call `applied` only after a successful MPRIS call. Repeated Play attempts
    /// are rate-limited by the caller; a failed Pause must not grant resume credit.
    pub fn action(&mut self, selected: bool, paused: bool, playing: bool) -> Option<Action> {
        if !selected {
            let stop = self.owned && playing;
            *self = Self::default();
            return stop.then_some(Action::Pause);
        }
        if !self.selected {
            self.selected = true;
            self.manual = false;
        } else if self.owned && !self.paused && !playing {
            self.manual = true;
            self.owned = false;
        }
        if paused {
            // Capture eligibility once; menu -> map is one uninterrupted pause.
            if !self.paused { self.resume = self.owned && playing && !self.manual; }
            if !playing && !self.pause_sent { self.resume = false; }
            self.paused = true;
            return (self.resume && playing).then_some(Action::Pause);
        }
        if self.paused {
            self.paused = false;
            // Startup in a menu, or a desktop pause before opening it, cannot
            // acquire playback merely by closing the menu.
            if !self.resume || !self.pause_sent { self.manual = true; }
            self.resume = false;
            self.pause_sent = false;
        }
        if playing {
            self.owned = true;
            self.manual = false;
            None
        } else if !self.manual {
            Some(Action::Play)
        } else {
            None
        }
    }

    pub fn applied(&mut self, action: Action) {
        if action == Action::Pause {
            self.pause_sent = true;
            self.owned = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn owned_menu_map_resumes_but_manual_pause_does_not() {
        let mut p = Playback::default();
        assert_eq!(p.action(true, false, true), None);
        assert_eq!(p.action(true, true, true), Some(Action::Pause));
        p.applied(Action::Pause);
        assert_eq!(p.action(true, true, false), None);
        assert_eq!(p.action(true, true, false), None); // map
        assert_eq!(p.action(true, false, false), Some(Action::Play));
        p.applied(Action::Play);
        assert_eq!(p.action(true, false, true), None);
        assert_eq!(p.action(true, false, false), None); // desktop Pause
        assert_eq!(p.action(true, true, false), None);
        assert_eq!(p.action(true, false, false), None);
    }
    #[test]
    fn startup_paused_and_tune_away_never_resume() {
        let mut p = Playback::default();
        assert_eq!(p.action(true, true, false), None);
        assert_eq!(p.action(true, false, false), None);
        p.action(false, false, false);
        assert_eq!(p.action(true, false, false), Some(Action::Play));
        p.applied(Action::Play);
        p.action(true, false, true);
        assert_eq!(p.action(true, true, true), Some(Action::Pause));
        p.applied(Action::Pause);
        p.action(false, true, false);
        assert_eq!(p.action(false, false, false), None);
    }
    #[test]
    fn heartbeat_loss_drops_resume_credit() {
        let mut p = Playback::default();
        p.action(true, false, true);
        assert_eq!(p.action(true, true, true), Some(Action::Pause));
        p.applied(Action::Pause);
        assert!(p.owns());
        // Radio::stop resets this policy on a missing/stale/malformed request.
        p = Playback::default();
        assert!(!p.owns());
        assert_eq!(p.action(true, true, false), None);
        assert_eq!(p.action(true, false, false), None);
    }
    #[test]
    fn failed_pause_cannot_grant_resume_and_play_can_settle_asynchronously() {
        let mut p = Playback::default();
        assert_eq!(p.action(true, false, false), Some(Action::Play));
        p.applied(Action::Play);
        assert_eq!(p.action(true, false, false), Some(Action::Play));
        p.action(true, false, true);
        assert_eq!(p.action(true, true, true), Some(Action::Pause));
        // Pause failed; a desktop Pause is not ours to undo.
        assert_eq!(p.action(true, false, false), None);
    }
    #[test]
    fn pause_does_not_spend_last_car_grace() {
        let mut s = Station::default();
        assert!(!s.play(false, true, Duration::from_secs(100)));
        assert!(s.play(true, false, Duration::ZERO));
        assert!(s.play(false, false, Duration::from_millis(100)));
        assert!(s.play(false, true, Duration::from_secs(100)));
        assert!(s.play(false, false, Duration::from_millis(100)));
        assert!(!s.play(false, false, Duration::from_millis(100)));
        assert!(s.play(true, false, Duration::ZERO));
        s.cancel(); // explicit tune-away, not absence of mixer hits
        assert!(!s.play(false, true, Duration::ZERO));
    }
    #[test]
    fn one_poll_gap_is_debounced_but_radio_off_stops_promptly() {
        let mut s = Station::default();
        assert!(s.play(true, false, Duration::ZERO));
        assert!(s.play(false, false, Duration::from_millis(150)));
        assert!(s.play(true, false, Duration::from_millis(150))); // next mixer hit
        assert!(s.play(false, false, Duration::from_millis(150)));
        assert!(!s.play(false, false, Duration::from_millis(151)));
        // An audible receiver outside the car still asks for playback. Elapsed
        // time, the player's seat, and an assumed controller button do not stop it.
        assert!(s.play(true, false, Duration::from_secs(100)));
        assert!(s.play(true, false, Duration::from_secs(100)));
    }
}

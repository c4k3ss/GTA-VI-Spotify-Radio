//! No I/O: deadlines use caller-supplied monotonic durations.
use std::time::Duration;

const STABLE: Duration = Duration::from_millis(900);
const QUIET: Duration = Duration::from_millis(400);
const LIMIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Wait,
    MoveMuted,
    Release,
}

pub struct Handoff {
    started: Duration,
    paused_since: Option<Duration>,
    moved: bool,
    warned: bool,
}

impl Handoff {
    pub fn new(now: Duration) -> Self {
        Self {
            started: now,
            paused_since: None,
            moved: false,
            warned: false,
        }
    }

    /// A successful Pause reply is deliberately not an input. Require repeated
    /// observed non-playing status and a drained/stable monitor tail instead.
    /// None (MPRIS failure) revokes all accumulated evidence.
    pub fn step(&mut self, now: Duration, paused: Option<bool>, quiet_for: Duration) -> Step {
        if paused != Some(true) {
            self.paused_since = None;
            return Step::Wait;
        }
        let since = *self.paused_since.get_or_insert(now);
        if now.saturating_sub(since) < STABLE || (!self.moved && quiet_for < QUIET) {
            return Step::Wait;
        }
        if self.moved {
            Step::Release
        } else {
            Step::MoveMuted
        }
    }

    pub fn moved(&mut self, now: Duration) {
        self.moved = true;
        self.paused_since = None;
        self.started = now;
        self.warned = false;
    }

    pub fn warn_timeout(&mut self, now: Duration) -> bool {
        if !self.warned && now.saturating_sub(self.started) >= LIMIT {
            self.warned = true;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn pause_reply_is_not_silence_and_tail_must_drain() {
        let mut h = Handoff::new(ms(0));
        assert_eq!(h.step(ms(0), Some(false), ms(1000)), Step::Wait);
        assert_eq!(h.step(ms(150), Some(true), ms(0)), Step::Wait);
        assert_eq!(h.step(ms(1100), Some(true), ms(20)), Step::Wait);
        assert_eq!(h.step(ms(1500), Some(true), ms(420)), Step::MoveMuted);
        h.moved(ms(1500));
        assert_eq!(h.step(ms(1650), Some(true), ms(1000)), Step::Wait);
        assert_eq!(h.step(ms(2550), Some(true), ms(1000)), Step::Release);
    }

    #[test]
    fn routing_auto_resume_and_status_failure_restart_grace() {
        let mut h = Handoff::new(ms(0));
        h.moved(ms(0));
        h.step(ms(0), Some(true), ms(1000));
        assert_eq!(h.step(ms(800), Some(false), ms(1000)), Step::Wait);
        h.step(ms(1000), Some(true), ms(1000));
        assert_eq!(h.step(ms(1800), None, ms(1000)), Step::Wait);
        h.step(ms(2000), Some(true), ms(1000));
        assert_eq!(h.step(ms(2900), Some(true), ms(1000)), Step::Release);
    }

    #[test]
    fn deadline_never_forces_audible_release_and_can_recover() {
        let mut h = Handoff::new(ms(0));
        assert!(h.warn_timeout(ms(5000)));
        assert!(!h.warn_timeout(ms(6000)));
        assert_eq!(h.step(ms(6000), None, ms(6000)), Step::Wait);
        assert_eq!(h.step(ms(7000), Some(true), ms(6000)), Step::Wait);
        assert_eq!(h.step(ms(7900), Some(true), ms(6000)), Step::MoveMuted);
    }
}

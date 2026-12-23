//! Budgets that decide when to retry, change relay or give up.

use std::time::Duration;

use tokio::time::Instant;

use crate::progress::RelayLabel;

const REPLAY_BASE_DELAY: Duration = Duration::from_secs(1);
const REPLAY_MAX_DELAY: Duration = Duration::from_secs(30);
const REPLAY_MAX_FAILURES: u32 = 3;
/// Failures are consecutive only when they follow each other within this long,
/// so outages separated by healthy time cannot add up to a terminal one.
const REPLAY_FAILURE_DECAY: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplayAttempt {
    pub consecutive_failures: u32,
    pub delay: Duration,
    pub delay_cap: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayRequest {
    Retry(ReplayAttempt),
    /// The budget ran out; the caller must stop trusting this worker.
    Exhausted {
        consecutive_failures: u32,
    },
    /// Already exhausted and not cooled down.
    Refused,
}

/// Counts failures to complete work or hand it over durably. Only a durable
/// handoff or healthy time clears it: a received event proves nothing about
/// recovery capacity.
#[derive(Debug, Default)]
pub struct ReplayBudget {
    consecutive: u32,
    last_failure: Option<Instant>,
    exhausted: bool,
}

impl ReplayBudget {
    /// `jitter` in `0.0..=1.0` picks the delay from the whole `0..=cap` range.
    pub fn request(&mut self, now: Instant, jitter: f64) -> ReplayRequest {
        if self
            .last_failure
            .is_some_and(|at| now.duration_since(at) >= REPLAY_FAILURE_DECAY)
        {
            *self = Self::default();
        }
        if self.exhausted {
            return ReplayRequest::Refused;
        }
        self.consecutive += 1;
        self.last_failure = Some(now);
        if self.consecutive >= REPLAY_MAX_FAILURES {
            self.exhausted = true;
            return ReplayRequest::Exhausted {
                consecutive_failures: self.consecutive,
            };
        }
        let delay_cap = REPLAY_MAX_DELAY.min(REPLAY_BASE_DELAY * (1 << (self.consecutive - 1)));
        ReplayRequest::Retry(ReplayAttempt {
            consecutive_failures: self.consecutive,
            delay: delay_cap.mul_f64(jitter.clamp(0.0, 1.0)),
            delay_cap,
        })
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Relay failures since the last new event. Neither a connection nor a replayed
/// event clears them: a relay stuck on one sequence offers both forever.
#[derive(Debug, Default)]
pub struct RelayBudget {
    errors: u32,
    failovers: u32,
    stalls: u32,
    /// One of the errors was a frame that could not be handled.
    bad_frame: bool,
    /// The highest sequence seen, by [`RelayLabel`]. Each relay numbers its own
    /// events, and returning to one replays some of them.
    newest: [Option<u64>; 2],
}

impl RelayBudget {
    const MAX_FAILOVERS: u32 = 2;

    pub fn errors(&self) -> u32 {
        self.errors
    }

    pub fn record_event(&mut self, relay: RelayLabel, seq: u64) {
        let newest = &mut self.newest[relay as usize];
        if newest.is_none_or(|newest| seq > newest) {
            *newest = Some(seq);
            self.clear_failures();
        }
    }

    /// Any event from a source that may have nothing new between restarts. It
    /// excuses lost connections, but not a frame that fails on every replay.
    pub fn record_quiet_event(&mut self, relay: RelayLabel, seq: u64) {
        self.record_event(relay, seq);
        if !self.bad_frame {
            self.clear_failures();
        }
    }

    fn clear_failures(&mut self) {
        *self = Self {
            newest: self.newest,
            ..Self::default()
        };
    }

    pub fn record_error(&mut self, bad_frame: bool) -> u32 {
        self.errors += 1;
        self.bad_frame |= bad_frame;
        self.errors
    }

    pub fn record_stall(&mut self) -> u32 {
        self.stalls += 1;
        self.stalls
    }

    /// Spend one relay change, or refuse once both relays had their turn.
    pub fn take_failover(&mut self) -> bool {
        if self.failovers >= Self::MAX_FAILOVERS {
            return false;
        }
        *self = Self {
            failovers: self.failovers + 1,
            newest: self.newest,
            ..Self::default()
        };
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt(request: ReplayRequest) -> ReplayAttempt {
        match request {
            ReplayRequest::Retry(attempt) => attempt,
            other => panic!("expected a retry, got {other:?}"),
        }
    }

    #[test]
    fn delay_is_full_jitter_under_a_doubling_cap() {
        let now = Instant::now();
        let mut budget = ReplayBudget::default();
        let first = attempt(budget.request(now, 0.5));
        assert_eq!(first.delay_cap, Duration::from_secs(1));
        assert_eq!(first.delay, Duration::from_millis(500));
        let second = attempt(budget.request(now, 1.0));
        assert_eq!(second.delay_cap, Duration::from_secs(2));
        assert_eq!(second.delay, Duration::from_secs(2));
    }

    #[test]
    fn exhausts_once_then_refuses_until_healthy_time_passed() {
        let start = Instant::now();
        let mut budget = ReplayBudget::default();
        attempt(budget.request(start, 0.0));
        attempt(budget.request(start, 0.0));
        assert_eq!(
            budget.request(start, 0.0),
            ReplayRequest::Exhausted {
                consecutive_failures: 3
            }
        );
        assert_eq!(budget.request(start, 0.0), ReplayRequest::Refused);
        let later = start + REPLAY_FAILURE_DECAY;
        assert_eq!(attempt(budget.request(later, 0.0)).consecutive_failures, 1);
    }

    #[test]
    fn a_healthy_interval_or_a_handoff_clears_the_burst() {
        let start = Instant::now();
        let mut budget = ReplayBudget::default();
        attempt(budget.request(start, 0.0));
        let close = start + REPLAY_FAILURE_DECAY / 2;
        assert_eq!(attempt(budget.request(close, 0.0)).consecutive_failures, 2);
        budget.clear();
        assert_eq!(attempt(budget.request(close, 0.0)).consecutive_failures, 1);
        let healthy = close + REPLAY_FAILURE_DECAY;
        assert_eq!(
            attempt(budget.request(healthy, 0.0)).consecutive_failures,
            1
        );
    }

    #[test]
    fn only_a_new_event_restores_the_failover_budget() {
        use RelayLabel::{Primary, Secondary};
        let mut budget = RelayBudget::default();
        budget.record_event(Primary, 70);
        budget.record_event(Secondary, 5_000);
        for _ in 0..2 {
            budget.record_error(false);
            budget.record_error(false);
            assert_eq!(budget.record_error(false), 3);
            assert!(budget.take_failover());
            assert_eq!(budget.errors(), 0);
        }
        for (relay, seq) in [(Primary, 70), (Primary, 69), (Secondary, 5_000)] {
            budget.record_event(relay, seq);
            assert!(!budget.take_failover(), "{seq} was seen before");
        }
        // Lower than the secondary's, but new on the primary.
        budget.record_event(Primary, 71);
        assert!(budget.take_failover());
    }

    #[test]
    fn a_quiet_source_is_excused_lost_connections_but_not_bad_frames() {
        let relay = RelayLabel::Primary;
        let mut budget = RelayBudget::default();
        budget.record_quiet_event(relay, 70);
        budget.record_error(false);
        budget.record_quiet_event(relay, 70);
        assert_eq!(budget.errors(), 0);

        budget.record_error(true);
        budget.record_quiet_event(relay, 70);
        assert_eq!(budget.record_error(true), 2);
        budget.record_quiet_event(relay, 71);
        assert_eq!(budget.errors(), 0);
    }
}

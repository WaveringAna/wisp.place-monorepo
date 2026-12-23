//! How far behind the relay's own clock the accepted events are.

use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat};
use serde::Serialize;

pub const READY_MAX_AGE_MS: i64 = 5 * 60_000;
/// Relay clocks may run slightly ahead of ours; beyond this they are not trusted.
const CLOCK_SKEW_MS: i64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RelayLabel {
    Primary,
    Secondary,
}

impl RelayLabel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReplayStatus {
    Unknown,
    Invalid,
    CaughtUp,
    CatchingUp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplayAge {
    pub status: ReplayStatus,
    pub age_ms: Option<i64>,
    /// Never true before a trusted timestamp was seen.
    pub ready: bool,
}

/// Progress of one relay since it became active.
#[derive(Clone, Debug)]
pub struct Progress {
    pub relay: RelayLabel,
    /// The newest trusted event time. PDSes stamp their own events, so an old
    /// stamp must not pull it back, nor an unusable one refresh it.
    pub source_time_ms: Option<i64>,
    pub sequence: Option<u64>,
    pub invalid_timestamps: u64,
    last_was_invalid: bool,
    observed: bool,
}

impl Progress {
    pub fn new(relay: RelayLabel) -> Self {
        Self {
            relay,
            source_time_ms: None,
            sequence: None,
            invalid_timestamps: 0,
            last_was_invalid: false,
            observed: false,
        }
    }

    /// Record an accepted event. Returns the replay age when this is the first
    /// event since the relay became active and it is older than readiness
    /// allows: numeric cursors say nothing about age before that.
    pub fn observe(&mut self, seq: u64, time: Option<&str>, now_ms: i64) -> Option<i64> {
        let trusted = time.and_then(|time| trusted_time(time, now_ms));
        self.sequence = Some(seq);
        self.last_was_invalid = trusted.is_none();
        match trusted {
            Some(ms) => self.source_time_ms = self.source_time_ms.max(Some(ms)),
            None => self.invalid_timestamps += 1,
        }
        if std::mem::replace(&mut self.observed, true) {
            return None;
        }
        let age = self.age(now_ms);
        age.age_ms
            .filter(|_| age.status == ReplayStatus::CatchingUp)
    }

    pub fn age(&self, now_ms: i64) -> ReplayAge {
        let Some(source) = self.source_time_ms else {
            let status = if self.last_was_invalid {
                ReplayStatus::Invalid
            } else {
                ReplayStatus::Unknown
            };
            return ReplayAge {
                status,
                age_ms: None,
                ready: false,
            };
        };
        let age_ms = (now_ms - source).max(0);
        let ready = age_ms <= READY_MAX_AGE_MS;
        ReplayAge {
            status: if ready {
                ReplayStatus::CaughtUp
            } else {
                ReplayStatus::CatchingUp
            },
            age_ms: Some(age_ms),
            ready,
        }
    }
}

/// Allow clock skew up to one minute. There is no lower bound: a real replay can be old.
pub fn trusted_time(time: &str, now_ms: i64) -> Option<i64> {
    parse_time(time).filter(|ms| *ms <= now_ms + CLOCK_SKEW_MS)
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Epoch milliseconds of an event's `time`. Accepts what `Date.parse` does for
/// ISO dates; a missing offset means UTC.
pub fn parse_time(time: &str) -> Option<i64> {
    if let Ok(at) = DateTime::parse_from_rfc3339(time) {
        return Some(at.timestamp_millis());
    }
    let at = NaiveDateTime::parse_from_str(time, "%Y-%m-%dT%H:%M:%S%.f")
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(time, "%Y-%m-%d")
                .ok()?
                .and_hms_opt(0, 0, 0)
        })?;
    Some(at.and_utc().timestamp_millis())
}

/// `Date.prototype.toISOString`.
pub fn iso_time(ms: i64) -> Option<String> {
    DateTime::from_timestamp_millis(ms).map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_777_636_800_000;

    fn at(offset_ms: i64) -> String {
        iso_time(NOW + offset_ms).unwrap()
    }

    #[test]
    fn a_recent_event_is_caught_up_up_to_the_threshold() {
        let mut progress = Progress::new(RelayLabel::Primary);
        assert_eq!(progress.observe(7, Some(&at(-READY_MAX_AGE_MS)), NOW), None);
        assert_eq!(progress.sequence, Some(7));
        let age = progress.age(NOW);
        assert_eq!(
            (age.status, age.age_ms, age.ready),
            (ReplayStatus::CaughtUp, Some(READY_MAX_AGE_MS), true)
        );
        assert!(!progress.age(NOW + 1).ready);
    }

    #[test]
    fn unusable_times_never_claim_readiness() {
        let future = at(3_600_000);
        for time in [Some("garbage"), Some(""), Some(future.as_str()), None] {
            let mut progress = Progress::new(RelayLabel::Primary);
            assert_eq!(progress.observe(1, time, NOW), None);
            let age = progress.age(NOW);
            assert_eq!((age.status, age.ready), (ReplayStatus::Invalid, false));
        }
        let mut skewed = Progress::new(RelayLabel::Primary);
        skewed.observe(1, Some(&at(5_000)), NOW);
        assert_eq!(skewed.age(NOW).age_ms, Some(0));
    }

    #[test]
    fn old_and_unusable_times_keep_the_trusted_one_ageing() {
        let mut progress = Progress::new(RelayLabel::Primary);
        progress.observe(1, Some(&at(-1_000)), NOW);
        progress.observe(2, Some("garbage"), NOW);
        progress.observe(3, Some(&at(-172_800_000)), NOW);
        assert_eq!(progress.sequence, Some(3));
        assert_eq!(progress.invalid_timestamps, 1);
        assert_eq!(progress.age(NOW).age_ms, Some(1_000));
        assert!(!progress.age(NOW + READY_MAX_AGE_MS).ready);
    }

    #[test]
    fn reports_a_stale_start_once() {
        let mut progress = Progress::new(RelayLabel::Secondary);
        assert_eq!(
            progress.observe(1, Some(&at(-3_600_000)), NOW),
            Some(3_600_000)
        );
        assert_eq!(progress.observe(2, Some(&at(-3_000_000)), NOW), None);
        let mut fresh = Progress::new(RelayLabel::Secondary);
        assert_eq!(fresh.observe(1, Some(&at(-1_000)), NOW), None);
        assert_eq!(fresh.observe(2, Some(&at(-3_600_000)), NOW), None);
    }

    #[test]
    fn an_unobserved_relay_is_unknown() {
        let age = Progress::new(RelayLabel::Primary).age(NOW);
        assert_eq!((age.status, age.ready), (ReplayStatus::Unknown, false));
    }

    #[test]
    fn trusts_any_age_but_no_future() {
        assert_eq!(trusted_time("1970-01-01T00:00:00Z", NOW), Some(0));
        assert!(trusted_time(&at(CLOCK_SKEW_MS), NOW).is_some());
        assert_eq!(trusted_time(&at(CLOCK_SKEW_MS + 1), NOW), None);
    }

    #[test]
    fn parses_the_times_relays_send() {
        for time in [
            "2026-05-01T12:00:00.000Z",
            "2026-05-01T12:00:00Z",
            "2026-05-01T14:00:00.000+02:00",
            "2026-05-01T12:00:00.000123456Z",
            "2026-05-01T12:00:00",
        ] {
            assert_eq!(parse_time(time), Some(NOW), "{time}");
        }
        assert_eq!(parse_time("not a time"), None);
        assert_eq!(iso_time(NOW).unwrap(), "2026-05-01T12:00:00.000Z");
    }
}

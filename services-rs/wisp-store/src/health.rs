//! Read health of one S3 source: the typed outage error and its circuit breaker.
use crate::metadata::now_ms;
use parking_lot::Mutex;
use serde::Serialize;
use std::sync::Arc;

const FAILURE_THRESHOLD: u64 = 3;
const COOLDOWN_MS: i64 = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Authentication,
    Network,
    Service,
    Timeout,
    Unknown,
    CircuitOpen,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Authentication => "authentication",
            Self::Network => "network",
            Self::Service => "service",
            Self::Timeout => "timeout",
            Self::Unknown => "unknown",
            Self::CircuitOpen => "circuit-open",
        }
    }
}

/// The source of truth could not answer, which is not the same as an object being absent. Holds
/// only safe values: never a key, bucket, endpoint or driver message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("Storage is temporarily unavailable")]
pub struct StorageUnavailable {
    /// TypeScript's `StorageReadOperation` name.
    pub operation: &'static str,
    pub kind: Kind,
}

/// The outage behind `error`, when that is what it is.
pub fn unavailable(error: &anyhow::Error) -> Option<&StorageUnavailable> {
    error.downcast_ref()
}

/// Snapshot of a source's read health, with the TypeScript field names.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadHealth {
    pub configured: bool,
    pub status: &'static str,
    pub breaker: &'static str,
    pub consecutive_failures: u64,
    pub total_failures: u64,
    pub total_successes: u64,
    pub circuit_rejections: u64,
    pub last_success_at: Option<i64>,
    pub last_failure_at: Option<i64>,
    pub last_error_kind: Option<&'static str>,
    pub last_success_age_ms: Option<u64>,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Breaker {
    #[default]
    Closed,
    Open {
        until: i64,
    },
    HalfOpen,
}

#[derive(Default)]
struct State {
    breaker: Breaker,
    consecutive_failures: u64,
    total_failures: u64,
    total_successes: u64,
    circuit_rejections: u64,
    last_success_at: Option<i64>,
    last_failure_at: Option<i64>,
    last_error_kind: Option<Kind>,
}

#[derive(Default)]
pub(crate) struct Health(Mutex<State>);

/// Leave to do one read. Dropped without a verdict (the caller went away), a probe hands the
/// breaker to the next read and counts as nothing.
pub(crate) struct Permit {
    health: Arc<Health>,
    probe: bool,
    settled: bool,
}

impl Health {
    pub fn begin(self: &Arc<Self>, operation: &'static str) -> Result<Permit, StorageUnavailable> {
        self.begin_at(operation, now_ms())
    }

    fn begin_at(
        self: &Arc<Self>,
        operation: &'static str,
        now: i64,
    ) -> Result<Permit, StorageUnavailable> {
        let mut state = self.0.lock();
        let probe = match state.breaker {
            Breaker::Closed => false,
            Breaker::Open { until } if now >= until => {
                state.breaker = Breaker::HalfOpen;
                true
            }
            Breaker::Open { .. } | Breaker::HalfOpen => {
                state.circuit_rejections += 1;
                return Err(StorageUnavailable {
                    operation,
                    kind: Kind::CircuitOpen,
                });
            }
        };
        Ok(Permit {
            health: self.clone(),
            probe,
            settled: false,
        })
    }

    pub fn snapshot(&self) -> ReadHealth {
        let state = self.0.lock();
        let (breaker, status) = match state.breaker {
            Breaker::Closed if state.consecutive_failures > 0 => ("closed", "degraded"),
            Breaker::Closed => ("closed", "healthy"),
            Breaker::Open { .. } => ("open", "unavailable"),
            Breaker::HalfOpen => ("half-open", "unavailable"),
        };
        ReadHealth {
            configured: true,
            status,
            breaker,
            consecutive_failures: state.consecutive_failures,
            total_failures: state.total_failures,
            total_successes: state.total_successes,
            circuit_rejections: state.circuit_rejections,
            last_success_at: state.last_success_at,
            last_failure_at: state.last_failure_at,
            last_error_kind: state.last_error_kind.map(Kind::as_str),
            last_success_age_ms: state
                .last_success_at
                .map(|at| (now_ms() - at).max(0) as u64),
        }
    }
}

impl ReadHealth {
    /// No S3 source: the disk is the source of truth.
    pub(crate) fn not_configured() -> Self {
        Self {
            configured: false,
            status: "not-configured",
            ..Health::default().snapshot()
        }
    }
}

impl Permit {
    pub fn success(mut self) {
        self.settled = true;
        let mut state = self.health.0.lock();
        state.total_successes += 1;
        state.consecutive_failures = 0;
        state.last_success_at = Some(now_ms());
        state.breaker = Breaker::Closed;
    }

    pub fn failure(self, kind: Kind) {
        self.failure_at(kind, now_ms());
    }

    fn failure_at(mut self, kind: Kind, now: i64) {
        self.settled = true;
        let mut state = self.health.0.lock();
        state.total_failures += 1;
        state.consecutive_failures += 1;
        state.last_failure_at = Some(now);
        state.last_error_kind = Some(kind);
        if self.probe || state.consecutive_failures >= FAILURE_THRESHOLD {
            state.breaker = Breaker::Open {
                until: now + COOLDOWN_MS,
            };
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if self.probe && !self.settled {
            let mut state = self.health.0.lock();
            if state.breaker == Breaker::HalfOpen {
                state.breaker = Breaker::Open { until: 0 };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fail(health: &Arc<Health>, now: i64) {
        let Ok(permit) = health.begin_at("get", now) else {
            panic!("the breaker is not closed")
        };
        permit.failure_at(Kind::Timeout, now);
    }

    #[test]
    fn three_failures_open_the_breaker_and_a_probe_closes_it() {
        let health = Arc::new(Health::default());
        fail(&health, 1_000);
        assert_eq!(health.snapshot().status, "degraded");
        fail(&health, 1_000);
        fail(&health, 1_000);
        let rejected = health.begin_at("exists", 5_999).err().unwrap();
        assert_eq!(
            (rejected.operation, rejected.kind),
            ("exists", Kind::CircuitOpen)
        );
        let snapshot = health.snapshot();
        assert_eq!((snapshot.breaker, snapshot.circuit_rejections), ("open", 1));
        assert_eq!(
            (snapshot.status, snapshot.last_error_kind),
            ("unavailable", Some("timeout"))
        );

        let probe = health.begin_at("get", 6_000).ok().unwrap();
        assert_eq!(health.snapshot().breaker, "half-open");
        assert!(
            health.begin_at("get", 6_000).is_err(),
            "one probe at a time"
        );
        probe.success();
        assert_eq!(health.snapshot().status, "healthy");
    }

    #[test]
    fn a_failed_probe_reopens_and_an_abandoned_one_hands_over() {
        let health = Arc::new(Health::default());
        (0..3).for_each(|_| fail(&health, 0));
        health
            .begin_at("get", 5_000)
            .ok()
            .unwrap()
            .failure_at(Kind::Service, 5_000);
        assert!(health.begin_at("get", 9_999).is_err());
        drop(health.begin_at("get", 10_000).ok().unwrap());
        assert_eq!(
            health.snapshot().total_failures,
            4,
            "abandoning is not a failure"
        );
        assert!(
            health.begin_at("get", 10_000).is_ok(),
            "the next read probes at once"
        );
    }

    #[test]
    fn abandoned_ordinary_reads_count_as_nothing() {
        let health = Arc::new(Health::default());
        (0..4).for_each(|_| drop(health.begin("getStream")));
        let snapshot = health.snapshot();
        assert_eq!(
            (
                snapshot.breaker,
                snapshot.total_failures,
                snapshot.total_successes
            ),
            ("closed", 0, 0)
        );
    }
}

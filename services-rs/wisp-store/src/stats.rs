//! Counters exposed on the observability endpoints.
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Keys whose reads may await a flush at once; reads of further keys are counted as dropped.
const MAX_PENDING_KEYS: u64 = 10_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct TierStats {
    pub bytes: u64,
    pub items: u64,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

/// Bytes and objects of a tier that does not count reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct TierSize {
    pub bytes: u64,
    pub items: u64,
}

/// `TieredStorage.getStats()`
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hot: Option<TierStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warm: Option<TierSize>,
    pub cold: TierSize,
    pub total_hits: u64,
    pub total_misses: u64,
    pub hit_rate: f64,
}

/// `TieredStorage.getAccessStatsBufferStats()`
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessStats {
    pub pending_keys: u64,
    pub flushed_keys: u64,
    pub dropped_reads: u64,
}

/// The warm disk tier's fill against its cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarmUsage {
    pub used_bytes: u64,
    pub max_bytes: u64,
}

/// Budget and totals of the buffered access statistics, shared by both cache tiers.
pub(crate) struct AccessCounters {
    limit: u64,
    pending: AtomicU64,
    flushed: AtomicU64,
    dropped: AtomicU64,
}

impl Default for AccessCounters {
    fn default() -> Self {
        Self::with_limit(MAX_PENDING_KEYS)
    }
}

impl AccessCounters {
    pub fn with_limit(limit: u64) -> Self {
        Self {
            limit,
            pending: AtomicU64::new(0),
            flushed: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// Room to remember one more key; a refusal drops this read from the statistics.
    pub fn reserve(&self) -> bool {
        let reserved = self
            .pending
            .try_update(Relaxed, Relaxed, |n| (n < self.limit).then_some(n + 1))
            .is_ok();
        if !reserved {
            self.dropped.fetch_add(1, Relaxed);
        }
        reserved
    }

    pub fn release(&self, written: bool) {
        self.pending.fetch_sub(1, Relaxed);
        self.flushed.fetch_add(u64::from(written), Relaxed);
    }

    pub fn stats(&self) -> AccessStats {
        AccessStats {
            pending_keys: self.pending.load(Relaxed),
            flushed_keys: self.flushed.load(Relaxed),
            dropped_reads: self.dropped.load(Relaxed),
        }
    }
}

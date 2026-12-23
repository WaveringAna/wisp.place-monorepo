//! Aggregated visibility for hosting's deliberate fail-closed 503s.
//!
//! One summary line per site and reason when the window flushes, never one per request. Distinct
//! sites per window are capped and the rest counted under `other`. Lines carry the site's
//! did/rkey and nothing from the request itself.
use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard},
};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};

const MAX_SITES: usize = 500;
const OVERFLOW_SITE: &str = "other";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Reason {
    Updating,
    ManifestMiss,
    CidMiss,
    CidMismatch,
    StorageUnavailable,
}

impl Reason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Updating => "updating",
            Self::ManifestMiss => "manifest-miss",
            Self::CidMiss => "cid-miss",
            Self::CidMismatch => "cid-mismatch",
            Self::StorageUnavailable => "storage-unavailable",
        }
    }
}

/// Why a 503 was built, attached to the response: only the one a request returns is counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Cause {
    pub reason: Reason,
    /// What the 503 did about repair: the queue's answer, or `none` when it asked for none.
    pub revalidate: &'static str,
}

struct Bucket {
    count: u64,
    first_at: DateTime<Utc>,
    last_at: DateTime<Utc>,
    revalidate: Map<String, Value>,
}

#[derive(Default)]
struct Window {
    sites: HashMap<String, HashMap<Reason, Bucket>>,
}

pub(crate) struct UnavailableLog {
    max_sites: usize,
    window: Mutex<Window>,
}

impl Default for UnavailableLog {
    fn default() -> Self {
        Self {
            max_sites: MAX_SITES,
            window: Mutex::default(),
        }
    }
}

impl UnavailableLog {
    fn window(&self) -> MutexGuard<'_, Window> {
        self.window
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn record(&self, did: &str, rkey: &str, cause: Cause) {
        let now = Utc::now();
        let mut site = format!("{did}/{rkey}");
        let sites = &mut self.window().sites;
        if sites.len() >= self.max_sites && !sites.contains_key(&site) {
            site = OVERFLOW_SITE.to_owned();
        }
        let bucket = sites
            .entry(site)
            .or_default()
            .entry(cause.reason)
            .or_insert_with(|| Bucket {
                count: 0,
                first_at: now,
                last_at: now,
                revalidate: Map::new(),
            });
        bucket.count += 1;
        bucket.last_at = now;
        let outcome = bucket
            .revalidate
            .entry(cause.revalidate)
            .or_insert(json!(0));
        *outcome = json!(outcome.as_u64().unwrap_or(0) + 1);
    }

    /// Start a new window and return one summary per site and reason of the finished one.
    pub fn take(&self) -> Vec<Value> {
        let finished = std::mem::take(&mut *self.window());
        let iso = |at: DateTime<Utc>| at.to_rfc3339_opts(SecondsFormat::Millis, true);
        let mut summaries = Vec::new();
        for (site, buckets) in finished.sites {
            for (reason, bucket) in buckets {
                summaries.push(json!({
                    "site": site,
                    "reason": reason.as_str(),
                    "count": bucket.count,
                    "firstAt": iso(bucket.first_at),
                    "lastAt": iso(bucket.last_at),
                    "revalidate": bucket.revalidate,
                }));
            }
        }
        summaries
    }

    /// End the window. The caller decides how long one is.
    pub fn flush(&self) {
        for summary in self.take() {
            tracing::info!(target: "hosting-service", context = %summary, "[FailClosed] 503 summary");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MISS: Cause = Cause {
        reason: Reason::CidMiss,
        revalidate: "enqueued",
    };

    #[test]
    fn a_burst_is_one_line_per_site_and_reason() {
        let log = UnavailableLog::default();
        for i in 0..1000 {
            let revalidate = if i < 3 { "enqueued" } else { "none" };
            log.record("did:a", "s", Cause { revalidate, ..MISS });
        }
        let updating = Cause {
            reason: Reason::Updating,
            revalidate: "none",
        };
        log.record("did:a", "s", updating);
        let mut lines = log.take();
        lines.sort_by_key(|line| line["count"].as_u64());
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["reason"], "updating");
        assert_eq!(lines[1]["site"], "did:a/s");
        assert_eq!(lines[1]["reason"], "cid-miss");
        assert_eq!(lines[1]["count"], 1000);
        assert_eq!(lines[1]["revalidate"], json!({"enqueued": 3, "none": 997}));
        assert!(lines[1]["firstAt"].as_str() <= lines[1]["lastAt"].as_str());
        assert!(log.take().is_empty());
    }

    #[test]
    fn distinct_sites_are_capped() {
        let log = UnavailableLog {
            max_sites: 2,
            ..Default::default()
        };
        for rkey in ["a", "b", "c", "d", "a"] {
            log.record("did:a", rkey, MISS);
        }
        let mut lines: Vec<_> = log
            .take()
            .into_iter()
            .map(|line| {
                (
                    line["site"].as_str().unwrap().to_owned(),
                    line["count"].clone(),
                )
            })
            .collect();
        lines.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            lines,
            [
                ("did:a/a".into(), json!(2)),
                ("did:a/b".into(), json!(1)),
                ("other".into(), json!(2))
            ]
        );
    }
}

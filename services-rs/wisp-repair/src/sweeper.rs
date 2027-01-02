//! Re-checks cached sites the owner's PDS reported as `RecordNotFound`.
//!
//! A mark only ever comes from a confirmed `RecordNotFound` on the owner's current PDS. An
//! unreachable, deactivated or taken-down PDS leaves the site untouched, so an account that is away
//! for months comes back to its site. Purging re-reads the record under the site lock before
//! removing anything, and removes only cached files: domain claims are never touched here.

use std::time::Duration;

use anyhow::Result;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use wisp_at::{Lookup, Resources};
use wisp_projection::AbsentSiteMark;

use crate::policy::error_kind;
use crate::work::SharedWork;
use crate::{now_ms, pause};

const PURGE_MIN_CHECKS: i32 = 3;
const PURGE_MIN_AGE_SECONDS: i64 = 30 * 24 * 60 * 60;
const SWEEP_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const FIRST_SWEEP_DELAY: Duration = Duration::from_secs(10 * 60);
const SWEEP_BATCH: i64 = 100;
const LOOKUP_DEADLINE: Duration = Duration::from_secs(60);
const LOOKUP_BYTE_BUDGET: u64 = 4 * 1024 * 1024;

pub(crate) async fn run(work: SharedWork, stop: CancellationToken) {
    let mut delay = FIRST_SWEEP_DELAY;
    while pause(&stop, delay).await {
        match sweep(&work, &stop, now_ms() / 1000).await {
            Ok(Sweep { checked: 0, .. }) => {}
            Ok(Sweep {
                checked,
                restored,
                counted,
                purged,
                skipped,
            }) => {
                info!(
                    checked,
                    restored, counted, purged, skipped, "[AbsentSites] Sweep complete"
                );
            }
            Err(_) => warn!("[AbsentSites] Sweep failed"),
        }
        delay = SWEEP_INTERVAL;
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Sweep {
    checked: usize,
    restored: usize,
    counted: usize,
    purged: usize,
    skipped: usize,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Restored,
    Counted,
    Purged,
    Skipped,
}

/// One pass over marked sites, oldest first. A failure on one site never stops the pass.
pub(crate) async fn sweep(
    work: &SharedWork,
    stop: &CancellationToken,
    now_seconds: i64,
) -> Result<Sweep> {
    let mut result = Sweep::default();
    for site in work.absent_sites(SWEEP_BATCH).await? {
        if stop.is_cancelled() {
            break;
        }
        result.checked += 1;
        let outcome = recheck(work, &site, stop, now_seconds)
            .await
            .unwrap_or_else(|error| {
                warn!(
                    errorKind = error_kind(&error),
                    "[AbsentSites] Check failed; leaving {}/{} as is", site.did, site.rkey
                );
                Outcome::Skipped
            });
        match outcome {
            Outcome::Restored => result.restored += 1,
            Outcome::Counted => result.counted += 1,
            Outcome::Purged => result.purged += 1,
            Outcome::Skipped => result.skipped += 1,
        }
    }
    Ok(result)
}

async fn recheck(
    work: &SharedWork,
    site: &AbsentSiteMark,
    stop: &CancellationToken,
    now_seconds: i64,
) -> Result<Outcome> {
    let (did, rkey) = (site.did.as_str(), site.rkey.as_str());
    let resources = Resources::new(Some(LOOKUP_DEADLINE), Some(LOOKUP_BYTE_BUDGET), Some(stop));
    match work.site_record(did, rkey, &resources).await {
        Ok(Lookup::Present { .. }) => {
            if work.clear_absent(did, rkey).await? {
                work.publish_update(did, rkey).await;
                info!("[AbsentSites] Record is back; serving again: {did}/{rkey}");
            }
            Ok(Outcome::Restored)
        }
        Ok(Lookup::Absent { confirmed: true }) => {
            let Some(mark) = work.mark_absent(did, rkey).await? else {
                return Ok(Outcome::Skipped);
            };
            if !is_purgeable(&mark, now_seconds) {
                return Ok(Outcome::Counted);
            }
            work.delete_site(did, rkey, Resources::new(None, None, Some(stop)))
                .await?;
            info!(
                absentChecks = mark.absent_checks,
                "[AbsentSites] Purged cached files after grace period: {did}/{rkey}"
            );
            Ok(Outcome::Purged)
        }
        Ok(Lookup::Absent { confirmed: false }) | Err(_) => Ok(Outcome::Skipped),
    }
}

fn is_purgeable(mark: &AbsentSiteMark, now_seconds: i64) -> bool {
    mark.absent_checks >= PURGE_MIN_CHECKS
        && now_seconds - mark.absent_since >= PURGE_MIN_AGE_SECONDS
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::tests::{FakeWork, absent, present, unreachable};

    const NOW: i64 = 1_800_000_000;

    fn mark(rkey: &str, age_seconds: i64, checks: i32) -> AbsentSiteMark {
        AbsentSiteMark {
            did: "did:plc:test".into(),
            rkey: rkey.into(),
            absent_since: NOW - age_seconds,
            absent_checks: checks,
        }
    }

    #[test]
    fn purging_needs_enough_confirmations_over_the_full_grace_period() {
        assert!(is_purgeable(&mark("a", PURGE_MIN_AGE_SECONDS, 3), NOW));
        assert!(!is_purgeable(
            &mark("a", PURGE_MIN_AGE_SECONDS - 1, 99),
            NOW
        ));
        assert!(!is_purgeable(&mark("a", PURGE_MIN_AGE_SECONDS * 9, 2), NOW));
    }

    #[tokio::test]
    async fn restores_counts_purges_and_skips_each_site() {
        let fake = Arc::new(FakeWork::default());
        let old = PURGE_MIN_AGE_SECONDS + 1;
        for (site, lookup) in [
            (mark("back", old, 9), present()),
            (mark("recent", 60, 1), absent(true)),
            (mark("gone", old, 2), absent(true)),
            (mark("gateway", old, 9), absent(false)),
            (mark("down", old, 9), unreachable()),
        ] {
            fake.lookups
                .lock()
                .unwrap()
                .insert(site.rkey.clone(), lookup);
            fake.marks.lock().unwrap().insert(site.rkey.clone(), site);
        }
        let work: SharedWork = fake.clone();
        let result = sweep(&work, &CancellationToken::new(), NOW).await.unwrap();
        let expected = Sweep {
            checked: 5,
            restored: 1,
            counted: 1,
            purged: 1,
            skipped: 2,
        };
        assert_eq!(result, expected);
        assert_eq!(fake.calls_to("delete"), ["gone"]);
        assert_eq!(fake.calls_to("clear"), ["back"]);
        assert_eq!(fake.calls_to("publish"), ["back"]);
        let mut marked = fake.calls_to("mark");
        marked.sort();
        assert_eq!(marked, ["gone", "recent"]);
    }

    #[tokio::test]
    async fn one_failing_site_does_not_end_the_pass() {
        let fake = Arc::new(FakeWork::default());
        for rkey in ["a", "b"] {
            fake.lookups
                .lock()
                .unwrap()
                .insert(rkey.into(), absent(true));
            fake.marks
                .lock()
                .unwrap()
                .insert(rkey.into(), mark(rkey, PURGE_MIN_AGE_SECONDS, 5));
        }
        fake.delete_errors.lock().unwrap().push("a".into());
        let work: SharedWork = fake.clone();
        let result = sweep(&work, &CancellationToken::new(), NOW).await.unwrap();
        assert_eq!((result.checked, result.purged, result.skipped), (2, 1, 1));
    }
}

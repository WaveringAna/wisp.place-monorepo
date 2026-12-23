use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::bail;
use wisp_at::RepoProbe;
use wisp_cache::revalidate::quarantine_key;
use wisp_projection::AbsentSiteMark;

use super::Harness;
use super::quarantine::{HOUR, Job, MINUTE};
use crate::absence::STATE_KEY;
use crate::policy::{Class, ProcessingError};

const OLD_PDS: &str = "https://pds.old.example";
const NEW_PDS: &str = "https://pds.new.example";

fn gone(pds: &str) -> RepoProbe {
    RepoProbe::RepoAbsent { pds: pds.into() }
}

fn unavailable(reason: &'static str) -> RepoProbe {
    RepoProbe::Unavailable {
        reason: reason.into(),
    }
}

impl Harness {
    /// A job whose preflight finds the repo gone, which the retry gives up on at once.
    fn absence_job(&self, answer: impl Fn(&str, i64) -> RepoProbe + Send + Sync + 'static) -> Job {
        self.work.on_preflight(|()| {
            let class = Class::Permanent;
            Box::pin(async move {
                bail!(ProcessingError {
                    class,
                    code: "HTTP_400"
                })
            })
        });
        let job = self.job(true);
        let (clock, start) = (job.clock.clone(), job.start);
        self.work.on_probe(move |did| {
            let probe = answer(&did, clock.load(Ordering::SeqCst) - start);
            Box::pin(async { probe })
        });
        job
    }

    fn cached(&self, rkey: &str) {
        let mark = AbsentSiteMark {
            did: String::new(),
            rkey: rkey.into(),
            absent_since: 0,
            absent_checks: 0,
        };
        self.work.marks.lock().unwrap().insert(rkey.into(), mark);
    }

    async fn watched(&self) -> u64 {
        self.command(&["HLEN", STATE_KEY]).await
    }
}

#[tokio::test]
async fn a_gone_repo_is_confirmed_after_a_day_and_its_fences_released() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let did = "did:plc:gone";
    h.cached("site");
    h.cached("legacy");
    h.fence_site(did, "site", "").await;
    // A fence from before dead-letter generations has no classification and is never retried.
    h.redis
        .set(&quarantine_key(did, "legacy"), "", None)
        .await
        .unwrap();
    let mut job = h.absence_job(|_, _| gone(OLD_PDS));
    let mut released_at = None;
    while job.elapsed() < 48 * HOUR {
        job.run_for(5 * MINUTE).await;
        let fences = (h.fence(did, "site").await, h.fence(did, "legacy").await);
        if released_at.is_none() && fences == (None, None) {
            released_at = Some(job.elapsed());
        }
    }
    assert!((24 * HOUR..25 * HOUR).contains(&released_at.unwrap()));
    for kind in ["mark", "publish"] {
        let mut sites = h.work.calls_to(kind);
        sites.sort();
        assert_eq!(sites, ["legacy", "site"], "{kind}");
    }
    assert_eq!(h.work.count("tombstone"), 0);
    // Four probes each to confirm, then a watch probe every 8 h (32 h and 40 h).
    assert_eq!((h.work.count("probe"), h.watched().await), (2 * 6, 2));
}

#[tokio::test]
async fn migrations_outages_and_takedowns_keep_their_fence() {
    let Some(h) = Harness::new().await else {
        return;
    };
    for did in [
        "did:plc:moving",
        "did:plc:flaky",
        "did:plc:deactivated",
        "did:plc:takendown",
    ] {
        h.fence_site(did, "site", "").await;
    }
    let flaky_calls = AtomicUsize::new(0);
    let mut job = h.absence_job(move |did, at| match did {
        "did:plc:moving" if at < 10 * HOUR => gone(OLD_PDS),
        "did:plc:moving" if at < 20 * HOUR => gone(NEW_PDS),
        "did:plc:moving" => RepoProbe::Present,
        "did:plc:flaky" if flaky_calls.fetch_add(1, Ordering::SeqCst) % 3 == 2 => gone(OLD_PDS),
        "did:plc:flaky" => unavailable("HTTP_503"),
        "did:plc:deactivated" => unavailable("RepoDeactivated"),
        _ => unavailable("RepoTakendown"),
    });
    job.run_for(48 * HOUR).await;
    for did in [
        "did:plc:moving",
        "did:plc:flaky",
        "did:plc:deactivated",
        "did:plc:takendown",
    ] {
        assert!(h.fence(did, "site").await.is_some(), "{did}");
    }
    assert_eq!(
        h.work.count("mark") + h.work.count("tombstone") + h.work.count("publish"),
        0
    );
    assert!(h.work.count("probe") <= 4 * 8);
}

#[tokio::test]
async fn a_tombstoned_did_is_released_on_its_first_probe() {
    let Some(h) = Harness::new().await else {
        return;
    };
    // The site has no cache row, so it is tombstoned instead of marked.
    h.fence_site("did:plc:tombstoned", "site", "").await;
    let mut job = h.absence_job(|_, _| RepoProbe::DidTombstoned);
    job.run_for(30 * MINUTE).await;
    assert_eq!(h.fence("did:plc:tombstoned", "site").await, None);
    assert_eq!(h.work.calls_to("tombstone"), ["site"]);
}

#[tokio::test]
async fn a_returning_repo_is_restored_through_a_normal_repair() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let did = "did:plc:returns";
    h.cached("site");
    h.fence_site(did, "site", "").await;
    let back = Arc::new(AtomicBool::new(false));
    let is_back = back.clone();
    let mut job = h.absence_job(move |_, _| {
        if is_back.load(Ordering::SeqCst) {
            RepoProbe::Present
        } else {
            gone(OLD_PDS)
        }
    });
    job.run_for(25 * HOUR).await;
    assert_eq!(h.fence(did, "site").await, None);
    assert_eq!(h.work.count("clear"), 0);

    back.store(true, Ordering::SeqCst);
    job.run_for(25 * HOUR).await;
    assert_eq!(h.work.calls_to("clear"), ["site"]);
    assert_eq!(h.watched().await, 0);
    let entries = h.entries(&h.options.revalidate_stream).await;
    assert_eq!(entries[0].1["reason"], "storage-miss:repo-returned");
    h.deliver_last().await;
    assert_eq!(h.work.calls_to("update"), ["site"]);
}

#[tokio::test]
async fn a_fence_that_changed_after_the_probe_is_not_released() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let did = "did:plc:raced";
    h.cached("site");
    h.fence_site(did, "site", "").await;
    let mut job = h.absence_job(|_, _| gone(OLD_PDS));
    let (clock, start, redis) = (job.clock.clone(), job.start, h.redis.clone());
    h.work.on_probe(move |_| {
        let (redis, at) = (redis.clone(), clock.load(Ordering::SeqCst) - start);
        Box::pin(async move {
            if at >= 24 * HOUR {
                redis
                    .set(&quarantine_key(did, "site"), "3newerrevisio", None)
                    .await
                    .unwrap();
            }
            gone(OLD_PDS)
        })
    });
    let mut refused = 0;
    while job.elapsed() < 25 * HOUR {
        refused += job
            .tick()
            .await
            .absence
            .get("refused")
            .copied()
            .unwrap_or(0);
        job.advance(5 * MINUTE);
    }
    assert_eq!(refused, 1);
    assert_eq!(h.fence(did, "site").await.as_deref(), Some("3newerrevisio"));
    assert_eq!(h.work.count("mark"), 0);
}

#[tokio::test]
async fn switched_off_it_leaves_every_fence_alone() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.fence_site("did:plc:off", "site", "").await;
    let mut job = h.absence_job(|_, _| gone(OLD_PDS));
    job.retry.absence = None;
    job.run_for(48 * HOUR).await;
    assert!(h.fence("did:plc:off", "site").await.is_some());
    assert_eq!((h.work.count("probe"), h.watched().await), (0, 0));
}

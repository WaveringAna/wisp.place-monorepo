use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use anyhow::bail;
use wisp_at::RepoProbe;
use wisp_cache::revalidate::{quarantine_key, site_version_key};
use wisp_runtime::Env;

use super::{Harness, proof, store_site, unreachable};
use crate::absence;
use crate::now_ms;
use crate::policy::{Class, ProcessingError};
use crate::process::Message;
use crate::protocol::capability_key;
use crate::quarantine::{Clock, QuarantineRetry, SCHEDULE_MS, STATE_KEY, Snapshot, Tick};

pub(super) const MINUTE: i64 = 60_000;
pub(super) const HOUR: i64 = 60 * MINUTE;

/// The retry job on a clock that only the test moves.
pub(super) struct Job {
    pub retry: QuarantineRetry,
    pub clock: Arc<AtomicI64>,
    pub start: i64,
    pub actions: Vec<&'static str>,
}

impl Harness {
    pub(super) fn job(&self, absence: bool) -> Job {
        let start = now_ms();
        let clock = Arc::new(AtomicI64::new(start));
        let now = clock.clone();
        let retry = QuarantineRetry {
            context: self.context(Env::new()),
            redis: self.redis.clone(),
            retries: true,
            absence: absence.then(|| absence::Policy::from_env(&Env::new())),
            clock: Clock {
                now: Arc::new(move || now.load(Ordering::SeqCst)),
                random: Arc::new(|| 0.5),
            },
            stop: self.stop.clone(),
        };
        Job {
            retry,
            clock,
            start,
            actions: Vec::new(),
        }
    }

    /// Fence a site the way production does: the worker dead-letters its last failed delivery.
    pub(super) async fn fence_site(&self, did: &str, rkey: &str, version: &str) {
        self.work.on_lookup(rkey, unreachable());
        let fields = [
            ("did", did),
            ("rkey", rkey),
            ("reason", "storage-miss"),
            ("sourceVersion", version),
        ];
        let message = self.pending(&fields).await;
        self.processor().process(&message, 3).await.unwrap();
        assert!(self.fence(did, rkey).await.is_some());
        self.work.on_lookup(rkey, super::present());
    }

    async fn fence_permanently(&self, did: &str, rkey: &str) {
        self.work
            .on_lookup(rkey, super::FakeLookup::Fails("INVALID_RECORD"));
        let message = self.pending(&[("did", did), ("rkey", rkey)]).await;
        self.processor().process(&message, 1).await.unwrap();
        assert!(self.fence(did, rkey).await.is_some());
    }

    /// Deliver the only queued entry to the worker as its final attempt.
    pub(super) async fn deliver_last(&self) {
        self.read().await;
        let mut entries = self.entries(&self.options.revalidate_stream).await;
        assert_eq!(entries.len(), 1);
        let (id, fields) = entries.remove(0);
        self.processor()
            .process(&Message { id, fields }, 3)
            .await
            .unwrap();
    }

    fn preflight_fails(&self, class: Class, code: &'static str) {
        self.work.on_preflight(move |()| {
            Box::pin(async move { bail!(ProcessingError { class, code }) })
        });
    }

    async fn state(&self, field: &str) -> Option<serde_json::Value> {
        let raw: Option<String> = self.command(&["HGET", STATE_KEY, field]).await;
        raw.map(|raw| serde_json::from_str(&raw).unwrap())
    }

    pub(super) async fn exists(&self, key: &str) -> bool {
        self.command::<u64>(&["EXISTS", key]).await == 1
    }
}

impl Job {
    pub(super) fn advance(&self, ms: i64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    pub(super) fn elapsed(&self) -> i64 {
        self.clock.load(Ordering::SeqCst) - self.start
    }

    pub(super) async fn tick(&mut self) -> Tick {
        let tick = self.retry.tick().await.unwrap();
        for (outcome, count) in &tick.outcomes {
            self.actions.extend(std::iter::repeat_n(*outcome, *count));
        }
        tick
    }

    /// Tick every five minutes for `ms`.
    pub(super) async fn run_for(&mut self, ms: i64) {
        for _ in 0..ms / (5 * MINUTE) {
            self.tick().await;
            self.advance(5 * MINUTE);
        }
    }
}

#[tokio::test]
async fn a_transient_fence_is_retried_on_schedule_and_released_once_the_fetch_works() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.fence_site("did:plc:transient", "site", "").await;
    h.preflight_fails(Class::Transient, "FETCH_FAILED");
    let mut job = h.job(false);
    let snapshot = job.tick().await.snapshot;
    assert_eq!((snapshot.transient, snapshot.dlq_entries), (1, 1));
    assert_eq!(h.work.count("preflight"), 0);

    job.advance(SCHEDULE_MS[0] + MINUTE);
    job.tick().await;
    assert_eq!(job.actions, ["failed"]);
    assert!(h.fence("did:plc:transient", "site").await.is_some());
    assert_eq!(h.stream_length().await, 0);
    // Not due again until the second delay has passed.
    job.advance(30 * MINUTE);
    job.tick().await;
    assert_eq!(h.work.count("preflight"), 1);

    h.work.on_preflight(|()| Box::pin(async { Ok(proof()) }));
    job.advance(SCHEDULE_MS[1]);
    job.tick().await;
    assert_eq!(job.actions, ["failed", "retrying"]);
    assert_eq!(h.fence("did:plc:transient", "site").await, None);

    h.deliver_last().await;
    let snapshot = job.tick().await.snapshot;
    assert_eq!(job.actions, ["failed", "retrying", "recovered"]);
    let expected = Snapshot {
        dlq_entries: 1,
        ..Snapshot::default()
    };
    assert_eq!(snapshot, expected);
    assert!(!h.exists(STATE_KEY).await);
    assert_eq!((h.stream_length().await, h.work.count("update")), (0, 1));
}

#[tokio::test]
async fn a_permanent_fence_is_never_retried() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.fence_permanently("did:plc:permanent", "site").await;
    let mut job = h.job(false);
    job.run_for(48 * HOUR).await;
    assert_eq!(job.tick().await.snapshot.permanent, 1);
    assert_eq!((h.work.count("preflight"), job.actions.len()), (0, 0));
    assert!(h.fence("did:plc:permanent", "site").await.is_some());
    assert!(!h.exists(STATE_KEY).await);
}

#[tokio::test]
async fn gives_up_after_the_last_scheduled_attempt_and_leaves_the_fence() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.fence_site("did:plc:gives-up", "site", "").await;
    h.preflight_fails(Class::Transient, "FETCH_FAILED");
    let mut job = h.job(false);
    job.run_for(72 * HOUR).await;
    assert_eq!(h.work.count("preflight"), SCHEDULE_MS.len());
    assert_eq!(job.actions, ["failed", "failed", "failed", "gave-up"]);
    assert!(h.fence("did:plc:gives-up", "site").await.is_some());
}

#[tokio::test]
async fn a_permanent_failure_found_by_the_retry_ends_the_schedule() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.fence_site("did:plc:turns", "site", "").await;
    h.preflight_fails(Class::Permanent, "BLOB_SIZE_MISMATCH");
    let mut job = h.job(false);
    job.run_for(48 * HOUR).await;
    assert_eq!(
        (h.work.count("preflight"), job.actions.as_slice()),
        (1, &["gave-up"][..])
    );
}

#[tokio::test]
async fn a_newer_version_during_the_preflight_keeps_the_fence() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let did = "did:plc:raced";
    h.fence_site(did, "site", "").await;
    let redis = h.redis.clone();
    h.work.on_preflight(move |()| {
        let redis = redis.clone();
        Box::pin(async move {
            redis
                .set(&site_version_key(did, "site"), "3newerrevisio", None)
                .await?;
            Ok(proof())
        })
    });
    let mut job = h.job(false);
    job.advance(SCHEDULE_MS[0] + MINUTE);
    job.tick().await;
    assert_eq!(job.actions, ["skipped"]);
    assert!(h.fence(did, "site").await.is_some());
    assert_eq!(h.stream_length().await, 0);
}

#[tokio::test]
async fn a_repair_dead_lettered_again_counts_and_keeps_its_schedule() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let did = "did:plc:fails-again";
    let field = "did%3Aplc%3Afails-again/site";
    // The failed event was newer than the last reconciled version, so the repair is fenced again
    // under a different value; that must not restart the schedule.
    h.redis
        .set(&site_version_key(did, "site"), "3oldrevision2", None)
        .await
        .unwrap();
    h.fence_site(did, "site", "3qnewrevision").await;
    let mut job = h.job(false);
    job.advance(SCHEDULE_MS[0] + MINUTE);
    job.tick().await;
    assert_eq!(job.actions, ["retrying"]);
    assert!(h.state(field).await.unwrap()["token"].is_string());

    h.work.on_lookup("site", unreachable());
    h.deliver_last().await;
    assert_eq!(h.fence(did, "site").await.as_deref(), Some("3oldrevision2"));
    job.tick().await;
    assert_eq!(job.actions, ["retrying", "failed"]);
    let state = h.state(field).await.unwrap();
    assert_eq!((&state["attempts"], state.get("token")), (&1.into(), None));
    assert_eq!(h.work.count("preflight"), 1);
    job.advance(SCHEDULE_MS[1]);
    job.tick().await;
    assert_eq!(h.work.count("preflight"), 2);
}

#[tokio::test]
async fn defers_without_a_live_worker_or_queue_capacity() {
    let Some(mut h) = Harness::new().await else {
        return;
    };
    h.fence_site("did:plc:no-worker", "site", "").await;
    let capability = capability_key(&h.options.revalidate_stream, &h.options.group);
    let lease = h.redis.get(&capability).await.unwrap().unwrap();
    h.command::<()>(&["DEL", &capability]).await;
    h.options.stream_max_len = 0;
    let mut job = h.job(false);
    job.advance(SCHEDULE_MS[0] + MINUTE);
    job.tick().await;
    assert_eq!(
        (job.actions.as_slice(), h.work.count("preflight")),
        (&["deferred"][..], 0)
    );

    h.redis.set(&capability, &lease, None).await.unwrap();
    job.advance(SCHEDULE_MS[0]);
    job.tick().await;
    assert_eq!(
        (job.actions.as_slice(), h.work.count("preflight")),
        (&["deferred"; 2][..], 1)
    );
    let state = h.state("did%3Aplc%3Ano-worker/site").await.unwrap();
    assert_eq!((&state["attempts"], state.get("token")), (&0.into(), None));
    assert!(h.fence("did:plc:no-worker", "site").await.is_some());
}

#[tokio::test]
async fn only_a_few_sites_are_attempted_per_tick_and_a_stop_is_no_attempt() {
    let Some(h) = Harness::new().await else {
        return;
    };
    for index in 0..7 {
        h.fence_site(&format!("did:plc:many{index}"), "site", "")
            .await;
    }
    let mut job = h.job(false);
    job.advance(SCHEDULE_MS[0] + MINUTE);
    job.tick().await;
    assert_eq!(h.stream_length().await, 5);

    let (stop, reached) = (h.stop.clone(), Arc::new(AtomicBool::new(false)));
    let flag = reached.clone();
    h.work.on_preflight(move |()| {
        flag.store(true, Ordering::SeqCst);
        stop.cancel();
        Box::pin(async { bail!("aborted") })
    });
    let tick = job.tick().await;
    assert!(reached.load(Ordering::SeqCst));
    assert!(tick.outcomes.is_empty());
    assert_eq!(h.stream_length().await, 5);
}

#[tokio::test]
async fn counts_fences_and_touches_nothing_when_retries_are_off() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.fence_site("did:plc:a", "one", "").await;
    h.fence_permanently("did:plc:b", "two").await;
    h.redis
        .set(&quarantine_key("did:plc:c", "legacy"), "", None)
        .await
        .unwrap();
    h.redis
        .set("wisp:revalidate:quarantine:not-a-site", "", None)
        .await
        .unwrap();
    let mut job = h.job(false);
    job.retry.retries = false;
    job.advance(3 * HOUR);
    let snapshot = job.tick().await.snapshot;
    assert_eq!(
        (snapshot.transient, snapshot.permanent, snapshot.unknown),
        (1, 1, 2)
    );
    assert_eq!(snapshot.dlq_entries, 2);
    assert!((10_800..10_860).contains(&snapshot.oldest_fence_age_seconds));
    assert!(!h.exists(STATE_KEY).await);
    assert_eq!(h.work.count("preflight"), 0);
}

#[tokio::test]
async fn the_released_entry_repairs_the_site_with_its_proof() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.fence_site("did:plc:proof", "site", "").await;
    h.work.on_probe(|_| Box::pin(async { RepoProbe::Present }));
    h.work.on_update(|options| {
        let request = options.verified_repair.clone().unwrap();
        assert_eq!(request.record_cid, proof().record_cid);
        assert_eq!(request.manifest_fingerprint, proof().manifest_fingerprint);
        Box::pin(store_site(options))
    });
    let mut job = h.job(false);
    job.advance(SCHEDULE_MS[0] + MINUTE);
    job.tick().await;
    h.deliver_last().await;
    assert_eq!((h.stream_length().await, h.pending_count().await), (0, 0));
    assert_eq!(h.fence("did:plc:proof", "site").await, None);
}

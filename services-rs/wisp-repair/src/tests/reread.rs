use std::sync::Arc;

use anyhow::bail;
use tokio_util::sync::CancellationToken;
use wisp_cache::revalidate::{quarantine_key, site_version_key};

use super::{DID, FakeLookup, Harness, absent, env, site_fields, store_site};
use crate::protocol::quarantine_generation_key;
use crate::queue::SITE_DELETE_TOMBSTONE_REASON;
use crate::reread::{keys, schedule, step};

const FAILED: &str = "firehose-processing-failed:update";
const FENCE: &str = "3qnewrevision";

impl Harness {
    async fn fenced_hint(&self, key: &str, reason: &str) -> bool {
        self.redis
            .set(&quarantine_key(DID, key), FENCE, None)
            .await
            .unwrap();
        schedule(&self.redis, &self.options, DID, key, reason)
            .await
            .unwrap()
    }

    async fn reread_next(&self) -> bool {
        step(&self.redis, &self.context(env()), &self.stop)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_fence_without_a_dlq_row_needs_a_verified_repair() {
    let Some(mut h) = Harness::new().await else {
        return;
    };
    h.options.stream_max_len = 1;
    let [due, state] = keys(&h.options);
    assert!(h.fenced_hint("a", FAILED).await);
    assert!(h.fenced_hint("a", FAILED).await);
    assert!(!h.fenced_hint("b", FAILED).await);
    assert_eq!(h.command::<usize>(&["ZCARD", &due]).await, 1);
    assert_eq!(h.command::<usize>(&["HLEN", &state]).await, 1);
    assert_eq!(h.fence(DID, "a").await.as_deref(), Some(FENCE));
    assert!(h.reread_next().await);
    assert_eq!(h.work.count("preflight"), 1);
    let update = h.work.last_update.lock().unwrap().take().unwrap();
    assert_eq!(update.verified_repair.unwrap().record_cid, "bafyrecord");
    assert_eq!(h.fence(DID, "a").await, None);
    assert_eq!(h.fence(DID, "b").await.as_deref(), Some(FENCE));
    assert!(!h.reread_next().await);
    assert_eq!(h.command::<usize>(&["HLEN", &state]).await, 0);
    assert!(h.fenced_hint("b", FAILED).await);
}

#[tokio::test]
async fn a_new_hint_during_repair_requires_another_read_and_does_not_starve_others() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let [due, state] = keys(&h.options);
    assert!(h.fenced_hint("a", FAILED).await);
    assert!(h.fenced_hint("b", FAILED).await);
    let redis = h.redis.clone();
    let options = h.options.clone();
    h.work.on_update(move |options_used| {
        let (redis, options) = (redis.clone(), options.clone());
        Box::pin(async move {
            assert!(schedule(&redis, &options, DID, "a", FAILED).await?);
            store_site(options_used).await
        })
    });
    assert!(h.reread_next().await);
    assert_eq!(h.fence(DID, "a").await.as_deref(), Some(FENCE));
    assert_eq!(h.command::<usize>(&["ZCARD", &due]).await, 2);
    h.work.on_update(|options| Box::pin(store_site(options)));
    assert!(h.reread_next().await);
    assert_eq!(h.work.calls_to("update"), ["a", "b"]);
    h.command::<i64>(&["ZADD", &due, "0", &format!("{DID}/a")])
        .await;
    assert!(h.reread_next().await);
    assert_eq!(h.work.calls_to("update"), ["a", "b", "a"]);
    assert_eq!(h.command::<usize>(&["HLEN", &state]).await, 0);
}

#[tokio::test]
async fn completion_cannot_clear_a_changed_generation_revision_or_fence() {
    let Some(h) = Harness::new().await else {
        return;
    };
    for changed in [
        quarantine_generation_key(DID, "a"),
        site_version_key(DID, "a"),
        quarantine_key(DID, "a"),
    ] {
        assert!(h.fenced_hint("a", FAILED).await);
        let redis = h.redis.clone();
        h.work.on_update(move |options| {
            let (redis, key) = (redis.clone(), changed.clone());
            Box::pin(async move {
                redis.set(&key, "new-value", None).await?;
                store_site(options).await
            })
        });
        assert!(h.reread_next().await);
        assert!(h.fence(DID, "a").await.is_some());
        let [due, _] = keys(&h.options);
        assert_eq!(h.command::<usize>(&["ZCARD", &due]).await, 1);
        h.command::<i64>(&["ZADD", &due, "0", &format!("{DID}/a")])
            .await;
        h.work.on_update(|options| Box::pin(store_site(options)));
        assert!(h.reread_next().await);
        assert!(h.fence(DID, "a").await.is_none());
    }
}

#[tokio::test]
async fn failed_writes_back_off_then_leave_evidence_without_releasing_the_fence() {
    let Some(mut h) = Harness::new().await else {
        return;
    };
    Arc::make_mut(&mut h.config).max_attempts = 2;
    let generation = quarantine_generation_key(DID, "a");
    h.redis.set(&generation, "1-0", None).await.unwrap();
    let field = "did%3Aplc%3Atest/a";
    h.redis
        .hset(crate::quarantine::STATE_KEY, field, "old")
        .await
        .unwrap();
    let [due, state] = keys(&h.options);
    assert!(h.fenced_hint("a", FAILED).await);
    h.work
        .on_update(|_| Box::pin(async { bail!("write failed") }));
    assert!(h.reread_next().await);
    assert!(!h.reread_next().await);
    assert_eq!(h.work.count("update"), 1);
    assert_eq!(h.fence(DID, "a").await.as_deref(), Some(FENCE));
    h.command::<i64>(&["ZADD", &due, "0", &format!("{DID}/a")])
        .await;
    assert!(h.reread_next().await);
    let letter = h.dead_letter().await;
    assert_eq!(letter["reason"], "fenced-reread");
    assert_eq!(letter["attempts"], "2");
    let id = h.redis.get(&generation).await.unwrap().unwrap();
    assert_ne!(id, "1-0");
    assert_eq!(
        h.redis.entry(&h.options.dlq_stream, &id).await.unwrap(),
        Some(letter)
    );
    assert_eq!(
        h.redis
            .hmget(crate::quarantine::STATE_KEY, &[field])
            .await
            .unwrap(),
        [None]
    );
    assert_eq!(h.fence(DID, "a").await.as_deref(), Some(FENCE));
    assert_eq!(h.command::<usize>(&["HLEN", &state]).await, 0);
    assert!(!h.reread_next().await);
}

#[tokio::test]
async fn the_next_leader_can_resume_an_interrupted_reread() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let stop = CancellationToken::new();
    let interrupt = stop.clone();
    h.work.on_update(move |_| {
        interrupt.cancel();
        Box::pin(async { Ok(()) })
    });
    assert!(h.fenced_hint("a", FAILED).await);
    assert!(!step(&h.redis, &h.context(env()), &stop).await.unwrap());
    assert_eq!(h.fence(DID, "a").await.as_deref(), Some(FENCE));
    let [due, _] = keys(&h.options);
    h.command::<i64>(&["ZADD", &due, "0", &format!("{DID}/a")])
        .await;
    h.work.on_update(|options| Box::pin(store_site(options)));
    assert!(h.reread_next().await);
    assert_eq!(h.fence(DID, "a").await, None);
}

#[tokio::test]
async fn only_confirmed_absence_can_send_a_tombstone_to_the_locked_writer() {
    let Some(h) = Harness::new().await else {
        return;
    };
    for (key, confirmed) in [("proxy", false), ("owner", true)] {
        h.work.on_lookup(key, absent(confirmed));
        assert!(h.fenced_hint(key, SITE_DELETE_TOMBSTONE_REASON).await);
        assert!(h.reread_next().await);
    }
    assert_eq!(h.work.calls_to("delete"), ["owner"]);
    assert!(h.fence(DID, "proxy").await.is_some());
    assert_eq!(h.fence(DID, "owner").await, None);
}

#[tokio::test]
async fn a_late_fence_cannot_acknowledge_the_only_copy_at_capacity() {
    let Some(mut h) = Harness::new().await else {
        return;
    };
    h.options.stream_max_len = 1;
    assert!(h.fenced_hint("a", FAILED).await);
    h.redis
        .set(&quarantine_key(DID, "b"), FENCE, None)
        .await
        .unwrap();
    let m = h.pending(&site_fields("b", FAILED)).await;
    h.processor().process(&m, 99).await.unwrap();
    assert_eq!(h.pending_count().await, 1);
    assert!(h.reread_next().await);
    h.processor().process(&m, 100).await.unwrap();
    assert_eq!(h.pending_count().await, 0);
    assert!(h.reread_next().await);
    assert_eq!(h.work.calls_to("update"), ["a", "b"]);
}

#[tokio::test]
async fn a_missing_update_can_only_mark_absence() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.work.on_lookup("gone", absent(true));
    assert!(h.fenced_hint("gone", FAILED).await);
    assert!(h.reread_next().await);
    assert_eq!(h.work.calls_to("mark"), ["gone"]);
    assert_eq!(h.work.count("delete"), 0);
}

#[tokio::test]
async fn an_unconfirmed_tombstone_gets_the_extended_schedule() {
    let Some(mut h) = Harness::new().await else {
        return;
    };
    Arc::make_mut(&mut h.config).max_attempts = 1;
    let [due, _] = keys(&h.options);
    h.work.on_lookup("a", absent(false));
    assert!(h.fenced_hint("a", SITE_DELETE_TOMBSTONE_REASON).await);
    assert!(h.reread_next().await);
    assert_eq!(h.length(&h.options.dlq_stream).await, 0);
    assert_eq!(h.work.count("delete"), 0);
    let at = h
        .command::<f64>(&["ZSCORE", &due, &format!("{DID}/a")])
        .await;
    assert!(at > crate::now_ms() as f64 + 800_000.0);
    assert!(h.fence(DID, "a").await.is_some());
}

#[tokio::test]
async fn a_superseded_failure_delays_but_never_discards_the_new_hint() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let [due, _] = keys(&h.options);
    assert!(h.fenced_hint("a", FAILED).await);
    let redis = h.redis.clone();
    let options = h.options.clone();
    h.work.on_preflight(move |_| {
        let (redis, options) = (redis.clone(), options.clone());
        Box::pin(async move {
            assert!(schedule(&redis, &options, DID, "a", FAILED).await?);
            bail!("preflight failed")
        })
    });
    assert!(h.reread_next().await);
    let at = h
        .command::<f64>(&["ZSCORE", &due, &format!("{DID}/a")])
        .await;
    assert!(at > crate::now_ms() as f64 + 50_000.0);
    assert_eq!(h.work.count("update"), 0);
    assert!(h.fence(DID, "a").await.is_some());
}

#[tokio::test]
async fn the_fence_of_a_taken_down_site_goes_without_a_read() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.work.on_lookup("a", FakeLookup::TakenDown);
    assert!(h.fenced_hint("a", FAILED).await);
    assert!(h.reread_next().await);
    assert_eq!(h.fence(DID, "a").await, None);
    assert_eq!((h.work.count("enforce"), h.work.count("update")), (1, 0));
}

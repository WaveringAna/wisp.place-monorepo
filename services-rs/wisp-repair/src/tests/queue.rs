use super::{DID, Harness};
use crate::queue::{EnqueueResult, Queue, QueueOptions, SETTINGS_UPDATE_FAILURE_REASON};
use wisp_cache::revalidate::{quarantine_key, site_version_key};
use wisp_runtime::{Env, Runtime};

const FAILED: &str = "firehose-processing-failed:update";
const OLD: &str = "3oldrevision2";
const NEW: &str = "3qnewrevision";

async fn queue(options: QueueOptions) -> Queue {
    let url = std::env::var("WISP_REPAIR_TEST_REDIS_URL").unwrap();
    let env = Env::from([("REDIS_URL".into(), url)]);
    Queue::new(&Runtime::new(env, false).await.unwrap(), options)
}

#[tokio::test]
async fn enqueues_once_per_site_and_kind_of_work() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let queue = queue(h.options.clone()).await;
    let enqueue = |reason| queue.enqueue_site_revalidation(DID, "site", reason, NEW);
    assert_eq!(enqueue(FAILED).await, EnqueueResult::Enqueued);
    assert_eq!(enqueue(FAILED).await, EnqueueResult::Deduplicated);
    assert_eq!(enqueue("storage-miss").await, EnqueueResult::Enqueued);
    let entries = h.entries(&h.options.revalidate_stream).await;
    assert_eq!(entries.len(), 2);
    let fields = &entries[0].1;
    assert_eq!(fields["did"], DID);
    assert_eq!(fields["rkey"], "site");
    assert_eq!(fields["reason"], FAILED);
    assert_eq!(fields["sourceVersion"], NEW);
    assert!(fields["ts"].parse::<i64>().is_ok());

    // The dedupe key only counts while its entry exists.
    h.command::<()>(&["XDEL", &h.options.revalidate_stream, &entries[0].0])
        .await;
    assert_eq!(enqueue(FAILED).await, EnqueueResult::Enqueued);
}

#[tokio::test]
async fn a_new_revision_or_a_hint_during_a_read_needs_its_own_entry() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let queue = queue(h.options.clone()).await;
    let enqueue = |version| queue.enqueue_site_revalidation(DID, "site", FAILED, version);
    assert_eq!(enqueue(OLD).await, EnqueueResult::Enqueued);
    assert_eq!(enqueue(NEW).await, EnqueueResult::Enqueued);
    assert_eq!(enqueue("").await, EnqueueResult::Enqueued);
    assert_eq!(enqueue("").await, EnqueueResult::Deduplicated);
    h.read().await;
    assert_eq!(h.pending_count().await, 3);
    assert_eq!(enqueue("").await, EnqueueResult::Enqueued);
    assert_eq!(h.stream_length().await, 4);
}

#[tokio::test]
async fn capacity_is_backpressure_and_never_trims() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let queue = queue(QueueOptions {
        stream_max_len: 1,
        ..h.options.clone()
    })
    .await;
    let enqueue = |rkey| queue.enqueue_site_revalidation(DID, rkey, FAILED, "");
    assert_eq!(enqueue("one").await, EnqueueResult::Enqueued);
    assert_eq!(enqueue("two").await, EnqueueResult::Capacity);
    assert_eq!(enqueue("one").await, EnqueueResult::Deduplicated);
    assert_eq!(h.stream_length().await, 1);
}

#[tokio::test]
async fn only_a_newer_event_or_settings_enter_the_ordinary_stream_past_a_fence() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let queue = queue(h.options.clone()).await;
    h.redis
        .set(&quarantine_key(DID, "site"), OLD, None)
        .await
        .unwrap();
    for (reason, version, expected) in [
        ("storage-miss", "", EnqueueResult::Quarantined),
        (FAILED, "", EnqueueResult::Enqueued),
        (FAILED, OLD, EnqueueResult::Enqueued),
        (SETTINGS_UPDATE_FAILURE_REASON, "", EnqueueResult::Enqueued),
        (FAILED, NEW, EnqueueResult::Enqueued),
    ] {
        let result = queue
            .enqueue_site_revalidation(DID, "site", reason, version)
            .await;
        assert_eq!(result, expected, "{reason} {version}");
    }
    assert_eq!(h.stream_length().await, 2);
}

#[tokio::test]
async fn reconciliation_clears_only_an_older_fence() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let queue = queue(h.options.clone()).await;
    h.redis
        .set(&quarantine_key(DID, "site"), OLD, None)
        .await
        .unwrap();
    let version_key = site_version_key(DID, "site");

    assert!(queue.record_site_reconciliation(DID, "site", OLD).await);
    assert_eq!(h.fence(DID, "site").await.as_deref(), Some(OLD));
    assert!(queue.record_site_reconciliation(DID, "site", NEW).await);
    assert_eq!(h.fence(DID, "site").await, None);
    // A relay replay of an older event changes nothing.
    h.redis
        .set(&quarantine_key(DID, "site"), "", None)
        .await
        .unwrap();
    assert!(queue.record_site_reconciliation(DID, "site", OLD).await);
    assert_eq!(
        h.redis.get(&version_key).await.unwrap().as_deref(),
        Some(NEW)
    );
    assert_eq!(h.fence(DID, "site").await.as_deref(), Some(""));
    assert!(
        !queue
            .record_site_reconciliation(DID, "site", "not-a-revision")
            .await
    );
}

#[tokio::test]
async fn without_redis_work_is_unavailable_and_there_is_no_fence_to_clear() {
    let queue = Queue::new(
        &Runtime::new(Env::new(), false).await.unwrap(),
        QueueOptions::default(),
    );
    let result = queue
        .enqueue_site_revalidation(DID, "site", FAILED, "")
        .await;
    assert_eq!(result, EnqueueResult::Unavailable);
    assert!(queue.record_site_reconciliation(DID, "site", NEW).await);
}

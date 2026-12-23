use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Result, bail};
use wisp_cache::revalidate::{quarantine_key, site_version_key};
use wisp_writer::{VerifiedRepairRequest, VerifiedSitePreflight};

use super::{CONSUMER, Harness, proof, unreachable};
use crate::protocol::{capability_key, quarantine_generation_key, receipt_key};
use crate::repair::{
    FenceSnapshot, Release, RepairOptions, RepairResult, release_and_enqueue, repair_site,
};

const DID: &str = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa";
const VERSION: &str = "3oldrevision2";

impl Harness {
    /// A site with an empty fence and a known version, next to a fenced neighbour.
    async fn fenced_site(&self) -> FenceSnapshot {
        for (key, value) in [
            (quarantine_key(DID, "site"), ""),
            (site_version_key(DID, "site"), VERSION),
            (quarantine_key(DID, "other"), "untouched"),
        ] {
            self.redis.set(&key, value, None).await.unwrap();
        }
        FenceSnapshot::read(&self.redis, DID, "site").await.unwrap()
    }

    async fn release(&self, snapshot: &FenceSnapshot) -> Result<Release> {
        let request = VerifiedRepairRequest {
            token: "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa".into(),
            record_cid: "root-cid".into(),
            manifest_fingerprint: "a".repeat(64),
        };
        let (stream, group) = (&self.options.revalidate_stream, &self.options.group);
        let max_len = self.options.stream_max_len;
        let site = (DID, "site");
        release_and_enqueue(
            &self.redis,
            stream,
            group,
            max_len,
            site,
            snapshot,
            &request,
        )
        .await
    }

    async fn assert_refused(&self, snapshot: &FenceSnapshot, refusal: &str) {
        let fence = self.fence(DID, "site").await;
        let length = self.stream_length().await;
        assert_eq!(
            self.release(snapshot).await.unwrap(),
            Release::Refused(refusal.into())
        );
        assert_eq!(self.fence(DID, "site").await, fence);
        assert_eq!(self.fence(DID, "other").await.as_deref(), Some("untouched"));
        assert_eq!(self.stream_length().await, length);
    }

    fn repair_options(&self, apply: bool) -> RepairOptions {
        RepairOptions {
            did: DID.into(),
            rkey: "site".into(),
            apply,
            wait: Duration::from_secs(5),
            stream: self.options.revalidate_stream.clone(),
            group: self.options.group.clone(),
            max_stream_length: self.options.stream_max_len,
        }
    }

    async fn repair(&self, options: &RepairOptions) -> Result<RepairResult> {
        repair_site(options, &self.redis, &*self.work, &self.stop, |_, _| ()).await
    }

    /// Run a repair while a worker takes the entry it enqueues.
    async fn repair_with_worker(&self) -> Result<RepairResult> {
        let options = self.repair_options(true);
        let worker = async {
            while self.stream_length().await == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            self.deliver_last().await;
        };
        tokio::join!(self.repair(&options), worker).0
    }

    async fn repair_error(&self) -> String {
        format!(
            "{:#}",
            self.repair(&self.repair_options(true)).await.unwrap_err()
        )
    }
}

#[tokio::test]
async fn the_release_enqueues_the_exact_repair_and_keeps_the_evidence() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let snapshot = h.fenced_site().await;
    let Release::Enqueued(id) = h.release(&snapshot).await.unwrap() else {
        panic!("refused")
    };
    assert_eq!(h.fence(DID, "site").await, None);
    assert_eq!(h.fence(DID, "other").await.as_deref(), Some("untouched"));
    let entries = h.entries(&h.options.revalidate_stream).await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, id);
    let fields = &entries[0].1;
    for (field, value) in [
        ("did", DID),
        ("rkey", "site"),
        ("reason", "storage-miss:verified-repair"),
        ("sourceVersion", VERSION),
        ("repairProtocol", "1"),
        ("repairRecordCid", "root-cid"),
    ] {
        assert_eq!(fields[field], value, "{field}");
    }
    let dedupe = format!("revalidate:site:storage-miss:{DID}:site");
    assert_eq!(h.redis.get(&dedupe).await.unwrap(), Some(id));
}

#[tokio::test]
async fn an_absent_fence_is_not_an_empty_one() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let empty = h.fenced_site().await;
    let absent = FenceSnapshot {
        fence: None,
        ..empty.clone()
    };
    h.assert_refused(&absent, "changed-fence").await;
    h.command::<()>(&["DEL", &quarantine_key(DID, "site")])
        .await;
    h.assert_refused(&empty, "changed-fence").await;
    // An unfenced site with a bad cache may be repaired explicitly.
    assert!(matches!(
        h.release(&absent).await.unwrap(),
        Release::Enqueued(_)
    ));
}

#[tokio::test]
async fn anything_that_moved_since_the_snapshot_refuses_the_release() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let snapshot = h.fenced_site().await;
    for (key, original, refusal) in [
        (quarantine_key(DID, "site"), Some(""), "changed-fence"),
        (
            site_version_key(DID, "site"),
            Some(VERSION),
            "changed-version",
        ),
        // The same fence value again is still a new quarantine.
        (
            quarantine_generation_key(DID, "site"),
            None,
            "changed-generation",
        ),
    ] {
        h.redis.set(&key, "moved", None).await.unwrap();
        h.assert_refused(&snapshot, refusal).await;
        match original {
            Some(value) => h.redis.set(&key, value, None).await.unwrap(),
            None => h.command(&["DEL", &key]).await,
        }
    }
    let other_generation = FenceSnapshot {
        generation: Some("1-0".into()),
        ..snapshot
    };
    h.assert_refused(&other_generation, "changed-generation")
        .await;
}

#[tokio::test]
async fn only_the_sole_capable_worker_may_receive_a_repair() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let snapshot = h.fenced_site().await;
    let (stream, group) = (h.options.revalidate_stream.clone(), h.options.group.clone());
    let capability = capability_key(&stream, &group);
    h.redis.set(&capability, "1:another", None).await.unwrap();
    h.assert_refused(&snapshot, "refused-worker").await;
    h.command::<()>(&["DEL", &capability]).await;
    h.assert_refused(&snapshot, "refused-worker").await;
    h.redis
        .set(&capability, &format!("1:{CONSUMER}"), None)
        .await
        .unwrap();
    h.command::<()>(&["XGROUP", "CREATECONSUMER", &stream, &group, "second"])
        .await;
    h.assert_refused(&snapshot, "refused-worker").await;
    assert!(h.repair_error().await.contains("No sole active worker"));
    h.command::<()>(&["XGROUP", "CREATE", &stream, "extra", "0"])
        .await;
    h.assert_refused(&snapshot, "refused-group").await;
    assert!(
        h.repair_error()
            .await
            .contains("exactly the configured worker group")
    );
    h.command::<()>(&["XGROUP", "DESTROY", &stream, "extra"])
        .await;
    h.command::<()>(&["XGROUP", "DESTROY", &stream, &group])
        .await;
    h.assert_refused(&snapshot, "refused-group").await;
    assert_eq!(h.work.count("preflight"), 0);
}

#[tokio::test]
async fn capacity_and_pending_work_keep_the_fence() {
    let Some(mut h) = Harness::new().await else {
        return;
    };
    let snapshot = h.fenced_site().await;
    let existing = h.add(&[("did", "did:plc:other")]).await;
    h.options.stream_max_len = 1;
    h.assert_refused(&snapshot, "capacity").await;
    let dedupe = format!("revalidate:site:storage-miss:{DID}:site");
    h.redis.set(&dedupe, &existing.id, None).await.unwrap();
    h.assert_refused(&snapshot, "already-pending").await;
}

#[tokio::test]
async fn a_failing_script_changes_nothing() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let snapshot = h.fenced_site().await;
    h.command::<()>(&[
        "LPUSH",
        &quarantine_generation_key(DID, "site"),
        "wrong type",
    ])
    .await;
    assert!(
        h.release(&snapshot)
            .await
            .unwrap_err()
            .to_string()
            .contains("WRONGTYPE")
    );
    assert_eq!(h.fence(DID, "site").await.as_deref(), Some(""));
    assert_eq!(h.stream_length().await, 0);
}

#[tokio::test]
async fn a_dry_run_verifies_and_writes_nothing() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let snapshot = h.fenced_site().await;
    let result = h.repair(&h.repair_options(false)).await.unwrap();
    assert_eq!(
        result,
        RepairResult::DryRun {
            snapshot,
            verified: proof()
        }
    );
    assert_eq!((h.work.count("preflight"), h.stream_length().await), (1, 0));
    assert_eq!(h.fence(DID, "site").await.as_deref(), Some(""));
}

#[tokio::test]
async fn success_needs_the_workers_proof() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.fenced_site().await;
    let result = h.repair_with_worker().await.unwrap();
    let RepairResult::Materialized { receipt, .. } = result else {
        panic!("dry run")
    };
    assert_eq!(receipt.record_cid, proof().record_cid);
    let key = receipt_key(&h.options.revalidate_stream, &receipt.token);
    assert!(h.redis.get(&key).await.unwrap().is_some());
    // Before the release, after a second look, and after the repair.
    assert_eq!((h.work.count("preflight"), h.work.count("update")), (3, 1));
    let version = h.redis.get(&site_version_key(DID, "site")).await.unwrap();
    assert_eq!(version.as_deref(), Some(VERSION));
}

/// Preflights whose `changed_at`th answer has another manifest.
fn changing(
    changed_at: usize,
) -> impl Fn(()) -> futures_util::future::BoxFuture<'static, Result<VerifiedSitePreflight>> {
    let calls = Arc::new(AtomicUsize::new(0));
    move |()| {
        let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move {
            let mut proof = proof();
            if call == changed_at {
                proof.manifest_fingerprint = "b".repeat(64);
            }
            Ok(proof)
        })
    }
}

#[tokio::test]
async fn a_source_that_fails_or_changes_is_never_released_or_confirmed() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.fenced_site().await;
    h.work
        .on_preflight(|()| Box::pin(async { bail!("BLOB_CID_MISMATCH") }));
    assert!(h.repair_error().await.contains("BLOB_CID_MISMATCH"));
    h.work.on_preflight(changing(2));
    assert!(h.repair_error().await.contains("Source manifest changed"));
    assert_eq!(h.fence(DID, "site").await.as_deref(), Some(""));
    assert_eq!(h.stream_length().await, 0);
    h.work.on_preflight(changing(3));
    let error = h.repair_with_worker().await.unwrap_err();
    assert!(error.to_string().contains("Source changed after enqueue"));
}

#[tokio::test]
async fn an_entry_without_proof_is_not_success() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.fenced_site().await;
    let mut options = h.repair_options(true);
    options.wait = Duration::from_millis(50);
    let error = h.repair(&options).await.unwrap_err();
    assert!(error.to_string().contains("remains unconfirmed"));

    // The worker quarantines it again.
    h.work.on_lookup("site", unreachable());
    h.deliver_last().await;
    let error = h.repair_with_worker().await.unwrap_err();
    assert!(error.to_string().contains("quarantined again"), "{error}");

    // The entry vanishes.
    let vanish = async {
        while h.stream_length().await == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        h.command::<()>(&["XTRIM", &h.options.revalidate_stream, "MAXLEN", "0"])
            .await;
    };
    let options = h.repair_options(true);
    let error = tokio::join!(h.repair(&options), vanish).0.unwrap_err();
    assert!(error.to_string().contains("without materialization proof"));
}

#[tokio::test]
async fn a_cancelled_repair_writes_nothing() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.fenced_site().await;
    let stop = h.stop.clone();
    h.work.on_preflight(move |()| {
        stop.cancel();
        Box::pin(async { Ok(proof()) })
    });
    assert!(h.repair_error().await.contains("cancelled"));
    assert_eq!(h.fence(DID, "site").await.as_deref(), Some(""));
    assert_eq!(h.stream_length().await, 0);
}

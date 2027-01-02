use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{anyhow, bail};
use wisp_at::{BlobError, BlobIntegrityCode, BlobIntegrityError, BlobSource};
use wisp_cache::revalidate::{quarantine_key, site_version_key};
use wisp_projection::AbsentSiteMark;
use wisp_writer::{VerifiedRepairProof, WriteError};

use super::{DID, FakeLookup, Harness, absent, lookup_error, site_fields, store_site, unreachable};
use crate::now_ms;
use crate::process::RepairCompletedError;
use crate::protocol::{REPAIR_REASON, quarantine_generation_key, receipt_key};
use crate::queue::{
    SETTINGS_DELETE_FAILURE_REASON, SETTINGS_UPDATE_FAILURE_REASON, SITE_DELETE_TOMBSTONE_REASON,
};

const TOKEN: &str = "12345678-1234-1234-1234-123456789abc";
const FAILED: &str = "firehose-processing-failed:update";

fn repair_fields(fingerprint: &str) -> [(&str, &str); 7] {
    [
        ("did", DID),
        ("rkey", "site"),
        ("reason", REPAIR_REASON),
        ("repairProtocol", "1"),
        ("repairToken", TOKEN),
        ("repairRecordCid", "bafyrecord"),
        ("repairManifestFingerprint", fingerprint),
    ]
}

impl Harness {
    /// Nothing was acknowledged, quarantined or delayed.
    async fn assert_untouched(&self, id: &str) {
        assert_eq!(self.pending_count().await, 1);
        assert_eq!(self.length(&self.options.dlq_stream).await, 0);
        assert_eq!(self.ttl(&format!("revalidate:retry:{id}")).await, -2);
    }

    async fn assert_completed(&self) {
        assert_eq!(
            (self.pending_count().await, self.stream_length().await),
            (0, 0)
        );
        assert_eq!(self.length(&self.options.dlq_stream).await, 0);
    }
}

#[tokio::test]
async fn a_storage_miss_downloads_everything_and_is_acknowledged() {
    let Some(h) = Harness::new().await else {
        return;
    };
    for (reason, download, rewrite) in [
        ("storage-miss:index.html", true, false),
        ("", true, false),
        ("rewrite-miss:index.html", false, true),
        (FAILED, false, false),
        (SITE_DELETE_TOMBSTONE_REASON, true, false),
    ] {
        let message = h.pending(&site_fields("site", reason)).await;
        h.processor().process(&message, 1).await.unwrap();
        let options = h.work.last_update.lock().unwrap().take().unwrap();
        assert_eq!(options.force_download, download, "{reason}");
        assert_eq!(options.force_rewrite_html, rewrite, "{reason}");
        assert_eq!(options.skip_invalidation, rewrite, "{reason}");
        assert_eq!(options.serve_previous, !download, "{reason}");
        // Filesystem repair has no aggregate deadline or transfer cap.
        let resources = options.resources.unwrap();
        assert!(resources.deadline().is_none() && resources.remaining().is_none());
        h.assert_completed().await;
    }
    assert_eq!(h.work.count("delete"), 0);
}

#[tokio::test]
async fn only_a_confirmed_absence_marks_a_site() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let mark = AbsentSiteMark {
        did: DID.into(),
        rkey: "site".into(),
        absent_since: 1,
        absent_checks: 0,
    };
    h.work.marks.lock().unwrap().insert("site".into(), mark);
    for (confirmed, marks) in [(false, 0), (true, 1)] {
        h.work.on_lookup("site", absent(confirmed));
        let message = h.pending(&site_fields("site", "storage-miss")).await;
        h.processor().process(&message, 1).await.unwrap();
        assert_eq!(
            (h.work.count("mark"), h.work.count("publish")),
            (marks, marks)
        );
        h.assert_completed().await;
    }
    assert_eq!(h.work.count("delete") + h.work.count("update"), 0);
}

#[tokio::test]
async fn a_delete_tombstone_is_acknowledged_only_after_the_delete() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.work.on_lookup("site", absent(true));
    h.work.delete_errors.lock().unwrap().push("site".into());
    let message = h
        .pending(&site_fields("site", SITE_DELETE_TOMBSTONE_REASON))
        .await;
    h.processor().process(&message, 1).await.unwrap();
    assert_eq!(h.pending_count().await, 1);
    assert_eq!(h.ttl(&format!("revalidate:retry:{}", message.id)).await, 60);
    h.work.delete_errors.lock().unwrap().clear();
    h.processor().process(&message, 2).await.unwrap();
    assert_eq!((h.work.count("delete"), h.work.count("mark")), (2, 0));
    h.assert_completed().await;
}

#[tokio::test]
async fn a_blob_backoff_delays_the_site_without_acknowledging_it() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.work.on_update(|_| {
        let until_ms = now_ms() + 900_000;
        let (did, rkey) = (DID.into(), "site".into());
        Box::pin(async move {
            bail!(WriteError::SiteBlobBackoff {
                did,
                rkey,
                until_ms,
                failures: 1
            })
        })
    });
    // Even the last attempt waits instead of going to the dead-letter queue.
    for reason in ["storage-miss", FAILED, SITE_DELETE_TOMBSTONE_REASON] {
        h.command::<()>(&[
            "DEL",
            &format!("revalidate:site:failure-backoff:{DID}:site"),
        ])
        .await;
        let message = h.pending(&site_fields("site", reason)).await;
        h.processor().process(&message, 3).await.unwrap();
        let retry = h.ttl(&format!("revalidate:retry:{}", message.id)).await;
        let site = h
            .ttl(&format!("revalidate:site:failure-backoff:{DID}:site"))
            .await;
        assert!(
            (890..=900).contains(&retry) && (890..=900).contains(&site),
            "{retry} {site}"
        );
    }
    assert_eq!((h.pending_count().await, h.work.count("update")), (3, 3));

    // Another entry of the site now waits as well, before anything is fetched.
    let lookups = h.work.count("lookup");
    let message = h.pending(&site_fields("site", "rewrite-miss:a.html")).await;
    h.processor().process(&message, 1).await.unwrap();
    assert!(h.ttl(&format!("revalidate:retry:{}", message.id)).await > 800);
    assert_eq!(h.work.count("lookup"), lookups);
    // A tombstone still looks, so a real delete is not hidden by a stale backoff.
    let tombstone = h
        .pending(&site_fields("site", SITE_DELETE_TOMBSTONE_REASON))
        .await;
    h.processor().process(&tombstone, 1).await.unwrap();
    assert_eq!(
        (h.work.count("lookup"), h.work.count("update")),
        (lookups + 1, 3)
    );
    h.work.on_lookup("site", absent(true));
    h.processor().process(&tombstone, 1).await.unwrap();
    assert_eq!((h.work.count("delete"), h.pending_count().await), (1, 4));
}

#[tokio::test]
async fn transient_failures_are_retried_and_then_quarantined() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.work.on_lookup("a/b site", unreachable());
    h.redis
        .set(&site_version_key(DID, "a/b site"), "3reconciled22", None)
        .await
        .unwrap();
    let message = h.pending(&site_fields("a/b site", "storage-miss:x")).await;
    for (attempt, delay) in [(1, 60), (2, 120)] {
        h.processor().process(&message, attempt).await.unwrap();
        assert_eq!(
            h.ttl(&format!("revalidate:retry:{}", message.id)).await,
            delay
        );
        assert_eq!(h.length(&h.options.dlq_stream).await, 0);
    }
    h.processor().process(&message, 3).await.unwrap();

    assert_eq!((h.pending_count().await, h.stream_length().await), (0, 0));
    let letter = h.dead_letter().await;
    for (field, value) in [
        ("sourceId", message.id.as_str()),
        ("did", DID),
        ("rkey", "a/b site"),
        ("reason", "storage-miss:x"),
        ("errorCode", "FETCH_FAILED"),
        ("classification", "transient"),
        ("attempts", "3"),
        ("blobDetails", ""),
    ] {
        assert_eq!(letter[field], value, "{field}");
    }
    assert!(!letter["error"].is_empty());
    assert!((now_ms() - letter["quarantinedAt"].parse::<i64>().unwrap()).abs() < 60_000);
    // An entry without a version is fenced at the last reconciled one.
    assert_eq!(
        h.fence(DID, "a/b site").await.as_deref(),
        Some("3reconciled22")
    );
    let key = "wisp:revalidate:quarantine:did%3Aplc%3Atest/a%2Fb%20site";
    assert_eq!(quarantine_key(DID, "a/b site"), key);
    let generation = h
        .redis
        .get(&quarantine_generation_key(DID, "a/b site"))
        .await
        .unwrap();
    let (id, _) = h.entries(&h.options.dlq_stream).await.remove(0);
    assert_eq!(generation, Some(id));
    assert_eq!(h.work.count("update"), 0);
}

#[tokio::test]
async fn permanent_failures_are_quarantined_at_once_with_their_evidence() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.work.on_update(|_| {
        let source = BlobSource {
            pds: "https://user:secret@pds.example/path?query".into(),
            record_cid: "record-cid".into(),
            path: "assets/app.js".into(),
            blob_cid: "blob-cid".into(),
            owner_did: "did:plc:owner".into(),
            expected_size: 42,
        };
        let code = BlobIntegrityCode::CidMismatch;
        let error = BlobIntegrityError::new(code, &source, Some(41), None);
        Box::pin(async { Err(BlobError::from(error).into()) })
    });
    let fields = [
        ("did", DID),
        ("rkey", "site"),
        ("sourceVersion", "3mzzzzzzzzzzz"),
    ];
    let message = h.pending(&fields).await;
    h.processor().process(&message, 1).await.unwrap();
    let letter = h.dead_letter().await;
    assert_eq!(letter["errorCode"], "BLOB_CID_MISMATCH");
    assert_eq!(letter["classification"], "permanent");
    assert_eq!(
        letter["blobDetails"],
        r#"{"pds":"https://pds.example","recordCid":"record-cid","path":"assets/app.js","blobCid":"blob-cid","ownerDid":"did:plc:owner","expectedSize":42,"actualSize":41}"#
    );
    assert_eq!(h.fence(DID, "site").await.as_deref(), Some("3mzzzzzzzzzzz"));
}

#[tokio::test]
async fn malformed_and_exhausted_entries_never_reach_the_writer() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let malformed = h.pending(&[("rkey", "site"), ("reason", "bad\u{7}")]).await;
    h.processor().process(&malformed, 1).await.unwrap();
    let letter = h.dead_letter().await;
    assert_eq!(
        (letter["errorCode"].as_str(), letter["reason"].as_str()),
        ("MALFORMED_MESSAGE", "bad ")
    );
    assert_eq!(letter["error"], "Revalidation failed: MALFORMED_MESSAGE");
    h.command::<()>(&["DEL", &h.options.dlq_stream]).await;

    let exhausted = h.pending(&site_fields("site", "storage-miss")).await;
    h.processor().process(&exhausted, 4).await.unwrap();
    let letter = h.dead_letter().await;
    assert_eq!(
        (letter["errorCode"].as_str(), letter["attempts"].as_str()),
        ("MAX_ATTEMPTS", "4")
    );
    assert_eq!((h.work.total_calls(), h.pending_count().await), (0, 0));
}

#[tokio::test]
async fn a_fence_drops_covered_work_but_not_newer_events_or_settings() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.redis
        .set(&quarantine_key(DID, "site"), "3bbbbbbbbbbbb", None)
        .await
        .unwrap();
    for (version, updates) in [
        ("", 0),
        ("3aaaaaaaaaaaa", 0),
        ("3bbbbbbbbbbbb", 0),
        ("3cccccccccccc", 1),
    ] {
        let fields = [
            ("did", DID),
            ("rkey", "site"),
            ("reason", FAILED),
            ("sourceVersion", version),
        ];
        let message = h.pending(&fields).await;
        h.processor().process(&message, 1).await.unwrap();
        assert_eq!(h.work.count("update"), updates, "{version}");
        // Applying a newer event clears the fence, as it does without the detour.
        assert_eq!(h.fence(DID, "site").await.is_none(), updates == 1);
        h.assert_completed().await;
    }
    let version = h.redis.get(&site_version_key(DID, "site")).await.unwrap();
    assert_eq!(version.as_deref(), Some("3cccccccccccc"));

    h.redis
        .set(&quarantine_key(DID, "site"), "3dddddddddddd", None)
        .await
        .unwrap();
    let settings = h
        .pending(&site_fields("site", SETTINGS_UPDATE_FAILURE_REASON))
        .await;
    h.processor().process(&settings, 1).await.unwrap();
    assert_eq!(h.work.count("settings"), 1);
    h.assert_completed().await;
    assert!(h.fence(DID, "site").await.is_some());
}

#[tokio::test]
async fn settings_stay_pending_until_their_lookup_is_certain() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let message = h
        .pending(&site_fields("site", SETTINGS_DELETE_FAILURE_REASON))
        .await;
    *h.work.settings_error.lock().unwrap() = Some(lookup_error("PDS_UNRESOLVED"));
    h.processor().process(&message, 1).await.unwrap();
    assert_eq!(
        (
            h.pending_count().await,
            h.length(&h.options.dlq_stream).await
        ),
        (1, 0)
    );
    *h.work.settings_error.lock().unwrap() = Some(lookup_error("INVALID_RECORD"));
    h.processor().process(&message, 2).await.unwrap();
    assert_eq!(h.dead_letter().await["errorCode"], "INVALID_RECORD");
    assert_eq!((h.work.count("settings"), h.work.count("lookup")), (2, 0));
}

#[tokio::test]
async fn a_verified_repair_stores_its_receipt_before_the_acknowledgement() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let fingerprint = "a".repeat(64);
    let message = h.pending(&repair_fields(&fingerprint)).await;
    let key = receipt_key(&h.options.revalidate_stream, TOKEN);
    let (redis, written) = (h.redis.clone(), key.clone());
    h.work.on_update(move |options| {
        assert!(options.force_download && !options.skip_invalidation);
        let (redis, written) = (redis.clone(), written.clone());
        Box::pin(async move {
            store_site(options).await?;
            // No expiry until the entry is gone: the proof must outlive any retry.
            let ttl: i64 = redis.run(redis::cmd("TTL").arg(&written)).await?;
            assert_eq!(ttl, -1);
            Ok(())
        })
    });
    h.processor().process(&message, 1).await.unwrap();
    let receipt = h.redis.get(&key).await.unwrap().unwrap();
    let expected = format!(
        r#"{{"token":"{TOKEN}","recordCid":"bafyrecord","manifestFingerprint":"{fingerprint}","invalidationStreamId":"123-0","did":"{DID}","rkey":"site"}}"#
    );
    assert_eq!(receipt, expected);
    assert!((86_395..=86_400).contains(&h.ttl(&key).await));
    h.assert_completed().await;
}

#[tokio::test]
async fn a_repair_without_proof_is_never_reported_as_done() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let fingerprint = "a".repeat(64);
    let message = h.pending(&repair_fields(&fingerprint)).await;
    // The writer changed nothing.
    h.work.on_update(|_| Box::pin(async { Ok(()) }));
    h.processor().process(&message, 1).await.unwrap();
    assert_eq!(
        (
            h.pending_count().await,
            h.length(&h.options.dlq_stream).await
        ),
        (1, 0)
    );
    // The writer proved something else.
    h.work.on_update(|options| {
        let proof = VerifiedRepairProof {
            record_cid: "another".into(),
            manifest_fingerprint: "a".repeat(64),
            invalidation_stream_id: "123-0".into(),
        };
        options.on_verified_repair_complete.unwrap()(proof)
    });
    h.processor().process(&message, 2).await.unwrap();
    assert_eq!(h.pending_count().await, 1);
    let key = receipt_key(&h.options.revalidate_stream, TOKEN);
    assert_eq!(h.redis.get(&key).await.unwrap(), None);
    // The record is gone.
    h.work.on_lookup("site", absent(true));
    h.processor().process(&message, 1).await.unwrap();
    assert_eq!(h.dead_letter().await["errorCode"], "REPAIR_SOURCE_ABSENT");
    assert_eq!(h.work.count("mark"), 0);
}

#[tokio::test]
async fn a_failure_after_the_receipt_never_quarantines_and_replays_without_work() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let fingerprint = "a".repeat(64);
    let message = h.pending(&repair_fields(&fingerprint)).await;
    let updates = Arc::new(AtomicUsize::new(0));
    let counted = updates.clone();
    h.work.on_update(move |options| {
        counted.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            store_site(options).await?;
            Err(anyhow!("lost the lock while releasing it"))
        })
    });
    let error = h.processor().process(&message, 3).await.unwrap_err();
    assert!(error.is::<RepairCompletedError>());
    h.assert_untouched(&message.id).await;

    // A newer fence, a changed source and the attempt limit no longer matter.
    h.redis
        .set(&quarantine_key(DID, "site"), "newer-fence", None)
        .await
        .unwrap();
    h.work.on_lookup("site", absent(true));
    h.processor().process(&message, 100).await.unwrap();
    h.assert_completed().await;
    assert_eq!(
        (updates.load(Ordering::SeqCst), h.work.count("lookup")),
        (1, 1)
    );
    assert_eq!(h.fence(DID, "site").await.as_deref(), Some("newer-fence"));
}

#[tokio::test]
async fn a_receipt_for_something_else_leaves_the_entry_pending() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let fingerprint = "a".repeat(64);
    let message = h.pending(&repair_fields(&fingerprint)).await;
    let key = receipt_key(&h.options.revalidate_stream, TOKEN);
    let receipt = format!(
        r#"{{"token":"{TOKEN}","recordCid":"bafyrecord","manifestFingerprint":"{fingerprint}","invalidationStreamId":"123-0","did":"{DID}","rkey":"other"}}"#
    );
    h.redis.set(&key, &receipt, None).await.unwrap();
    assert!(h.processor().process(&message, 99).await.is_err());
    // Redis not answering the lookup is no reason to fence the site either.
    h.command::<()>(&["DEL", &key]).await;
    h.command::<()>(&["LPUSH", &key, "wrong type"]).await;
    assert!(h.processor().process(&message, 99).await.is_err());
    h.assert_untouched(&message.id).await;
    assert_eq!(h.work.total_calls(), 0);
}

#[tokio::test]
async fn a_fenced_verified_repair_is_dead_lettered_and_a_malformed_one_too() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let fingerprint = "a".repeat(64);
    h.redis
        .set(&quarantine_key(DID, "site"), "", None)
        .await
        .unwrap();
    let message = h.pending(&repair_fields(&fingerprint)).await;
    h.processor().process(&message, 1).await.unwrap();
    assert_eq!(h.dead_letter().await["errorCode"], "REPAIR_QUARANTINED");
    h.command::<()>(&["DEL", &h.options.dlq_stream]).await;

    let malformed = h.pending(&site_fields("site", REPAIR_REASON)).await;
    h.processor().process(&malformed, 3).await.unwrap();
    assert_eq!(
        h.dead_letter().await["error"],
        "Invalid verified repair request"
    );
    assert_eq!(h.work.total_calls(), 0);
}

#[tokio::test]
async fn a_stop_leaves_the_entry_exactly_as_it_was() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.work.on_lookup("site", FakeLookup::UntilCancelled);
    let message = h.pending(&site_fields("site", "storage-miss")).await;
    let processor = h.processor();
    let (result, ()) = tokio::join!(processor.process(&message, 3), async {
        while h.work.count("lookup") == 0 {
            tokio::task::yield_now().await;
        }
        h.stop.cancel();
    });
    result.unwrap();
    h.assert_untouched(&message.id).await;
}

#[tokio::test]
async fn an_entry_someone_else_acknowledged_is_not_an_error() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let message = h.pending(&site_fields("site", "storage-miss")).await;
    let (stream, group) = (&h.options.revalidate_stream, &h.options.group);
    h.command::<()>(&["XACK", stream, group, &message.id]).await;
    h.processor().process(&message, 1).await.unwrap();
    // The orphan is left to the drained-stream maintenance.
    assert_eq!(h.stream_length().await, 1);
}

#[tokio::test]
async fn an_entry_for_a_taken_down_site_is_settled_without_reading_it() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.work.on_lookup("site", FakeLookup::TakenDown);
    for reason in ["storage-miss", FAILED, SITE_DELETE_TOMBSTONE_REASON] {
        let message = h.pending(&site_fields("site", reason)).await;
        h.processor().process(&message, 1).await.unwrap();
        h.assert_completed().await;
    }
    assert_eq!(h.work.count("enforce"), 3);
    assert_eq!(h.work.count("update") + h.work.count("delete"), 0);

    // Lifted between the two looks, or storage failed: the entry is tried again.
    h.work.delete_errors.lock().unwrap().push("site".into());
    let message = h.pending(&site_fields("site", FAILED)).await;
    h.processor().process(&message, 1).await.unwrap();
    assert_eq!(h.pending_count().await, 1);

    // A repair promised to store the site, and did not.
    let fingerprint = "f".repeat(64);
    let message = h.pending(&repair_fields(&fingerprint)).await;
    h.processor().process(&message, 1).await.unwrap();
    assert_eq!(h.dead_letter().await["errorCode"], "TAKEN_DOWN");
}

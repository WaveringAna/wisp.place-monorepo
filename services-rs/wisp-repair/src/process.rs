use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, anyhow, bail, ensure};
use redis::{Value, cmd};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use wisp_at::{Lookup, Resources};
use wisp_cache::revalidate::{quarantine_key, site_version_key};
use wisp_writer::{
    RepairCallback, UpdateOptions, VerifiedRepairProof, VerifiedRepairRequest, is_taken_down,
};

use crate::config::WorkerConfig;
use crate::conn::{Fields, Redis, eval};
use crate::now_ms;
use crate::policy::{self, Class, Failure, ProcessingError, classify};
use crate::protocol::{self, Receipt, parse_receipt, parse_request, quarantine_generation_key};
use crate::queue::{self, QueueOptions, SITE_DELETE_TOMBSTONE_REASON, SITE_UPDATE_FAILURE_REASON};
use crate::work::SharedWork;

/// If the reply is lost, Redis has either not run this (the entry is pending) or run both commands;
/// an acknowledged orphan cannot consume the producer capacity limit.
const COMPLETE_SCRIPT: &str = "
local acknowledged = redis.call('XACK', KEYS[1], ARGV[1], ARGV[2])
if acknowledged ~= 1 then return {acknowledged, 0} end
local deleted = redis.call('XDEL', KEYS[1], ARGV[2])
if deleted == 1 and KEYS[2] then redis.call('EXPIRE', KEYS[2], ARGV[3]) end
return {acknowledged, deleted}
";

/// Writes the DLQ record before touching the source entry. Redis runs the whole script atomically,
/// so a successful XACK/XDEL can never precede the quarantine write.
const QUARANTINE_SCRIPT: &str = "
local dlqId = redis.call('XADD', KEYS[2], 'MAXLEN', '~', ARGV[11], '*',
  'sourceId', ARGV[2],
  'did', ARGV[3],
  'rkey', ARGV[4],
  'reason', ARGV[5],
  'errorCode', ARGV[6],
  'error', ARGV[7],
  'classification', ARGV[9],
  'attempts', ARGV[8],
  'quarantinedAt', ARGV[10],
  'blobDetails', ARGV[13])
local fenceVersion = ARGV[12]
if fenceVersion == '' then fenceVersion = redis.call('GET', KEYS[4]) or '' end
redis.call('SET', KEYS[3], fenceVersion)
redis.call('SET', KEYS[5], dlqId)
local acknowledged = redis.call('XACK', KEYS[1], ARGV[1], ARGV[2])
if acknowledged ~= 1 then return {acknowledged, dlqId, 0} end
local deleted = redis.call('XDEL', KEYS[1], ARGV[2])
return {acknowledged, dlqId, deleted}
";

/// A durable repair proof must never be replaced by poison-message quarantine.
#[derive(Debug, thiserror::Error)]
#[error("Verified repair completed; acknowledgement remains pending")]
pub(crate) struct RepairCompletedError(#[source] Box<dyn std::error::Error + Send + Sync>);

#[derive(Debug)]
pub(crate) struct Message {
    pub id: String,
    pub fields: Fields,
}

impl Message {
    fn field(&self, name: &str) -> &str {
        self.fields
            .get(name)
            .map(String::as_str)
            .unwrap_or_default()
    }

    fn did(&self) -> &str {
        self.field("did")
    }

    fn rkey(&self) -> &str {
        self.field("rkey")
    }

    fn reason(&self) -> &str {
        match self.field("reason") {
            "" => "storage-miss",
            reason => reason,
        }
    }

    fn source_version(&self) -> &str {
        self.field("sourceVersion")
    }
}

pub(crate) fn retry_key(id: &str) -> String {
    format!("revalidate:retry:{id}")
}

/// Takes one queue entry through repair, retry or quarantine.
pub(crate) struct Processor {
    pub redis: Redis,
    pub work: SharedWork,
    pub options: QueueOptions,
    pub config: Arc<WorkerConfig>,
    pub stop: CancellationToken,
}

struct Site<'a> {
    message: &'a Message,
    repair: Option<VerifiedRepairRequest>,
    resources: &'a Resources,
    backoff_key: String,
}

impl Processor {
    /// Process one claimed entry unless its retry delay is still running.
    pub async fn deliver(&self, message: &Message) -> Result<()> {
        // A retry backoff is not a delivery, so it is checked before the attempt is counted.
        if self.stop.is_cancelled() || self.redis.get(&retry_key(&message.id)).await?.is_some() {
            return Ok(());
        }
        let attempt = self.delivery_attempt(&message.id).await?;
        self.process(message, attempt).await
    }

    async fn delivery_attempt(&self, id: &str) -> Result<u64> {
        let mut command = cmd("XPENDING");
        command
            .arg(&self.options.revalidate_stream)
            .arg(&self.options.group)
            .arg(id)
            .arg(id)
            .arg(1);
        let rows: Vec<(String, String, u64, u64)> = self.redis.run(&command).await?;
        Ok(rows
            .first()
            .map_or(1, |(.., deliveries)| *deliveries)
            .max(1))
    }

    /// An error means the entry stays pending without its failure being recorded.
    pub async fn process(&self, message: &Message, attempt: u64) -> Result<()> {
        // Filesystem repair is bounded by per-request limits, manifest admission and lifecycle.
        // Retries must not consume a second transfer quota.
        let resources = if queue::is_settings_failure(message.reason()) {
            let budget = self.config.transfer_budget_bytes;
            Resources::new(Some(self.config.deadline), Some(budget), Some(&self.stop))
        } else {
            Resources::new(None, None, Some(&self.stop))
        };
        let result = self.attempt(message, attempt, &resources).await;
        // A lifecycle stop is not a delivery attempt. The entry must remain pending for the next
        // leader: no ACK, no quarantine, no retry key.
        if self.stop.is_cancelled() {
            Ok(())
        } else {
            result
        }
    }

    async fn attempt(&self, message: &Message, attempt: u64, resources: &Resources) -> Result<()> {
        // Replay durable completion before delivery accounting, source reads, or quarantine. Redis
        // uncertainty here leaves the entry pending and never creates a new fence.
        if self.complete_receipted_repair(message, resources).await? {
            return Ok(());
        }
        // A quarantine may have appeared after admission. A full reread lane or a lost
        // reply must leave this entry pending, not spend its last PDS attempt.
        let (did, rkey, reason) = (message.did(), message.rkey(), message.reason());
        let firehose_site = crate::reread::site_event(reason);
        let invalid = did.is_empty()
            || rkey.is_empty()
            || (firehose_site && !crate::repair::is_exact_site(did, rkey));
        if firehose_site && !invalid && self.is_fenced(message).await? {
            if crate::reread::schedule(&self.redis, &self.options, did, rkey, reason).await? {
                return self.complete(&message.id, None).await;
            }
            return self.suppress_retry(&message.id, 1).await;
        }
        let rejected = if attempt > self.config.max_attempts {
            Some("MAX_ATTEMPTS")
        } else if invalid {
            warn!(id = message.id, "[Revalidate] Invalid did/rkey in message");
            Some("MALFORMED_MESSAGE")
        } else {
            None
        };
        if let Some(code) = rejected {
            let error = ProcessingError::permanent(code).into();
            return self
                .quarantine(message, &error, attempt, &classify(&error))
                .await;
        }

        let Err(error) = self.repair(message, resources).await else {
            return Ok(());
        };
        if self.stop.is_cancelled() || error.is::<RepairCompletedError>() {
            return Err(error);
        }
        let failure = classify(&error);
        if failure.class == Class::Permanent || attempt >= self.config.max_attempts {
            return self.quarantine(message, &error, attempt, &failure).await;
        }
        let delay = self.config.retry_backoff(attempt);
        self.suppress_retry(&message.id, delay.as_millis().div_ceil(1000) as u64)
            .await?;
        warn!(
            did = message.did(),
            rkey = message.rkey(),
            reason = message.reason(),
            errorCode = failure.code,
            attempt,
            nextRetryInMs = delay.as_millis() as u64,
            "[Revalidate] Retaining {} pending after transient failure",
            message.id
        );
        Ok(())
    }

    async fn complete_receipted_repair(
        &self,
        message: &Message,
        resources: &Resources,
    ) -> Result<bool> {
        // A malformed request is quarantined by the ordinary path.
        let Ok(Some(request)) = parse_request(&message.fields) else {
            return Ok(false);
        };
        if message.did().is_empty() || message.rkey().is_empty() {
            return Ok(false);
        }
        let key = protocol::receipt_key(&self.options.revalidate_stream, &request.token);
        let Some(receipt) = self.redis.get(&key).await? else {
            return Ok(false);
        };
        resources.check()?;
        parse_receipt(&receipt, &request, message.did(), message.rkey())?;
        self.complete(&message.id, Some(&key)).await?;
        Ok(true)
    }

    async fn repair(&self, message: &Message, resources: &Resources) -> Result<()> {
        let (did, rkey, reason) = (message.did(), message.rkey(), message.reason());
        let repair = parse_request(&message.fields)?;
        if !crate::reread::site_event(reason) && self.is_fenced(message).await? {
            if repair.is_some() {
                return Err(ProcessingError::permanent("REPAIR_QUARANTINED").into());
            }
            info!(
                did,
                rkey,
                reason,
                "[Revalidate] Dropping {}: site remains quarantined until a newer firehose event",
                message.id
            );
            return self.complete(&message.id, None).await;
        }

        info!(
            "[Revalidate] Received message {}: {did}/{rkey} ({reason})",
            message.id
        );
        if queue::is_settings_failure(reason) {
            // Whether the event was an update or a delete, the current record decides. An old failed
            // delete must not remove settings that have since come back.
            self.work
                .reconcile_settings(did, rkey, resources.clone())
                .await?;
            resources.check()?;
            return self.complete(&message.id, None).await;
        }
        let backoff_key = format!("revalidate:site:failure-backoff:{did}:{rkey}");
        self.repair_site(&Site {
            message,
            repair,
            resources,
            backoff_key,
        })
        .await
    }

    /// Whether the site's fence covers this entry. Settings are never fenced.
    async fn is_fenced(&self, message: &Message) -> Result<bool> {
        if queue::is_settings_failure(message.reason()) {
            return Ok(false);
        }
        let fence = self
            .redis
            .get(&quarantine_key(message.did(), message.rkey()))
            .await?;
        let version = message.source_version();
        Ok(fence.is_some_and(|fence| version.is_empty() || *version <= *fence))
    }

    async fn repair_site(&self, site: &Site<'_>) -> Result<()> {
        let Site {
            message, resources, ..
        } = site;
        let (did, rkey, id) = (message.did(), message.rkey(), &message.id);
        let is_tombstone = message.reason() == SITE_DELETE_TOMBSTONE_REASON;
        let backoff: i64 = self.redis.run(cmd("TTL").arg(&site.backoff_key)).await?;
        let backoff = u64::try_from(backoff).unwrap_or(0);
        resources.check()?;
        if backoff > 0 && !is_tombstone {
            // The entry is a durable repair request: another failure's backoff only delays it.
            self.suppress_retry(id, backoff).await?;
            info!(
                "[Revalidate] Keeping {id} pending: {did}/{rkey} site backoff active ({backoff}s remaining)"
            );
            return Ok(());
        }

        let lookup = self.work.site_record(did, rkey, resources).await;
        resources.check()?;
        match lookup {
            Ok(Lookup::Present { .. }) => {}
            Ok(Lookup::Absent { confirmed }) => {
                if site.repair.is_some() {
                    return Err(ProcessingError::permanent("REPAIR_SOURCE_ABSENT").into());
                }
                return self.settle_absent(site, is_tombstone, confirmed).await;
            }
            Err(error) if site.repair.is_none() && is_taken_down(&error) => {
                info!("[Revalidate] Not reading {did}/{rkey}: it is taken down");
                self.work
                    .enforce_takedown(did, rkey, (*resources).clone())
                    .await?;
                resources.check()?;
                return self.complete_event(message).await;
            }
            Err(error) => {
                warn!(
                    outcome = classify(&error).code,
                    "[Revalidate] PDS lookup remains retryable for {did}/{rkey}"
                );
                return Err(error);
            }
        }
        if backoff > 0 {
            // The deleted record is back. Keep the tombstone until the backoff expires rather than
            // losing the materialization it now stands for.
            self.suppress_retry(id, backoff).await?;
            info!(
                "[Revalidate] Keeping delete tombstone {id} pending: {did}/{rkey} site backoff active ({backoff}s remaining)"
            );
            return Ok(());
        }
        self.materialize(site, is_tombstone).await
    }

    async fn settle_absent(
        &self,
        site: &Site<'_>,
        is_tombstone: bool,
        confirmed: bool,
    ) -> Result<()> {
        let Site {
            message, resources, ..
        } = site;
        let (did, rkey, id) = (message.did(), message.rkey(), &message.id);
        if is_tombstone {
            // Stays pending until cleanup succeeds; deleting twice is safe.
            info!("[Revalidate] Applying delete tombstone {id}: {did}/{rkey}");
            self.work
                .delete_site(did, rkey, (*resources).clone())
                .await?;
            resources.check()?;
            info!("[Revalidate] Completed delete tombstone {id}: {did}/{rkey}");
            return self.complete_event(message).await;
        }
        warn!(
            confirmed,
            "[Revalidate] Site record not found on PDS: {did}/{rkey}"
        );
        // Only the owner's current PDS saying RecordNotFound marks a site. A missed delete event
        // otherwise leaves it served forever; an away account never gets here as `confirmed`.
        if confirmed && let Some(mark) = self.work.mark_absent(did, rkey).await? {
            info!(
                absentChecks = mark.absent_checks,
                "[Revalidate] Marked site absent: {did}/{rkey}"
            );
            self.work.publish_update(did, rkey).await;
        }
        resources.check()?;
        if confirmed {
            self.complete_event(message).await
        } else {
            self.complete(id, None).await
        }
    }

    /// Acknowledge an entry that was applied. A firehose event is then as reconciled as if it had
    /// been applied directly, so its revision clears an older fence.
    async fn complete_event(&self, message: &Message) -> Result<()> {
        let revision = message.source_version();
        if crate::reread::site_event(message.reason()) && queue::is_revision(revision) {
            queue::record_reconciliation(&self.redis, message.did(), message.rkey(), revision)
                .await?;
        }
        self.complete(&message.id, None).await
    }

    async fn materialize(&self, site: &Site<'_>, is_tombstone: bool) -> Result<()> {
        let Site {
            message,
            repair,
            resources,
            ..
        } = site;
        let (did, rkey, reason) = (message.did(), message.rkey(), message.reason());
        let is_rewrite = reason.starts_with("rewrite-miss");
        let repaired = Arc::new(AtomicBool::new(false));
        let options = UpdateOptions {
            // A failed delete can have removed blobs before its row, so a record that came back
            // needs everything downloaded, as after a storage miss.
            force_download: is_tombstone || reason.starts_with("storage-miss"),
            force_rewrite_html: is_rewrite,
            // Rewrite repairs only repopulate derived HTML. They must not flip the whole site into
            // "updating" while the original files remain serveable.
            skip_invalidation: is_rewrite,
            // The firehose hands over updates that take too long, and a reader of the old version can
            // ask for a rewrite meanwhile. The writer refuses this unless the old one is complete.
            serve_previous: is_rewrite || reason == SITE_UPDATE_FAILURE_REASON,
            resources: Some((*resources).clone()),
            verified_repair: repair.clone(),
            on_verified_repair_complete: repair
                .clone()
                .map(|request| self.receipt_writer(site, request, repaired.clone())),
        };
        let mut result = self.work.update_site(did, rkey, options).await;
        if result.is_ok() && repair.is_some() && !repaired.load(Ordering::SeqCst) {
            result = Err(anyhow!("Verified repair did not materialize"));
        }
        if let Err(error) = result {
            if repaired.load(Ordering::SeqCst) {
                return Err(RepairCompletedError(error.into()).into());
            }
            resources.check()?;
            return self.back_off_site(site, error).await;
        }

        let receipt = repair
            .as_ref()
            .map(|request| protocol::receipt_key(&self.options.revalidate_stream, &request.token));
        let completed = async {
            resources.check()?;
            info!("[Revalidate] Completed {}: {did}/{rkey}", message.id);
            match receipt.as_deref() {
                Some(receipt) => self.complete(&message.id, Some(receipt)).await,
                None => self.complete_event(message).await,
            }
        };
        match completed.await {
            Err(error) if receipt.is_some() => Err(RepairCompletedError(error.into()).into()),
            result => result,
        }
    }

    /// Persists the proof of a repair. The writer calls this under the site lock, once the files
    /// are stored and the invalidation is published.
    fn receipt_writer(
        &self,
        site: &Site<'_>,
        request: VerifiedRepairRequest,
        repaired: Arc<AtomicBool>,
    ) -> RepairCallback {
        let redis = self.redis.clone();
        let resources = site.resources.clone();
        let key = protocol::receipt_key(&self.options.revalidate_stream, &request.token);
        let (did, rkey) = (
            site.message.did().to_string(),
            site.message.rkey().to_string(),
        );
        Arc::new(move |proof: VerifiedRepairProof| {
            let (redis, resources, key) = (redis.clone(), resources.clone(), key.clone());
            let repaired = repaired.clone();
            let receipt = Receipt {
                token: request.token.clone(),
                record_cid: request.record_cid.clone(),
                manifest_fingerprint: request.manifest_fingerprint.clone(),
                invalidation_stream_id: proof.invalidation_stream_id,
                did: did.clone(),
                rkey: rkey.clone(),
            };
            let matches = proof.record_cid == request.record_cid
                && proof.manifest_fingerprint == request.manifest_fingerprint
                && protocol::is_stream_id(&receipt.invalidation_stream_id);
            Box::pin(async move {
                resources.check()?;
                ensure!(matches, "Invalid verified repair completion proof");
                repaired.store(true, Ordering::SeqCst);
                redis
                    .set(&key, &serde_json::to_string(&receipt)?, None)
                    .await
            })
        })
    }

    /// Delay every entry of a site whose blobs keep failing. Any other error is passed on.
    async fn back_off_site(&self, site: &Site<'_>, error: anyhow::Error) -> Result<()> {
        let Some(backoff) = policy::site_backoff(&error) else {
            return Err(error);
        };
        let Site { message, .. } = site;
        let now = now_ms();
        let until = backoff.until_ms.max(now + 1_000);
        let remaining = ((until - now) as u64).div_ceil(1000);
        let ttl = self.config.failure_backoff_seconds.max(remaining);
        self.redis
            .set(&site.backoff_key, &until.to_string(), Some(ttl))
            .await?;
        site.resources.check()?;
        // The per-message key keeps scans from turning this wait into deliveries.
        self.suppress_retry(&message.id, ttl).await?;
        let (did, rkey) = (message.did(), message.rkey());
        warn!(
            did,
            rkey,
            failures = backoff.failures,
            backoffUntil = %policy::iso(until),
            ttlSeconds = ttl,
            "[Revalidate] Blob backoff for {did}/{rkey}; keeping {} pending",
            message.id
        );
        Ok(())
    }

    async fn suppress_retry(&self, id: &str, ttl_seconds: u64) -> Result<()> {
        self.redis
            .set(&retry_key(id), "1", Some(ttl_seconds.max(1)))
            .await
    }

    async fn complete(&self, id: &str, receipt_key: Option<&str>) -> Result<()> {
        let keys: Vec<&str> = [self.options.revalidate_stream.as_str()]
            .into_iter()
            .chain(receipt_key)
            .collect();
        let ttl = protocol::RECEIPT_TTL_SECONDS.to_string();
        let command = eval(COMPLETE_SCRIPT, &keys, &[&self.options.group, id, &ttl]);
        let (acknowledged, deleted): (i64, i64) = self.redis.run(&command).await?;
        if acknowledged != 1 {
            warn!(
                "[Revalidate] Completion invariant failed for {id}: expected XACK 1, got {acknowledged}"
            );
        } else if deleted != 1 {
            bail!("Revalidate completion script failed to XDEL {id}: got {deleted}");
        }
        Ok(())
    }

    async fn quarantine(
        &self,
        message: &Message,
        error: &anyhow::Error,
        attempt: u64,
        failure: &Failure,
    ) -> Result<()> {
        let (did, rkey, id) = (message.did(), message.rkey(), message.id.as_str());
        let classification = failure.class.as_str();
        let command = eval(
            QUARANTINE_SCRIPT,
            &[
                &self.options.revalidate_stream,
                &self.options.dlq_stream,
                &quarantine_key(did, rkey),
                &site_version_key(did, rkey),
                &quarantine_generation_key(did, rkey),
            ],
            &[
                &self.options.group,
                id,
                &policy::bounded_text(did, 2048),
                &policy::bounded_text(rkey, 2048),
                &policy::bounded_text(message.reason(), 2048),
                &policy::bounded_text(&failure.code, 128),
                &policy::bounded_text(&error.to_string(), 512),
                &attempt.to_string(),
                classification,
                &now_ms().to_string(),
                &self.options.dlq_max_len.to_string(),
                &policy::bounded_text(message.source_version(), 2048),
                &policy::blob_details(error)
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
            ],
        );
        let reply: Value = self.redis.run_once(&command).await?;
        let (acknowledged, dlq_id, deleted): (i64, String, i64) =
            redis::from_owned_redis_value(reply)?;
        if acknowledged != 1 || deleted != 1 {
            bail!("Revalidate quarantine did not ACK and delete {id}");
        }
        warn!(
            did,
            rkey,
            reason = message.reason(),
            errorCode = failure.code,
            classification,
            dlqId = dlq_id,
            "[Revalidate] Quarantined {id} after {attempt} attempt(s)"
        );
        Ok(())
    }
}

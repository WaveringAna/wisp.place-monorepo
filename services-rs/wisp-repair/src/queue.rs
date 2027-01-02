use std::time::Duration;

use anyhow::Result;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use wisp_cache::revalidate::{quarantine_key, site_version_key};
use wisp_runtime::Runtime;

use crate::conn::{Redis, eval};
use crate::policy::error_kind;
use crate::{now_ms, reread};

// Values of the stream's `reason` field. They must stay stable: messages stay pending in Redis
// across deployments.
pub const SITE_DELETE_TOMBSTONE_REASON: &str = "firehose-delete-tombstone";
pub const SITE_CREATE_FAILURE_REASON: &str = "firehose-processing-failed:create";
pub const SITE_UPDATE_FAILURE_REASON: &str = "firehose-processing-failed:update";
pub const SETTINGS_UPDATE_FAILURE_REASON: &str = "firehose-settings-failed:update";
pub const SETTINGS_DELETE_FAILURE_REASON: &str = "firehose-settings-failed:delete";

pub(crate) fn is_settings_failure(reason: &str) -> bool {
    matches!(
        reason,
        SETTINGS_UPDATE_FAILURE_REASON | SETTINGS_DELETE_FAILURE_REASON
    )
}

#[derive(Debug, Clone)]
pub struct QueueOptions {
    pub revalidate_stream: String,
    pub group: String,
    pub dlq_stream: String,
    pub stream_max_len: u64,
    pub dedupe_ttl_seconds: u64,
    pub dlq_max_len: u64,
    /// Bound on one producer command, so a stalled Redis cannot outlast the leader lease.
    pub command_timeout: Duration,
}

impl Default for QueueOptions {
    fn default() -> Self {
        Self {
            revalidate_stream: wisp_cache::revalidate::DEFAULT_STREAM.into(),
            group: "firehose-service".into(),
            dlq_stream: wisp_cache::revalidate::DEFAULT_DLQ_STREAM.into(),
            stream_max_len: 10_000,
            dedupe_ttl_seconds: 60,
            dlq_max_len: 10_000,
            command_timeout: Duration::from_secs(5),
        }
    }
}

/// Whether direct firehose work is durably covered by the revalidation stream.
///
/// Only `Enqueued` and `Deduplicated` permit a caller to advance its cursor. `Capacity` is explicit
/// backpressure and must be retried without dropping work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueResult {
    Enqueued,
    Deduplicated,
    Quarantined,
    Capacity,
    Unavailable,
}

// This script deliberately has no MAXLEN. A producer must never remove a pending consumer-group
// entry. Capacity is a hard backpressure boundary; ACK plus XDEL is the only normal removal path.
const ENQUEUE_SCRIPT: &str = "
if ARGV[7] == '1' then
  local quarantine = redis.call('GET', KEYS[3])
  if quarantine and (ARGV[8] == '' or ARGV[8] <= quarantine) then return {-2, quarantine} end
end

local existing = redis.call('GET', KEYS[1])
if existing then
  local found = redis.call('XRANGE', KEYS[2], existing, existing, 'COUNT', 1)
  if #found == 1 and found[1][1] == existing then
    -- A delivered entry may already have read the old record. Only a still-unread
    -- request can cover a new hint. An unknown group is not evidence of coverage.
    local pending = redis.pcall('XPENDING', KEYS[2], ARGV[9], existing, existing, 1)
    if not pending.err and #pending == 0 then
      local fields = found[1][2]
      for i = 1, #fields, 2 do
        if fields[i] == 'sourceVersion' and fields[i+1] == ARGV[8] then return {0, existing} end
      end
    end
  end
end
if redis.call('XLEN', KEYS[2]) >= tonumber(ARGV[1]) then return {-1, ''} end
local id = redis.call('XADD', KEYS[2], '*', 'did', ARGV[2], 'rkey', ARGV[3], 'reason', ARGV[4], 'ts', ARGV[5], 'sourceVersion', ARGV[8])
redis.call('SET', KEYS[1], id, 'EX', ARGV[6])
return {1, id}
";

const RECORD_RECONCILIATION_SCRIPT: &str = "
local current = redis.call('GET', KEYS[1])
if current and current >= ARGV[1] then return 0 end
redis.call('SET', KEYS[1], ARGV[1])
local quarantine = redis.call('GET', KEYS[2])
if quarantine and ARGV[1] > quarantine then redis.call('DEL', KEYS[2]) end
return 1
";

fn dedupe_category(reason: &str) -> &'static str {
    match reason {
        SITE_DELETE_TOMBSTONE_REASON => "delete-tombstone",
        _ if reason.starts_with("firehose-settings-failed:") => "settings",
        _ if reason.starts_with("rewrite-miss") => "rewrite-miss",
        _ if reason.starts_with("storage-miss") => "storage-miss",
        _ => "full-repair",
    }
}

/// The firehose's producer side of the revalidation stream.
#[derive(Clone)]
pub struct Queue {
    redis: Option<Redis>,
    options: QueueOptions,
}

impl Queue {
    pub fn new(rt: &Runtime, options: QueueOptions) -> Self {
        let connect =
            |client| Redis::new(client, options.command_timeout, CancellationToken::new());
        Self {
            redis: rt.redis_client.clone().map(connect),
            options,
        }
    }

    /// The same producer over a job's own connection.
    pub(crate) fn with_redis(redis: Redis, options: QueueOptions) -> Self {
        Self {
            redis: Some(redis),
            options,
        }
    }

    /// Hand one site to the revalidation worker. Never fails: an uncertain outcome is `Unavailable`,
    /// and asking again is safe because the dedupe key names the entry that already exists.
    pub async fn enqueue_site_revalidation(
        &self,
        did: &str,
        rkey: &str,
        reason: &str,
        source_version: &str,
    ) -> EnqueueResult {
        let Some(redis) = &self.redis else {
            return EnqueueResult::Unavailable;
        };
        let (status, id) = match self.enqueue(redis, did, rkey, reason, source_version).await {
            Ok(reply) => reply,
            Err(error) => {
                error!(
                    did,
                    rkey,
                    reason,
                    errorKind = error_kind(&error),
                    "[Revalidate] Failed to enqueue site after firehose failure"
                );
                return EnqueueResult::Unavailable;
            }
        };
        match status {
            1 => {
                info!(
                    reason,
                    streamId = id,
                    "[Revalidate] Enqueued {did}/{rkey} after firehose failure"
                );
                EnqueueResult::Enqueued
            }
            0 => EnqueueResult::Deduplicated,
            -2 if reread::site_event(reason) => {
                // The fence can outlive its DLQ entry. Never advance on the fence alone.
                match reread::schedule(redis, &self.options, did, rkey, reason).await {
                    Ok(true) => {
                        info!(did, rkey, reason, "[Revalidate] Scheduled fenced reread");
                        EnqueueResult::Enqueued
                    }
                    Ok(false) => EnqueueResult::Capacity,
                    Err(error) => {
                        error!(
                            did,
                            rkey,
                            errorKind = error_kind(&error),
                            "[Revalidate] Fenced reread unavailable"
                        );
                        EnqueueResult::Unavailable
                    }
                }
            }
            -2 => EnqueueResult::Quarantined,
            -1 => {
                warn!("[Revalidate] Queue capacity reached for {did}/{rkey}");
                EnqueueResult::Capacity
            }
            _ => EnqueueResult::Unavailable,
        }
    }

    async fn enqueue(
        &self,
        redis: &Redis,
        did: &str,
        rkey: &str,
        reason: &str,
        source_version: &str,
    ) -> Result<(i64, String)> {
        let category = dedupe_category(reason);
        let fenced = if category == "settings" { "0" } else { "1" };
        let command = eval(
            ENQUEUE_SCRIPT,
            &[
                &format!("revalidate:site:{category}:{did}:{rkey}"),
                &self.options.revalidate_stream,
                &quarantine_key(did, rkey),
            ],
            &[
                &self.options.stream_max_len.to_string(),
                did,
                rkey,
                reason,
                &now_ms().to_string(),
                &self.options.dedupe_ttl_seconds.to_string(),
                fenced,
                source_version,
                &self.options.group,
            ],
        );
        redis.run(&command).await
    }

    /// Record a successfully reconciled repo revision and clear only an older DLQ fence.
    ///
    /// Repo revisions are monotonic TIDs, so relay replays of the same or an older event cannot
    /// reopen hosting repair work. Without Redis there is no fence to clear.
    pub async fn record_site_reconciliation(&self, did: &str, rkey: &str, revision: &str) -> bool {
        let Some(redis) = &self.redis else {
            return true;
        };
        if !is_revision(revision) {
            return false;
        }
        let result = record_reconciliation(redis, did, rkey, revision).await;
        if let Err(error) = &result {
            error!(
                did,
                rkey,
                errorKind = error_kind(error),
                "[Revalidate] Failed to record successful site reconciliation"
            );
        }
        result.is_ok()
    }
}

/// See [`Queue::record_site_reconciliation`]. The caller checks the revision.
pub(crate) async fn record_reconciliation(
    redis: &Redis,
    did: &str,
    rkey: &str,
    revision: &str,
) -> Result<()> {
    let keys = [site_version_key(did, rkey), quarantine_key(did, rkey)];
    let command = eval(
        RECORD_RECONCILIATION_SCRIPT,
        &[&keys[0], &keys[1]],
        &[revision],
    );
    redis.run::<i64>(&command).await.map(drop)
}

/// A repo revision is a TID: 13 characters of sortable base32.
pub(crate) fn is_revision(revision: &str) -> bool {
    revision.len() == 13
        && revision
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'2'..=b'7'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupe_categories_never_hide_one_kind_of_work_behind_another() {
        for (reason, category) in [
            (SITE_DELETE_TOMBSTONE_REASON, "delete-tombstone"),
            (SETTINGS_UPDATE_FAILURE_REASON, "settings"),
            (SETTINGS_DELETE_FAILURE_REASON, "settings"),
            ("rewrite-miss:index.html", "rewrite-miss"),
            ("storage-miss:manifest", "storage-miss"),
            ("firehose-processing-failed:update", "full-repair"),
        ] {
            assert_eq!(dedupe_category(reason), category);
        }
    }

    #[test]
    fn only_tids_are_revisions() {
        assert!(is_revision("3mzzzzzzzzzzz"));
        for revision in [
            "",
            "3mzzzzzzzzzz",
            "3mzzzzzzzzzzz2",
            "3Mzzzzzzzzzzz",
            "1mzzzzzzzzzzz",
        ] {
            assert!(!is_revision(revision), "{revision}");
        }
    }
}

//! The revalidation stream: how hosting asks the firehose service to fetch a site again.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use redis::aio::{ConnectionLike, MultiplexedConnection};
use redis::{AsyncConnectionConfig, Script};
use tokio::sync::Mutex;
use wisp_runtime::Runtime;

use crate::env::{bounded, non_empty};

pub const DEFAULT_STREAM: &str = "wisp:revalidate";
pub const DEFAULT_STREAM_CAPACITY: u64 = 1_000_000;
/// A quarantine with its own schema and manual replay; never folded into the work stream.
pub const DEFAULT_DLQ_STREAM: &str = "wisp:revalidate:dlq";
pub const QUARANTINE_KEY_PREFIX: &str = "wisp:revalidate:quarantine:";

/// Repair for a site with no cached row, asked for by a request that found no manifest.
pub const MANIFEST_MISS_REASON: &str = "storage-miss:manifest";
/// Repair for a site with no cached row whose record the edge has just seen on the owner's PDS.
pub const BACKFILL_REASON: &str = "storage-miss:backfill";

/// Everything `encodeURIComponent` escapes.
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

fn site_component(did: &str, rkey: &str) -> String {
    let encode = |part| utf8_percent_encode(part, COMPONENT);
    format!("{}/{}", encode(did), encode(rkey))
}

/// The per-site fence set when repair work reaches the DLQ. Producers must not recreate work behind it;
/// only a newer firehose event or a verified repair clears it.
pub fn quarantine_key(did: &str, rkey: &str) -> String {
    format!("{QUARANTINE_KEY_PREFIX}{}", site_component(did, rkey))
}

/// Holds the newest repo revision reconciled for a site.
pub fn site_version_key(did: &str, rkey: &str) -> String {
    format!("wisp:revalidate:version:{}", site_component(did, rkey))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasonCategory {
    StorageMiss,
    RewriteMiss,
    Other,
}

impl ReasonCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StorageMiss => "storage-miss",
            Self::RewriteMiss => "rewrite-miss",
            Self::Other => "other",
        }
    }
}

pub fn reason_category(reason: &str) -> ReasonCategory {
    if reason.starts_with("storage-miss") {
        ReasonCategory::StorageMiss
    } else if reason.starts_with("rewrite-miss") {
        ReasonCategory::RewriteMiss
    } else {
        ReasonCategory::Other
    }
}

/// One outstanding repair per site and category, except that manifest misses are deduped per account:
/// anyone can name made-up sites, and each would otherwise put its own entry in the shared stream.
pub fn dedupe_key(did: &str, rkey: &str, reason: &str) -> String {
    if reason == MANIFEST_MISS_REASON {
        return format!("revalidate:account:manifest-miss:{did}");
    }
    let category = reason_category(reason).as_str();
    format!("revalidate:site:{category}:{did}:{rkey}")
}

/// Dedupe and enqueue atomically. The dedupe key holds the entry's stream ID and counts only while XRANGE
/// proves that entry still exists. It never trims: MAXLEN could drop work a consumer group still owes.
pub const ENQUEUE_SCRIPT: &str = "
local quarantine = redis.call('GET', KEYS[3])
if quarantine then return {-2, quarantine} end
local sourceVersion = redis.call('GET', KEYS[4]) or ''

local existing = redis.call('GET', KEYS[1])
if existing then
  local found = redis.call('XRANGE', KEYS[2], existing, existing, 'COUNT', 1)
  if #found == 1 and found[1][1] == existing then return {0, existing} end
  redis.call('DEL', KEYS[1])
end

if redis.call('XLEN', KEYS[2]) >= tonumber(ARGV[2]) then return {-1, ''} end
local streamId = redis.pcall('XADD', KEYS[2], '*', 'did', ARGV[3], 'rkey', ARGV[4], 'reason', ARGV[5], 'ts', ARGV[6])
if type(streamId) == 'table' and streamId.err then
  redis.call('DEL', KEYS[1])
  return redis.error_reply(streamId.err)
end
redis.call('SET', KEYS[1], streamId, 'EX', ARGV[1])
return {1, streamId}
";

pub struct Request<'a> {
    pub stream: &'a str,
    pub max_len: u64,
    pub dedupe_ttl_seconds: u64,
    pub did: &'a str,
    pub rkey: &'a str,
    pub reason: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Enqueued,
    Deduped,
    Quarantined,
    /// The stream is at capacity; nothing was added.
    Full,
}

pub async fn enqueue_site<C>(redis: &mut C, request: &Request<'_>) -> anyhow::Result<Outcome>
where
    C: ConnectionLike + Send,
{
    let Request {
        did, rkey, reason, ..
    } = *request;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let (status, stream_id): (i64, String) = Script::new(ENQUEUE_SCRIPT)
        .key(dedupe_key(did, rkey, reason))
        .key(request.stream)
        .key(quarantine_key(did, rkey))
        .key(site_version_key(did, rkey))
        .arg(request.dedupe_ttl_seconds)
        .arg(request.max_len)
        .arg(did)
        .arg(rkey)
        .arg(reason)
        .arg(now.to_string())
        .invoke_async(redis)
        .await
        .context("revalidation enqueue script failed")?;
    match status {
        1 if !stream_id.is_empty() => Ok(Outcome::Enqueued),
        0 if !stream_id.is_empty() => Ok(Outcome::Deduped),
        -2 => Ok(Outcome::Quarantined),
        -1 => Ok(Outcome::Full),
        _ => bail!("unexpected revalidation enqueue status {status}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueResult {
    Enqueued,
    Deduped,
    Quarantined,
    /// REDIS_URL is not set.
    Disabled,
    Error,
}

impl EnqueueResult {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Enqueued => "enqueued",
            Self::Deduped => "deduped",
            Self::Quarantined => "quarantined",
            Self::Disabled => "disabled",
            Self::Error => "error",
        }
    }
}

const MAX_DEDUPE_TTL_SECONDS: u64 = 7 * 24 * 60 * 60;
/// A request waits for its enqueue, so a Redis that does not answer must not hold it long. The whole
/// enqueue may take a reconnect and a second command.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(1);
const ENQUEUE_TIMEOUT: Duration = Duration::from_secs(3);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(60);

/// Hosting's producer side of the stream, on its own connection opened by the first enqueue.
pub(crate) struct Queue {
    client: Option<redis::Client>,
    connection: Mutex<Option<MultiplexedConnection>>,
    logged_disabled: AtomicBool,
    stream: String,
    max_len: u64,
    dedupe_ttl_seconds: u64,
    storage_miss_dedupe_ttl_seconds: u64,
}

impl Queue {
    pub fn new(rt: &Runtime) -> Self {
        let number = |name: &str, fallback, max| bounded(rt.env.get(name), fallback, 1, max);
        let dedupe = number(
            "WISP_REVALIDATE_DEDUPE_TTL_SECONDS",
            60,
            MAX_DEDUPE_TTL_SECONDS,
        );
        Self {
            client: rt.redis_client.clone(),
            connection: Mutex::new(None),
            logged_disabled: AtomicBool::new(false),
            stream: non_empty(&rt.env, "WISP_REVALIDATE_STREAM")
                .unwrap_or(DEFAULT_STREAM)
                .to_owned(),
            max_len: number(
                "WISP_REVALIDATE_STREAM_MAXLEN",
                10_000,
                DEFAULT_STREAM_CAPACITY,
            ),
            dedupe_ttl_seconds: dedupe,
            storage_miss_dedupe_ttl_seconds: number(
                "WISP_REVALIDATE_STORAGE_MISS_DEDUPE_TTL_SECONDS",
                dedupe.max(600),
                MAX_DEDUPE_TTL_SECONDS,
            ),
        }
    }

    pub async fn enqueue(&self, did: &str, rkey: &str, reason: &str) -> EnqueueResult {
        let Some(client) = &self.client else {
            if !self.logged_disabled.swap(true, Ordering::Relaxed) {
                tracing::warn!("[Revalidate] REDIS_URL not set; skipping queue enqueue");
            }
            return EnqueueResult::Disabled;
        };
        let request = Request {
            stream: &self.stream,
            max_len: self.max_len,
            dedupe_ttl_seconds: match reason_category(reason) {
                ReasonCategory::StorageMiss => self.storage_miss_dedupe_ttl_seconds,
                _ => self.dedupe_ttl_seconds,
            },
            did,
            rkey,
            reason,
        };
        let sent = tokio::time::timeout(ENQUEUE_TIMEOUT, self.send(client, &request)).await;
        match sent.unwrap_or_else(|elapsed| Err(elapsed.into())) {
            Ok(Outcome::Enqueued) => {
                tracing::info!(
                    "[Revalidate] Enqueued {did}/{rkey} ({reason}) to {}",
                    self.stream
                );
                EnqueueResult::Enqueued
            }
            Ok(Outcome::Deduped) => EnqueueResult::Deduped,
            Ok(Outcome::Quarantined) => EnqueueResult::Quarantined,
            Ok(Outcome::Full) => {
                tracing::warn!("[Revalidate] Queue capacity reached for {did}/{rkey}");
                EnqueueResult::Error
            }
            Err(error) => {
                tracing::error!(
                    did,
                    rkey,
                    reason,
                    errorKind = error_kind(&error),
                    "[Revalidate] Failed to enqueue"
                );
                EnqueueResult::Error
            }
        }
    }

    async fn send(&self, client: &redis::Client, request: &Request<'_>) -> anyhow::Result<Outcome> {
        let mut connection = self.connect(client).await?;
        let result = enqueue_site(&mut connection, request).await;
        if !result.as_ref().is_err_and(is_broken_connection) {
            return result;
        }
        // The kept connection died while idle. Enqueuing is deduped, so asking again is safe.
        self.connection.lock().await.take();
        let mut connection = self.connect(client).await?;
        enqueue_site(&mut connection, request).await
    }

    async fn connect(&self, client: &redis::Client) -> redis::RedisResult<MultiplexedConnection> {
        let mut slot = self.connection.lock().await;
        if let Some(connection) = &*slot {
            return Ok(connection.clone());
        }
        let config = AsyncConnectionConfig::new()
            .set_connection_timeout(COMMAND_TIMEOUT)
            .set_response_timeout(COMMAND_TIMEOUT);
        let connection = client
            .get_multiplexed_async_connection_with_config(&config)
            .await?;
        tracing::info!("[Revalidate] Redis connected, stream: {}", self.stream);
        Ok(slot.insert(connection).clone())
    }

    /// Ping an open connection every minute: enqueues are rare, and haproxy cuts one idle for 180 s.
    pub async fn keep_alive(&self) {
        let mut ticks = tokio::time::interval(KEEPALIVE_INTERVAL);
        loop {
            ticks.tick().await;
            let connection = self.connection.lock().await.clone();
            let Some(mut connection) = connection else {
                continue;
            };
            if let Err(error) = redis::cmd("PING").exec_async(&mut connection).await {
                tracing::warn!(
                    "[Revalidate] Redis keepalive failed ({})",
                    error_kind(&error.into())
                );
                self.connection.lock().await.take();
            }
        }
    }

    pub async fn close(&self) {
        self.connection.lock().await.take();
    }
}

fn is_broken_connection(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<redis::RedisError>()
        .is_some_and(|error| {
            error.is_timeout() || error.is_connection_dropped() || error.is_unrecoverable_error()
        })
}

/// A Redis failure's kind. The message may name the endpoint, so it is never logged.
pub(crate) fn error_kind(error: &anyhow::Error) -> &'static str {
    let Some(error) = error.downcast_ref::<redis::RedisError>() else {
        return match error.is::<tokio::time::error::Elapsed>() {
            true => "TimeoutError",
            false => "Error",
        };
    };
    if error.is_timeout() {
        "TimeoutError"
    } else if error.is_connection_dropped() || error.is_io_error() {
        "ConnectionError"
    } else {
        "ReplyError"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;
    use redis::AsyncCommands;

    #[test]
    fn keys_match_the_ones_other_services_write() {
        assert_eq!(
            quarantine_key("did:plc:a", "my site!"),
            "wisp:revalidate:quarantine:did%3Aplc%3Aa/my%20site!"
        );
        assert_eq!(
            site_version_key("did:web:h%3A1", "~a.b_c-d"),
            "wisp:revalidate:version:did%3Aweb%3Ah%253A1/~a.b_c-d"
        );
    }

    #[test]
    fn manifest_misses_are_deduped_per_account_and_the_rest_per_site() {
        let key = |rkey, reason| dedupe_key("did:plc:a", rkey, reason);
        assert_eq!(
            key("one", MANIFEST_MISS_REASON),
            key("two", MANIFEST_MISS_REASON)
        );
        assert_ne!(key("one", BACKFILL_REASON), key("two", BACKFILL_REASON));
        assert_eq!(
            key("s", "storage-miss:index.html"),
            "revalidate:site:storage-miss:did:plc:a:s"
        );
        assert_eq!(
            key("s", "rewrite-miss:x"),
            "revalidate:site:rewrite-miss:did:plc:a:s"
        );
        assert_eq!(key("s", "manual"), "revalidate:site:other:did:plc:a:s");
    }

    async fn live_queue(max_len: u64) -> Option<(Queue, MultiplexedConnection)> {
        let url = testing::live(testing::LIVE_REDIS)?;
        let client = redis::Client::open(url).unwrap();
        let connection = client.get_multiplexed_async_connection().await.unwrap();
        let queue = Queue {
            client: Some(client),
            connection: Mutex::new(None),
            logged_disabled: AtomicBool::new(false),
            stream: testing::unique("test:revalidate:"),
            max_len,
            dedupe_ttl_seconds: 60,
            storage_miss_dedupe_ttl_seconds: 600,
        };
        Some((queue, connection))
    }

    #[tokio::test]
    async fn live_enqueues_once_until_the_entry_is_consumed() {
        let Some((queue, mut redis)) = live_queue(100).await else {
            return;
        };
        let did = testing::unique("did:plc:");
        let reason = "storage-miss:index.html";
        assert_eq!(
            queue.enqueue(&did, "s", reason).await,
            EnqueueResult::Enqueued
        );
        assert_eq!(
            queue.enqueue(&did, "s", reason).await,
            EnqueueResult::Deduped
        );
        assert_eq!(
            queue.enqueue(&did, "s", "rewrite-miss:x").await,
            EnqueueResult::Enqueued
        );
        let entries: redis::streams::StreamRangeReply =
            redis.xrange_all(&queue.stream).await.unwrap();
        let entry = &entries.ids[0];
        let field = |name: &str| entry.get::<String>(name).unwrap();
        assert_eq!(
            (field("did"), field("rkey"), field("reason")),
            (did.clone(), "s".into(), reason.into())
        );
        assert!(field("ts").parse::<u64>().unwrap() > 1_700_000_000_000);
        let ttl: i64 = redis.ttl(dedupe_key(&did, "s", reason)).await.unwrap();
        assert!((590..=600).contains(&ttl));
        // The key only counts while its entry exists.
        let _: () = redis.xdel(&queue.stream, &[&entry.id]).await.unwrap();
        assert_eq!(
            queue.enqueue(&did, "s", reason).await,
            EnqueueResult::Enqueued
        );
        let _: () = redis.del(&queue.stream).await.unwrap();
    }

    #[tokio::test]
    async fn live_respects_quarantine_and_capacity() {
        let Some((queue, mut redis)) = live_queue(1).await else {
            return;
        };
        let did = testing::unique("did:plc:");
        let fence = quarantine_key(&did, "bad");
        let _: () = redis.set_ex(&fence, "3kabc", 60).await.unwrap();
        assert_eq!(
            queue.enqueue(&did, "bad", "x").await,
            EnqueueResult::Quarantined
        );
        assert_eq!(
            queue.enqueue(&did, "one", "x").await,
            EnqueueResult::Enqueued
        );
        assert_eq!(queue.enqueue(&did, "two", "x").await, EnqueueResult::Error);
        let length: u64 = redis.xlen(&queue.stream).await.unwrap();
        assert_eq!(length, 1);
        let _: () = redis.del(&queue.stream).await.unwrap();
    }

    #[tokio::test]
    async fn live_a_failed_add_releases_its_dedupe_key() {
        let Some((queue, mut redis)) = live_queue(100).await else {
            return;
        };
        let did = testing::unique("did:plc:");
        // XADD refuses to add after the largest possible ID.
        let _: () = redis::cmd("XADD")
            .arg(&queue.stream)
            .arg("18446744073709551615-18446744073709551615")
            .arg("a")
            .arg("b")
            .query_async::<redis::Value>(&mut redis)
            .await
            .map(|_| ())
            .unwrap();
        assert_eq!(queue.enqueue(&did, "s", "x").await, EnqueueResult::Error);
        let exists: bool = redis.exists(dedupe_key(&did, "s", "x")).await.unwrap();
        assert!(!exists);
        let _: () = redis.del(&queue.stream).await.unwrap();
    }

    #[tokio::test]
    async fn live_reconnects_when_its_idle_connection_was_cut() {
        let Some((queue, mut redis)) = live_queue(100).await else {
            return;
        };
        let did = testing::unique("did:plc:");
        queue.enqueue(&did, "a", "x").await;
        let mut held = queue.connection.lock().await.clone().unwrap();
        let id: i64 = redis::cmd("CLIENT")
            .arg("ID")
            .query_async(&mut held)
            .await
            .unwrap();
        let kill = redis::cmd("CLIENT")
            .arg("KILL")
            .arg("ID")
            .arg(id)
            .to_owned();
        let _: i64 = kill.query_async(&mut redis).await.unwrap();
        assert_eq!(queue.enqueue(&did, "b", "x").await, EnqueueResult::Enqueued);
        let _: () = redis.del(&queue.stream).await.unwrap();
    }

    #[tokio::test]
    async fn without_redis_nothing_is_enqueued_and_an_unreachable_one_is_an_error() {
        let env = wisp_runtime::Env::new();
        let rt = Runtime::new(env, true).await.unwrap();
        assert_eq!(
            Queue::new(&rt).enqueue("d", "s", "x").await,
            EnqueueResult::Disabled
        );
        // Accepts connections and never answers.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("redis://{}", silent.local_addr().unwrap());
        let client = redis::Client::open(url).unwrap();
        let queue = Queue {
            client: Some(client),
            ..Queue::new(&rt)
        };
        let started = std::time::Instant::now();
        let burst = (0..10).map(|_| queue.enqueue("d", "s", "x"));
        let burst = futures_util::future::join_all(burst).await;
        assert_eq!(burst, [EnqueueResult::Error; 10]);
        assert!(started.elapsed() < Duration::from_secs(4));
    }
}

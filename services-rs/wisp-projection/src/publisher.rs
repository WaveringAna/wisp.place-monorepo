//! Tells hosting nodes that a site changed: a durable stream entry, then a pub/sub message.
//!
//! The entry comes first so a node that missed the message still finds it when it catches up.

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, ensure};
use redis::{Cmd, FromRedisValue, RedisError, aio::MultiplexedConnection};
use serde::Serialize;
use tokio::{
    sync::Mutex,
    time::{Instant, MissedTickBehavior, interval_at, sleep, timeout},
};
use tokio_util::sync::{CancellationToken, DropGuard};
use wisp_runtime::{Env, Runtime};

pub const CHANNEL: &str = "wisp:cache-invalidate";
const DEFAULT_STREAM: &str = "wisp:cache-invalidate-stream";
const DEFAULT_STREAM_MAX_LEN: usize = 10_000;
/// Haproxy cuts Redis connections that are silent for 180 s.
const KEEPALIVE: Duration = Duration::from_secs(60);
const RECONNECT_DELAY: Duration = Duration::from_millis(50);
/// Enough to reconnect from another continent. The last report is sent under the site lock.
const PROGRESS_LIMIT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    /// A rewrite has started: hosting answers with the updating page until its token completes.
    Updating,
    Update,
    Delete,
    Settings,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Updating => "updating",
            Self::Update => "update",
            Self::Delete => "delete",
            Self::Settings => "settings",
        }
    }
}

#[derive(Clone, Debug)]
pub struct PublishOptions {
    pub stream: String,
    pub max_len: usize,
    /// Bounds each command, reconnecting included.
    pub command_timeout: Duration,
}

impl PublishOptions {
    pub fn from_env(env: &Env) -> Result<Self> {
        let stream = env
            .get("WISP_CACHE_INVALIDATION_STREAM")
            .map_or(DEFAULT_STREAM, String::as_str);
        let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b":_-".contains(&byte);
        ensure!(
            (1..=128).contains(&stream.len()) && stream.bytes().all(allowed),
            "Invalid WISP_CACHE_INVALIDATION_STREAM"
        );
        let max_len = integer(env, "WISP_CACHE_INVALIDATION_STREAM_MAXLEN", 1, 1_000_000);
        let leader_ttl = integer(env, "LEADER_TTL_MS", 1_000, 300_000).unwrap_or(30_000);
        Ok(Self {
            stream: stream.into(),
            max_len: max_len.map_or(DEFAULT_STREAM_MAX_LEN, |value| value as usize),
            // Well under the leader lease, so a slow Redis cannot outlast leadership.
            command_timeout: Duration::from_millis((leader_ttl / 4).clamp(100, 5_000)),
        })
    }
}

/// A canonical decimal integer within bounds; anything else counts as unset.
fn integer(env: &Env, name: &str, minimum: u64, maximum: u64) -> Option<u64> {
    let raw = env.get(name)?;
    let canonical = raw == "0" || !raw.starts_with('0');
    if !canonical || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse()
        .ok()
        .filter(|value| (minimum..=maximum).contains(value))
}

/// Owner-visible state for one exact manifest. Only the app, after checking
/// the edge receipts and the primary database, can call it live.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Deployment<'a> {
    Processing {
        files_completed: usize,
        files_total: usize,
    },
    Propagating {
        files_completed: usize,
        files_total: usize,
        token: &'a str,
    },
    Rejected {
        reason: &'static str,
    },
    Superseded,
}

// Redis supplies the clock even across leader changes. Two transitions in
// one millisecond must still wake a client waiting on the first revision.
const SNAPSHOT: &str = r#"
local now = redis.call('TIME')
local ms = now[1] * 1000 + math.floor(now[2] / 1000)
local old = redis.call('GET', KEYS[1])
local value = cjson.decode(ARGV[1])
value.revision = old and math.max(ms, cjson.decode(old).revision + 1) or ms
redis.call('SET', KEYS[1], cjson.encode(value), 'EX', 3600)
return 1
"#;

/// Publishes cache invalidations over one lazily opened connection shared by all clones.
#[derive(Clone)]
pub struct Publisher(Option<Arc<Inner>>);

struct Inner {
    redis: Connection,
    options: PublishOptions,
    closed: CancellationToken,
    _keepalive: DropGuard,
}

#[derive(Clone)]
struct Connection {
    client: redis::Client,
    current: Arc<Mutex<Option<MultiplexedConnection>>>,
    limit: Duration,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Message<'a> {
    did: &'a str,
    rkey: &'a str,
    action: Action,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<&'a str>,
    stream_id: &'a str,
}

impl Publisher {
    /// Options come from the environment; must run inside a tokio runtime. Without `REDIS_URL`
    /// publishing is disabled.
    pub fn new(runtime: &Runtime) -> Result<Self> {
        let options = PublishOptions::from_env(&runtime.env)?;
        Ok(Self::with_options(runtime.redis_client.clone(), options))
    }

    pub fn with_options(client: Option<redis::Client>, options: PublishOptions) -> Self {
        let Some(client) = client else {
            tracing::warn!(
                "[CacheInvalidation] REDIS_URL not set; cache invalidation publishing disabled"
            );
            return Self(None);
        };
        let redis = Connection {
            client,
            current: Arc::default(),
            limit: options.command_timeout,
        };
        let closed = CancellationToken::new();
        tokio::spawn(keep_alive(redis.clone(), closed.clone()));
        Self(Some(Arc::new(Inner {
            redis,
            options,
            _keepalive: closed.clone().drop_guard(),
            closed,
        })))
    }

    /// Publish, logging a failure: hosting also expires stale state by itself, so invalidation
    /// must not fail a site update that is already durable.
    pub async fn publish(&self, did: &str, rkey: &str, action: Action, token: Option<&str>) {
        if self.0.is_none() {
            return;
        }
        if let Err(error) = self.publish_strict(did, rkey, action, token).await {
            tracing::error!(error = %format!("{error:#}"), "[CacheInvalidation] Failed to publish");
        }
    }

    /// Publish and return the stream entry's id, or fail unless both steps succeeded.
    pub async fn publish_strict(
        &self,
        did: &str,
        rkey: &str,
        action: Action,
        token: Option<&str>,
    ) -> Result<String> {
        let inner = self
            .0
            .as_deref()
            .context("Cache invalidation requires Redis")?;
        ensure!(
            !inner.closed.is_cancelled(),
            "Cache invalidation publisher is closed"
        );
        let mut insert = redis::cmd("XADD");
        insert
            .arg(&inner.options.stream)
            .arg(&["MAXLEN", "~"])
            .arg(inner.options.max_len)
            .arg(&["*", "did", did, "rkey", rkey, "action", action.as_str()]);
        if let Some(token) = token.filter(|token| !token.is_empty()) {
            insert.arg(&["token", token]);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        insert.arg("ts").arg(now.as_millis().to_string());
        let stream_id: String = inner.redis.run(&insert).await?;

        let message = Message {
            did,
            rkey,
            action,
            token,
            stream_id: &stream_id,
        };
        let mut announce = redis::cmd("PUBLISH");
        announce.arg(CHANNEL).arg(serde_json::to_string(&message)?);
        let () = inner.redis.run(&announce).await?;

        ensure!(
            is_stream_id(&stream_id),
            "Cache invalidation did not return a stream ID"
        );
        tracing::debug!(
            "[CacheInvalidation] Publishing {} for {did}/{rkey} to {CHANNEL} (stream {stream_id})",
            action.as_str()
        );
        Ok(stream_id)
    }

    /// Losing a report only leaves its reader without news, so it gets less time than a publish.
    pub async fn progress(&self, did: &str, rkey: &str, cid: &str, state: Deployment<'_>) {
        let Some(inner) = &self.0 else { return };
        if inner.closed.is_cancelled() {
            return;
        }
        let key = format!(
            "{}:deploy:v1:record:{did}/{rkey}/{cid}",
            inner.options.stream
        );
        let mut cmd = redis::cmd("EVAL");
        cmd.arg(SNAPSHOT)
            .arg(1)
            .arg(key)
            .arg(serde_json::json!(state).to_string());
        let redis = Connection {
            limit: inner.redis.limit.min(PROGRESS_LIMIT),
            ..inner.redis.clone()
        };
        if let Err(error) = redis.run::<i64>(&cmd).await {
            let error = format!("{error:#}");
            tracing::debug!(did, rkey, error, "Could not report deployment progress");
        }
    }

    /// Refuse further publishes and let the connection go.
    pub async fn close(&self) {
        if let Some(inner) = &self.0 {
            inner.closed.cancel();
            inner.redis.current.lock().await.take();
        }
    }
}

impl Connection {
    /// Run `command`, reconnecting while the connection proves broken and time remains. An idle
    /// connection can be dead without knowing it, and the command lost on it may or may not have
    /// run. Repeating is the safe choice: hosting applies the same invalidation twice at no harm,
    /// and the repeat still precedes whatever this publisher sends next.
    async fn run<T: FromRedisValue>(&self, command: &Cmd) -> Result<T> {
        let mut last_error = None;
        let answered = timeout(self.limit, async {
            loop {
                let error = match self.connection().await {
                    Ok(mut connection) => match command.query_async(&mut connection).await {
                        Err(error) if error.is_unrecoverable_error() => error,
                        answer => return answer,
                    },
                    Err(error) => error,
                };
                self.current.lock().await.take();
                last_error = Some(error);
                sleep(RECONNECT_DELAY).await;
            }
        });
        if let Ok(answer) = answered.await {
            return Ok(answer?);
        }
        // A connection that went silent must not cost the next command its time too.
        self.current.lock().await.take();
        let limit = format!("Redis did not answer within {}ms", self.limit.as_millis());
        Err(match last_error {
            Some(error) => anyhow::Error::from(error).context(limit),
            None => anyhow!(limit),
        })
    }

    async fn connection(&self) -> Result<MultiplexedConnection, RedisError> {
        let mut current = self.current.lock().await;
        if let Some(connection) = &*current {
            return Ok(connection.clone());
        }
        let connection = self.client.get_multiplexed_async_connection().await?;
        tracing::info!("[CacheInvalidation] Redis publisher connected");
        Ok(current.insert(connection).clone())
    }
}

/// Publishes are rare, so without this most would find their connection cut by the proxy.
async fn keep_alive(redis: Connection, closed: CancellationToken) {
    let mut ticks = interval_at(Instant::now() + KEEPALIVE, KEEPALIVE);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            () = closed.cancelled() => return,
            _ = ticks.tick() => {}
        }
        if redis.current.lock().await.is_some()
            && let Err(error) = redis.run::<()>(&redis::cmd("PING")).await
        {
            let error = format!("{error:#}");
            tracing::warn!(
                error,
                "[CacheInvalidation] Redis publisher keepalive failed"
            );
        }
    }
}

fn is_stream_id(id: &str) -> bool {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    id.split_once('-')
        .is_some_and(|(time, sequence)| digits(time) && digits(sequence))
}

#[cfg(test)]
mod tests;

//! Applies the invalidations main-app and the firehose service publish.
//!
//! Pub/sub delivers them with low latency; the Redis stream replays whatever pub/sub missed and alone moves
//! the durable cursor. Every event is therefore usually applied twice, which is harmless.

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use futures_util::{FutureExt, StreamExt};
use redis::aio::MultiplexedConnection;
use redis::streams::StreamReadReply;
use redis::{AsyncConnectionConfig, Value};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use wisp_runtime::Env;

use crate::acks::{Acks, edge_id_from_env};
use crate::cursor::Cursor;
use crate::env::{leading_positive, non_empty};
use crate::message::{Action, CHANNEL, DEFAULT_STREAM, Event, Message, StreamId};
use crate::prewarm::Prewarm;
use crate::revalidate::error_kind;
use crate::sites::Sites;
use crate::tiers::Tiers;
use crate::updating::UpdatingSites;
use crate::{EdgeHooks, Invalidated};

pub(crate) const TARGET: &str = "cache-invalidation";
/// Live events waiting to be applied. Past this they are dropped: replay delivers them anyway.
const MAX_LIVE_BACKLOG: usize = 10_000;

#[derive(Debug, Clone)]
pub(crate) struct Config {
    stream: String,
    batch: u64,
    block: Duration,
    /// Longest wait for a blocking read before its connection counts as dead.
    read_timeout: Duration,
    connect_timeout: Duration,
    /// haproxy cuts a connection idle for 180 s, and a subscriber is usually silent.
    ping_interval: Duration,
    ping_timeout: Duration,
    replay_retry: Duration,
    max_reconnect_delay: Duration,
    /// Names this edge when it acknowledges a deploy. None sends no acknowledgements.
    edge_id: Option<String>,
}

impl Config {
    pub fn from_env(env: &Env) -> anyhow::Result<Self> {
        let ms = |name, fallback| leading_positive(env, name, fallback);
        let block = ms("WISP_CACHE_INVALIDATION_BLOCK_MS", 5000);
        let grace = ms("WISP_CACHE_INVALIDATION_BLOCKING_GRACE_MS", 1000);
        let socket = ms(
            "WISP_CACHE_INVALIDATION_SOCKET_TIMEOUT_MS",
            block.saturating_add(grace).saturating_add(10_000),
        );
        Ok(Self {
            stream: non_empty(env, "WISP_CACHE_INVALIDATION_STREAM")
                .unwrap_or(DEFAULT_STREAM)
                .to_owned(),
            batch: leading_positive(env, "WISP_CACHE_INVALIDATION_BATCH_COUNT", 100),
            block: Duration::from_millis(block),
            read_timeout: Duration::from_millis(
                socket.max(block.saturating_add(grace).saturating_add(1000)),
            ),
            connect_timeout: Duration::from_secs(10),
            ping_interval: Duration::from_secs(60),
            ping_timeout: Duration::from_secs(30),
            replay_retry: Duration::from_secs(1),
            max_reconnect_delay: Duration::from_secs(2),
            edge_id: edge_id_from_env(env)?,
        })
    }
}

/// Connection and replay state, for the health endpoint. Times are Unix milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InvalidationHealth {
    /// True only once SUBSCRIBE was acknowledged on the current connection.
    pub subscriber_connected: bool,
    pub replay_connected: bool,
    pub replay_state: ReplayState,
    pub cursor: String,
    pub last_event_at: Option<i64>,
    pub last_error_at: Option<i64>,
    pub last_gap_at: Option<i64>,
    pub gap_count: u64,
    pub last_gap_recovery_at: Option<i64>,
    pub retrying: bool,
    pub subscriber_recreations: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplayState {
    #[default]
    Stopped,
    Starting,
    Healthy,
    Degraded,
}

pub(crate) fn now_ms() -> i64 {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH);
    elapsed.map_or(0, |elapsed| elapsed.as_millis() as i64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    PubSub,
    Replay,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Self::PubSub => "pubsub",
            Self::Replay => "replay",
        }
    }
}

/// Called with the (did, rkey) of each site whose update finished.
pub type UpdateListener = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Everything an invalidation reaches.
pub(crate) struct Invalidator {
    pub config: Config,
    pub tiers: Arc<dyn Tiers>,
    pub sites: Sites,
    pub updating: Arc<UpdatingSites>,
    pub prewarm: Prewarm,
    pub cursor: Cursor,
    pub hooks: Arc<dyn EdgeHooks>,
    pub invalidated: RwLock<Vec<Arc<dyn Invalidated>>>,
    pub updated: RwLock<Vec<UpdateListener>>,
    acks: Option<Acks>,
    health: Mutex<InvalidationHealth>,
    /// Held while one event is applied, so live and replayed events never interleave.
    applying: tokio::sync::Mutex<()>,
}

impl Invalidator {
    pub fn new(
        config: Config,
        cursor: Cursor,
        tiers: Arc<dyn Tiers>,
        sites: Sites,
        updating: Arc<UpdatingSites>,
        prewarm: Prewarm,
        hooks: Arc<dyn EdgeHooks>,
    ) -> Self {
        Self {
            acks: config
                .edge_id
                .clone()
                .map(|id| Acks::new(id, &config.stream)),
            config,
            tiers,
            sites,
            updating,
            prewarm,
            cursor,
            hooks,
            invalidated: RwLock::default(),
            updated: RwLock::default(),
            health: Mutex::default(),
            applying: tokio::sync::Mutex::default(),
        }
    }

    fn health_mut(&self) -> MutexGuard<'_, InvalidationHealth> {
        self.health.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn health(&self) -> InvalidationHealth {
        InvalidationHealth {
            cursor: self.cursor.position().last.to_string(),
            ..self.health_mut().clone()
        }
    }

    fn record_error(&self) {
        self.health_mut().last_error_at = Some(now_ms());
    }

    fn each_invalidated(&self, tell: impl Fn(&dyn Invalidated)) {
        let listeners = self.invalidated.read().unwrap_or_else(|p| p.into_inner());
        listeners.iter().for_each(|listener| tell(&**listener));
    }

    async fn apply(&self, message: &Message, source: Source) -> anyhow::Result<()> {
        let _applying = self.applying.lock().await;
        self.health_mut().last_event_at = Some(now_ms());
        let id = message.stream_id;
        // Pub/sub is only a hint and never moves the cursor: a live event may be ahead of ones not replayed.
        let replayed = id.filter(|_| source == Source::Replay);
        if replayed.is_some_and(|id| id <= self.cursor.position().last) {
            return Ok(());
        }
        match &message.event {
            Event::Domain {
                domain,
                kind,
                custom_domain_id,
            } => {
                let domain = domain.trim().to_lowercase();
                if !domain.is_empty() {
                    let custom_id = custom_domain_id.as_deref().filter(|id| !id.is_empty());
                    self.hooks
                        .domain_changed(&domain, kind.as_deref(), custom_id);
                    tracing::info!(
                        target: TARGET,
                        domain,
                        domainKind = kind,
                        "[CacheInvalidation] Domain lookup cache invalidated"
                    );
                }
            }
            // No site's files changed, so nothing below may run for this.
            Event::Addresses { did } => {
                if !did.is_empty() {
                    self.hooks.addresses_changed(did);
                }
            }
            Event::Site { did, rkey, .. } if did.is_empty() || rkey.is_empty() => {
                tracing::warn!(
                    target: TARGET,
                    source = source.as_str(),
                    "[CacheInvalidation] Site invalidation missing identifier"
                );
            }
            Event::Site {
                action,
                did,
                rkey,
                token,
            } => {
                self.apply_site(*action, did, rkey, token.as_deref(), id, source)
                    .await?;
            }
        }
        if let Some(id) = replayed {
            self.cursor.advance(id);
            self.acknowledge(&message.event, id);
        }
        Ok(())
    }

    /// Report an applied update as served here, unless a newer one is already replacing it.
    fn acknowledge(&self, event: &Event, id: StreamId) {
        if let (
            Some(acks),
            Event::Site {
                action: Action::Update,
                did,
                rkey,
                token: Some(token),
            },
        ) = (&self.acks, event)
            && !did.is_empty()
            && !rkey.is_empty()
            && !self.updating.contains(did, rkey)
        {
            acks.push(token, id);
        }
    }

    async fn apply_site(
        &self,
        action: Action,
        did: &str,
        rkey: &str,
        token: Option<&str>,
        id: Option<StreamId>,
        source: Source,
    ) -> anyhow::Result<()> {
        let stream_id = id.map(|id| id.to_string());
        match action {
            Action::Updating => {
                let marked = self.updating.begin(did, rkey, token.map(str::to_owned), id);
                tracing::info!(
                    target: TARGET,
                    source = source.as_str(),
                    streamId = stream_id,
                    did,
                    rkey,
                    "[CacheInvalidation] {}",
                    if marked { "Site marked updating" } else { "Superseded updating marker ignored" }
                );
                return Ok(());
            }
            Action::Settings => {
                // Settings change routing and fallbacks, never the stored files.
                self.sites.forget_settings(did, rkey);
                self.each_invalidated(|listener| listener.site(did, rkey, true));
                return Ok(());
            }
            Action::Update | Action::Delete => {}
        }

        let purge = self
            .tiers
            .invalidate_prefix(&format!("{did}/{rkey}/"))
            .await;
        tracing::info!(
            target: TARGET,
            hotDeleted = purge.hot_deleted,
            warmDeleted = purge.warm_deleted,
            source = source.as_str(),
            streamId = stream_id,
            did,
            rkey,
            "[CacheInvalidation] Site file tiers invalidated"
        );
        self.sites.forget(did, rkey);
        self.prewarm.reset(did, rkey);
        self.each_invalidated(|listener| listener.site(did, rkey, false));

        // Until every tier is purged the marker stays, so a retry serves "updating" and not stale files.
        if !purge.failures.is_empty() {
            self.record_error();
            for (tier, error) in &purge.failures {
                tracing::error!(
                    target: TARGET,
                    tier,
                    did,
                    rkey,
                    error = %error,
                    "[CacheInvalidation] Tier invalidation failed"
                );
            }
            bail!("failed to invalidate file caches");
        }
        self.updating.finish(did, rkey, token, id);
        if action == Action::Update {
            let listeners = self
                .updated
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            for listener in listeners {
                // A listener is an optimization; it must not hold back the cursor or the next listener.
                let told = AssertUnwindSafe(|| listener(did, rkey));
                if std::panic::catch_unwind(told).is_err() {
                    tracing::warn!(
                        target: TARGET,
                        did,
                        rkey,
                        "[CacheInvalidation] Site update listener failed"
                    );
                }
            }
        }
        Ok(())
    }

    /// Run until cancelled, finishing the event being applied.
    pub async fn run(self: Arc<Self>, client: redis::Client, cancel: CancellationToken) {
        self.cursor.load().await;
        // A panic, say in a listener, must not end invalidation while health still reports it running.
        while AssertUnwindSafe(self.run_connections(&client, &cancel))
            .catch_unwind()
            .await
            .is_err()
        {
            self.disconnected(ReplayState::Degraded);
            self.record_error();
            tracing::error!(target: TARGET, "[CacheInvalidation] Replay loop crashed");
            let retry = tokio::time::sleep(self.config.replay_retry);
            if cancel.run_until_cancelled(retry).await.is_none() {
                break;
            }
        }
        if self.cursor.position().established {
            self.cursor.persist().await;
        }
        if let Some(acks) = &self.acks {
            acks.flush(&client).await;
        }
        self.disconnected(ReplayState::Stopped);
    }

    fn disconnected(&self, state: ReplayState) {
        let mut health = self.health_mut();
        health.subscriber_connected = false;
        health.replay_connected = false;
        health.retrying = false;
        health.replay_state = state;
    }

    /// The subscriber, replay, cursor writer and deploy acknowledgements, until cancelled.
    async fn run_connections(&self, client: &redis::Client, cancel: &CancellationToken) {
        self.health_mut().replay_state = ReplayState::Starting;
        let (live, queued) = mpsc::channel(MAX_LIVE_BACKLOG);
        let acknowledge = async {
            if let Some(acks) = &self.acks {
                cancel.run_until_cancelled(acks.run(client)).await;
            }
        };
        tokio::join!(
            acknowledge,
            cancel.run_until_cancelled(self.cursor.persist_changes()),
            self.subscribe(client, live, cancel),
            self.apply_live(queued),
            self.replay(client, cancel),
        );
    }

    async fn apply_live(&self, mut queued: mpsc::Receiver<Message>) {
        // Ends once the subscriber stops, after the events it already queued.
        while let Some(message) = queued.recv().await {
            if self.apply(&message, Source::PubSub).await.is_err() {
                self.record_error();
                tracing::error!(
                    target: TARGET,
                    "[CacheInvalidation] Pub/sub message processing failed"
                );
            }
        }
    }

    /// Keep a live subscription open, replacing the connection whenever it fails or stops answering pings.
    async fn subscribe(
        &self,
        client: &redis::Client,
        live: mpsc::Sender<Message>,
        cancel: &CancellationToken,
    ) {
        let mut attempt = 0;
        loop {
            let ended = tokio::select! {
                () = cancel.cancelled() => return,
                Err(error) = self.subscription(client, &live, &mut attempt) => error,
            };
            self.health_mut().subscriber_connected = false;
            self.record_error();
            tracing::error!(
                target: TARGET,
                errorKind = error_kind(&ended),
                "[CacheInvalidation] Redis subscriber error"
            );
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(self.reconnect_delay(&mut attempt)) => {}
            }
        }
    }

    async fn subscription(
        &self,
        client: &redis::Client,
        live: &mpsc::Sender<Message>,
        attempt: &mut u32,
    ) -> anyhow::Result<std::convert::Infallible> {
        let connect = async {
            let (mut sink, stream) = client.get_async_pubsub().await?.split();
            sink.subscribe(CHANNEL).await?;
            // The client reports a refused SUBSCRIBE as success; the pong tells whether it took effect.
            if !is_subscriber_pong(&sink.ping().await?) {
                bail!("Redis refused the subscription");
            }
            anyhow::Ok((sink, stream))
        };
        let (mut sink, mut messages) = tokio::time::timeout(self.config.connect_timeout, connect)
            .await
            .context("Redis subscribe timed out")??;
        *attempt = 0;
        self.health_mut().subscriber_connected = true;
        tracing::info!(
            target: TARGET,
            channel = CHANNEL,
            "[CacheInvalidation] Redis subscription established"
        );

        let pings = async {
            loop {
                tokio::time::sleep(self.config.ping_interval).await;
                let pong =
                    tokio::time::timeout(self.config.ping_timeout, sink.ping::<Value>()).await;
                if !matches!(&pong, Ok(Ok(pong)) if is_subscriber_pong(pong)) {
                    self.health_mut().subscriber_recreations += 1;
                    tracing::warn!(
                        target: TARGET,
                        reason = "heartbeat-ping-failed",
                        "[CacheInvalidation] Redis subscriber wedged; recreating client"
                    );
                    return;
                }
            }
        };
        let received = async {
            while let Some(message) = messages.next().await {
                let payload = String::from_utf8_lossy(message.get_payload_bytes());
                let Some(message) = Message::decode(&payload) else {
                    self.record_error();
                    tracing::warn!(
                        target: TARGET,
                        "[CacheInvalidation] Invalid pub/sub message discarded"
                    );
                    continue;
                };
                if live.try_send(message).is_err() {
                    self.record_error();
                    tracing::warn!(
                        target: TARGET,
                        "[CacheInvalidation] Too many live events; leaving one to replay"
                    );
                }
            }
        };
        tokio::select! {
            () = pings => bail!("Redis subscriber stopped answering"),
            () = received => bail!("Redis subscriber connection closed"),
        }
    }

    fn reconnect_delay(&self, attempt: &mut u32) -> Duration {
        *attempt = attempt.saturating_add(1);
        let delay = Duration::from_millis(50).saturating_mul(*attempt);
        delay.min(self.config.max_reconnect_delay)
    }

    /// Apply the stream in order from the cursor, for ever.
    async fn replay(&self, client: &redis::Client, cancel: &CancellationToken) {
        let mut connection = None;
        let mut attempt = 0;
        while !cancel.is_cancelled() {
            let Err(error) = self
                .replay_next(client, &mut connection, &mut attempt, cancel)
                .await
            else {
                continue;
            };
            let lost = connection.is_none();
            {
                let mut health = self.health_mut();
                health.replay_state = ReplayState::Degraded;
                health.replay_connected = !lost;
                health.last_error_at = Some(now_ms());
                health.retrying = true;
            }
            tracing::error!(
                target: TARGET,
                errorKind = error_kind(&error),
                "[CacheInvalidation] Replay loop error"
            );
            let delay = match lost {
                true => self.reconnect_delay(&mut attempt),
                false => self.config.replay_retry,
            };
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(delay) => {}
            }
            self.health_mut().retrying = false;
        }
    }

    /// One read and its events. A failure of the connection itself leaves `connection` empty.
    async fn replay_next(
        &self,
        client: &redis::Client,
        connection: &mut Option<MultiplexedConnection>,
        attempt: &mut u32,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        // Only the waits are cancelled. An event being applied is always finished.
        let read = async {
            let redis = match &mut *connection {
                Some(redis) => redis,
                None => {
                    let config = AsyncConnectionConfig::new()
                        .set_connection_timeout(self.config.connect_timeout)
                        .set_response_timeout(self.config.read_timeout);
                    let redis = client
                        .get_multiplexed_async_connection_with_config(&config)
                        .await?;
                    self.health_mut().replay_connected = true;
                    tracing::info!(
                        target: TARGET,
                        "[CacheInvalidation] Redis replay client connected"
                    );
                    connection.insert(redis)
                }
            };
            self.recover_from_gap(redis).await?;
            let mut read = redis::cmd("XREAD");
            read.arg("COUNT").arg(self.config.batch);
            // Until one read has succeeded nothing proves replay works, so that one answers at once.
            if self.health_mut().replay_state == ReplayState::Healthy {
                read.arg("BLOCK").arg(self.config.block.as_millis() as u64);
            }
            let batch: Option<StreamReadReply> = read
                .arg("STREAMS")
                .arg(&self.config.stream)
                .arg(self.cursor.position().last.to_string())
                .query_async(redis)
                .await?;
            anyhow::Ok(batch)
        };
        let batch = tokio::select! {
            () = cancel.cancelled() => return Ok(()),
            batch = read => batch,
        };
        let batch = match batch {
            Ok(batch) => batch,
            Err(error) => {
                let error_is_final = error.downcast_ref::<redis::RedisError>().is_some_and(|e| {
                    e.is_timeout()
                        || e.is_io_error()
                        || e.is_connection_dropped()
                        || e.is_unrecoverable_error()
                });
                if error_is_final {
                    *connection = None;
                }
                return Err(error);
            }
        };
        *attempt = 0;
        {
            let mut health = self.health_mut();
            health.replay_connected = true;
            health.replay_state = ReplayState::Healthy;
        }
        for entry in batch
            .into_iter()
            .flat_map(|batch| batch.keys)
            .flat_map(|key| key.ids)
        {
            if cancel.is_cancelled() {
                break;
            }
            let fields = entry.map.iter().filter_map(|(name, value)| {
                Some((name.clone(), redis::from_redis_value(value).ok()?))
            });
            match Message::from_entry(&entry.id, fields) {
                Some(message) => self.apply(&message, Source::Replay).await?,
                // It will never parse, so it must not wedge the cursor.
                None => {
                    self.health_mut().last_event_at = Some(now_ms());
                    tracing::warn!(
                        target: TARGET,
                        streamId = entry.id,
                        "[CacheInvalidation] Invalid replay stream entry discarded"
                    );
                    if let Ok(id) = entry.id.parse() {
                        self.cursor.advance(id);
                    }
                }
            }
        }
        Ok(())
    }

    /// If the stream was trimmed past the cursor, some invalidations are lost for good: drop everything they
    /// could have reached, then replay what is left. The warm disk stays, since its entries are checked
    /// against the manifest's CIDs when read.
    async fn recover_from_gap(&self, redis: &mut MultiplexedConnection) -> anyhow::Result<()> {
        let position = self.cursor.position();
        // A first boot has no cursor that could be behind.
        if !position.established {
            return Ok(());
        }
        let info = redis::cmd("XINFO")
            .arg("STREAM")
            .arg(&self.config.stream)
            .query_async(redis)
            .await;
        let info: Value = match info {
            Ok(info) => info,
            Err(error) if error.to_string().to_lowercase().contains("no such key") => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let Some(first) = first_entry(&info)?.filter(|first| position.last < *first) else {
            return Ok(());
        };
        let gap_count = {
            let mut health = self.health_mut();
            health.last_gap_at = Some(now_ms());
            health.last_error_at = health.last_gap_at;
            health.gap_count += 1;
            health.replay_state = ReplayState::Degraded;
            health.gap_count
        };
        tracing::warn!(
            target: TARGET,
            priorCursor = %position.last,
            firstRetainedStreamId = %first,
            gapCount = gap_count,
            "[CacheInvalidation] Replay retention gap detected; starting fail-closed recovery"
        );
        {
            let _applying = self.applying.lock().await;
            self.sites.clear();
            self.hooks.clear_all();
            self.each_invalidated(|listener| listener.all());
            self.updating.clear();
            self.prewarm.reset_all();
            self.tiers.clear_hot().await;
            self.cursor.reset().await?;
        }
        let mut health = self.health_mut();
        health.last_gap_recovery_at = Some(now_ms());
        health.replay_state = ReplayState::Starting;
        drop(health);
        tracing::info!(
            target: TARGET,
            "[CacheInvalidation] Replay retention gap recovered; replaying retained stream"
        );
        Ok(())
    }
}

/// A subscribed connection answers PING with an array, any other with a plain `PONG`.
fn is_subscriber_pong(reply: &Value) -> bool {
    matches!(reply, Value::Array(_))
}

/// The ID of the oldest entry in an XINFO STREAM reply, or None for an empty stream.
fn first_entry(info: &Value) -> anyhow::Result<Option<StreamId>> {
    let text = |value: &Value| redis::from_redis_value::<String>(value).ok();
    let find = |wanted: &str| match info {
        Value::Array(items) => items
            .as_chunks()
            .0
            .iter()
            .find(|[name, _]| text(name).as_deref() == Some(wanted))
            .map(|[_, value]| value),
        Value::Map(pairs) => pairs
            .iter()
            .find(|(name, _)| text(name).as_deref() == Some(wanted))
            .map(|(_, value)| value),
        _ => None,
    };
    match find("first-entry") {
        Some(Value::Nil) => Ok(None),
        Some(Value::Array(entry)) => {
            let id = entry.first().and_then(text).and_then(|id| id.parse().ok());
            id.map(Some).context("malformed XINFO first-entry")
        }
        None if find("length").and_then(text).as_deref() == Some("0") => Ok(None),
        _ => bail!("malformed XINFO STREAM reply"),
    }
}

#[cfg(test)]
#[path = "invalidation_tests.rs"]
mod tests;

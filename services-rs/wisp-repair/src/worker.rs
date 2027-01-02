use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use redis::aio::MultiplexedConnection;
use redis::{AsyncConnectionConfig, Client, Value, cmd, from_owned_redis_value};
use serde::Serialize;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{error, info, warn};
use wisp_runtime::{Env, Runtime};
use wisp_writer::Writer;

use crate::config::WorkerConfig;
use crate::conn::{Redis, eval, stream_entries};
use crate::policy::error_kind;
use crate::process::{Message, Processor, retry_key};
use crate::protocol::{CAPABILITY_TTL_SECONDS, PROTOCOL, capability_key};
use crate::queue::{Queue, QueueOptions};
use crate::work::SharedWork;
use crate::{cas_gc, quarantine, sweeper, takedowns};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Never let one stale-entry sweep run forever on a cyclic cursor.
const MAX_CLAIM_SCAN_ROUNDS: usize = 100;

// Cleanup of acknowledged orphans that releases before atomic completion left behind. It is much
// stricter than producer capacity: every consumer group must be entirely drained. The checks and
// XTRIM run atomically, so a producer cannot add an entry in between, and unknown groups or groups
// without lag fail closed instead of losing entries.
const TRIM_DRAINED_SCRIPT: &str = "
local groups = redis.call('XINFO', 'GROUPS', KEYS[1])
local configuredFound = false
for _, group in ipairs(groups) do
  local name = nil
  local pending = nil
  local lag = nil
  for i = 1, #group, 2 do
    if group[i] == 'name' then name = group[i + 1] end
    if group[i] == 'pending' then pending = tonumber(group[i + 1]) end
    if group[i] == 'lag' then lag = tonumber(group[i + 1]) end
  end
  if not name or pending == nil or lag == nil then return 0 end
  if name == ARGV[1] then configuredFound = true end
  if pending ~= 0 or lag ~= 0 then return 0 end
end
if not configuredFound then return 0 end
return redis.call('XTRIM', KEYS[1], 'MAXLEN', '=', 0)
";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerState {
    pub running: bool,
    pub has_redis_client: bool,
    pub has_loop: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopResult {
    /// True only when all work settled before the grace period elapsed.
    pub stopped: bool,
    /// The process must not release shared authority: old work may still be writing.
    pub forced: bool,
}

/// The leader's revalidation work: the stream loop, and the periodic jobs that must not run on two
/// nodes at once.
#[derive(Clone)]
pub struct Worker(Arc<Inner>);

struct Inner {
    context: JobContext,
    life: Mutex<Option<Life>>,
}

/// One start of the worker.
struct Life {
    stop: CancellationToken,
    tasks: TaskTracker,
    stream: Arc<StreamState>,
}

#[derive(Default)]
struct StreamState {
    connected: AtomicBool,
    looping: AtomicBool,
}

/// What every job of one start shares.
#[derive(Clone)]
pub(crate) struct JobContext {
    pub client: Option<Client>,
    pub work: SharedWork,
    pub options: QueueOptions,
    pub config: Arc<WorkerConfig>,
    pub env: Arc<Env>,
}

impl Worker {
    pub fn new(rt: &Runtime, writer: Writer, options: QueueOptions) -> Self {
        Self::with_work(
            rt.redis_client.clone(),
            rt.env.clone(),
            Arc::new(writer),
            options,
        )
    }

    pub(crate) fn with_work(
        client: Option<Client>,
        env: Arc<Env>,
        work: SharedWork,
        options: QueueOptions,
    ) -> Self {
        let config = Arc::new(WorkerConfig::from_env(&env));
        let context = JobContext {
            client,
            work,
            options,
            config,
            env,
        };
        Self(Arc::new(Inner {
            context,
            life: Mutex::default(),
        }))
    }

    /// Start all jobs. Does nothing while a previous start still has unsettled work, so a
    /// replacement can never overlap a handler that ignored its stop.
    pub fn start(&self) {
        let mut life = self.life();
        if life
            .as_ref()
            .is_some_and(|life| !life.stop.is_cancelled() || !life.tasks.is_empty())
        {
            return;
        }
        let context = &self.0.context;
        let next = Life {
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
            stream: Arc::default(),
        };
        match context.client.clone() {
            Some(client) => {
                next.stream.looping.store(true, Ordering::SeqCst);
                let stream = StreamLoop {
                    client: client.clone(),
                    context: context.clone(),
                    stop: next.stop.clone(),
                    state: next.stream.clone(),
                };
                next.tasks.spawn(stream.supervise());
                next.tasks.spawn(crate::reread::run(
                    client.clone(),
                    context.clone(),
                    next.stop.clone(),
                ));
                next.tasks
                    .spawn(quarantine::run(client, context.clone(), next.stop.clone()));
            }
            None => warn!("[Revalidate] REDIS_URL not set; revalidate worker disabled"),
        }
        next.tasks
            .spawn(sweeper::run(context.work.clone(), next.stop.clone()));
        for job in cas_gc::jobs(&context.env, context.work.clone(), next.stop.clone()) {
            next.tasks.spawn(job);
        }
        let queue = context.client.clone().map(|client| {
            let timeout = context.options.command_timeout;
            let redis = Redis::new(client, timeout, next.stop.clone());
            Queue::with_redis(redis, context.options.clone())
        });
        let takedowns = takedowns::Sweeper::new(
            context.work.clone(),
            queue,
            cas_gc::grace_seconds(&context.env),
            next.stop.clone(),
        );
        next.tasks.spawn(takedowns.run());
        next.tasks.close();
        *life = Some(next);
    }

    /// Stop all jobs. In-flight work is told to settle and awaited for `grace`; its queue entry
    /// stays pending for the next leader.
    pub async fn stop(&self, grace: Duration) -> StopResult {
        let tasks = self.life().as_ref().map(|life| {
            life.stop.cancel();
            life.tasks.clone()
        });
        let stopped = match tasks {
            Some(tasks) => timeout(grace, tasks.wait()).await.is_ok(),
            None => true,
        };
        StopResult {
            stopped,
            forced: !stopped,
        }
    }

    pub fn state(&self) -> WorkerState {
        let life = self.life();
        let Some(life) = life.as_ref() else {
            return WorkerState {
                running: false,
                has_redis_client: false,
                has_loop: false,
            };
        };
        let running = !life.stop.is_cancelled() && self.0.context.client.is_some();
        WorkerState {
            running,
            has_redis_client: running && life.stream.connected.load(Ordering::SeqCst),
            has_loop: life.stream.looping.load(Ordering::SeqCst),
        }
    }

    fn life(&self) -> MutexGuard<'_, Option<Life>> {
        self.0.life.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct StreamLoop {
    client: Client,
    context: JobContext,
    stop: CancellationToken,
    state: Arc<StreamState>,
}

/// Also runs when a handler panics, so health reports a dead loop instead of a silent one.
impl Drop for StreamLoop {
    fn drop(&mut self) {
        self.state.connected.store(false, Ordering::SeqCst);
        self.state.looping.store(false, Ordering::SeqCst);
    }
}

impl StreamLoop {
    /// Keep the loop connected, with full-jitter backoff between failures.
    async fn supervise(self) {
        let mut attempt = 0;
        while !self.stop.is_cancelled() {
            let result = self.run(&mut attempt).await;
            self.state.connected.store(false, Ordering::SeqCst);
            if self.stop.is_cancelled() {
                return;
            }
            if let Err(error) = result {
                error!(
                    "[Revalidate] Redis worker connection failed ({})",
                    error_kind(&error)
                );
            }
            let delay = self
                .context
                .config
                .reconnect_delay(attempt, fastrand::f64());
            attempt += 1;
            tokio::select! {
                () = self.stop.cancelled() => {}
                () = sleep(delay) => {}
            }
        }
    }

    async fn run(&self, attempt: &mut u32) -> Result<()> {
        let options = &self.context.options;
        let config = &self.context.config;
        let redis = Redis::new(
            self.client.clone(),
            config.socket_timeout,
            self.stop.clone(),
        );
        let mut create = cmd("XGROUP");
        create
            .arg("CREATE")
            .arg(&options.revalidate_stream)
            .arg(&options.group);
        match redis.run::<()>(create.arg("0").arg("MKSTREAM")).await {
            Err(error) if !error.to_string().contains("BUSYGROUP") => return Err(error),
            _ => {}
        }
        let mut reader = self.connect_reader().await?;
        self.state.connected.store(true, Ordering::SeqCst);
        info!(
            "[Revalidate] Redis connected, stream: {}, group: {}",
            options.revalidate_stream, options.group
        );

        let processor = Processor {
            redis: redis.clone(),
            work: self.context.work.clone(),
            options: options.clone(),
            config: config.clone(),
            stop: self.stop.clone(),
        };
        let capability_key = capability_key(&options.revalidate_stream, &options.group);
        let capability = format!("{PROTOCOL}:{}", config.consumer);
        while !self.stop.is_cancelled() {
            redis
                .set(&capability_key, &capability, Some(CAPABILITY_TTL_SECONDS))
                .await?;
            self.claim_stale(&processor).await?;
            let messages = self.read_new(&mut reader).await?;
            // A read, even an empty one, proves this connection recovered.
            *attempt = 0;
            if messages.is_empty() {
                self.trim_drained(&redis).await;
            }
            self.process_all(&processor, messages).await;
        }
        Ok(())
    }

    /// Blocking reads get their own connection: they would hold up every other command.
    async fn connect_reader(&self) -> Result<MultiplexedConnection> {
        let config = &self.context.config;
        let connection = AsyncConnectionConfig::new()
            .set_connection_timeout(CONNECT_TIMEOUT)
            .set_response_timeout(config.block + config.blocking_grace);
        tokio::select! {
            () = self.stop.cancelled() => bail!("Revalidation worker stopping"),
            reader = self.client.get_multiplexed_async_connection_with_config(&connection) => Ok(reader?),
        }
    }

    /// Entries never delivered before. Stopping drops the read, which closes its connection; an
    /// entry Redis hands out at that moment stays pending and is claimed later.
    async fn read_new(&self, reader: &mut MultiplexedConnection) -> Result<Vec<Message>> {
        let options = &self.context.options;
        let config = &self.context.config;
        let mut read = cmd("XREADGROUP");
        read.arg("GROUP").arg(&options.group).arg(&config.consumer);
        read.arg("COUNT")
            .arg(config.batch_size)
            .arg("BLOCK")
            .arg(config.block.as_millis() as u64);
        read.arg("STREAMS").arg(&options.revalidate_stream).arg(">");
        let reply: Option<Vec<(String, Value)>> = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Ok(Vec::new()),
            reply = read.query_async(reader) => reply?,
        };
        Ok(reply
            .into_iter()
            .flatten()
            .flat_map(|(_, entries)| messages(entries))
            .collect())
    }

    /// Take over entries whose consumer went quiet and whose retry delay has passed.
    pub(crate) async fn claim_stale(&self, processor: &Processor) -> Result<()> {
        let options = &self.context.options;
        let config = &self.context.config;
        let redis = &processor.redis;
        let mut cursor = "0-0".to_string();
        let mut visited = HashSet::new();
        while !self.stop.is_cancelled() {
            if visited.len() >= MAX_CLAIM_SCAN_ROUNDS {
                warn!("[Revalidate] Stale-entry scan reached {MAX_CLAIM_SCAN_ROUNDS} rounds");
                return Ok(());
            }
            if !visited.insert(cursor.clone()) {
                warn!("[Revalidate] Stale-entry scan stopped on repeated cursor {cursor}");
                return Ok(());
            }
            // JUSTID claims ownership without incrementing the delivery counter. The XCLAIM below
            // is the only increment for an attempt.
            let mut scan = cmd("XAUTOCLAIM");
            scan.arg(&options.revalidate_stream)
                .arg(&options.group)
                .arg(&config.consumer);
            scan.arg(config.claim_idle.as_millis() as u64).arg(&cursor);
            scan.arg("COUNT").arg(config.batch_size).arg("JUSTID");
            // Redis 7 adds the IDs it dropped because their entry is gone; Redis 6 omits them.
            let reply: Vec<Value> = redis.run(&scan).await?;
            let mut reply = reply.into_iter();
            let mut next = || reply.next().context("Malformed XAUTOCLAIM reply");
            let next_cursor: String = from_owned_redis_value(next()?)?;
            let claimed: Vec<String> = from_owned_redis_value(next()?)?;

            let eligible = without_retry_delay(redis, claimed).await?;
            if !eligible.is_empty() {
                let mut claim = cmd("XCLAIM");
                claim
                    .arg(&options.revalidate_stream)
                    .arg(&options.group)
                    .arg(&config.consumer);
                let reply = redis.run(claim.arg(0).arg(&eligible)).await?;
                self.process_all(processor, messages(reply)).await;
            }
            if next_cursor == "0-0" || next_cursor == cursor {
                return Ok(());
            }
            cursor = next_cursor;
        }
        Ok(())
    }

    async fn process_all(&self, processor: &Processor, messages: Vec<Message>) {
        for message in messages {
            if self.stop.is_cancelled() {
                return;
            }
            if let Err(error) = processor.deliver(&message).await
                && !self.stop.is_cancelled()
            {
                error!(
                    "[Revalidate] Failed to process message {} ({})",
                    message.id,
                    error_kind(&error)
                );
            }
        }
    }

    /// Optional maintenance: Redis before 7 has no group lag. Never substitute a riskier trim.
    async fn trim_drained(&self, redis: &Redis) {
        let options = &self.context.options;
        let command = eval(
            TRIM_DRAINED_SCRIPT,
            &[&options.revalidate_stream],
            &[&options.group],
        );
        if let Err(error) = redis.run::<i64>(&command).await
            && !self.stop.is_cancelled()
        {
            warn!(
                "[Revalidate] Drained-stream maintenance skipped ({})",
                error_kind(&error)
            );
        }
    }
}

async fn without_retry_delay(redis: &Redis, ids: Vec<String>) -> Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(ids);
    }
    let keys: Vec<_> = ids.iter().map(|id| retry_key(id)).collect();
    let delays = redis.mget(&keys).await?;
    Ok(ids
        .into_iter()
        .zip(delays)
        .filter_map(|(id, delay)| delay.is_none().then_some(id))
        .collect())
}

fn messages(entries: Value) -> Vec<Message> {
    stream_entries(entries)
        .into_iter()
        .map(|(id, fields)| Message { id, fields })
        .collect()
}

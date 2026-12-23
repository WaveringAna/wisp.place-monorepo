use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use redis::{Client, Cmd, FromRedisValue, Value, cmd, from_owned_redis_value};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// How often a command is sent again after its connection dropped, as ioredis `maxRetriesPerRequest`.
const RETRIES: usize = 2;

pub(crate) type Fields = HashMap<String, String>;

/// Lazily connected command connection that reconnects by itself.
///
/// Every command ends when `stop` is cancelled, so work that ignores cancellation cannot write to
/// Redis once its owner has been told to stop.
#[derive(Clone)]
pub(crate) struct Redis {
    client: Client,
    manager: Arc<Mutex<Option<ConnectionManager>>>,
    /// Bound on one command with its retries.
    timeout: Duration,
    stop: CancellationToken,
}

impl Redis {
    pub fn new(client: Client, timeout: Duration, stop: CancellationToken) -> Self {
        Self {
            client,
            manager: Arc::default(),
            timeout,
            stop,
        }
    }

    /// Run a command that is safe to repeat. A dropped connection is retried on a new one.
    pub async fn run<T: FromRedisValue>(&self, command: &Cmd) -> Result<T> {
        let retried = async {
            for _ in 0..RETRIES {
                match self.send(command).await {
                    Err(error) if is_disconnect(&error) => {}
                    result => return result,
                }
            }
            self.send(command).await
        };
        Ok(from_owned_redis_value(self.bounded(retried).await?)?)
    }

    /// Run a command whose effect must not be repeated. The connection is proven first, so an idle
    /// one that a proxy closed does not turn into an ambiguous result.
    pub async fn run_once<T: FromRedisValue>(&self, command: &Cmd) -> Result<T> {
        self.run::<()>(&cmd("PING")).await?;
        Ok(from_owned_redis_value(
            self.bounded(self.send(command)).await?,
        )?)
    }

    /// A proven connection for a command built elsewhere.
    pub async fn connection(&self) -> Result<ConnectionManager> {
        self.run::<()>(&cmd("PING")).await?;
        self.manager().await
    }

    async fn bounded<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            () = self.stop.cancelled() => bail!("Redis connection closed"),
            result = tokio::time::timeout(self.timeout, work) => match result {
                Ok(result) => result,
                Err(_) => {
                    // The peer may be gone without having closed the socket.
                    self.manager.lock().await.take();
                    bail!("Redis command timed out")
                }
            },
        }
    }

    async fn send(&self, command: &Cmd) -> Result<Value> {
        let mut manager = self.manager().await?;
        Ok(manager
            .send_packed_command(command)
            .await?
            .extract_error()?)
    }

    async fn manager(&self) -> Result<ConnectionManager> {
        let mut manager = self.manager.lock().await;
        if let Some(manager) = &*manager {
            return Ok(manager.clone());
        }
        let config = ConnectionManagerConfig::new()
            .set_connection_timeout(self.timeout)
            .set_number_of_retries(1);
        let connected = self
            .client
            .get_connection_manager_with_config(config)
            .await?;
        Ok(manager.insert(connected).clone())
    }

    pub async fn get(&self, key: &str) -> Result<Option<String>> {
        self.run(cmd("GET").arg(key)).await
    }

    pub async fn mget(&self, keys: &[String]) -> Result<Vec<Option<String>>> {
        let values: Vec<_> = self.run(cmd("MGET").arg(keys)).await?;
        same_length(values, keys.len())
    }

    /// Set a key, optionally with an expiry. Anything but `OK` is an error.
    pub async fn set(&self, key: &str, value: &str, ttl_seconds: Option<u64>) -> Result<()> {
        let mut command = cmd("SET");
        command.arg(key).arg(value);
        if let Some(seconds) = ttl_seconds {
            command.arg("EX").arg(seconds);
        }
        self.run(&command).await
    }

    pub async fn hmget(&self, key: &str, fields: &[&str]) -> Result<Vec<Option<String>>> {
        let values: Vec<_> = self.run(cmd("HMGET").arg(key).arg(fields)).await?;
        same_length(values, fields.len())
    }

    pub async fn hset(&self, key: &str, field: &str, value: &str) -> Result<()> {
        self.run(cmd("HSET").arg(key).arg(field).arg(value)).await
    }

    pub async fn hdel(&self, key: &str, field: &str) -> Result<()> {
        self.run(cmd("HDEL").arg(key).arg(field)).await
    }

    /// Next cursor and the field/value pairs of one page.
    pub async fn hscan(
        &self,
        key: &str,
        cursor: &str,
        count: usize,
    ) -> Result<(String, Vec<(String, String)>)> {
        self.run(cmd("HSCAN").arg(key).arg(cursor).arg("COUNT").arg(count))
            .await
    }

    /// The fields of one stream entry, if it still exists.
    pub async fn entry(&self, stream: &str, id: &str) -> Result<Option<Fields>> {
        let mut range = cmd("XRANGE");
        range.arg(stream).arg(id).arg(id).arg("COUNT").arg(1);
        Ok(stream_entries(self.run(&range).await?)
            .pop()
            .map(|(_, fields)| fields))
    }
}

pub(crate) fn eval(script: &str, keys: &[&str], args: &[&str]) -> Cmd {
    let mut command = cmd("EVAL");
    command.arg(script).arg(keys.len()).arg(keys).arg(args);
    command
}

/// `[id, [field, value, ...]]` rows. Entries deleted since they were claimed come back without
/// fields and are skipped.
pub(crate) fn stream_entries(reply: Value) -> Vec<(String, Fields)> {
    let Ok(rows) = reply.into_sequence() else {
        return Vec::new();
    };
    rows.into_iter()
        .filter_map(|row| {
            let mut row = row.into_sequence().ok()?.into_iter();
            let id = text(&row.next()?)?;
            let flat = row.next()?.into_sequence().ok()?;
            let flat = flat.iter().map(text).collect::<Option<Vec<_>>>()?;
            let (pairs, _) = flat.as_chunks::<2>();
            let pairs = pairs.iter().filter(|[name, _]| !name.is_empty());
            Some((
                id,
                pairs
                    .map(|pair| (pair[0].clone(), pair[1].clone()))
                    .collect(),
            ))
        })
        .collect()
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::BulkString(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        Value::SimpleString(text) => Some(text.clone()),
        _ => None,
    }
}

fn same_length<T>(values: Vec<T>, expected: usize) -> Result<Vec<T>> {
    if values.len() != expected {
        bail!("Redis returned {} values for {expected} keys", values.len());
    }
    Ok(values)
}

fn is_disconnect(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<redis::RedisError>()
        .is_some_and(|error| error.is_connection_dropped() || error.is_io_error())
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;
    use tokio::time::Instant;

    use super::*;

    /// A peer that accepts connections and never answers.
    async fn silent_peer(timeout: Duration, stop: CancellationToken) -> (TcpListener, Redis) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        (
            listener,
            Redis::new(Client::open(url).unwrap(), timeout, stop),
        )
    }

    #[tokio::test]
    async fn a_silent_peer_is_bounded_and_not_kept() {
        let (_listener, redis) =
            silent_peer(Duration::from_millis(100), CancellationToken::new()).await;
        let started = Instant::now();
        assert!(redis.get("key").await.is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(redis.manager.lock().await.is_none());
    }

    #[tokio::test]
    async fn a_stop_ends_a_waiting_command() {
        let stop = CancellationToken::new();
        let (_listener, redis) = silent_peer(Duration::from_secs(60), stop.clone()).await;
        let started = Instant::now();
        let (result, ()) = tokio::join!(redis.get("key"), async { stop.cancel() });
        assert!(result.is_err() && started.elapsed() < Duration::from_secs(1));
    }
}

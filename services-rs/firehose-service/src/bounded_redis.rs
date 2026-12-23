//! A Redis connection whose every operation is short enough to leave a lease margin.
//!
//! Commands never queue behind a reconnect: an operation connects if needed, runs once, and a
//! timed-out or broken connection is discarded so later attempts cannot reuse it.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow};
use redis::{AsyncConnectionConfig, Client, Cmd, Value, aio::MultiplexedConnection};
use tokio::{sync::Mutex, time::timeout};

#[derive(Clone)]
pub struct BoundedRedis {
    client: Client,
    timeout: Duration,
    connection: Arc<Mutex<Option<Connection>>>,
}

#[derive(Clone)]
struct Connection {
    inner: MultiplexedConnection,
    /// Identifies this connection so a late failure cannot discard its replacement.
    id: Arc<()>,
}

impl BoundedRedis {
    pub fn new(url: &str, timeout: Duration) -> Result<Self> {
        Ok(Self {
            client: Client::open(url).map_err(|_| anyhow!("Invalid REDIS_URL"))?,
            timeout,
            connection: Arc::default(),
        })
    }

    pub async fn command(&self, command: Cmd) -> Result<Value> {
        let mut connection = self.connect().await?;
        let outcome = timeout(
            self.timeout,
            command.query_async::<Value>(&mut connection.inner),
        )
        .await;
        match outcome {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => {
                if error.is_connection_dropped() || error.is_timeout() || error.is_io_error() {
                    self.discard(&connection).await;
                }
                Err(error).context("Redis command failed")
            }
            Err(_) => {
                self.discard(&connection).await;
                Err(anyhow!("Redis command timed out"))
            }
        }
    }

    pub async fn eval(&self, script: &str, keys: &[&str], args: &[&str]) -> Result<Value> {
        let mut command = redis::cmd("EVAL");
        command.arg(script).arg(keys.len()).arg(keys).arg(args);
        self.command(command).await
    }

    pub async fn close(&self) {
        self.connection.lock().await.take();
    }

    async fn connect(&self) -> Result<Connection> {
        let mut slot = self.connection.lock().await;
        if let Some(connection) = slot.as_ref() {
            return Ok(connection.clone());
        }
        let config = AsyncConnectionConfig::new()
            .set_connection_timeout(self.timeout)
            .set_response_timeout(self.timeout);
        let inner = timeout(
            self.timeout,
            self.client
                .get_multiplexed_async_connection_with_config(&config),
        )
        .await
        .map_err(|_| anyhow!("Redis connect timed out"))?
        .context("Redis connect failed")?;
        let connection = Connection {
            inner,
            id: Arc::default(),
        };
        *slot = Some(connection.clone());
        Ok(connection)
    }

    async fn discard(&self, failed: &Connection) {
        let mut slot = self.connection.lock().await;
        if slot
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(&current.id, &failed.id))
        {
            slot.take();
        }
    }
}

/// Reads an integer reply, which Redis scripts may return as a number or a decimal string.
pub fn integer_reply(value: &Value) -> Option<i64> {
    match value {
        Value::Int(integer) => Some(*integer),
        _ => string_reply(value)?.parse().ok(),
    }
}

pub fn string_reply(value: &Value) -> Option<&str> {
    match value {
        Value::BulkString(bytes) => std::str::from_utf8(bytes).ok(),
        Value::SimpleString(text) => Some(text),
        Value::Okay => Some("OK"),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use tokio::{io::AsyncReadExt, net::TcpListener, time::Instant};

    use super::*;

    /// The disposable Redis for live tests, or `None` to skip them.
    pub(crate) fn live() -> Option<BoundedRedis> {
        let url = std::env::var("FIREHOSE_TEST_REDIS_URL").ok()?;
        Some(BoundedRedis::new(&url, Duration::from_secs(2)).unwrap())
    }

    fn ping() -> Cmd {
        redis::cmd("PING")
    }

    #[tokio::test]
    async fn a_silent_server_is_bounded_and_its_connection_is_discarded() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let connections = tokio::spawn(async move {
            let mut accepted = Vec::new();
            while accepted.len() < 2 {
                accepted.push(listener.accept().await.unwrap().0);
            }
            // The first connection was closed by its owner.
            let mut received = Vec::new();
            accepted[0].read_to_end(&mut received).await.unwrap();
        });
        let limit = Duration::from_millis(100);
        let redis = BoundedRedis::new(&format!("redis://{address}"), limit).unwrap();
        for _ in 0..2 {
            let begun = Instant::now();
            assert!(redis.command(ping()).await.is_err());
            assert!(begun.elapsed() < limit * 4);
        }
        connections.await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_connection_fails_at_once_and_recovers_when_the_server_does() {
        let Some(live) = live() else { return };
        assert_eq!(
            string_reply(&live.command(ping()).await.unwrap()),
            Some("PONG")
        );
        live.close().await;
        assert!(live.command(ping()).await.is_ok());

        let refused = BoundedRedis::new("redis://127.0.0.1:1", Duration::from_secs(5)).unwrap();
        let begun = Instant::now();
        assert!(refused.command(ping()).await.is_err());
        assert!(begun.elapsed() < Duration::from_secs(1));
    }
}

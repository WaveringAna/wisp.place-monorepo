//! A Redis connection whose every operation is short enough to leave a lease margin.
//!
//! Commands never queue behind a reconnect: an operation connects if needed and runs once, unless
//! its caller allows one resend. A timed-out or broken connection is discarded so later attempts
//! cannot reuse it.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow};
use redis::{AsyncConnectionConfig, Client, Cmd, RedisError, Value, aio::MultiplexedConnection};
use tokio::{
    sync::Mutex,
    time::{Instant, timeout, timeout_at},
};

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
        let connection = self.connect().await?;
        self.query(connection, &command, Instant::now() + self.timeout)
            .await
    }

    pub async fn eval(&self, script: &str, keys: &[&str], args: &[&str]) -> Result<Value> {
        self.command(eval_command(script, keys, args)).await
    }

    /// Like [`Self::eval`], but resends the script once if the connection drops before its reply.
    ///
    /// The first run may have taken effect, so the script must be safe to repeat. Connecting and
    /// both runs share one deadline. Replies, including errors, and timeouts are never retried.
    pub async fn eval_resending(
        &self,
        script: &str,
        keys: &[&str],
        args: &[&str],
    ) -> Result<Value> {
        let command = eval_command(script, keys, args);
        let deadline = Instant::now() + self.timeout;
        match self.command_by(&command, deadline).await {
            Err(error) if is_connection_dropped(&error) => {
                self.command_by(&command, deadline).await
            }
            outcome => outcome,
        }
    }

    async fn command_by(&self, command: &Cmd, deadline: Instant) -> Result<Value> {
        let connection = timeout_at(deadline, self.connect())
            .await
            .map_err(|_| anyhow!("Redis connect timed out"))??;
        self.query(connection, command, deadline).await
    }

    async fn query(
        &self,
        mut connection: Connection,
        command: &Cmd,
        deadline: Instant,
    ) -> Result<Value> {
        let outcome = timeout_at(
            deadline,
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

fn eval_command(script: &str, keys: &[&str], args: &[&str]) -> Cmd {
    let mut command = redis::cmd("EVAL");
    command.arg(script).arg(keys.len()).arg(keys).arg(args);
    command
}

fn is_connection_dropped(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<RedisError>()
        .is_some_and(RedisError::is_connection_dropped)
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
    use std::{future::pending, io};

    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
        sync::mpsc::{self, UnboundedReceiver, UnboundedSender},
        time::sleep,
    };

    use super::*;

    /// How a scripted server settles one EVAL.
    #[derive(Clone, Copy)]
    pub(crate) enum Answer {
        Reply(&'static str),
        /// Closes the connection without a reply, so the client cannot tell whether it ran.
        DropAfter(Duration),
        /// Like a drop, but with a TCP reset instead of an orderly close.
        Reset,
        Silence,
    }

    pub(crate) const OK: Answer = Answer::Reply("+OK\r\n");
    pub(crate) const NIL: Answer = Answer::Reply("$-1\r\n");
    pub(crate) const DROP: Answer = Answer::DropAfter(Duration::ZERO);

    /// An EVAL and the index of the connection it arrived on.
    type Received = (usize, Vec<String>);

    /// A loopback server that speaks just enough RESP to lose replies on purpose.
    pub(crate) struct ScriptedRedis {
        pub(crate) url: String,
        evals: UnboundedReceiver<Received>,
    }

    impl ScriptedRedis {
        /// Each connection follows the next script and closes at its end. Connections beyond the
        /// last script open but are never answered.
        pub(crate) async fn start(scripts: &[&[Answer]]) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("redis://{}", listener.local_addr().unwrap());
            let scripts: Vec<_> = scripts.iter().map(|script| script.to_vec()).collect();
            let (received, evals) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                for (index, script) in scripts.into_iter().enumerate() {
                    let (stream, _) = listener.accept().await.unwrap();
                    tokio::spawn(serve(stream, index, script, received.clone()));
                }
                // Keeps the listener open.
                pending::<()>().await;
            });
            Self { url, evals }
        }

        /// The EVALs received since the last call.
        pub(crate) fn received(&mut self) -> Vec<Received> {
            std::iter::from_fn(|| self.evals.try_recv().ok()).collect()
        }

        /// The connections those EVALs arrived on.
        pub(crate) fn connections(&mut self) -> Vec<usize> {
            self.received()
                .into_iter()
                .map(|(index, _)| index)
                .collect()
        }
    }

    async fn serve(
        stream: TcpStream,
        index: usize,
        script: Vec<Answer>,
        received: UnboundedSender<Received>,
    ) -> io::Result<()> {
        let mut stream = BufReader::new(stream);
        for answer in script {
            let eval = loop {
                let command = read_command(&mut stream).await?;
                if command[0] == "EVAL" {
                    break command;
                }
                // The client introduces itself on every new connection.
                stream.write_all(b"+OK\r\n").await?;
            };
            let _ = received.send((index, eval));
            match answer {
                Answer::Reply(reply) => stream.write_all(reply.as_bytes()).await?,
                Answer::DropAfter(delay) => {
                    sleep(delay).await;
                    break;
                }
                Answer::Reset => {
                    stream.get_ref().set_zero_linger()?;
                    break;
                }
                Answer::Silence => pending().await,
            }
        }
        Ok(())
    }

    async fn read_command(stream: &mut BufReader<TcpStream>) -> io::Result<Vec<String>> {
        let mut command = Vec::new();
        for _ in 0..read_length(stream).await? {
            let length = read_length(stream).await?;
            let mut argument = vec![0; length + 2];
            stream.read_exact(&mut argument).await?;
            argument.truncate(length);
            command.push(String::from_utf8(argument).map_err(io::Error::other)?);
        }
        Ok(command)
    }

    /// Reads the number of a `*<count>` or `$<length>` header.
    async fn read_length(stream: &mut BufReader<TcpStream>) -> io::Result<usize> {
        let mut line = String::new();
        stream.read_line(&mut line).await?;
        let digits = line.get(1..).unwrap_or_default().trim_end();
        digits.parse().map_err(io::Error::other)
    }

    fn client(server: &ScriptedRedis, limit: Duration) -> BoundedRedis {
        BoundedRedis::new(&server.url, limit).unwrap()
    }

    async fn resending(redis: &BoundedRedis) -> Result<Value> {
        redis.eval_resending("script", &["key"], &["token"]).await
    }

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

    #[tokio::test]
    async fn the_driver_reports_every_closed_socket_as_dropped() {
        let limit = Duration::from_secs(5);
        for answer in [DROP, Answer::Reset] {
            let server = ScriptedRedis::start(&[&[answer]]).await;
            let outcome = client(&server, limit).eval("script", &[], &[]).await;
            assert!(is_connection_dropped(&outcome.unwrap_err()));
        }
        // A cached connection closed while idle, both before and after its driver noticed.
        for idle in [Duration::ZERO, Duration::from_millis(100)] {
            let server = ScriptedRedis::start(&[&[OK]]).await;
            let redis = client(&server, limit);
            redis.eval("script", &[], &[]).await.unwrap();
            sleep(idle).await;
            let outcome = redis.eval("script", &[], &[]).await;
            assert!(is_connection_dropped(&outcome.unwrap_err()));
        }
    }

    #[tokio::test]
    async fn a_dropped_connection_is_replaced_and_its_command_resent_once() {
        let limit = Duration::from_secs(5);
        // The server closes the idle connection after its first reply.
        let mut server = ScriptedRedis::start(&[&[OK], &[OK]]).await;
        let redis = client(&server, limit);
        for _ in 0..2 {
            assert_eq!(resending(&redis).await.unwrap(), Value::Okay);
        }
        assert_eq!(server.connections(), [0, 1]);

        // The server takes the command, but its reply is lost.
        let mut server = ScriptedRedis::start(&[&[DROP], &[OK, OK]]).await;
        let redis = client(&server, limit);
        for _ in 0..2 {
            assert_eq!(resending(&redis).await.unwrap(), Value::Okay);
        }
        assert_eq!(server.connections(), [0, 1, 1]);

        // A second loss is final.
        let mut server = ScriptedRedis::start(&[&[DROP], &[Answer::Reset], &[OK]]).await;
        assert!(resending(&client(&server, limit)).await.is_err());
        assert_eq!(server.connections(), [0, 1]);
    }

    #[tokio::test]
    async fn replies_errors_and_timeouts_are_never_resent() {
        for answer in [
            NIL,
            Answer::Reply("-NOAUTH Authentication required.\r\n"),
            Answer::Reply("-READONLY You can't write against a read only replica.\r\n"),
            Answer::Reply("-LOADING Redis is loading the dataset in memory\r\n"),
            Answer::Reply("?malformed\r\n"),
            Answer::Silence,
        ] {
            let mut server = ScriptedRedis::start(&[&[answer], &[OK]]).await;
            let outcome = resending(&client(&server, Duration::from_millis(500))).await;
            assert!(!matches!(outcome, Ok(Value::Okay)));
            assert_eq!(server.connections(), [0]);
        }
    }

    #[tokio::test]
    async fn a_resend_gets_only_the_time_its_first_run_left() {
        let limit = Duration::from_secs(1);
        let late = Answer::DropAfter(limit * 7 / 10);

        // The replacement opens but never answers its handshake.
        let mut server = ScriptedRedis::start(&[&[late]]).await;
        let begun = Instant::now();
        assert!(resending(&client(&server, limit)).await.is_err());
        assert!((limit..limit * 3 / 2).contains(&begun.elapsed()));
        assert_eq!(server.connections(), [0]);

        // The replacement swallows the resent command, so it is discarded as well.
        let mut server = ScriptedRedis::start(&[&[late], &[Answer::Silence], &[OK]]).await;
        let redis = client(&server, limit);
        let begun = Instant::now();
        assert!(resending(&redis).await.is_err());
        assert!((limit..limit * 3 / 2).contains(&begun.elapsed()));
        assert_eq!(resending(&redis).await.unwrap(), Value::Okay);
        assert_eq!(server.connections(), [0, 1, 2]);
    }

    #[tokio::test]
    async fn concurrent_failures_share_one_replacement() {
        let late = Answer::DropAfter(Duration::from_millis(100));
        let mut server = ScriptedRedis::start(&[&[OK, late], &[OK, OK]]).await;
        let redis = client(&server, Duration::from_secs(5));
        resending(&redis).await.unwrap();
        // Neither caller may discard the connection that the other one already replaced.
        let (first, second) = tokio::join!(resending(&redis), resending(&redis));
        assert_eq!(first.unwrap(), Value::Okay);
        assert_eq!(second.unwrap(), Value::Okay);
        assert_eq!(server.connections(), [0, 0, 1, 1]);
    }
}

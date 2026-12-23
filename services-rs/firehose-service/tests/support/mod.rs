//! Real service processes with fake peers.
#![allow(dead_code, reason = "each test binary uses a part of this")]

use std::{
    collections::VecDeque,
    process::ExitStatus,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    extract::{
        RawQuery, State,
        ws::{Message, WebSocketUpgrade},
    },
    routing::get,
};
use redis::AsyncCommands;
use serde_json::{Value, json};
use tokio::{
    process::{Child, Command},
    time::{sleep, timeout},
};
use uuid::Uuid;

pub const SUPERVISOR: &str = env!("CARGO_BIN_EXE_firehose-supervisor");
const WATCHDOG: &str = env!("CARGO_BIN_EXE_firehose-watchdog");
const FIREHOSE: &str = env!("CARGO_BIN_EXE_firehose");
pub const DEADLINE: Duration = Duration::from_secs(20);
pub const DID: &str = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa";

pub struct Backends {
    pub database_url: String,
    pub redis_url: String,
    /// Isolates the authority names of one test.
    pub scope: String,
}

impl Backends {
    pub fn from_env() -> Option<Self> {
        Some(Self {
            database_url: std::env::var("FIREHOSE_TEST_DATABASE_URL").ok()?,
            redis_url: std::env::var("FIREHOSE_TEST_REDIS_URL").ok()?,
            scope: format!("firehose-test:{}", Uuid::new_v4()),
        })
    }

    pub fn lease_key(&self) -> String {
        format!("{}:lease", self.scope)
    }

    pub fn configure<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        command
            .env_clear()
            .env("NODE_ENV", "test")
            .env("DATABASE_URL", &self.database_url)
            .env("REDIS_URL", &self.redis_url)
            .env("FIREHOSE_SUPERVISOR_PATH", SUPERVISOR)
            .env("FIREHOSE_WATCHDOG_PATH", WATCHDOG)
            .env("SUPERVISOR_REDIS_LEASE_KEY", self.lease_key())
            .env(
                "SUPERVISOR_REDIS_EPOCH_KEY",
                format!("{}:epoch", self.scope),
            )
            .env("SUPERVISOR_ADVISORY_LOCK_KEY", &self.scope)
            .env("LEADER_TTL_MS", "3000")
            .env("LEADER_RENEW_INTERVAL_MS", "100")
            .env("LEADER_POLL_INTERVAL_MS", "100")
            .env("SUPERVISOR_COMMAND_TIMEOUT_MS", "1000")
            .kill_on_drop(true)
    }

    pub async fn redis(&self) -> redis::aio::MultiplexedConnection {
        redis::Client::open(self.redis_url.as_str())
            .unwrap()
            .get_multiplexed_async_connection()
            .await
            .unwrap()
    }

    pub async fn lease_holder(&self) -> Option<String> {
        self.redis().await.get(self.lease_key()).await.unwrap()
    }
}

pub async fn exited(child: &mut Child) -> ExitStatus {
    timeout(DEADLINE, child.wait())
        .await
        .expect("process exits")
        .unwrap()
}

/// A relay which sends an event every 50 ms: the next queued commit, or else an identity event.
#[derive(Clone, Default)]
pub struct FakeRelay {
    /// The cursor of each connection so far.
    pub cursors: Arc<Mutex<Vec<Option<String>>>>,
    commits: Arc<Mutex<VecDeque<Value>>>,
}

impl FakeRelay {
    pub async fn serve(self) -> u16 {
        let router = Router::new()
            .route(
                "/xrpc/com.atproto.sync.subscribeRepos",
                get(Self::subscribe),
            )
            .with_state(self);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, router).await });
        port
    }

    /// Queues a commit without its blocks, so its operation cannot be verified.
    pub fn commit(&self, collection: &str, rkey: &str, action: &str) {
        let path = format!("{collection}/{rkey}");
        self.commits.lock().unwrap().push_back(json!({
            "repo": DID,
            "rev": "3mzzzzzzzzzzz",
            "ops": [{ "action": action, "path": path }],
        }));
    }

    async fn subscribe(
        State(relay): State<Self>,
        RawQuery(query): RawQuery,
        upgrade: WebSocketUpgrade,
    ) -> axum::response::Response {
        let cursor = query
            .as_deref()
            .and_then(|query| {
                query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("cursor="))
            })
            .map(str::to_owned);
        let start = cursor
            .as_ref()
            .map_or(1000, |cursor| cursor.parse().unwrap());
        relay.cursors.lock().unwrap().push(cursor);
        upgrade.on_upgrade(async move |mut socket| {
            for seq in start + 1.. {
                let commit = relay.commits.lock().unwrap().pop_front();
                let frame = match commit {
                    Some(commit) => frame("#commit", seq, commit),
                    None => frame("#identity", seq, json!({ "did": DID })),
                };
                if socket.send(frame).await.is_err() {
                    return;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
    }
}

/// `{ op: 1, t }` then the event, as DAG-CBOR.
pub fn frame(tag: &str, seq: u32, mut event: Value) -> Message {
    event["seq"] = seq.into();
    event["time"] = chrono::Utc::now()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        .into();
    let mut bytes = serde_ipld_dagcbor::to_vec(&json!({ "op": 1, "t": tag })).unwrap();
    bytes.extend(serde_ipld_dagcbor::to_vec(&event).unwrap());
    Message::Binary(bytes.into())
}

pub struct Service {
    pub process: Child,
    pub port: u16,
    pub _cache: tempfile::TempDir,
}

impl Service {
    pub fn start(backends: &Backends, relay: u16, args: &[&str], vars: &[(&str, &str)]) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .unwrap()
            .port();
        let cache = tempfile::tempdir().unwrap();
        let process = backends
            .configure(&mut Command::new(FIREHOSE))
            .args(args)
            .env("FIREHOSE_SERVICE", format!("ws://127.0.0.1:{relay}"))
            .env("HEALTH_PORT", port.to_string())
            .env("CACHE_DIR", cache.path())
            .env("CURSOR_SAVE_INTERVAL_MS", "100")
            .env(
                "WISP_REVALIDATE_STREAM",
                format!("{}:queue", backends.scope),
            )
            .envs(vars.iter().copied())
            .spawn()
            .unwrap();
        Self {
            process,
            port,
            _cache: cache,
        }
    }

    /// Waits until the health report satisfies `reached` and returns its status and body.
    pub async fn health(&self, reached: impl Fn(&Value) -> bool) -> (u16, Value) {
        let url = format!("http://127.0.0.1:{}/health", self.port);
        let mut last = Value::Null;
        for _ in 0..200 {
            if let Ok(response) = reqwest::get(&url).await {
                let status = response.status().as_u16();
                last = response.json().await.unwrap();
                if reached(&last) {
                    return (status, last);
                }
            }
            sleep(Duration::from_millis(50)).await;
        }
        panic!("health never got there: {last:#}");
    }

    pub async fn terminate(&mut self) -> ExitStatus {
        let pid = rustix::process::Pid::from_raw(self.process.id().unwrap() as i32).unwrap();
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
        exited(&mut self.process).await
    }
}

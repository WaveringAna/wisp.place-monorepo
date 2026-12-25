use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

use crate::testing::FakeTiers;

const D: &str = "did:plc:a";

/// Records, in order, everything the invalidator tells the rest of the edge.
#[derive(Default)]
struct Log(Mutex<Vec<String>>);

impl Log {
    fn push(&self, line: String) {
        self.0.lock().unwrap().push(line);
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }

    fn contains(&self, line: &str) -> bool {
        self.0.lock().unwrap().iter().any(|l| l == line)
    }
}

impl EdgeHooks for Log {
    fn domain_changed(&self, domain: &str, kind: Option<&str>, id: Option<&str>) {
        self.push(format!("domain {domain} {kind:?} {id:?}"));
    }
    fn addresses_changed(&self, did: &str) {
        self.push(format!("addresses {did}"));
    }
    fn clear_all(&self) {
        self.push("clear".into());
    }
    fn is_taken_down(&self, _: &str, _: &str) -> bool {
        false
    }
    fn recent_visits(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

impl Invalidated for Log {
    fn site(&self, _: &str, rkey: &str, settings_only: bool) {
        self.push(format!(
            "{} {rkey}",
            if settings_only { "settings" } else { "files" }
        ));
    }
    fn all(&self) {
        self.push("all".into());
    }
}

struct Edge {
    invalidator: Arc<Invalidator>,
    tiers: Arc<FakeTiers>,
    log: Arc<Log>,
    _dir: tempfile::TempDir,
}

fn edge() -> Edge {
    let dir = tempfile::tempdir().unwrap();
    let tiers = Arc::new(FakeTiers::default());
    let log = Arc::new(Log::default());
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://unused@localhost/unused")
        .unwrap();
    let env = Env::from([
        ("WISP_CACHE_INVALIDATION_BLOCK_MS".into(), "50".into()),
        ("WISP_EDGE_ID".into(), "edge-1".into()),
    ]);
    let config = Config {
        read_timeout: Duration::from_millis(500),
        ping_interval: Duration::from_millis(40),
        ping_timeout: Duration::from_millis(100),
        replay_retry: Duration::from_millis(20),
        ..Config::from_env(&env).unwrap()
    };
    let invalidator = Invalidator::new(
        config,
        Cursor::new(dir.path().join("cursor")),
        tiers.clone(),
        Sites::new(db, &env),
        Arc::new(UpdatingSites::new(100)),
        Prewarm::new(tiers.clone()),
        log.clone(),
    );
    invalidator.invalidated.write().unwrap().push(log.clone());
    let updated = log.clone();
    invalidator
        .updated
        .write()
        .unwrap()
        .push(Arc::new(move |_, rkey| {
            updated.push(format!("updated {rkey}"))
        }));
    Edge {
        invalidator: Arc::new(invalidator),
        tiers,
        log,
        _dir: dir,
    }
}

fn site(action: Action, rkey: &str, id: u64) -> Message {
    Message {
        event: Event::Site {
            action,
            did: D.into(),
            rkey: rkey.into(),
            token: None,
        },
        stream_id: Some(StreamId(id, 0)),
    }
}

impl Edge {
    async fn live(&self, message: Message) -> anyhow::Result<()> {
        self.invalidator.apply(&message, Source::PubSub).await
    }

    async fn replay(&self, message: Message) -> anyhow::Result<()> {
        self.invalidator.apply(&message, Source::Replay).await
    }

    fn cursor(&self) -> StreamId {
        self.invalidator.cursor.position().last
    }

    fn is_updating(&self, rkey: &str) -> bool {
        self.invalidator.updating.contains(D, rkey)
    }
}

#[tokio::test]
async fn each_event_reaches_only_what_it_changed() {
    let edge = edge();
    edge.replay(site(Action::Settings, "s", 1)).await.unwrap();
    assert_eq!(edge.log.take(), ["settings s"]);
    let event = Event::Addresses { did: D.into() };
    let stream_id = Some(StreamId(2, 0));
    edge.replay(Message { event, stream_id }).await.unwrap();
    assert_eq!(edge.log.take(), [format!("addresses {D}")]);
    let event = Event::Domain {
        domain: " Ex.COM ".into(),
        kind: Some("custom".into()),
        custom_domain_id: Some("h".into()),
    };
    let stream_id = Some(StreamId(3, 0));
    edge.replay(Message { event, stream_id }).await.unwrap();
    assert_eq!(
        edge.log.take(),
        [r#"domain ex.com Some("custom") Some("h")"#]
    );
    edge.replay(site(Action::Updating, "s", 4)).await.unwrap();
    assert!(edge.is_updating("s") && edge.log.take().is_empty());
    assert!(edge.tiers.purged.lock().unwrap().is_empty());

    edge.replay(site(Action::Update, "s", 5)).await.unwrap();
    assert_eq!(edge.log.take(), ["files s", "updated s"]);
    edge.replay(site(Action::Delete, "t", 6)).await.unwrap();
    assert_eq!(edge.log.take(), ["files t"]);
    assert_eq!(
        *edge.tiers.purged.lock().unwrap(),
        [format!("{D}/s/"), format!("{D}/t/")]
    );
    assert!(!edge.is_updating("s"));
    assert_eq!(edge.cursor(), StreamId(6, 0));
}

#[tokio::test]
async fn live_events_never_move_the_cursor_and_replay_skips_what_it_has_done() {
    let edge = edge();
    edge.live(site(Action::Update, "b", 9)).await.unwrap();
    assert_eq!(edge.cursor(), StreamId::default());
    edge.replay(site(Action::Update, "a", 5)).await.unwrap();
    assert_eq!(edge.cursor(), StreamId(5, 0));
    edge.log.take();
    edge.replay(site(Action::Update, "a", 5)).await.unwrap();
    assert!(edge.log.take().is_empty());
    // The live update is newer than this replayed start of it.
    edge.replay(site(Action::Updating, "b", 8)).await.unwrap();
    assert!(!edge.is_updating("b"));
}

#[tokio::test]
async fn an_older_delete_purges_but_leaves_the_newer_marker() {
    let edge = edge();
    edge.live(site(Action::Updating, "s", 9)).await.unwrap();
    edge.replay(site(Action::Delete, "s", 8)).await.unwrap();
    assert!(edge.is_updating("s"));
    assert_eq!(edge.log.take(), ["files s"]);
}

#[tokio::test]
async fn a_failed_purge_keeps_the_cursor_and_the_marker_until_it_succeeds() {
    let edge = edge();
    edge.replay(site(Action::Updating, "s", 1)).await.unwrap();
    edge.tiers.failing_purges.store(1, Ordering::SeqCst);
    assert!(edge.replay(site(Action::Update, "s", 2)).await.is_err());
    assert!(edge.is_updating("s"));
    assert_eq!(edge.cursor(), StreamId(1, 0));
    // Lookups are dropped even so, but nobody is told the update finished.
    assert_eq!(edge.log.take(), ["files s"]);
    assert!(edge.invalidator.health().last_error_at.is_some());
    edge.replay(site(Action::Update, "s", 2)).await.unwrap();
    assert!(!edge.is_updating("s"));
    assert_eq!(edge.log.take(), ["files s", "updated s"]);
}

#[tokio::test]
async fn a_panicking_listener_holds_back_nothing() {
    let edge = edge();
    let listeners = &edge.invalidator.updated;
    listeners
        .write()
        .unwrap()
        .insert(0, Arc::new(|_, _| panic!("listener bug")));
    edge.replay(site(Action::Update, "s", 1)).await.unwrap();
    assert!(edge.log.contains("updated s"));
    assert_eq!(edge.cursor(), StreamId(1, 0));
}

const TOKEN: &str = "0b9f2c4e-6a1d-4c3b-8e5f-7a9d0c1b2e3f";

fn deploy(action: Action, token: &str, id: StreamId) -> Message {
    let event = Event::Site {
        action,
        did: D.into(),
        rkey: "s".into(),
        token: Some(token.into()),
    };
    Message {
        event,
        stream_id: Some(id),
    }
}

/// The IDs of entries added to the stream one after another, just now.
fn recent_ids<const N: usize>() -> [StreamId; N] {
    let now = now_ms() as u64;
    std::array::from_fn(|n| StreamId(now, n as u64))
}

impl Edge {
    fn acks(&self) -> &Acks {
        self.invalidator.acks.as_ref().unwrap()
    }
}

#[tokio::test]
async fn only_a_replayed_update_is_acknowledged() {
    let edge = edge();
    let [live, updating, settings, deleted, updated] = recent_ids();
    let update = deploy(Action::Update, TOKEN, live);
    edge.live(update).await.unwrap();
    for (action, id) in [
        (Action::Updating, updating),
        (Action::Settings, settings),
        (Action::Delete, deleted),
    ] {
        edge.replay(deploy(action, TOKEN, id)).await.unwrap();
    }
    assert!(edge.acks().tokens().is_empty());
    let update = deploy(Action::Update, TOKEN, updated);
    edge.replay(update.clone()).await.unwrap();
    edge.replay(update).await.unwrap();
    assert_eq!(edge.acks().tokens(), [TOKEN]);
}

#[tokio::test]
async fn a_failed_purge_is_acknowledged_only_once_it_succeeds() {
    let edge = edge();
    let [id] = recent_ids();
    let update = deploy(Action::Update, TOKEN, id);
    edge.tiers.failing_purges.store(1, Ordering::SeqCst);
    assert!(edge.replay(update.clone()).await.is_err());
    assert!(edge.acks().tokens().is_empty());
    edge.replay(update).await.unwrap();
    assert_eq!(edge.acks().tokens(), [TOKEN]);
}

#[tokio::test]
async fn an_update_already_being_replaced_is_not_acknowledged() {
    let edge = edge();
    let next = "1b9f2c4e-6a1d-4c3b-8e5f-7a9d0c1b2e3f";
    let [first, started, finished] = recent_ids();
    let updating = deploy(Action::Updating, next, started);
    edge.live(updating).await.unwrap();
    let update = deploy(Action::Update, TOKEN, first);
    edge.replay(update).await.unwrap();
    assert!(edge.is_updating("s") && edge.acks().tokens().is_empty());
    let update = deploy(Action::Update, next, finished);
    edge.replay(update).await.unwrap();
    assert_eq!(edge.acks().tokens(), [next]);
}

#[test]
fn reads_the_oldest_entry_from_stream_info() {
    let text = |s: &str| Value::BulkString(s.as_bytes().to_vec());
    let entry = Value::Array(vec![text("5-1"), Value::Array(vec![])]);
    let array = |last| {
        Value::Array(vec![
            text("length"),
            Value::Int(2),
            text("first-entry"),
            last,
        ])
    };
    assert_eq!(
        first_entry(&array(entry.clone())).unwrap(),
        Some(StreamId(5, 1))
    );
    assert_eq!(first_entry(&array(Value::Nil)).unwrap(), None);
    let map = Value::Map(vec![(text("first-entry"), entry)]);
    assert_eq!(first_entry(&map).unwrap(), Some(StreamId(5, 1)));
    let empty = Value::Array(vec![text("length"), Value::Int(0)]);
    assert_eq!(first_entry(&empty).unwrap(), None);
    for bad in [
        array(Value::Int(3)),
        array(Value::Array(vec![text("x")])),
        Value::Nil,
    ] {
        assert!(first_entry(&bad).is_err());
    }
}

/// Just enough of a Redis server to script its failures.
#[derive(Default)]
struct FakeRedis {
    /// (id, action, rkey)
    entries: Mutex<Vec<(StreamId, &'static str, &'static str)>>,
    published: Mutex<Vec<String>>,
    malformed_info: AtomicBool,
    ignore_pings: AtomicBool,
    refuse_subscribe: AtomicBool,
    subscriptions: AtomicUsize,
    /// Drop every replay connection once.
    cut_reads: AtomicUsize,
    /// The key and edge of each acknowledgement.
    acks: Mutex<Vec<[String; 2]>>,
    refuse_acks: AtomicBool,
}

fn bulk(text: &str) -> String {
    format!("${}\r\n{text}\r\n", text.len())
}

impl FakeRedis {
    async fn start(self: &Arc<Self>) -> redis::Client {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        let this = self.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let this = this.clone();
                tokio::spawn(async move { this.serve(socket).await });
            }
        });
        redis::Client::open(url).unwrap()
    }

    fn add(&self, id: u64, action: &'static str, rkey: &'static str) {
        self.entries
            .lock()
            .unwrap()
            .push((StreamId(id, 0), action, rkey));
    }

    fn publish(&self, payload: String) {
        self.published.lock().unwrap().push(payload);
    }

    fn entry(&(id, action, rkey): &(StreamId, &str, &str)) -> String {
        let fields = [("action", action), ("did", D), ("rkey", rkey), ("ts", "1")];
        let fields = fields.map(|(k, v)| bulk(k) + &bulk(v)).concat();
        format!("*2\r\n{}*8\r\n{fields}", bulk(&id.to_string()))
    }

    async fn serve(&self, socket: TcpStream) -> Option<()> {
        let mut socket = BufReader::new(socket);
        let mut subscribed = false;
        loop {
            let command = tokio::select! {
                command = read_command(&mut socket) => command?,
                () = tokio::time::sleep(Duration::from_millis(5)), if subscribed => {
                    let payloads = std::mem::take(&mut *self.published.lock().unwrap());
                    for payload in payloads {
                        let push = format!("*3\r\n{}{}{}", bulk("message"), bulk(CHANNEL), bulk(&payload));
                        socket.write_all(push.as_bytes()).await.ok()?;
                    }
                    continue;
                }
            };
            let reply = match &*command[0].to_uppercase() {
                "SUBSCRIBE" if self.refuse_subscribe.load(Ordering::SeqCst) => {
                    "-NOPERM no\r\n".into()
                }
                "SUBSCRIBE" => {
                    subscribed = true;
                    self.subscriptions.fetch_add(1, Ordering::SeqCst);
                    format!("*3\r\n{}{}:1\r\n", bulk("subscribe"), bulk(CHANNEL))
                }
                "PING" if self.ignore_pings.load(Ordering::SeqCst) => continue,
                "PING" if !subscribed => "+PONG\r\n".into(),
                "PING" => format!("*2\r\n{}{}", bulk("pong"), bulk("")),
                "XINFO" if self.malformed_info.load(Ordering::SeqCst) => {
                    "*2\r\n$1\r\nx\r\n:1\r\n".into()
                }
                "XINFO" => match self.entries.lock().unwrap().first() {
                    Some(first) => format!("*2\r\n{}{}", bulk("first-entry"), Self::entry(first)),
                    None => "-ERR no such key\r\n".into(),
                },
                "XREAD" => {
                    if self
                        .cut_reads
                        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                        .is_ok()
                    {
                        return None;
                    }
                    let after: StreamId = command.last()?.parse().ok()?;
                    let found: Vec<_> = {
                        let entries = self.entries.lock().unwrap();
                        entries
                            .iter()
                            .filter(|(id, ..)| *id > after)
                            .map(Self::entry)
                            .collect()
                    };
                    if found.is_empty() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        "*-1\r\n".into()
                    } else {
                        format!(
                            "*1\r\n*2\r\n{}*{}\r\n{}",
                            bulk(DEFAULT_STREAM),
                            found.len(),
                            found.concat()
                        )
                    }
                }
                "EVAL" if self.refuse_acks.load(Ordering::SeqCst) => "-READONLY no\r\n".into(),
                "EVAL" => {
                    let ack = [command[3].clone(), command[4].clone()];
                    self.acks.lock().unwrap().push(ack);
                    ":1\r\n".into()
                }
                _ => "+OK\r\n".into(),
            };
            socket.write_all(reply.as_bytes()).await.ok()?;
        }
    }
}

async fn read_command(socket: &mut BufReader<TcpStream>) -> Option<Vec<String>> {
    // Only the first line can be cut short by `select!`, and a cancelled read keeps its bytes buffered
    // because nothing is consumed until a whole line is there.
    let count = loop {
        let buffered = socket.fill_buf().await.ok()?;
        if buffered.is_empty() {
            return None;
        }
        if buffered.contains(&b'\n') {
            break read_number(socket).await?;
        }
        tokio::task::yield_now().await;
    };
    let mut words = Vec::new();
    for _ in 0..count {
        let length = read_number(socket).await?;
        let mut word = vec![0; length + 2];
        socket.read_exact(&mut word).await.ok()?;
        word.truncate(length);
        words.push(String::from_utf8(word).ok()?);
    }
    Some(words)
}

async fn read_number(socket: &mut BufReader<TcpStream>) -> Option<usize> {
    let mut line = String::new();
    socket.read_line(&mut line).await.ok()?;
    line.trim_end().get(1..)?.parse().ok()
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

struct Running {
    edge: Edge,
    redis: Arc<FakeRedis>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

async fn run(edge: Edge, redis: FakeRedis) -> Running {
    let redis = Arc::new(redis);
    let client = redis.start().await;
    let cancel = CancellationToken::new();
    let task = tokio::spawn(edge.invalidator.clone().run(client, cancel.clone()));
    Running {
        edge,
        redis,
        cancel,
        task,
    }
}

impl Running {
    fn health(&self) -> InvalidationHealth {
        self.edge.invalidator.health()
    }

    fn is_healthy(&self) -> bool {
        let health = self.health();
        health.subscriber_connected
            && health.replay_connected
            && health.replay_state == ReplayState::Healthy
    }

    async fn stop(self) -> Edge {
        self.cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), self.task)
            .await
            .expect("stops promptly")
            .unwrap();
        let health = self.edge.invalidator.health();
        assert!(!health.subscriber_connected && !health.replay_connected);
        assert_eq!(health.replay_state, ReplayState::Stopped);
        self.edge
    }
}

#[tokio::test]
async fn replays_in_order_takes_live_events_and_keeps_its_cursor() {
    let redis = FakeRedis::default();
    redis.add(1, "update", "a");
    redis.add(2, "nonsense", "b");
    redis.add(3, "delete", "c");
    let running = run(edge(), redis).await;
    until("healthy", || running.is_healthy()).await;
    until("replayed", || running.edge.cursor() == StreamId(3, 0)).await;
    assert_eq!(running.edge.log.take(), ["files a", "updated a", "files c"]);
    running.redis.publish("garbage".into());
    running.redis.publish(format!(
        r#"{{"action":"settings","did":"{D}","rkey":"live"}}"#
    ));
    until("the live event", || {
        running.edge.log.contains("settings live")
    })
    .await;
    assert!(running.health().last_error_at.is_some());
    let path = running.edge._dir.path().join("cursor");
    let edge = running.stop().await;
    assert_eq!(std::fs::read_to_string(path).unwrap(), "3-0\n");
    drop(edge);
}

#[tokio::test]
async fn a_trimmed_stream_clears_everything_then_replays_from_the_start() {
    let edge = edge();
    std::fs::write(edge._dir.path().join("cursor"), "5-0\n").unwrap();
    edge.invalidator.updating.begin(D, "stuck", None, None);
    let redis = FakeRedis::default();
    redis.add(8, "delete", "a");
    let running = run(edge, redis).await;
    until("replayed", || running.edge.cursor() == StreamId(8, 0)).await;
    until("healthy", || running.is_healthy()).await;
    assert_eq!(running.edge.log.take(), ["clear", "all", "files a"]);
    assert_eq!(running.edge.tiers.hot_clears.load(Ordering::SeqCst), 1);
    assert!(!running.edge.is_updating("stuck"));
    let health = running.health();
    assert_eq!(health.gap_count, 1);
    assert!(health.last_gap_at.is_some() && health.last_gap_recovery_at.is_some());
    running.stop().await;
}

#[tokio::test]
async fn an_unreadable_stream_info_clears_nothing_and_is_retried() {
    let edge = edge();
    std::fs::write(edge._dir.path().join("cursor"), "5-0\n").unwrap();
    let redis = FakeRedis::default();
    redis.malformed_info.store(true, Ordering::SeqCst);
    redis.add(5, "delete", "old");
    redis.add(6, "delete", "a");
    let running = run(edge, redis).await;
    until("degraded", || {
        running.health().replay_state == ReplayState::Degraded
    })
    .await;
    assert!(running.edge.log.take().is_empty());
    assert_eq!(running.edge.cursor(), StreamId(5, 0));
    running.redis.malformed_info.store(false, Ordering::SeqCst);
    until("replayed", || running.edge.cursor() == StreamId(6, 0)).await;
    assert_eq!(running.edge.log.take(), ["files a"]);
    assert_eq!(running.health().gap_count, 0);
    running.stop().await;
}

#[tokio::test]
async fn replay_retries_a_failed_purge_and_a_cut_connection() {
    let redis = FakeRedis::default();
    redis.cut_reads.store(2, Ordering::SeqCst);
    redis.add(1, "update", "a");
    redis.add(2, "update", "b");
    let edge = edge();
    edge.tiers.failing_purges.store(1, Ordering::SeqCst);
    let running = run(edge, redis).await;
    until("replayed", || running.edge.cursor() == StreamId(2, 0)).await;
    assert_eq!(
        running.edge.log.take(),
        ["files a", "files a", "updated a", "files b", "updated b"]
    );
    until("healthy", || running.is_healthy()).await;
    running.stop().await;
}

#[tokio::test]
async fn refused_acknowledgements_hold_back_nothing_and_are_written_at_shutdown() {
    let redis = FakeRedis::default();
    redis.refuse_acks.store(true, Ordering::SeqCst);
    redis.add(1, "update", "a");
    let edge = edge();
    let [id] = recent_ids();
    edge.acks().push(TOKEN, id);
    let running = run(edge, redis).await;
    until("replayed", || running.edge.cursor() == StreamId(1, 0)).await;
    until("healthy", || running.is_healthy()).await;
    assert_eq!(running.edge.acks().tokens(), [TOKEN]);
    running.redis.refuse_acks.store(false, Ordering::SeqCst);
    let redis = running.redis.clone();
    let edge = running.stop().await;
    assert!(edge.acks().tokens().is_empty());
    let key = format!("{DEFAULT_STREAM}:deploy:v1:ack:{TOKEN}");
    assert_eq!(*redis.acks.lock().unwrap(), [[key, "edge-1".into()]]);
}

/// Panics the first time a site changes.
#[derive(Default)]
struct Faulty(AtomicBool);

impl Invalidated for Faulty {
    fn site(&self, _: &str, _: &str, _: bool) {
        assert!(self.0.swap(true, Ordering::SeqCst), "listener bug");
    }
    fn all(&self) {}
}

#[tokio::test]
async fn a_panic_restarts_invalidation_where_it_was() {
    let redis = FakeRedis::default();
    redis.add(1, "settings", "a");
    let edge = edge();
    let faulty = Arc::new(Faulty::default());
    edge.invalidator.invalidated.write().unwrap().push(faulty);
    let running = run(edge, redis).await;
    until("replayed", || running.edge.cursor() == StreamId(1, 0)).await;
    assert_eq!(running.edge.log.take(), ["settings a", "settings a"]);
    until("healthy", || running.is_healthy()).await;
    running.stop().await;
}

#[tokio::test]
async fn a_subscriber_that_stops_answering_is_replaced() {
    let running = run(edge(), FakeRedis::default()).await;
    until("healthy", || running.is_healthy()).await;
    // Pings keep a quiet subscription open.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(running.health().subscriber_recreations, 0);
    assert_eq!(running.redis.subscriptions.load(Ordering::SeqCst), 1);
    running.redis.ignore_pings.store(true, Ordering::SeqCst);
    until("replaced", || running.health().subscriber_recreations > 0).await;
    running.redis.ignore_pings.store(false, Ordering::SeqCst);
    until("subscribed again", || running.health().subscriber_connected).await;
    assert!(running.redis.subscriptions.load(Ordering::SeqCst) >= 2);
    running.stop().await;
}

#[tokio::test]
async fn a_refused_subscription_is_unhealthy_until_it_is_accepted() {
    let redis = FakeRedis::default();
    redis.refuse_subscribe.store(true, Ordering::SeqCst);
    let running = run(edge(), redis).await;
    until("replay is healthy", || {
        running.health().replay_state == ReplayState::Healthy
    })
    .await;
    assert!(!running.health().subscriber_connected);
    running
        .redis
        .refuse_subscribe
        .store(false, Ordering::SeqCst);
    until("healthy", || running.is_healthy()).await;
    running.stop().await;
}

#[test]
fn the_read_timeout_always_outlasts_the_block() {
    let config = |pairs: &[(&str, &str)]| {
        Config::from_env(
            &pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
        .unwrap()
    };
    let default = config(&[]);
    assert_eq!(default.block, Duration::from_secs(5));
    assert_eq!(default.read_timeout, Duration::from_secs(16));
    let short = config(&[("WISP_CACHE_INVALIDATION_SOCKET_TIMEOUT_MS", "10")]);
    assert_eq!(short.read_timeout, Duration::from_secs(7));
}

//! subscribeRepos over real sockets: the cursor table, slow and silent relays, deploys and shutdown.
use axum::body::Body;
use bytes::Bytes;
use hosting_service::subscribe::{Limits, Source, SubscribeRepos};
use http::{Request, Response};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::json;
use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, timeout};
use url::Url;

const ALICE: &str = "did:plc:abcdefghijklmnopqrstuvwx";
const BOB: &str = "did:plc:bbbbbbbbbbbbbbbbbbbbbbbb";
const PATH: &str = "/xrpc/com.atproto.sync.subscribeRepos";
const CHECKPOINT: &[u8] = b"frame checkpoint";
const BIG: usize = 250 * 1024;

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

fn frame(seq: i64) -> Vec<u8> {
    format!("frame {seq}").into_bytes()
}

/// Sites as storage holds them. Only Alice is a supporter.
#[derive(Default)]
struct Storage {
    files: Mutex<HashMap<String, Bytes>>,
    frames_read: AtomicUsize,
    down: Mutex<bool>,
    /// Holds the next `head.json` read, once it has its bytes, until notified.
    stall: Mutex<Option<Arc<Notify>>>,
}

impl Storage {
    fn put(&self, site: &str, path: &str, body: impl Into<Bytes>) {
        let mut files = self.files.lock().unwrap();
        files.insert(format!("{site}/{path}"), body.into());
    }

    fn remove(&self, site: &str, path: &str) {
        self.files.lock().unwrap().remove(&format!("{site}/{path}"));
    }

    fn opt_in(&self, site: &str) {
        self.put(site, "_redirects", format!("{PATH}  wisp:firehose  200\n"));
    }

    /// Deploy an at-sdp event log: its frames, the checkpoint and head.json.
    fn deploy(&self, site: &str, head: i64, from: i64, seqs: &[i64], body: fn(i64) -> Vec<u8>) {
        for seq in seqs {
            self.put(site, &format!("xrpc/_sdp/events/{seq}.cbor"), body(*seq));
        }
        self.put(site, "xrpc/_sdp/events/checkpoint.cbor", CHECKPOINT);
        let events: Vec<_> = seqs
            .iter()
            .map(|seq| json!({ "seq": seq, "file": format!("{seq}.cbor") }))
            .collect();
        let index = json!({
            "version": 1, "head": head, "replayable_from": from,
            "checkpoint": "checkpoint.cbor", "events": events,
        });
        self.put(site, "xrpc/_sdp/events/head.json", index.to_string());
    }
}

struct Files(Arc<Storage>);

impl Source for Files {
    async fn read(
        &self,
        did: &str,
        rkey: &str,
        path: &str,
        limit: usize,
    ) -> anyhow::Result<Option<Bytes>> {
        anyhow::ensure!(!*self.0.down.lock().unwrap(), "storage is down");
        if path.ends_with(".cbor") {
            self.0.frames_read.fetch_add(1, Ordering::Relaxed);
        }
        let key = format!("{did}/{rkey}/{path}");
        let found = self.0.files.lock().unwrap().get(&key).cloned();
        if path.ends_with("head.json") {
            let stall = self.0.stall.lock().unwrap().take();
            if let Some(stall) = stall {
                stall.notified().await;
            }
        }
        Ok(found.filter(|bytes| bytes.len() <= limit))
    }

    async fn is_supporter(&self, did: &str) -> bool {
        did == ALICE
    }
}

struct Harness {
    storage: Arc<Storage>,
    hub: SubscribeRepos<Files>,
    address: SocketAddr,
}

fn quick() -> Limits {
    Limits {
        reload_delay: ms(10),
        ..Limits::default()
    }
}

/// Serve `{did}/{rkey}` named by the Host header; what the hub leaves alone is a 418.
async fn start(limits: Limits) -> Harness {
    let storage = Arc::new(Storage::default());
    storage.opt_in(&alice());
    storage.deploy(&alice(), 5, 2, &[3, 4, 5], frame);
    let hub = SubscribeRepos::new(Files(storage.clone()), limits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let served = hub.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hub = served.clone();
            let service = service_fn(move |request: Request<hyper::body::Incoming>| {
                let hub = hub.clone();
                async move {
                    let parts = request.into_parts().0;
                    let site = parts.headers["host"].to_str().unwrap().to_owned();
                    let (did, rkey) = site.split_once('/').unwrap();
                    let url = Url::parse(&format!("http://x{}", parts.uri)).unwrap();
                    let answer = hub.handle(&parts, &url, did, rkey).await;
                    Ok::<_, Infallible>(answer.unwrap_or_else(|| {
                        Response::builder().status(418).body(Body::empty()).unwrap()
                    }))
                }
            });
            let connection = http1::Builder::new().serve_connection(TokioIo::new(stream), service);
            tokio::spawn(connection.with_upgrades());
        }
    });
    Harness {
        storage,
        hub,
        address,
    }
}

fn alice() -> String {
    format!("{ALICE}/feed")
}

struct Relay {
    head: String,
    stream: TcpStream,
}

impl Harness {
    /// Dial as a relay does, and read the answer's head.
    async fn dial_site(&self, site: &str, query: &str, client: &str, headers: &str) -> Relay {
        let mut stream = TcpStream::connect(self.address).await.unwrap();
        let request = format!(
            "GET {PATH}{query} HTTP/1.1\r\nHost: {site}\r\nX-Forwarded-For: {client}\r\n{headers}\r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(timeout(ms(2000), stream.read_u8()).await.unwrap().unwrap());
        }
        Relay {
            head: String::from_utf8(head).unwrap(),
            stream,
        }
    }

    async fn dial(&self, query: &str, client: &str) -> Relay {
        self.dial_site(&alice(), query, client, UPGRADE).await
    }

    fn updated(&self) {
        self.hub.site_updated(ALICE, "feed");
    }
}

const UPGRADE: &str = "Upgrade: websocket\r\nConnection: Upgrade\r\n\
    Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n";

impl Relay {
    fn status(&self) -> u16 {
        self.head[9..12].parse().unwrap()
    }

    /// The next message; its opcode and payload.
    async fn next(&mut self) -> std::io::Result<(u8, Vec<u8>)> {
        let mut head = [0; 2];
        self.stream.read_exact(&mut head).await?;
        assert_eq!(head[0] & 0xf0, 0x80, "messages are whole");
        let length = match head[1] {
            126 => self.stream.read_u16().await?.into(),
            127 => self.stream.read_u64().await?,
            length => length.into(),
        };
        let mut payload = vec![0; length as usize];
        self.stream.read_exact(&mut payload).await?;
        Ok((head[0] & 0x0f, payload))
    }

    async fn message(&mut self) -> Vec<u8> {
        let (opcode, payload) = timeout(ms(3000), self.next())
            .await
            .expect("a frame")
            .unwrap();
        assert_eq!(opcode, 2);
        payload
    }

    async fn expect(&mut self, frames: &[Vec<u8>]) {
        for wanted in frames {
            assert_eq!(&self.message().await, wanted);
        }
    }

    async fn expect_nothing(&mut self, wait: Duration) {
        let mut byte = [0];
        let read = timeout(wait, self.stream.peek(&mut byte)).await;
        assert!(read.is_err(), "nothing was sent: {read:?}");
    }

    async fn write(&mut self, opcode: u8, payload: &[u8]) {
        let mut frame = vec![0x80 | opcode, 0x80 | payload.len() as u8, 0, 0, 0, 0];
        frame.extend_from_slice(payload);
        self.stream.write_all(&frame).await.unwrap();
    }
}

async fn eventually<F: Future<Output = bool>>(check: impl Fn() -> F) {
    let deadline = Instant::now() + ms(3000);
    while !check().await {
        assert!(Instant::now() < deadline, "never happened");
        sleep(ms(5)).await;
    }
}

#[tokio::test]
async fn each_cursor_gets_its_frames_then_tails_the_next_deploy() {
    let harness = start(quick()).await;
    let mut relays = Vec::new();
    for (n, (query, frames)) in [
        ("", vec![CHECKPOINT.to_vec()]),
        ("?cursor=0", vec![CHECKPOINT.to_vec()]),
        ("?cursor=1", vec![CHECKPOINT.to_vec()]),
        ("?cursor=2", vec![frame(3), frame(4), frame(5)]),
        ("?cursor=4", vec![frame(5)]),
        ("?cursor=5", vec![]),
        ("?cursor=6", vec![]),
    ]
    .into_iter()
    .enumerate()
    {
        let mut relay = harness.dial(query, &format!("192.0.2.{n}")).await;
        assert_eq!(relay.status(), 101);
        assert!(relay.head.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
        relay.expect(&frames).await;
        relays.push(relay);
    }
    // Past the reload a site's first subscriber schedules, so only the update brings the deploy.
    sleep(ms(50)).await;
    harness
        .storage
        .deploy(&alice(), 100, 2, &[3, 4, 5, 100], frame);
    for relay in &mut relays {
        relay.expect_nothing(ms(20)).await;
    }
    harness.updated();
    for relay in &mut relays {
        relay.expect(&[frame(100)]).await;
    }
}

#[tokio::test]
async fn the_first_subscriber_gets_the_deploy_that_was_still_settling() {
    let harness = start(Limits {
        reload_delay: ms(200),
        ..quick()
    })
    .await;
    let mut relay = harness.dial("?cursor=5", "192.0.2.1").await;
    harness
        .storage
        .deploy(&alice(), 100, 2, &[3, 4, 5, 100], frame);
    relay.expect(&[frame(100)]).await;
}

#[tokio::test]
async fn dropping_the_opt_in_pauses_the_stream_and_adding_it_back_resumes_it() {
    let harness = start(quick()).await;
    let mut relay = harness.dial("?cursor=5", "192.0.2.1").await;
    harness
        .storage
        .put(&alice(), "_redirects", "/old /new 301\n");
    harness
        .storage
        .deploy(&alice(), 100, 2, &[3, 4, 5, 100], frame);
    harness.updated();
    relay.expect_nothing(ms(60)).await;
    assert_eq!(harness.dial("?cursor=5", "192.0.2.2").await.status(), 418);

    harness.storage.opt_in(&alice());
    harness.updated();
    relay.expect(&[frame(100)]).await;
}

#[tokio::test]
async fn a_storage_blip_is_not_an_opt_out() {
    let harness = start(quick()).await;
    let mut relay = harness.dial("?cursor=5", "192.0.2.1").await;
    *harness.storage.down.lock().unwrap() = true;
    harness
        .storage
        .deploy(&alice(), 100, 2, &[3, 4, 5, 100], frame);
    harness.updated();
    sleep(ms(50)).await;
    // The held log still answers dials.
    assert_eq!(harness.dial("?cursor=5", "192.0.2.2").await.status(), 101);
    *harness.storage.down.lock().unwrap() = false;
    relay.expect(&[frame(100)]).await;
}

#[tokio::test]
async fn a_slow_reload_cannot_take_the_site_back() {
    let harness = start(quick()).await;
    let mut first = harness.dial("?cursor=5", "192.0.2.1").await;
    sleep(ms(50)).await;
    let release = Arc::new(Notify::new());
    *harness.storage.stall.lock().unwrap() = Some(release.clone());
    harness.updated();
    eventually(|| async { harness.storage.stall.lock().unwrap().is_none() }).await;
    harness
        .storage
        .deploy(&alice(), 100, 2, &[3, 4, 5, 100], frame);
    harness.updated();
    first.expect(&[frame(100)]).await;
    release.notify_one();
    sleep(ms(50)).await;

    let mut second = harness.dial("?cursor=5", "192.0.2.2").await;
    second.expect(&[frame(100)]).await;
    first.expect_nothing(ms(20)).await;
}

#[tokio::test]
async fn what_is_not_an_upgrade_is_refused_uncached() {
    let harness = start(quick()).await;
    let site = alice();
    let without_key = "Upgrade: websocket\r\nConnection: Upgrade\r\n";
    for (query, headers, status) in [
        ("?cursor=0", "", 426),
        ("", without_key, 426),
        ("?cursor=x", UPGRADE, 400),
        ("?cursor=-1", UPGRADE, 400),
        ("?cursor=", UPGRADE, 400),
        ("?cursor=1.5", UPGRADE, 400),
        ("?cursor=9007199254740992", UPGRADE, 400),
    ] {
        let relay = harness.dial_site(&site, query, "192.0.2.1", headers).await;
        assert_eq!(relay.status(), status, "{query}");
        assert!(relay.head.contains("cache-control: no-store"));
    }
}

#[tokio::test]
async fn sites_that_do_not_publish_are_served_as_any_other() {
    let harness = start(quick()).await;
    let bridged = format!("{ALICE}/bridged");
    harness.storage.put(
        &bridged,
        "_redirects",
        format!("{PATH} wss://x.example 302\n"),
    );
    harness.storage.deploy(&bridged, 5, 2, &[3, 4, 5], frame);
    let without_log = format!("{ALICE}/nolog");
    harness.storage.opt_in(&without_log);
    let not_a_supporter = format!("{BOB}/feed");
    harness.storage.opt_in(&not_a_supporter);
    harness
        .storage
        .deploy(&not_a_supporter, 5, 2, &[3, 4, 5], frame);
    for site in [bridged, without_log, not_a_supporter] {
        let relay = harness.dial_site(&site, "", "192.0.2.1", UPGRADE).await;
        assert_eq!(relay.status(), 418, "{site}");
    }
}

#[tokio::test]
async fn dials_over_a_cap_are_refused_until_a_place_is_free() {
    let harness = start(Limits {
        max_sockets: 2,
        max_sockets_per_client_per_site: 1,
        ..quick()
    })
    .await;
    let first = harness.dial("?cursor=5", "192.0.2.1").await;
    assert_eq!(first.status(), 101);
    assert_eq!(harness.dial("", "192.0.2.1").await.status(), 503);
    let _second = harness.dial("?cursor=5", "192.0.2.2").await;
    assert_eq!(harness.dial("", "192.0.2.3").await.status(), 503);
    drop(first);
    eventually(|| async { harness.dial("?cursor=5", "192.0.2.3").await.status() == 101 }).await;
}

#[tokio::test]
async fn a_missing_frame_holds_the_stream_until_it_arrives() {
    for broken in [None, Some(vec![0; 256 * 1024 + 1])] {
        let harness = start(quick()).await;
        let path = "xrpc/_sdp/events/4.cbor";
        match broken {
            None => harness.storage.remove(&alice(), path),
            Some(body) => harness.storage.put(&alice(), path, body),
        }
        let mut relay = harness.dial("?cursor=2", "192.0.2.1").await;
        relay.expect(&[frame(3)]).await;
        relay.expect_nothing(ms(50)).await;
        harness.storage.put(&alice(), path, frame(4));
        relay.expect(&[frame(4), frame(5)]).await;
    }
}

#[tokio::test]
async fn past_the_grace_period_the_checkpoint_stands_in() {
    let harness = start(Limits {
        missing_frame: ms(100),
        ..quick()
    })
    .await;
    harness.storage.remove(&alice(), "xrpc/_sdp/events/4.cbor");
    harness
        .storage
        .remove(&alice(), "xrpc/_sdp/events/checkpoint.cbor");
    let dialled = Instant::now();
    let mut relay = harness.dial("?cursor=2", "192.0.2.1").await;
    relay.expect(&[frame(3)]).await;
    relay.expect_nothing(ms(150)).await;
    harness
        .storage
        .put(&alice(), "xrpc/_sdp/events/checkpoint.cbor", CHECKPOINT);
    relay.expect(&[CHECKPOINT.to_vec()]).await;
    assert!(dialled.elapsed() >= ms(100));

    harness
        .storage
        .deploy(&alice(), 100, 2, &[3, 4, 5, 100], frame);
    harness.updated();
    relay.expect(&[frame(100)]).await;
}

#[tokio::test]
async fn closing_says_going_away_and_refuses_new_dials() {
    let harness = start(quick()).await;
    let mut relay = harness.dial("?cursor=5", "192.0.2.1").await;
    harness.hub.close_all();
    let (opcode, payload) = timeout(ms(1000), relay.next()).await.unwrap().unwrap();
    assert_eq!((opcode, &payload[..2]), (8, &[3, 233][..]));
    timeout(ms(1000), harness.hub.closed())
        .await
        .expect("every socket ends");
    assert_eq!(harness.dial("", "192.0.2.2").await.status(), 503);
}

#[tokio::test]
async fn pings_and_closes_are_answered() {
    let harness = start(quick()).await;
    let mut relay = harness.dial("?cursor=5", "192.0.2.1").await;
    relay.write(9, b"are you there").await;
    assert_eq!(relay.next().await.unwrap(), (10, b"are you there".to_vec()));
    relay.write(8, &[3, 232]).await;
    assert_eq!(relay.next().await.unwrap(), (8, vec![3, 232]));
    assert!(relay.next().await.is_err());
}

fn big(seq: i64) -> Vec<u8> {
    vec![seq as u8; BIG]
}

/// About 16 MB of frames: more than loopback's socket buffers hold for a relay that stops reading.
async fn stalled(limits: Limits) -> (Harness, Relay, Vec<i64>) {
    let harness = start(limits).await;
    let relay = harness.dial("?cursor=5", "192.0.2.1").await;
    let seqs: Vec<i64> = (6..70).collect();
    harness.storage.deploy(&alice(), 69, 5, &seqs, big);
    harness.updated();
    sleep(ms(200)).await;
    (harness, relay, seqs)
}

#[tokio::test]
async fn a_relay_that_stops_reading_holds_the_stream_back() {
    let (harness, mut relay, seqs) = stalled(quick()).await;
    let read = harness.storage.frames_read.load(Ordering::Relaxed);
    assert!((1..seqs.len()).contains(&read), "{read} frames read");
    for seq in seqs {
        assert!(
            relay.message().await == big(seq),
            "frame {seq} once and in order"
        );
    }
}

#[tokio::test]
async fn a_stalled_relay_holding_the_budget_is_dropped_for_the_others() {
    let (harness, mut relay, seqs) = stalled(Limits {
        max_buffered_bytes: 300 * 1024,
        slow_reader: ms(1000),
        ..quick()
    })
    .await;
    let mut reader = harness.dial("?cursor=5", "192.0.2.9").await;
    reader.expect_nothing(ms(300)).await;
    for seq in &seqs {
        assert!(reader.message().await == big(*seq), "frame {seq}");
    }
    let mut taken = 0;
    while timeout(ms(1000), relay.next()).await.unwrap().is_ok() {
        taken += 1;
    }
    assert!(taken < seqs.len());
}

#[tokio::test]
async fn a_relay_that_leaves_while_the_stream_waits_frees_its_place() {
    let (harness, relay, _) = stalled(Limits {
        max_sockets_per_client_per_site: 1,
        ..quick()
    })
    .await;
    drop(relay);
    eventually(|| async { harness.dial("?cursor=69", "192.0.2.1").await.status() == 101 }).await;
}

#[tokio::test]
async fn relays_at_the_same_point_share_one_read() {
    let harness = start(quick()).await;
    let mut relays = Vec::new();
    for n in 1..4 {
        relays.push(harness.dial("?cursor=5", &format!("192.0.2.{n}")).await);
    }
    sleep(ms(30)).await;
    harness.storage.deploy(&alice(), 8, 5, &[6, 7, 8], frame);
    harness.updated();
    for relay in &mut relays {
        relay.expect(&[frame(6), frame(7), frame(8)]).await;
    }
    assert_eq!(harness.storage.frames_read.load(Ordering::Relaxed), 3);
}

#[test]
fn limits_come_from_the_environment() {
    let limits = |sockets: &str, bytes: &str| {
        Limits::from_env(&HashMap::from([
            ("SUBSCRIBE_REPOS_MAX_SOCKETS".to_owned(), sockets.to_owned()),
            (
                "SUBSCRIBE_REPOS_MAX_BUFFERED_BYTES".to_owned(),
                bytes.to_owned(),
            ),
        ]))
    };
    let set = limits("100", "4194304");
    assert_eq!((set.max_sockets, set.max_buffered_bytes), (100, 4 << 20));
    // A budget below one frame could never send anything.
    assert_eq!(limits("0", "1024"), Limits::default());
}

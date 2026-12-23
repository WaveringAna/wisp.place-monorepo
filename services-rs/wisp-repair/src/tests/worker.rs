use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::{Instant, sleep};

use super::{CONSUMER, FakeLookup, Harness, env, site_fields, unreachable};
use crate::protocol::capability_key;
use crate::worker::{StopResult, Worker, WorkerState};

const GRACE: Duration = Duration::from_secs(5);

impl Harness {
    fn worker(&self, vars: &[(&str, &str)]) -> Worker {
        let mut env = env();
        env.extend(
            vars.iter()
                .map(|(name, value)| (name.to_string(), value.to_string())),
        );
        let client = Some(self.client.clone());
        Worker::with_work(
            client,
            Arc::new(env),
            self.work.clone(),
            self.options.clone(),
        )
    }

    async fn deliveries(&self, id: &str) -> u64 {
        let (stream, group) = (&self.options.revalidate_stream, &self.options.group);
        let pending = ["XPENDING", stream, group, id, id, "1"];
        let rows: Vec<(String, String, u64, u64)> = self.command(&pending).await;
        rows[0].3
    }

    /// Closes every connection to this database but the harness's own. Other databases of the same
    /// server belong to other tests.
    async fn cut_other_connections(&self) {
        let own: u64 = self.command(&["CLIENT", "ID"]).await;
        let database = format!("db={}", self.client.get_connection_info().redis.db);
        let clients: String = self.command(&["CLIENT", "LIST"]).await;
        for client in clients
            .lines()
            .filter(|line| line.split(' ').any(|word| word == database))
        {
            let id = client
                .split(' ')
                .find_map(|word| word.strip_prefix("id="))
                .unwrap();
            if id != own.to_string() {
                self.command::<u64>(&["CLIENT", "KILL", "ID", id]).await;
            }
        }
    }
}

pub(super) async fn eventually(what: &str, mut condition: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition().await {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        sleep(Duration::from_millis(10)).await;
    }
}

fn state(running: bool, has_redis_client: bool, has_loop: bool) -> WorkerState {
    WorkerState {
        running,
        has_redis_client,
        has_loop,
    }
}

#[tokio::test]
async fn processes_new_entries_and_stops_during_a_blocking_read() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let worker = h.worker(&[]);
    assert_eq!(worker.state(), state(false, false, false));
    worker.start();
    worker.start();
    let message = h.add(&site_fields("site", "storage-miss")).await;
    eventually("the entry is done", async || h.stream_length().await == 0).await;
    assert_eq!((h.work.count("update"), h.pending_count().await), (1, 0));
    assert!(!message.id.is_empty());
    assert_eq!(worker.state(), state(true, true, true));
    let key = capability_key(&h.options.revalidate_stream, &h.options.group);
    assert_eq!(
        h.redis.get(&key).await.unwrap(),
        Some(format!("1:{CONSUMER}"))
    );
    assert!((1..=30).contains(&h.ttl(&key).await));

    let started = Instant::now();
    assert_eq!(
        worker.stop(GRACE).await,
        StopResult {
            stopped: true,
            forced: false
        }
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(worker.state(), state(false, false, false));

    // The same handle can lead again.
    h.add(&site_fields("again", "storage-miss")).await;
    worker.start();
    eventually("the second start works", async || {
        h.work.count("update") == 2
    })
    .await;
    assert!(worker.stop(GRACE).await.stopped);
}

#[tokio::test]
async fn an_unsettled_handler_forces_the_stop_and_blocks_a_restart() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let release = Arc::new(Notify::new());
    h.work.on_lookup("site", FakeLookup::Held(release.clone()));
    let worker = h.worker(&[]);
    worker.start();
    let message = h.add(&site_fields("site", "storage-miss")).await;
    eventually("the handler runs", async || h.work.count("lookup") == 1).await;
    let result = worker.stop(Duration::ZERO).await;
    assert_eq!(
        result,
        StopResult {
            stopped: false,
            forced: true
        }
    );
    assert_eq!(worker.state(), state(false, false, true));
    worker.start();
    assert_eq!(worker.state(), state(false, false, true));

    release.notify_one();
    assert!(worker.stop(GRACE).await.stopped);
    assert_eq!(worker.state(), state(false, false, false));
    // Its late answer changed nothing.
    assert_eq!((h.pending_count().await, h.work.count("mark")), (1, 0));
    assert_eq!(h.deliveries(&message.id).await, 1);
}

#[tokio::test]
async fn takes_over_stale_entries_only_when_their_retry_is_due() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let mut messages = Vec::new();
    for index in 0..25 {
        messages.push(
            h.pending(&site_fields(&format!("site-{index}"), "storage-miss"))
                .await,
        );
    }
    let delayed = &messages[3].id;
    h.redis
        .set(&format!("revalidate:retry:{delayed}"), "1", Some(100))
        .await
        .unwrap();
    // An entry that was deleted while it was pending is no obstacle.
    h.command::<()>(&["XDEL", &h.options.revalidate_stream, &messages[5].id])
        .await;
    sleep(Duration::from_millis(1_050)).await;
    let vars = [
        ("WISP_REVALIDATE_CLAIM_IDLE_MS", "1000"),
        ("WISP_REVALIDATE_BLOCK_MS", "1000"),
    ];
    let worker = h.worker(&vars);
    worker.start();
    eventually("all other entries are done", async || {
        h.stream_length().await == 1
    })
    .await;
    // Scans keep seeing the delayed entry, which is not a delivery.
    sleep(Duration::from_millis(2_500)).await;
    assert!(worker.stop(GRACE).await.stopped);
    assert_eq!(h.work.count("update"), 23);
    assert!(!h.work.calls_to("update").contains(&"site-3".to_string()));
    assert_eq!(h.deliveries(delayed).await, 1);
}

#[tokio::test]
async fn each_takeover_is_one_delivery_towards_the_limit() {
    let Some(h) = Harness::new().await else {
        return;
    };
    h.work.on_lookup("site", unreachable());
    let worker = h.worker(&[
        ("WISP_REVALIDATE_CLAIM_IDLE_MS", "1000"),
        ("WISP_REVALIDATE_BLOCK_MS", "1000"),
        ("WISP_REVALIDATE_RETRY_BACKOFF_BASE_MS", "100"),
        ("WISP_REVALIDATE_RETRY_BACKOFF_MAX_MS", "100"),
    ]);
    worker.start();
    h.add(&site_fields("site", "storage-miss")).await;
    eventually("the entry is dead-lettered", async || {
        h.length(&h.options.dlq_stream).await == 1
    })
    .await;
    assert!(worker.stop(GRACE).await.stopped);
    let letter = h.dead_letter().await;
    assert_eq!(
        (letter["attempts"].as_str(), letter["errorCode"].as_str()),
        ("3", "FETCH_FAILED")
    );
    assert_eq!((h.work.count("lookup"), h.stream_length().await), (3, 0));
}

#[tokio::test]
async fn trims_acknowledged_orphans_only_when_every_group_is_drained() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let (stream, group) = (h.options.revalidate_stream.clone(), h.options.group.clone());
    let orphan = h.pending(&site_fields("orphan", "storage-miss")).await;
    h.command::<()>(&["XACK", &stream, &group, &orphan.id])
        .await;
    h.command::<()>(&["XGROUP", "CREATE", &stream, "another", "0"])
        .await;
    let worker = h.worker(&[("WISP_REVALIDATE_BLOCK_MS", "1000")]);
    worker.start();
    sleep(Duration::from_millis(1_500)).await;
    assert_eq!(h.stream_length().await, 1);
    h.command::<()>(&["XGROUP", "DESTROY", &stream, "another"])
        .await;
    eventually("the orphan is trimmed", async || {
        h.stream_length().await == 0
    })
    .await;
    assert!(worker.stop(GRACE).await.stopped);
}

#[tokio::test]
async fn reconnects_after_its_connections_are_cut() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let worker = h.worker(&[("WISP_REVALIDATE_RECONNECT_MAX_MS", "250")]);
    worker.start();
    eventually("it is connected", async || worker.state().has_redis_client).await;
    h.cut_other_connections().await;
    h.add(&site_fields("site", "storage-miss")).await;
    eventually("the entry is done", async || h.work.count("update") == 1).await;
    eventually("health recovered", async || {
        worker.state() == state(true, true, true)
    })
    .await;
    assert!(worker.stop(GRACE).await.stopped);
}

#[tokio::test]
async fn an_unreachable_redis_is_live_but_not_ready_and_stops_promptly() {
    let client = redis::Client::open("redis://127.0.0.1:1").unwrap();
    let work = Arc::new(super::FakeWork::default());
    let options = crate::QueueOptions::default();
    let worker = Worker::with_work(Some(client), Arc::new(env()), work.clone(), options.clone());
    worker.start();
    sleep(Duration::from_millis(100)).await;
    assert_eq!(worker.state(), state(true, false, true));
    assert!(worker.stop(Duration::from_secs(1)).await.stopped);

    let disabled = Worker::with_work(None, Arc::new(env()), work, options);
    disabled.start();
    assert_eq!(disabled.state(), state(false, false, false));
    assert!(disabled.stop(Duration::from_secs(1)).await.stopped);
}

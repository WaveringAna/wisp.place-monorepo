use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

use anyhow::Result;
use futures_util::future::BoxFuture;
use jacquard_common::types::crypto::PublicKey;
use serde_json::json;
use tokio::{sync::Semaphore, task::JoinHandle, time::sleep};

use crate::{
    Action, Commit,
    fixture::{self, Op},
    ingest::{Event, IngestLimits, KeyResolver, Sink, run},
    test_relay::{Manner, TestRelay, until},
};

#[derive(Default)]
struct Keys {
    refreshes: Mutex<Vec<bool>>,
    /// Lookups to fail before answering.
    failures: AtomicUsize,
    absent_on: Option<bool>,
    unavailable_on: Option<bool>,
    hang: AtomicBool,
}

impl KeyResolver for Arc<Keys> {
    fn resolve<'a>(
        &'a self,
        did: &'a str,
        refresh: bool,
    ) -> BoxFuture<'a, Result<PublicKey<'static>>> {
        Box::pin(async move {
            assert_eq!(did, fixture::DID);
            self.refreshes.lock().unwrap().push(refresh);
            if self.absent_on == Some(refresh) {
                return Err(wisp_at::NoSigningKey.into());
            }
            if self.hang.load(SeqCst) {
                std::future::pending::<()>().await;
            }
            let failing = self
                .failures
                .try_update(SeqCst, SeqCst, |left| left.checked_sub(1));
            let failing = failing.is_ok() || self.unavailable_on == Some(refresh);
            anyhow::ensure!(!failing, "DID unavailable");
            Ok(fixture::key())
        })
    }
}

/// Records deliveries and, like a consumer that finishes at once, moves the
/// cursor to each delivered sequence unless told otherwise.
struct Recorder {
    seen: Mutex<Vec<(u64, Option<Commit>)>>,
    errors: Mutex<Vec<String>>,
    cursor: Mutex<Option<u64>>,
    advances: bool,
    connects: AtomicUsize,
    disconnects: AtomicUsize,
    /// Permits for deliveries, when they are held back.
    gate: Option<Semaphore>,
}

impl Recorder {
    fn new(cursor: Option<u64>) -> Self {
        Self {
            seen: Mutex::default(),
            errors: Mutex::default(),
            cursor: Mutex::new(cursor),
            advances: true,
            connects: AtomicUsize::new(0),
            disconnects: AtomicUsize::new(0),
            gate: None,
        }
    }

    fn seqs(&self) -> Vec<u64> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(seq, _)| *seq)
            .collect()
    }

    fn commits(&self) -> Vec<Commit> {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .filter_map(|(_, commit)| commit.clone())
            .collect()
    }

    fn error_count(&self) -> usize {
        self.errors.lock().unwrap().len()
    }
}

impl Sink for Arc<Recorder> {
    fn cursor(&self) -> Option<u64> {
        *self.cursor.lock().unwrap()
    }

    fn connected(&self) {
        self.connects.fetch_add(1, SeqCst);
    }

    fn disconnected(&self) {
        self.disconnects.fetch_add(1, SeqCst);
    }

    fn failed(&self, _: crate::ingest::Failure, error: &anyhow::Error) {
        self.errors.lock().unwrap().push(format!("{error:#}"));
    }

    async fn deliver(&self, event: Event) {
        if let Some(gate) = &self.gate {
            gate.acquire().await.unwrap().forget();
        }
        let seq = event.seq;
        let mut seen = self.seen.lock().unwrap();
        if event.commits.is_empty() {
            seen.push((seq, None));
        }
        seen.extend(event.commits.into_iter().map(|commit| (seq, Some(commit))));
        drop(seen);
        if self.advances {
            *self.cursor.lock().unwrap() = Some(seq);
        }
    }
}

fn quick() -> IngestLimits {
    IngestLimits {
        reconnect_unit: Duration::from_millis(10),
        replay_delay: Duration::from_millis(50),
        key_retry_delay: Duration::from_millis(50),
        ..IngestLimits::default()
    }
}

fn follow(
    relay: &TestRelay,
    keys: &(impl KeyResolver + Clone),
    sink: &Arc<Recorder>,
    limits: IngestLimits,
) -> JoinHandle<()> {
    let (url, keys, sink) = (relay.url.clone(), keys.clone(), sink.clone());
    tokio::spawn(async move { run(&url, &keys, &sink, &limits).await })
}

async fn three_frames(middle: Vec<u8>) -> TestRelay {
    TestRelay::new([
        (10, fixture::identity(10)),
        (11, middle),
        (12, fixture::identity(12)),
    ])
    .await
}

#[tokio::test]
async fn delivers_verified_records() {
    let relay = three_frames(fixture::commit(11)).await;
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(Recorder::new(Some(9))));
    let ingest = follow(&relay, &keys, &sink, quick());
    until("the last frame", || sink.seqs().last() == Some(&12)).await;
    ingest.abort();
    assert_eq!(sink.seqs(), [10, 11, 11, 12]);
    assert_eq!(*keys.refreshes.lock().unwrap(), [false]);
    assert_eq!(relay.cursors(), [Some(9)]);
    let commits = sink.commits();
    let expected = Commit {
        did: fixture::DID.into(),
        collection: "place.wisp.settings".into(),
        rkey: "one".into(),
        rev: fixture::REV.into(),
        cid: Some(fixture::RECORD_CID.into()),
        action: Action::Create,
        record: Some(
            json!({"$type": "place.wisp.settings", "cleanUrls": true, "directoryListing": true}),
        ),
        seq: 11,
        time: Some("1970-01-01T00:00:00.000Z".into()),
        unverified: false,
    };
    assert_eq!(commits[0], expected);
    assert_eq!(commits[1].rkey, "two");
}

#[tokio::test]
async fn a_missing_signer_yields_only_revalidation_hints_and_allows_the_next_frame() {
    for refresh in [false, true] {
        let mut commit = fixture::Commit::genuine(11);
        if refresh {
            commit.blocks.clear();
        }
        let relay = three_frames(commit.frame()).await;
        let keys = Arc::new(Keys {
            absent_on: Some(refresh),
            ..Keys::default()
        });
        let sink = Arc::new(Recorder::new(Some(9)));
        // A definitive answer is not worth waiting to ask again.
        let limits = IngestLimits {
            key_retry_delay: Duration::from_secs(3_600),
            ..quick()
        };
        let ingest = follow(&relay, &keys, &sink, limits);
        until("the next frame", || sink.cursor() == Some(12)).await;
        ingest.abort();
        assert_eq!(sink.seqs(), [10, 11, 11, 12]);
        assert_eq!(sink.error_count(), 0);
        assert_eq!(
            keys.refreshes.lock().unwrap().len(),
            if refresh { 2 } else { 1 }
        );
        for hint in sink.commits() {
            assert!(hint.unverified && hint.rev.is_empty());
            assert!(hint.record.is_none() && hint.cid.is_none());
        }
    }
}

#[tokio::test]
async fn a_failed_key_lookup_is_retried_in_place() {
    let relay = three_frames(fixture::commit(11)).await;
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(Recorder::new(Some(9))));
    keys.failures.store(1, SeqCst);
    let ingest = follow(&relay, &keys, &sink, quick());
    until("the last frame", || sink.seqs().last() == Some(&12)).await;
    ingest.abort();
    assert_eq!(sink.seqs(), [10, 11, 11, 12]);
    let commits = sink.commits();
    assert!(commits.iter().all(|c| !c.unverified && c.record.is_some()));
    assert_eq!(*keys.refreshes.lock().unwrap(), [false, true]);
    assert_eq!(sink.error_count(), 0);
    assert_eq!(relay.cursors(), [Some(9)]);
}

#[tokio::test]
async fn an_unavailable_key_yields_only_revalidation_hints_and_no_replay() {
    // Without a cursor there is nothing to replay from, which must not matter.
    for cursor in [Some(9), None] {
        for stale_key in [false, true] {
            let mut commit = fixture::Commit::genuine(11);
            let mut keys = Keys::default();
            if stale_key {
                // The remembered key does not verify it and the refresh fails.
                commit.blocks.clear();
                keys.unavailable_on = Some(true);
            } else {
                keys.failures = AtomicUsize::new(usize::MAX);
            }
            let relay = three_frames(commit.frame()).await;
            let (keys, sink) = (Arc::new(keys), Arc::new(Recorder::new(cursor)));
            let ingest = follow(&relay, &keys, &sink, quick());
            until("the next frame", || sink.cursor() == Some(12)).await;
            ingest.abort();
            assert_eq!(sink.seqs(), [10, 11, 11, 12]);
            assert_eq!(*keys.refreshes.lock().unwrap(), [false, true]);
            assert_eq!(sink.error_count(), 0);
            assert_eq!(relay.cursors(), [cursor]);
            for hint in sink.commits() {
                assert!(hint.unverified && hint.rev.is_empty());
                assert!(hint.record.is_none() && hint.cid.is_none());
            }
        }
    }
}

#[tokio::test]
async fn a_malformed_frame_is_never_skipped() {
    let relay = three_frames(vec![0xff]).await;
    let mut sink = Recorder::new(Some(9));
    sink.advances = false;
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(sink));
    let ingest = follow(&relay, &keys, &sink, quick());
    until("two failures", || sink.error_count() == 2).await;
    ingest.abort();
    assert_eq!(sink.seqs(), [10, 10]);
    assert_eq!(relay.cursors(), [Some(9), Some(9)]);
}

#[tokio::test]
async fn an_unverifiable_commit_is_passed_on_as_such() {
    let mut empty_car = fixture::Commit::genuine(11);
    empty_car.blocks.clear();
    let mut absent = fixture::Commit::genuine(11);
    absent.ops[1] = Op::create("absent");
    let mut still_there = fixture::Commit::genuine(11);
    still_there.ops[1] = Op::delete("two");
    let mut no_cid = fixture::Commit::genuine(11);
    no_cid.ops[1].cid = None;
    for (commit, rkey, action) in [
        (empty_car, "two", Action::Create),
        (absent, "absent", Action::Create),
        (still_there, "two", Action::Delete),
        (no_cid, "two", Action::Create),
    ] {
        let relay = three_frames(commit.frame()).await;
        let (keys, sink) = (Arc::<Keys>::default(), Arc::new(Recorder::new(Some(9))));
        let ingest = follow(&relay, &keys, &sink, quick());
        until("the frame after it", || sink.seqs().last() == Some(&12)).await;
        ingest.abort();
        assert_eq!(sink.error_count(), 0);
        assert_eq!(*keys.refreshes.lock().unwrap(), [false, true]);
        let commits = sink.commits();
        assert_eq!(commits.len(), 2);
        assert_eq!(
            (commits[1].rkey.as_str(), commits[1].action),
            (rkey, action)
        );
        for commit in commits {
            assert!(commit.unverified && commit.record.is_none() && commit.cid.is_none());
        }
    }
}

#[tokio::test]
async fn a_proven_deletion_carries_no_record() {
    let mut commit = fixture::Commit::genuine(11);
    commit.ops = vec![Op::delete("gone")];
    let relay = three_frames(commit.frame()).await;
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(Recorder::new(Some(9))));
    let ingest = follow(&relay, &keys, &sink, quick());
    until("the last frame", || sink.seqs().last() == Some(&12)).await;
    ingest.abort();
    let commits = sink.commits();
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].action, Action::Delete);
    assert!(!commits[0].unverified && commits[0].record.is_none());
}

#[tokio::test]
async fn ignores_other_collections() {
    let mut commit = fixture::Commit::genuine(11);
    commit.ops = ["app.bsky.feed.post/one", "place.wisp.fs.other/one"]
        .map(Op::at)
        .into();
    let relay = three_frames(commit.frame()).await;
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(Recorder::new(Some(9))));
    let ingest = follow(&relay, &keys, &sink, quick());
    until("the last frame", || sink.seqs().last() == Some(&12)).await;
    ingest.abort();
    assert_eq!(sink.seqs(), [10, 12]);
    assert_eq!(sink.error_count(), 0);
    assert!(
        keys.refreshes.lock().unwrap().is_empty(),
        "no key was needed"
    );
}

#[tokio::test]
async fn malformed_paths_do_not_block_valid_siblings_or_the_next_frame() {
    let mut commit = fixture::Commit::genuine(11);
    for path in [
        "app.bsky.feed.post",
        "app.bsky.feed.post/a/b",
        "",
        "place.wisp.fs/a b",
        "place.wisp.fs/a#",
        "place.wisp.fs/a/b",
        "place.wisp.fs/..",
        "place.wisp.settings/one?b",
    ] {
        commit.ops.push(Op::at(path));
    }
    let relay = three_frames(commit.frame()).await;
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(Recorder::new(Some(9))));
    let ingest = follow(&relay, &keys, &sink, quick());
    until("the last frame", || sink.cursor() == Some(12)).await;
    ingest.abort();
    assert_eq!(sink.seqs(), [10, 11, 11, 12]);
    let commits = sink.commits();
    assert!(commits.iter().all(|c| !c.unverified && c.record.is_some()));
    assert_eq!((&*commits[0].rkey, &*commits[1].rkey), ("one", "two"));
    assert_eq!(sink.error_count(), 0);
    assert_eq!(relay.cursors(), [Some(9)]);
}

#[tokio::test]
async fn an_unknown_action_is_no_event_unless_its_commit_does_not_verify() {
    let mut future = Op::create("two");
    future.action = "future".into();
    let mut unprovable = future.clone();
    unprovable.cid = None;
    let one = || Op::create("one");
    for (ops, seqs, commits) in [
        (vec![one(), future.clone()], vec![10, 11, 12], 1),
        (vec![one(), unprovable.clone()], vec![10, 11, 12], 1),
        (vec![future], vec![10, 12], 0),
        (vec![unprovable], vec![10, 11, 12], 0),
    ] {
        let mut commit = fixture::Commit::genuine(11);
        commit.ops = ops;
        let relay = three_frames(commit.frame()).await;
        let (keys, sink) = (Arc::<Keys>::default(), Arc::new(Recorder::new(Some(9))));
        let ingest = follow(&relay, &keys, &sink, quick());
        until("the last frame", || sink.seqs().last() == Some(&12)).await;
        ingest.abort();
        assert_eq!(sink.seqs(), seqs);
        assert_eq!(sink.commits().len(), commits);
        assert_eq!(sink.error_count(), 0);
    }
}

#[tokio::test]
async fn an_invalid_path_never_targets_an_existing_site() {
    let mut commit = fixture::Commit::genuine(11);
    commit.ops = vec![Op::at("place.wisp.fs/a?b"), Op::at("place.wisp.fs/")];
    let relay = three_frames(commit.frame()).await;
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(Recorder::new(Some(9))));
    let ingest = follow(&relay, &keys, &sink, quick());
    until("the last frame", || sink.seqs().last() == Some(&12)).await;
    ingest.abort();
    assert!(sink.commits().is_empty());
    assert!(keys.refreshes.lock().unwrap().is_empty());
    assert_eq!(sink.error_count(), 0);
}

#[tokio::test]
async fn without_a_safe_cursor_a_failure_ends_ingest() {
    let relay = three_frames(vec![0xff]).await;
    let mut sink = Recorder::new(None);
    sink.advances = false;
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(sink));
    follow(&relay, &keys, &sink, quick()).await.unwrap();
    assert_eq!(sink.seqs(), [10]);
    assert_eq!(relay.cursors(), [None]);
}

#[tokio::test]
async fn stopping_during_a_lookup_delivers_nothing_more() {
    let relay = three_frames(fixture::commit(11)).await;
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(Recorder::new(Some(9))));
    keys.hang.store(true, SeqCst);
    let ingest = follow(&relay, &keys, &sink, quick());
    until("the lookup", || !keys.refreshes.lock().unwrap().is_empty()).await;
    ingest.abort();
    assert!(ingest.await.unwrap_err().is_cancelled());
    assert_eq!(sink.seqs(), [10]);
    until("the socket to close", || relay.open() == 0).await;
}

#[tokio::test]
async fn stopping_before_a_lookup_is_retried_delivers_nothing_more() {
    let relay = three_frames(fixture::commit(11)).await;
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(Recorder::new(Some(9))));
    keys.failures.store(1, SeqCst);
    let limits = IngestLimits {
        key_retry_delay: Duration::from_secs(3_600),
        ..quick()
    };
    let ingest = follow(&relay, &keys, &sink, limits);
    until("the lookup", || !keys.refreshes.lock().unwrap().is_empty()).await;
    sleep(Duration::from_millis(50)).await;
    assert_eq!(sink.seqs(), [10], "later frames wait for the retry");
    ingest.abort();
    assert!(ingest.await.unwrap_err().is_cancelled());
    assert_eq!(*keys.refreshes.lock().unwrap(), [false]);
    assert_eq!(sink.seqs(), [10]);
    until("the socket to close", || relay.open() == 0).await;
}

#[tokio::test]
async fn reconnects_with_backoff_when_the_relay_hangs_up() {
    let relay = TestRelay::new([]).await;
    relay.behave(Manner::HangsUp);
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(Recorder::new(Some(9))));
    let ingest = follow(&relay, &keys, &sink, quick());
    until("some attempts", || sink.error_count() >= 3).await;
    ingest.abort();
    let errors = sink.errors.lock().unwrap();
    // Each handshake succeeded, so the backoff starts over.
    assert!(
        errors
            .iter()
            .all(|error| error.starts_with("Reconnect attempt 1:")),
        "{errors:?}"
    );
    assert_eq!(sink.connects.load(SeqCst), sink.disconnects.load(SeqCst));
}

#[tokio::test]
async fn counts_attempts_while_nothing_listens() {
    let mut relay = TestRelay::new([]).await;
    relay.url = "ws://127.0.0.1:1".into();
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(Recorder::new(None)));
    let ingest = follow(&relay, &keys, &sink, quick());
    until("three attempts", || sink.error_count() >= 3).await;
    ingest.abort();
    assert!(sink.errors.lock().unwrap()[2].starts_with("Reconnect attempt 3:"));
    assert_eq!(sink.connects.load(SeqCst), 0);
}

fn socket_limits(silence: Option<u64>) -> IngestLimits {
    let mut limits = quick();
    limits.socket.max_silence = silence.map(Duration::from_millis);
    limits.socket.ping_interval = Duration::from_millis(50);
    limits.socket.pong_timeout = Duration::from_millis(100);
    limits
}

#[tokio::test]
async fn a_silent_relay_is_replaced_unless_silence_is_normal() {
    let relay = TestRelay::new([]).await;
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(Recorder::new(None)));
    let ingest = follow(&relay, &keys, &sink, socket_limits(Some(100)));
    until("a reconnect", || sink.connects.load(SeqCst) >= 2).await;
    ingest.abort();
    assert!(sink.errors.lock().unwrap()[0].contains("No messages for 0.1s"));

    let quiet = Arc::new(Recorder::new(None));
    let ingest = follow(&relay, &keys, &quiet, socket_limits(None));
    sleep(Duration::from_millis(800)).await;
    ingest.abort();
    assert_eq!(quiet.connects.load(SeqCst), 1);
    assert_eq!(quiet.error_count(), 0);
}

#[tokio::test]
async fn a_relay_that_answers_no_pings_is_replaced() {
    let relay = TestRelay::new([]).await;
    relay.behave(Manner::Deaf);
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(Recorder::new(None)));
    let ingest = follow(&relay, &keys, &sink, socket_limits(None));
    until("a reconnect", || sink.connects.load(SeqCst) >= 2).await;
    ingest.abort();
    assert!(sink.errors.lock().unwrap()[0].contains("No pong"));
}

/// Fill far more than the queue while nothing is consumed, then let it go.
async fn fall_behind(advances: bool) {
    const FRAMES: u64 = 3_000;
    let padded = |seq| {
        let pad = "x".repeat(4_096);
        let body = json!({"seq": seq, "time": "1970-01-01T00:00:00.000Z", "pad": pad});
        (seq, fixture::frame("#identity", body))
    };
    let relay = TestRelay::new((1..=FRAMES).map(padded)).await;
    let mut sink = Recorder::new(None);
    sink.advances = advances;
    sink.gate = Some(Semaphore::new(5));
    let (keys, sink) = (Arc::<Keys>::default(), Arc::new(sink));
    let mut limits = quick();
    limits.socket.max_queued_bytes = 64 * 1024;
    let ingest = follow(&relay, &keys, &sink, limits);
    until("the overflow", || sink.disconnects.load(SeqCst) == 1).await;
    assert_eq!(sink.seqs().len(), 5);
    sink.gate.as_ref().unwrap().add_permits(FRAMES as usize * 2);
    until("the last frame", || sink.seqs().last() == Some(&FRAMES)).await;
    ingest.abort();
    assert_eq!(sink.seqs(), (1..=FRAMES).collect::<Vec<_>>());
    assert_eq!(
        sink.error_count(),
        0,
        "falling behind is not a relay failure"
    );
    let cursors = relay.cursors();
    assert_eq!(cursors[0], None);
    assert!(cursors.len() > 1 && cursors[1..].iter().all(Option::is_some));
}

#[tokio::test]
async fn falling_behind_resumes_from_the_safe_cursor() {
    fall_behind(true).await;
}

#[tokio::test]
async fn falling_behind_without_a_cursor_resumes_after_the_last_delivery() {
    fall_behind(false).await;
}

/// Reads a real relay for 20 s: `WISP_TEST_RELAY_URL=wss://bsky.network`.
/// `WISP_TEST_RELAY_REWIND=5000000` starts that many sequences back, which also
/// measures replay and is likely to meet genuine wisp commits.
#[tokio::test]
async fn reads_a_live_relay() {
    let Ok(url) = std::env::var("WISP_TEST_RELAY_URL") else {
        return;
    };
    let rewind = std::env::var("WISP_TEST_RELAY_REWIND").map_or(0, |seqs| seqs.parse().unwrap());
    wisp_runtime::init();
    let head = crate::socket::probe(&url, None, Duration::from_secs(20));
    let from = head.await.unwrap().seq - rewind;
    let mut relay = TestRelay::new([]).await;
    relay.url = url;
    let sink = Arc::new(Recorder::new(Some(from)));
    let keys = fixture::live_client().await;
    let ingest = follow(&relay, &keys, &sink, IngestLimits::default());
    sleep(Duration::from_secs(20)).await;
    ingest.abort();
    let (seqs, commits) = (sink.seqs(), sink.commits());
    println!(
        "{} sequences, {} events, {} wisp operations, {} of them unverified",
        seqs.last().unwrap() - from,
        seqs.len(),
        commits.len(),
        commits.iter().filter(|commit| commit.unverified).count()
    );
    for commit in &commits {
        println!(
            "{} {:?} {}/{}",
            commit.seq, commit.action, commit.collection, commit.rkey
        );
        assert_eq!(
            commit.record.is_some(),
            commit.action != Action::Delete && !commit.unverified
        );
    }
    // Relays may start a little before the cursor; the engine ignores repeats.
    println!("asked for {from}, first event {}", seqs[0]);
    assert!(seqs.is_sorted());
    assert_eq!(*sink.errors.lock().unwrap(), Vec::<String>::new());
}

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

use anyhow::{Result, anyhow};
use futures_util::{FutureExt, future::BoxFuture};
use jacquard_common::types::crypto::PublicKey;
use tokio::{sync::Semaphore, time::sleep};
use tokio_util::sync::CancellationToken;

use crate::{
    Commit, CursorRead, CursorStore, Handler, KeyResolver, Lifecycle, Options, Outcome, Relay,
    SourceMode,
    engine::{ERRORS_BEFORE_FAILOVER, Engine, Tuning},
    fixture,
    progress::iso_time,
    test_relay::{Manner, TestRelay, until},
};

struct FixtureKey;

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, _: &'a str, _: bool) -> BoxFuture<'a, Result<PublicKey<'static>>> {
        async { Ok(fixture::key()) }.boxed()
    }
}

/// A site handler and checkpoint store under the test's control.
struct World {
    handled: Mutex<Vec<(u64, String)>>,
    stops: Mutex<Vec<CancellationToken>>,
    /// Failures and handoffs still to report, before plain success.
    outcomes: Mutex<Vec<Result<Outcome>>>,
    gate: Semaphore,
    checkpoints: Mutex<HashMap<String, u64>>,
    store_down: AtomicBool,
    given_up: AtomicUsize,
}

impl World {
    fn new() -> Arc<Self> {
        let world = Self::blocked();
        world.gate.add_permits(1_000);
        world
    }

    fn blocked() -> Arc<Self> {
        Arc::new(Self {
            handled: Mutex::default(),
            stops: Mutex::default(),
            outcomes: Mutex::default(),
            gate: Semaphore::new(0),
            checkpoints: Mutex::default(),
            store_down: AtomicBool::new(false),
            given_up: AtomicUsize::new(0),
        })
    }

    fn handled(&self) -> Vec<u64> {
        self.handled
            .lock()
            .unwrap()
            .iter()
            .map(|(seq, _)| *seq)
            .collect()
    }

    fn will(&self, outcomes: impl IntoIterator<Item = Result<Outcome>>) {
        self.outcomes.lock().unwrap().extend(outcomes);
    }

    fn checkpoint(&self, relay: &TestRelay) -> Option<u64> {
        self.checkpoints.lock().unwrap().get(&relay.url).copied()
    }

    fn given_up(&self) -> usize {
        self.given_up.load(SeqCst)
    }
}

struct Site(Arc<World>);

impl Handler for Site {
    fn handle(
        &self,
        commit: Commit,
        stop: CancellationToken,
    ) -> BoxFuture<'static, Result<Outcome>> {
        self.0.stops.lock().unwrap().push(stop);
        let world = self.0.clone();
        async move {
            world.gate.acquire().await.unwrap().forget();
            world
                .handled
                .lock()
                .unwrap()
                .push((commit.seq, commit.rkey));
            let mut outcomes = world.outcomes.lock().unwrap();
            if outcomes.is_empty() {
                return Ok(Outcome::Done);
            }
            outcomes.remove(0)
        }
        .boxed()
    }
}

struct Store(Arc<World>);

impl CursorStore for Store {
    fn read(&self, service: String) -> BoxFuture<'static, CursorRead> {
        let read = if self.0.store_down.load(SeqCst) {
            CursorRead::Unavailable
        } else {
            let checkpoints = self.0.checkpoints.lock().unwrap();
            checkpoints
                .get(&service)
                .map_or(CursorRead::Missing, |cursor| CursorRead::Found(*cursor))
        };
        async move { read }.boxed()
    }

    fn save(&self, service: String, cursor: u64) -> BoxFuture<'static, bool> {
        let up = !self.0.store_down.load(SeqCst);
        if up {
            self.0.checkpoints.lock().unwrap().insert(service, cursor);
        }
        async move { up }.boxed()
    }
}

fn options(primary: &TestRelay, secondary: Option<&TestRelay>) -> Options {
    Options {
        source_mode: SourceMode::Relay,
        service: primary.url.clone(),
        secondary: secondary.map(|relay| relay.url.clone()),
        max_concurrency: 2,
        max_pending_events: 100,
        drain_grace: Duration::from_secs(5),
    }
}

fn tuning() -> Tuning {
    let mut tuning = Tuning::new(SourceMode::Relay);
    tuning.ingest.reconnect_unit = Duration::from_millis(10);
    tuning.ingest.replay_delay = Duration::from_millis(20);
    tuning
}

fn relay_with(world: &Arc<World>, options: Options, tuning: Tuning) -> Relay {
    let (site, store) = (Site(world.clone()), Store(world.clone()));
    Relay(Engine::new(
        options,
        tuning,
        Arc::new(FixtureKey),
        Arc::new(site),
        Arc::new(store),
    ))
}

fn start(relay: &Relay, world: &Arc<World>, cursor: Option<u64>) {
    let world = world.clone();
    relay.start(
        cursor,
        Arc::new(move || {
            world.given_up.fetch_add(1, SeqCst);
        }),
    );
}

async fn genuine_log() -> TestRelay {
    TestRelay::new([
        (10, fixture::identity(10)),
        (11, fixture::commit(11)),
        (12, fixture::identity(12)),
    ])
    .await
}

fn minutes_ago(minutes: i64) -> i64 {
    chrono::Utc::now().timestamp_millis() - minutes * 60_000
}

fn stamped(seq: u64, time_ms: i64) -> (u64, Vec<u8>) {
    (seq, fixture::identity_at(seq, &iso_time(time_ms).unwrap()))
}

#[tokio::test]
async fn the_cursor_follows_completed_work() {
    let (source, world) = (genuine_log().await, World::blocked());
    let relay = relay_with(&world, options(&source, None), tuning());
    assert_eq!(relay.health().lifecycle, Lifecycle::Stopped);
    start(&relay, &world, Some(9));
    assert_eq!(relay.checkpoint(), Some((source.url.clone(), 9)));
    until("the commit", || {
        relay.health().replay.last_accepted_sequence == Some(12)
    })
    .await;

    let health = relay.health();
    assert_eq!((health.queue_size, health.active_handlers), (2, 2));
    // 11 has two operations but one slot; 12 is complete behind it.
    assert_eq!(health.pending_cursor_events, 2);
    assert_eq!(relay.current_seq(), Some(10));
    world.gate.add_permits(1);
    until("one operation", || world.handled().len() == 1).await;
    assert_eq!(relay.current_seq(), Some(10));
    world.gate.add_permits(1);
    until("both operations", || relay.current_seq() == Some(11)).await;

    let result = relay.stop_and_drain(None).await;
    assert!(!result.forced && !result.replay_required);
    assert_eq!(
        (result.service, result.cursor),
        (source.url.clone(), Some(12))
    );
    assert_eq!(world.given_up(), 0);
}

#[tokio::test]
async fn health_has_the_shape_of_the_typescript_service() {
    let (source, world) = (TestRelay::new([]).await, World::new());
    let relay = relay_with(&world, options(&source, None), tuning());
    let idle = serde_json::to_value(relay.health()).unwrap();
    let keys: Vec<_> = idle.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        [
            "connected",
            "lastEventTime",
            "timeSinceLastEvent",
            "queueSize",
            "activeHandlers",
            "pendingCursorEvents",
            "lifecycle",
            "draining",
            "consecutiveFailures",
            "healthy",
            "ready",
            "replay"
        ]
    );
    assert_eq!(
        idle["replay"],
        serde_json::json!({"status": "unknown", "relay": "primary", "invalidTimestamps": 0})
    );
    assert_eq!(
        (&idle["lifecycle"], &idle["healthy"]),
        (&"stopped".into(), &false.into())
    );

    start(&relay, &world, None);
    until("the connection", || relay.health().connected).await;
    let health = relay.health();
    assert!(
        health.healthy && !health.ready,
        "live, but not known to be caught up"
    );
    let time = minutes_ago(1);
    let (seq, frame) = stamped(5, time);
    source.push(seq, frame);
    until("readiness", || relay.health().ready).await;
    let live = serde_json::to_value(relay.health()).unwrap();
    assert_eq!(live["replay"]["status"], "caught-up");
    assert_eq!(
        live["replay"]["lastSourceEventTime"],
        iso_time(time).unwrap()
    );
    assert_eq!(live["replay"]["lastAcceptedSequence"], 5);

    let drain = relay.stop_and_drain(None);
    let draining = relay.health();
    assert!(draining.draining && !draining.healthy && !draining.ready);
    drain.await;
    assert_eq!(relay.health().lifecycle, Lifecycle::Stopped);
}

#[tokio::test]
async fn failed_work_is_replayed_from_the_safe_cursor() {
    let (source, world) = (genuine_log().await, World::new());
    world.will([Err(anyhow!("queue unavailable"))]);
    let relay = relay_with(&world, options(&source, None), tuning());
    start(&relay, &world, Some(9));
    until("the replay", || relay.current_seq() == Some(11)).await;
    assert_eq!(source.cursors(), [Some(9), Some(10)]);
    assert_eq!(world.handled(), [11, 11, 11, 11]);
    assert_eq!(world.given_up(), 0);
    assert_eq!(relay.stop_and_drain(None).await.cursor, Some(12));
}

/// A relay that offers one good event, then a frame that never decodes.
async fn stuck_after(seq: u64) -> TestRelay {
    TestRelay::new([
        (seq, fixture::identity(seq)),
        (seq + 1, vec![0xff]),
        (seq + 2, fixture::identity(seq + 2)),
    ])
    .await
}

#[tokio::test]
async fn an_unreadable_first_frame_has_no_safe_position_to_switch_from() {
    let source = TestRelay::new([(10, vec![0xff]), (11, fixture::commit(11))]).await;
    let other = genuine_log().await;
    let world = World::new();
    let relay = relay_with(&world, options(&source, Some(&other)), tuning());
    start(&relay, &world, None);
    until("giving up", || world.given_up() == 1).await;
    assert_eq!(relay.stop_and_drain(None).await.cursor, None);
    assert!(other.cursors().is_empty());
    assert!(world.handled().is_empty());
}

#[tokio::test]
async fn a_relay_stuck_on_a_bad_frame_is_left_at_its_checkpoint() {
    let source = stuck_after(10).await;
    let other = TestRelay::new([(500, fixture::identity(500))]).await;
    let world = World::new();
    world
        .checkpoints
        .lock()
        .unwrap()
        .insert(other.url.clone(), 499);
    let relay = relay_with(&world, options(&source, Some(&other)), tuning());
    start(&relay, &world, Some(9));
    until("the failover", || {
        relay.health().replay.last_accepted_sequence == Some(500)
    })
    .await;
    // Event 10 came with every replay, but only the first was progress.
    let cursors = source.cursors();
    assert!((3..=4).contains(&cursors.len()), "{cursors:?}");
    assert!(cursors.iter().all(|cursor| *cursor == Some(9)));
    assert_eq!(world.checkpoint(&source), Some(9));
    assert_eq!(relay.checkpoint(), Some((other.url.clone(), 499)));
    assert_eq!(
        (relay.health().consecutive_failures, world.given_up()),
        (0, 0)
    );
    relay.stop_and_drain(None).await;
}

#[tokio::test]
async fn gives_up_when_every_relay_only_replays() {
    let (primary, secondary) = (stuck_after(10).await, stuck_after(500).await);
    let world = World::new();
    world
        .checkpoints
        .lock()
        .unwrap()
        .insert(secondary.url.clone(), 499);
    let relay = relay_with(&world, options(&primary, Some(&secondary)), tuning());
    start(&relay, &world, Some(9));
    until("giving up", || world.given_up() > 0).await;
    // The secondary's first event was new; back on either, nothing is.
    assert_eq!(relay.active_service(), secondary.url);
    assert_eq!(world.checkpoint(&primary), Some(9));
    // Draining seals the final good notice, never the unreadable frame after it.
    assert_eq!(relay.current_seq(), Some(499));
    assert_eq!(relay.stop_and_drain(None).await.cursor, Some(500));

    let alone = relay_with(&world, options(&primary, None), tuning());
    world.given_up.store(0, SeqCst);
    start(&alone, &world, Some(9));
    until("giving up alone", || world.given_up() > 0).await;
    assert_eq!(alone.current_seq(), Some(9));
    assert_eq!(alone.stop_and_drain(None).await.cursor, Some(10));
}

#[tokio::test]
async fn a_panicking_handler_is_a_failure_not_a_lost_event() {
    struct Panics(AtomicBool, Site);
    impl Handler for Panics {
        fn handle(
            &self,
            commit: Commit,
            stop: CancellationToken,
        ) -> BoxFuture<'static, Result<Outcome>> {
            if self.0.swap(true, SeqCst) {
                return self.1.handle(commit, stop);
            }
            async { panic!("bug in a handler") }.boxed()
        }
    }
    let (source, world) = (genuine_log().await, World::new());
    let engine = Engine::new(
        options(&source, None),
        tuning(),
        Arc::new(FixtureKey),
        Arc::new(Panics(AtomicBool::new(false), Site(world.clone()))),
        Arc::new(Store(world.clone())),
    );
    let relay = Relay(engine);
    start(&relay, &world, Some(9));
    until("the replay", || relay.current_seq() == Some(11)).await;
    assert!(!relay.stop_and_drain(None).await.forced);
}

#[tokio::test]
async fn repeated_failures_give_up_once_and_handoffs_start_over() {
    let (source, world) = (genuine_log().await, World::new());
    let failure = || Err(anyhow!("queue unavailable"));
    let handoff = || Ok(Outcome::DurableHandoff);
    // Two operations per pass. The handoff in pass two clears its failure too.
    world.will([failure(), handoff(), failure(), handoff()]);
    world.will((0..20).map(|_| failure()));
    let mut options = options(&source, None);
    options.max_concurrency = 1;
    let relay = relay_with(&world, options, tuning());
    start(&relay, &world, Some(9));
    until("giving up", || world.given_up() == 1).await;
    // Passes one and two, then the third consecutive failure in pass four.
    let passes = source.cursors().len();
    assert!((4..=5).contains(&passes), "{passes} passes");
    sleep(Duration::from_millis(100)).await;
    assert_eq!((world.given_up(), source.cursors().len()), (1, passes));
    let result = relay.stop_and_drain(None).await;
    assert!(result.replay_required && !result.forced);
    assert_eq!(result.cursor, Some(10));
}

#[tokio::test]
async fn a_full_queue_holds_intake_back() {
    let log = [
        (11, fixture::commit(11)),
        (12, fixture::commit(12)),
        (13, fixture::identity(13)),
    ];
    let (source, world) = (TestRelay::new(log).await, World::blocked());
    let mut options = options(&source, None);
    options.max_pending_events = 1;
    let relay = relay_with(&world, options, tuning());
    start(&relay, &world, Some(10));
    until("the first commit", || relay.health().active_handlers == 2).await;
    sleep(Duration::from_millis(50)).await;
    assert_eq!(relay.health().replay.last_accepted_sequence, Some(11));
    world.gate.add_permits(4);
    until("the rest", || relay.current_seq() == Some(12)).await;
    assert_eq!(relay.stop_and_drain(None).await.cursor, Some(13));
}

#[tokio::test]
async fn a_failing_relay_is_left_for_the_same_time_on_the_other() {
    // The secondary numbers its events differently, one a second for 30 minutes.
    let base = minutes_ago(30);
    let seq_at = |second: u64| 5_000 + second * 40;
    let log = (0..=1_800).map(|i| stamped(seq_at(i), base + i as i64 * 1_000));
    let secondary = TestRelay::new(log).await;
    // One wrong clock on each side: the primary's last completed event claims to
    // be new, and the secondary's live head to be old.
    secondary.live_after(seq_at(1_790));
    let (seq, frame) = stamped(seq_at(1_791), minutes_ago(24 * 60));
    secondary.push(seq, frame);
    let primary = TestRelay::new((62..=71).map(|seq| {
        let minutes = if seq == 70 { 0 } else { 10 };
        stamped(seq, minutes_ago(minutes))
    }))
    .await;
    let world = World::new();
    let relay = relay_with(&world, options(&primary, Some(&secondary)), tuning());
    start(&relay, &world, Some(61));
    until("the primary's events", || relay.current_seq() == Some(70)).await;

    primary.behave(Manner::HangsUp);
    until("the failover", || relay.active_service() == secondary.url).await;
    until("progress there", || relay.current_seq() > Some(60_000)).await;
    assert_eq!(world.checkpoint(&primary), Some(70));
    assert_eq!(world.given_up(), 0);
    let health = relay.health();
    assert_eq!(
        serde_json::to_value(health.replay.relay).unwrap(),
        "secondary"
    );
    // Resumed at least five minutes before the primary's ten minutes ago.
    let resumed = secondary.cursors().last().unwrap().unwrap();
    let first = (0..=1_800).find(|i| seq_at(*i) > resumed).unwrap();
    assert!(
        (13 * 60..=15 * 60).contains(&first),
        "resumed at second {first} after {resumed}"
    );
    relay.stop_and_drain(None).await;
}

#[tokio::test]
async fn failover_uses_the_stored_checkpoint_when_it_cannot_search() {
    let primary = TestRelay::new([]).await;
    primary.behave(Manner::HangsUp);
    let secondary = TestRelay::new([(43, fixture::identity(43))]).await;
    let world = World::new();
    world
        .checkpoints
        .lock()
        .unwrap()
        .insert(secondary.url.clone(), 42);
    let relay = relay_with(&world, options(&primary, Some(&secondary)), tuning());
    // Without an event the primary's time is unknown.
    start(&relay, &world, Some(100));
    until("the failover", || {
        relay.health().replay.last_accepted_sequence == Some(43)
    })
    .await;
    assert_eq!(secondary.cursors(), [Some(42)]);
    assert_eq!(world.checkpoint(&primary), Some(100));
    relay.stop_and_drain(None).await;
}

#[tokio::test]
async fn a_failover_without_a_target_position_never_skips_events() {
    // A saved cursor has no known time, and the target no checkpoint.
    let (primary, secondary) = (TestRelay::new([]).await, TestRelay::new([]).await);
    primary.behave(Manner::HangsUp);
    let world = World::new();
    let relay = relay_with(&world, options(&primary, Some(&secondary)), tuning());
    start(&relay, &world, Some(100));
    until("giving up", || world.given_up() == 1).await;
    assert_eq!(relay.active_service(), primary.url);
    assert_eq!(secondary.cursors(), []);
    assert_eq!(world.checkpoint(&primary), Some(100));
    assert_eq!(relay.stop_and_drain(None).await.cursor, Some(100));

    // One accepted event is too few to tell the time by.
    let (primary, world) = (stuck_after(10).await, World::new());
    secondary.behave(Manner::HangsUp);
    let relay = relay_with(&world, options(&primary, Some(&secondary)), tuning());
    start(&relay, &world, None);
    until("giving up after an event", || world.given_up() == 1).await;
    assert_eq!(relay.active_service(), primary.url);
    assert_eq!(relay.current_seq(), Some(9));
    assert_eq!(relay.stop_and_drain(None).await.cursor, Some(10));
}

#[tokio::test]
async fn a_failover_without_any_position_starts_live() {
    let primary = TestRelay::new([]).await;
    primary.behave(Manner::HangsUp);
    let secondary = TestRelay::new([(5, fixture::identity(5))]).await;
    let world = World::new();
    let relay = relay_with(&world, options(&primary, Some(&secondary)), tuning());
    start(&relay, &world, None);
    until("the failover", || {
        relay.health().replay.last_accepted_sequence == Some(5)
    })
    .await;
    assert_eq!(secondary.cursors(), [None]);
    assert_eq!(world.given_up(), 0);
    relay.stop_and_drain(None).await;
}

#[tokio::test]
async fn an_uncertain_checkpoint_stops_a_failover() {
    let (primary, secondary) = (TestRelay::new([]).await, TestRelay::new([]).await);
    primary.behave(Manner::HangsUp);
    let world = World::new();
    world.store_down.store(true, SeqCst);
    let relay = relay_with(&world, options(&primary, Some(&secondary)), tuning());
    start(&relay, &world, Some(100));
    until("giving up", || world.given_up() == 1).await;
    assert_eq!(relay.active_service(), primary.url);
    assert!(!relay.health().connected);
    assert_eq!(secondary.cursors(), []);
    assert_eq!(relay.stop_and_drain(None).await.cursor, Some(100));
}

#[tokio::test]
async fn gives_up_when_no_relay_works() {
    let (primary, secondary) = (TestRelay::new([]).await, TestRelay::new([]).await);
    primary.behave(Manner::HangsUp);
    secondary.behave(Manner::HangsUp);
    let world = World::new();
    let relay = relay_with(&world, options(&primary, Some(&secondary)), tuning());
    start(&relay, &world, None);
    until("giving up", || world.given_up() > 0).await;
    // There and back again, then no more changes.
    assert_eq!(relay.active_service(), primary.url);
    assert_eq!(primary.cursors().len() + secondary.cursors().len(), 9);
    relay.stop_and_drain(None).await;

    let alone = relay_with(&world, options(&primary, None), tuning());
    world.given_up.store(0, SeqCst);
    start(&alone, &world, None);
    until("giving up alone", || world.given_up() > 0).await;
    alone.stop_and_drain(None).await;
}

#[tokio::test]
async fn a_stalled_relay_is_kept_only_while_it_has_new_events() {
    let recent = |seq| stamped(seq, minutes_ago(1));
    let primary = TestRelay::new((62..=71).map(recent)).await;
    let secondary = TestRelay::new((500..=508).map(|seq| stamped(seq, minutes_ago(20)))).await;
    let world = World::new();
    let mut tuning = tuning();
    tuning.stall = Duration::from_millis(200);
    let relay = relay_with(&world, options(&primary, Some(&secondary)), tuning);
    start(&relay, &world, Some(61));
    for (connections, seq) in [(2, 72), (3, 73), (4, 74)] {
        until("a reconnect", || primary.cursors().len() == connections).await;
        let (seq, frame) = recent(seq);
        primary.push(seq, frame);
    }

    // From here every reconnect only replays 74.
    until("the failover", || relay.active_service() == secondary.url).await;
    assert_eq!(primary.cursors()[..5], [61, 70, 71, 72, 73].map(Some));
    assert_eq!(world.checkpoint(&primary), Some(73));
    assert_eq!(world.given_up(), 0);
    until("giving up", || world.given_up() > 0).await;
    relay.stop_and_drain(None).await;
}

#[tokio::test]
async fn slow_work_is_no_relay_failure() {
    let log = [
        (11, fixture::commit(11)),
        (12, fixture::commit(12)),
        (13, fixture::identity(13)),
    ];
    let (source, world) = (TestRelay::new(log).await, World::blocked());
    let mut options = options(&source, None);
    options.max_pending_events = 1;
    let mut tuning = tuning();
    tuning.stall = Duration::from_millis(200);
    let relay = relay_with(&world, options, tuning);
    start(&relay, &world, Some(10));
    until("the first commit", || relay.health().active_handlers == 2).await;
    sleep(Duration::from_secs(1)).await;
    assert_eq!(source.cursors(), [Some(10)], "five stalls, no reconnect");

    // Nor does losing the relay meanwhile make the worker unhealthy.
    source.behave(Manner::HangsUp);
    until("the disconnect", || !relay.health().connected).await;
    source.behave(Manner::Working);
    let health = relay.health();
    assert!(health.healthy && !health.ready);
    assert_eq!((health.consecutive_failures, world.given_up()), (0, 0));
    world.gate.add_permits(1_000);
    until("the work", || relay.current_seq() == Some(12)).await;
    assert_eq!(world.given_up(), 0);
    relay.stop_and_drain(None).await;
}

#[tokio::test]
async fn silence_from_a_local_pds_is_no_stall() {
    let (source, world) = (TestRelay::new([]).await, World::new());
    let mut options = options(&source, None);
    options.source_mode = SourceMode::DevPds;
    let mut tuning = Tuning::new(SourceMode::DevPds);
    tuning.stall = Duration::from_millis(20);
    tuning.ingest.socket.ping_interval = Duration::from_millis(20);
    let relay = relay_with(&world, options, tuning);
    start(&relay, &world, Some(1));
    sleep(Duration::from_millis(400)).await;
    assert!(relay.health().connected);
    assert_eq!((source.cursors().len(), world.given_up()), (1, 0));
    relay.stop_and_drain(None).await;
}

#[tokio::test]
async fn a_local_pds_stuck_on_a_bad_frame_is_given_up() {
    let (source, world) = (stuck_after(10).await, World::new());
    let mut options = options(&source, None);
    options.source_mode = SourceMode::DevPds;
    let mut tuning = Tuning::new(SourceMode::DevPds);
    tuning.ingest.replay_delay = Duration::from_millis(20);
    let relay = relay_with(&world, options, tuning);
    start(&relay, &world, Some(9));
    until("giving up", || world.given_up() > 0).await;
    assert_eq!(relay.current_seq(), Some(9));
    assert_eq!(relay.stop_and_drain(None).await.cursor, Some(10));
}

#[tokio::test]
async fn a_local_pds_may_restart_without_new_events() {
    let source = TestRelay::new([stamped(70, minutes_ago(1))]).await;
    let world = World::new();
    let mut options = options(&source, None);
    options.source_mode = SourceMode::DevPds;
    let mut tuning = Tuning::new(SourceMode::DevPds);
    tuning.ingest.reconnect_unit = Duration::from_millis(100);
    let relay = relay_with(&world, options, tuning);
    start(&relay, &world, Some(69));
    let mut last_event = 0;
    for _ in 0..=ERRORS_BEFORE_FAILOVER {
        until("the event", || {
            relay.health().replay.last_accepted_sequence == Some(70)
                && relay.health().last_event_time > last_event
        })
        .await;
        last_event = relay.health().last_event_time;
        source.behave(Manner::HangsUp);
        until("the disconnect", || !relay.health().connected).await;
        source.behave(Manner::Working);
    }
    assert_eq!(world.given_up(), 0);
    relay.stop_and_drain(None).await;
}

#[tokio::test]
async fn the_standby_checkpoint_follows_the_active_relay() {
    // The primary is 30 minutes behind, but its last event claims to be new.
    let primary = TestRelay::new((62..=71).map(|seq| {
        let minutes = if seq == 70 { 0 } else { 30 };
        stamped(seq, minutes_ago(minutes))
    }))
    .await;
    let secondary = TestRelay::new((500..=515).map(|seq| {
        let minutes = if seq <= 507 { 40 } else { 10 };
        stamped(seq, minutes_ago(minutes))
    }))
    .await;
    secondary.live_after(507);
    let world = World::new();
    let mut tuning = tuning();
    tuning.standby = Duration::from_millis(50);
    let relay = relay_with(&world, options(&primary, Some(&secondary)), tuning);
    start(&relay, &world, Some(61));
    until("the standby checkpoint", || {
        world.checkpoint(&secondary).is_some()
    })
    .await;
    // The last position whose next events are all but one from 40 minutes ago.
    assert_eq!(world.checkpoint(&secondary), Some(500));
    assert_eq!(relay.active_service(), primary.url);
    relay.stop_and_drain(None).await;
}

#[tokio::test]
async fn stopping_signals_accepted_work_and_waits_for_it() {
    let (source, world) = (genuine_log().await, World::blocked());
    let relay = relay_with(&world, options(&source, None), tuning());
    start(&relay, &world, Some(9));
    until("the work", || relay.health().active_handlers == 2).await;
    let stop = world.stops.lock().unwrap()[0].clone();
    assert!(!stop.is_cancelled());

    // Intake stops at the call, before anything is awaited.
    let drain = relay.stop_and_drain(None);
    assert!(stop.is_cancelled());
    let second = relay.stop_and_drain(Some(Duration::ZERO));
    source.push(13, fixture::commit(13));
    world.gate.add_permits(10);
    let result = drain.await;
    assert!(!result.forced);
    assert_eq!(second.await, result);
    assert_eq!(world.handled(), [11, 11]);
    until("the socket to close", || source.open() == 0).await;
}

#[tokio::test]
async fn a_forced_drain_is_reported_and_never_restarted() {
    let (source, world) = (genuine_log().await, World::blocked());
    let relay = relay_with(&world, options(&source, None), tuning());
    start(&relay, &world, Some(9));
    until("the work", || relay.health().active_handlers == 2).await;
    let result = relay.stop_and_drain(Some(Duration::from_millis(50))).await;
    assert!(result.forced && result.replay_required);
    assert_eq!((result.remaining_work, result.active_handlers), (2, 2));
    assert_eq!(result.cursor, Some(10));
    start(&relay, &world, Some(10));
    sleep(Duration::from_millis(50)).await;
    assert_eq!(relay.health().lifecycle, Lifecycle::Stopped);
    assert_eq!(source.cursors().len(), 1);
}

#[tokio::test]
async fn a_restart_waits_for_the_drain_and_a_later_stop_cancels_it() {
    let (source, world) = (genuine_log().await, World::blocked());
    let relay = relay_with(&world, options(&source, None), tuning());
    start(&relay, &world, Some(9));
    until("the work", || relay.health().active_handlers == 2).await;

    drop(relay.stop_and_drain(None));
    start(&relay, &world, Some(10));
    drop(relay.stop_and_drain(None));
    world.gate.add_permits(2);
    until("the drain", || {
        relay.health().lifecycle == Lifecycle::Stopped
    })
    .await;
    sleep(Duration::from_millis(50)).await;
    assert_eq!(source.cursors().len(), 1, "the start was cancelled");

    start(&relay, &world, Some(10));
    start(&relay, &world, Some(10));
    until("the restart", || relay.health().active_handlers == 2).await;
    start(&relay, &world, Some(1));
    world.gate.add_permits(2);
    until("new progress", || relay.current_seq() == Some(11)).await;
    assert_eq!(source.cursors(), [Some(9), Some(10)]);
    assert!(!relay.stop_and_drain(None).await.forced);
}

#[tokio::test]
async fn stopping_an_idle_worker_is_immediate() {
    let (source, world) = (TestRelay::new([]).await, World::new());
    let relay = relay_with(&world, options(&source, None), tuning());
    let result = relay.stop_and_drain(Some(Duration::ZERO)).await;
    assert!(!result.forced);
    assert_eq!(result.cursor, None);
}

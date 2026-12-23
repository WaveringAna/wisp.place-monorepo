//! The ingest lifecycle: one active relay, accepted site work, the cursor both
//! agree on, and every reason to change relay or stop.

use std::{
    future::Future,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use futures_util::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use serde::Serialize;
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior, interval_at, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;

use crate::{
    Commit, CursorRead, CursorStore, DrainResult, FailureCallback, Handler, Health, Options,
    Outcome, Replay, SourceMode,
    budget::{RelayBudget, ReplayBudget, ReplayRequest},
    cursor::{Admission, CursorTracker, Reservation},
    ingest::{self, Event, IngestLimits, KeyResolver, Sink},
    progress::{Progress, RelayLabel, iso_time},
    relay_fingerprint,
    scheduler::SiteScheduler,
    seek::{FAILOVER_REWIND_MS, Found, SeekLimits, seek_by_time},
    socket,
};

/// All that is logged of an error, as in the TypeScript service, where it is
/// the error's `name`: messages may quote URLs, credentials or remote data.
const ERROR_KIND: &str = "Error";
pub(crate) const ERRORS_BEFORE_FAILOVER: u32 = 3;
/// Liveness ignores replay age, so a lagging worker is not restarted while it
/// catches up.
const HEALTHY_SILENCE_MS: i64 = 60_000;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Tuning {
    pub ingest: IngestLimits,
    pub seek: SeekLimits,
    pub stall: Duration,
    pub standby: Duration,
    pub status: Duration,
}

impl Tuning {
    pub(crate) fn new(mode: SourceMode) -> Self {
        let mut ingest = IngestLimits::default();
        if mode == SourceMode::DevPds {
            ingest.socket.max_silence = None;
        }
        Self {
            ingest,
            seek: SeekLimits::default(),
            stall: Duration::from_secs(30),
            standby: Duration::from_secs(5 * 60),
            status: Duration::from_secs(60 * 60),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Lifecycle {
    Stopped,
    Running,
    Draining,
}

type Drain = Shared<BoxFuture<'static, DrainResult>>;

pub(crate) struct Engine {
    options: Options,
    tuning: Tuning,
    keys: Arc<dyn KeyResolver>,
    handler: Arc<dyn Handler>,
    cursors: Arc<dyn CursorStore>,
    sites: SiteScheduler,
    /// Never held across an await or a call to the handler or cursor store.
    state: Mutex<State>,
    /// A sequence completed, so a waiting event may have room.
    room: Notify,
}

struct State {
    lifecycle: Lifecycle,
    /// Cancelled when intake stops. Every start gets a new one, so accepted
    /// work keeps the signal it began with.
    stop: CancellationToken,
    active: String,
    /// Moves on before a connection is replaced. Whatever an older connection
    /// still reports is ignored.
    generation: u64,
    connected: bool,
    /// An event waits for room, so silence is ours and not the relay's.
    held_back: bool,
    switching: bool,
    tracker: CursorTracker,
    progress: Progress,
    last_event_ms: i64,
    relays: RelayBudget,
    replays: ReplayBudget,
    replay_pending: bool,
    on_failure: Option<FailureCallback>,
    /// To the driver; `None` unless running.
    signals: Option<mpsc::UnboundedSender<Signal>>,
    driver: Option<JoinHandle<()>>,
    drain: Option<Drain>,
    /// Counts starts and stops, so a start waiting for an earlier drain can
    /// tell it was superseded.
    requests: u64,
}

enum Signal {
    Replay(Duration),
    FailOver { generation: u64 },
}

impl State {
    fn running(&self) -> bool {
        self.lifecycle == Lifecycle::Running
    }

    fn accepts(&self, generation: u64) -> bool {
        self.running() && self.generation == generation
    }

    fn signal(&self, signal: Signal) {
        if let Some(signals) = &self.signals {
            let _ = signals.send(signal);
        }
    }

    /// The callback usually stops this engine, so it runs outside the lock.
    fn give_up(&self) {
        if let Some(callback) = self.on_failure.clone() {
            tokio::spawn(async move { callback() });
        }
    }

    /// Ignore the current connection from here on.
    fn detach(&mut self) {
        self.generation += 1;
        self.connected = false;
        self.held_back = false;
    }

    /// Replay from the last safe sequence, forgetting unfinished ones.
    fn rewind(&mut self) {
        self.detach();
        let (cursor, time) = (
            self.tracker.resumable_cursor(),
            self.tracker.resumable_time_ms(),
        );
        self.tracker.reset(cursor, time);
    }

    fn request_replay(&mut self) {
        if !self.running() || self.replay_pending {
            return;
        }
        match self.replays.request(Instant::now(), rand::random()) {
            ReplayRequest::Retry(attempt) => {
                self.replay_pending = true;
                self.connected = false;
                self.signal(Signal::Replay(attempt.delay));
                tracing::warn!(
                    consecutiveFailures = attempt.consecutive_failures,
                    delayMs = attempt.delay.as_millis() as u64,
                    delayCapMs = attempt.delay_cap.as_millis() as u64,
                    "[Firehose] Durable recovery unavailable; replay reconnect scheduled"
                );
            }
            ReplayRequest::Exhausted {
                consecutive_failures,
            } => {
                tracing::error!(
                    consecutiveFailures = consecutive_failures,
                    "[Firehose] Durable recovery replay failure budget exhausted"
                );
                self.give_up();
            }
            ReplayRequest::Refused => {}
        }
    }
}

impl Engine {
    pub(crate) fn new(
        options: Options,
        tuning: Tuning,
        keys: Arc<dyn KeyResolver>,
        handler: Arc<dyn Handler>,
        cursors: Arc<dyn CursorStore>,
    ) -> Arc<Self> {
        let state = State {
            lifecycle: Lifecycle::Stopped,
            stop: CancellationToken::new(),
            active: options.service.clone(),
            generation: 0,
            connected: false,
            held_back: false,
            switching: false,
            tracker: CursorTracker::new(options.max_pending_events),
            progress: Progress::new(RelayLabel::Primary),
            last_event_ms: now_ms(),
            relays: RelayBudget::default(),
            replays: ReplayBudget::default(),
            replay_pending: false,
            on_failure: None,
            signals: None,
            driver: None,
            drain: None,
            requests: 0,
        };
        Arc::new(Self {
            sites: SiteScheduler::new(options.max_concurrency),
            options,
            tuning,
            keys,
            handler,
            cursors,
            state: Mutex::new(state),
            room: Notify::new(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn label(&self, service: &str) -> RelayLabel {
        if service == self.options.service {
            RelayLabel::Primary
        } else {
            RelayLabel::Secondary
        }
    }

    fn alternate(&self, active: &str) -> Option<&str> {
        let secondary = self.options.secondary.as_deref()?;
        Some(if active == self.options.service {
            secondary
        } else {
            &self.options.service
        })
    }

    // Lifecycle

    pub(crate) fn start(self: &Arc<Self>, cursor: Option<u64>, on_failure: FailureCallback) {
        let mut state = self.state();
        if state.running() {
            tracing::warn!(
                "[Firehose] Start requested while already running; ignoring duplicate request"
            );
            return;
        }
        state.requests += 1;
        let Some(prior) = state.drain.clone() else {
            return self.start_now(&mut state, cursor, on_failure);
        };
        let (engine, request) = (self.clone(), state.requests);
        tokio::spawn(async move {
            let result = prior.await;
            let mut state = engine.state();
            if state.requests != request {
                return;
            }
            if result.forced {
                tracing::error!(
                    remainingWork = result.remaining_work,
                    "[Firehose] Not restarting after a forced drain"
                );
                return;
            }
            engine.start_now(&mut state, cursor, on_failure);
        });
    }

    fn start_now(
        self: &Arc<Self>,
        state: &mut State,
        cursor: Option<u64>,
        on_failure: FailureCallback,
    ) {
        tracing::info!(
            runtime = "rust",
            maxConcurrency = self.options.max_concurrency,
            "[Firehose] Starting"
        );
        if self.options.secondary.is_some() {
            tracing::info!("[Firehose] Secondary relay configured");
        }
        if cursor.is_some() {
            tracing::info!("[Firehose] Resuming from a saved cursor");
        }
        let (signals, inbox) = mpsc::unbounded_channel();
        state.lifecycle = Lifecycle::Running;
        state.stop = CancellationToken::new();
        state.active = self.options.service.clone();
        state.held_back = false;
        state.switching = false;
        state.tracker.reset(cursor, None);
        state.progress = Progress::new(RelayLabel::Primary);
        state.last_event_ms = now_ms();
        state.relays = RelayBudget::default();
        state.replays.clear();
        state.replay_pending = false;
        state.on_failure = Some(on_failure);
        state.signals = Some(signals);
        state.drain = None;
        state.driver = Some(tokio::spawn(self.clone().drive(state.stop.clone(), inbox)));
    }

    /// Stops intake before returning; the future only waits for the drain.
    pub(crate) fn stop_and_drain(self: &Arc<Self>, grace: Option<Duration>) -> Drain {
        let mut state = self.state();
        state.requests += 1;
        if let Some(drain) = &state.drain {
            return drain.clone();
        }
        let grace = grace.unwrap_or(self.options.drain_grace);
        tracing::info!(
            gracePeriodMs = grace.as_millis() as u64,
            "[Firehose] Stopping intake and draining queued work"
        );
        state.lifecycle = Lifecycle::Draining;
        state.stop.cancel();
        state.connected = false;
        state.relays = RelayBudget::default();
        state.signals = None;
        // No more events can arrive, so the last sequence may complete.
        state.tracker.seal();
        let driver = state.driver.take();
        // Spawned, so the drain goes on whether or not anybody waits for it.
        let drain = tokio::spawn(self.clone().drain(grace, driver))
            .map(|result| result.expect("the drain task does not panic"))
            .boxed()
            .shared();
        state.drain = Some(drain.clone());
        drain
    }

    async fn drain(
        self: Arc<Self>,
        grace: Duration,
        driver: Option<JoinHandle<()>>,
    ) -> DrainResult {
        // The connection first: until it is gone it may still schedule work it
        // had already accepted.
        let deadline = Instant::now() + grace;
        let relay_stopped = match driver {
            None => true,
            Some(_) if grace.is_zero() => false,
            Some(driver) => matches!(timeout(grace, driver).await, Ok(Ok(()))),
        };
        let left = deadline.saturating_duration_since(Instant::now());
        let work_done = self.sites.drain(left).await;

        let mut state = self.state();
        state.lifecycle = Lifecycle::Stopped;
        let pending_cursor_events = state.tracker.pending_count();
        let result = DrainResult {
            forced: !work_done || !relay_stopped,
            remaining_work: self.sites.unfinished(),
            active_handlers: self.sites.active(),
            pending_cursor_events,
            replay_required: pending_cursor_events > 0,
            service: state.active.clone(),
            cursor: state.tracker.resumable_cursor(),
        };
        if result.forced {
            tracing::warn!(
                remainingWork = result.remaining_work,
                activeHandlers = result.active_handlers,
                pendingCursorEvents = pending_cursor_events,
                relayDestroyFailed = !relay_stopped,
                "[Firehose] Drain did not complete safely; forced teardown is required"
            );
        } else {
            tracing::info!(
                pendingCursorEvents = pending_cursor_events,
                replayRequired = result.replay_required,
                "[Firehose] Drain complete"
            );
        }
        result
    }

    // The driver: it alone opens and closes connections, so they never overlap

    async fn drive(
        self: Arc<Self>,
        stop: CancellationToken,
        mut signals: mpsc::UnboundedReceiver<Signal>,
    ) {
        let every = |period| {
            let mut ticks = interval_at(Instant::now() + period, period);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            ticks
        };
        let mut stalls = every(self.tuning.stall);
        let mut standbys = every(self.tuning.standby);
        let mut statuses = every(self.tuning.status);
        let mut standby: Option<JoinHandle<()>> = None;
        let mut replay_at: Option<Instant> = None;
        let mut connection = self.connect();
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                Some(signal) = signals.recv() => match signal {
                    Signal::Replay(delay) => replay_at = Some(Instant::now() + delay),
                    // A pending replay reconnects this relay; let it.
                    Signal::FailOver { generation } => {
                        if replay_at.is_none() && self.state().accepts(generation) {
                            self.fail_over(&mut connection, &stop).await;
                        }
                    }
                },
                _ = sleep_until(replay_at.unwrap_or_else(Instant::now)), if replay_at.is_some() => {
                    replay_at = None;
                    self.state().rewind();
                    self.reconnect(&mut connection).await;
                    self.state().replay_pending = false;
                }
                _ = stalls.tick() => {
                    if replay_at.is_none() && self.options.source_mode == SourceMode::Relay {
                        self.check_stall(&mut connection, &stop).await;
                    }
                }
                _ = standbys.tick(), if self.options.secondary.is_some() => {
                    // Overlapping passes share the running one.
                    if standby.as_ref().is_none_or(JoinHandle::is_finished) {
                        standby = Some(tokio::spawn(self.clone().advance_standby(stop.clone())));
                    }
                }
                _ = statuses.tick() => tracing::info!(
                    queueSize = self.sites.unfinished(),
                    activeHandlers = self.sites.active(),
                    pendingCursorEvents = self.state().tracker.pending_count(),
                    "[Firehose] Status check"
                ),
            }
        }
        disconnect(&mut connection).await;
        if let Some(standby) = standby {
            let _ = standby.await;
        }
    }

    fn connect(self: &Arc<Self>) -> Option<JoinHandle<()>> {
        let mut state = self.state();
        if !state.running() {
            return None;
        }
        state.generation += 1;
        let service = state.active.clone();
        tracing::info!(
            relay = self.label(&service).as_str(),
            "[Firehose] Connecting"
        );
        let connection = Connection {
            engine: self.clone(),
            generation: state.generation,
        };
        Some(tokio::spawn(async move {
            let engine = connection.engine.clone();
            ingest::run(&service, &*engine.keys, &connection, &engine.tuning.ingest).await;
        }))
    }

    async fn reconnect(self: &Arc<Self>, connection: &mut Option<JoinHandle<()>>) {
        disconnect(connection).await;
        *connection = self.connect();
    }

    async fn check_stall(
        self: &Arc<Self>,
        connection: &mut Option<JoinHandle<()>>,
        stop: &CancellationToken,
    ) {
        enum Next {
            Reconnect,
            FailOver,
        }
        let next = {
            let mut state = self.state();
            if !state.running()
                || state.held_back
                || now_ms() - state.last_event_ms < self.tuning.stall.as_millis() as i64
            {
                return;
            }
            let relay = self.label(&state.active).as_str();
            if state.relays.record_stall() == 1 {
                tracing::warn!(
                    relay,
                    "[Firehose] Relay stalled; reconnecting from the safe cursor"
                );
                state.rewind();
                state.last_event_ms = now_ms();
                Next::Reconnect
            } else if let Some(alternate) = self.alternate(&state.active)
                && state.relays.take_failover()
            {
                tracing::warn!(
                    from = relay,
                    to = self.label(alternate).as_str(),
                    "[Firehose] Relay remained stalled; failing over"
                );
                Next::FailOver
            } else {
                tracing::error!(
                    relay,
                    "[Firehose] Relay stalled with no recoverable alternate"
                );
                state.give_up();
                return;
            }
        };
        match next {
            Next::Reconnect => self.reconnect(connection).await,
            Next::FailOver => self.fail_over(connection, stop).await,
        }
    }

    async fn fail_over(
        self: &Arc<Self>,
        connection: &mut Option<JoinHandle<()>>,
        stop: &CancellationToken,
    ) {
        let source = self.state().active.clone();
        let Some(target) = self.alternate(&source).map(str::to_owned) else {
            return;
        };
        {
            let mut state = self.state();
            state.detach();
            state.switching = true;
        }
        disconnect(connection).await;
        let switched = self.switch(&source, &target, stop).await;
        self.state().switching = false;
        match switched {
            Ok(()) => *connection = self.connect(),
            Err(_) => {
                tracing::error!(
                    from = self.label(&source).as_str(),
                    to = self.label(&target).as_str(),
                    errorKind = ERROR_KIND,
                    "[Firehose] Relay failover stopped because its checkpoint is uncertain"
                );
                self.state().give_up();
            }
        }
    }

    /// Move to a relay with its own sequence space: only once the old relay's
    /// completed prefix is durable, and only to a position known to be safe.
    async fn switch(&self, source: &str, target: &str, stop: &CancellationToken) -> Result<()> {
        let (source_cursor, source_time) = {
            let state = self.state();
            (
                state.tracker.resumable_cursor(),
                state.tracker.resumable_time_ms(),
            )
        };
        let (cursor, time_ms) = if relay_fingerprint(source) == relay_fingerprint(target) {
            (source_cursor, None)
        } else {
            // A live relay has no completed prefix; saving a made-up one would
            // turn a missing checkpoint into a misleading replay position.
            if let Some(cursor) = source_cursor
                && !self.cursors.save(source.to_owned(), cursor).await
            {
                bail!("Durable relay checkpoint is unavailable");
            }
            self.place(target, source_cursor, source_time, stop).await?
        };

        let mut state = self.state();
        if state.running() {
            state.active = target.to_owned();
            state.progress = Progress::new(self.label(target));
            state.tracker.reset(cursor, time_ms);
            state.last_event_ms = now_ms();
        }
        Ok(())
    }

    /// Where to resume `target`: by time when the source's is known, else from
    /// its own checkpoint, which is as old as its last turn as active relay.
    /// Only a source without a position may be left for the target's live head:
    /// after any other, that would skip events.
    async fn place(
        &self,
        target: &str,
        source_cursor: Option<u64>,
        source_time: Option<i64>,
        stop: &CancellationToken,
    ) -> Result<(Option<u64>, Option<i64>)> {
        let relay = self.label(target).as_str();
        if let Some(source_time) = source_time {
            match self.seek(target, source_time, stop).await {
                Ok(found) => {
                    tracing::info!(
                        relay,
                        cursor = found.cursor,
                        sourceTime = iso_time(source_time),
                        targetTime = iso_time(source_time - FAILOVER_REWIND_MS),
                        resumeTime = iso_time(found.time_ms),
                        probes = found.probes,
                        beyondRetention = found.beyond_retention,
                        "[Firehose] Placed target relay cursor by time"
                    );
                    if found.beyond_retention {
                        tracing::warn!(
                            relay,
                            "[Firehose] Target relay does not retain the failover time; resuming from its oldest event"
                        );
                    }
                    return Ok((Some(found.cursor), Some(found.time_ms)));
                }
                Err(_) => tracing::warn!(
                    relay,
                    errorKind = ERROR_KIND,
                    "[Firehose] Could not place target relay cursor by time; using its stored checkpoint"
                ),
            }
        }
        match self.cursors.read(target.to_owned()).await {
            CursorRead::Found(cursor) => Ok((Some(cursor), None)),
            CursorRead::Missing if source_cursor.is_some() => {
                bail!("Target relay has no checkpoint to continue from")
            }
            CursorRead::Missing => {
                tracing::warn!(
                    relay,
                    "[Firehose] Target relay has no checkpoint; starting live without cross-relay replay"
                );
                Ok((None, None))
            }
            CursorRead::Unavailable => bail!("Durable relay checkpoint is unavailable"),
        }
    }

    async fn seek(
        &self,
        service: &str,
        source_time: i64,
        stop: &CancellationToken,
    ) -> Result<Found> {
        let search = seek_by_time(
            |cursor, limit| socket::probe(service, cursor, limit),
            source_time - FAILOVER_REWIND_MS,
            self.tuning.seek,
        );
        stop.run_until_cancelled(search)
            .await
            .context("Relay probe aborted")?
    }

    /// Keep the inactive relay's checkpoint near the active one's progress, for
    /// a failover that cannot search by time.
    async fn advance_standby(self: Arc<Self>, stop: CancellationToken) {
        let (active, time) = {
            let state = self.state();
            (state.active.clone(), state.tracker.resumable_time_ms())
        };
        let settled = || {
            let state = self.state();
            state.running() && !state.switching && !state.replay_pending && state.active == active
        };
        let (Some(time), Some(standby)) = (time, self.alternate(&active)) else {
            return;
        };
        if !settled() {
            return;
        }
        let relay = self.label(standby).as_str();
        match self.seek(standby, time, &stop).await {
            Ok(found) => {
                if settled() && self.cursors.save(standby.to_owned(), found.cursor).await {
                    tracing::debug!(
                        relay,
                        cursor = found.cursor,
                        "[Firehose] Advanced standby relay checkpoint"
                    );
                }
            }
            Err(_) => tracing::warn!(
                relay,
                errorKind = ERROR_KIND,
                "[Firehose] Could not advance standby relay checkpoint"
            ),
        }
    }

    // Site work

    fn dispatch(
        self: &Arc<Self>,
        commit: Commit,
        reservation: Reservation,
        generation: u64,
        stop: CancellationToken,
    ) {
        if commit.unverified {
            tracing::warn!(
                did = commit.did,
                collection = commit.collection,
                rkey = commit.rkey,
                event = commit.action.as_str(),
                seq = commit.seq,
                "[Firehose] Commit failed proof verification; revalidating from the PDS"
            );
        }
        let site = format!("{}/{}", commit.did, commit.rkey);
        // Called now and polled in turn, so deadlines include the queue.
        let work = self.handler.handle(commit, stop);
        let engine = self.clone();
        let job = async move {
            let result = AssertUnwindSafe(work).catch_unwind().await;
            let result = result.unwrap_or_else(|_| Err(anyhow::anyhow!("Site handler panicked")));
            engine.settle(result, reservation, generation);
        };
        self.sites.schedule(site.into(), job.boxed());
    }

    fn settle(&self, result: Result<Outcome>, reservation: Reservation, generation: u64) {
        let mut state = self.state();
        match result {
            Ok(outcome) => {
                if outcome == Outcome::DurableHandoff {
                    state.replays.clear();
                }
                state.tracker.complete(reservation);
                drop(state);
                self.room.notify_waiters();
            }
            Err(_) => {
                state.tracker.fail(reservation);
                // Replacing the connection already replays this work.
                if state.generation == generation {
                    tracing::error!(
                        errorKind = ERROR_KIND,
                        "[Firehose] Site work requires replay"
                    );
                    state.request_replay();
                }
            }
        }
    }

    // Reporting

    /// The active relay and its cursor, read together: they are only
    /// meaningful as a pair.
    pub(crate) fn checkpoint(&self) -> Option<(String, u64)> {
        let state = self.state();
        Some((state.active.clone(), state.tracker.resumable_cursor()?))
    }

    pub(crate) fn active_service(&self) -> String {
        self.state().active.clone()
    }

    pub(crate) fn health(&self) -> Health {
        let state = self.state();
        let now = now_ms();
        let silence = now - state.last_event_ms;
        let running = state.running();
        let age = state.progress.age(now);
        Health {
            connected: state.connected,
            last_event_time: state.last_event_ms,
            time_since_last_event: silence,
            queue_size: self.sites.unfinished(),
            active_handlers: self.sites.active(),
            pending_cursor_events: state.tracker.pending_count(),
            lifecycle: state.lifecycle,
            draining: state.lifecycle == Lifecycle::Draining,
            consecutive_failures: state.relays.errors(),
            // A restart would not make accepted work any faster.
            healthy: running
                && (state.held_back || state.connected && silence < HEALTHY_SILENCE_MS),
            ready: running && state.connected && age.ready,
            replay: Replay {
                status: age.status,
                replay_age_ms: age.age_ms,
                last_source_event_time: state.progress.source_time_ms.and_then(iso_time),
                last_accepted_sequence: state.progress.sequence,
                relay: state.progress.relay,
                invalid_timestamps: state.progress.invalid_timestamps,
            },
        }
    }
}

/// Close a connection and wait until none of its code can still run.
async fn disconnect(connection: &mut Option<JoinHandle<()>>) {
    if let Some(connection) = connection.take() {
        connection.abort();
        if connection.await.is_err_and(|error| error.is_panic()) {
            tracing::error!("[Firehose] Relay connection panicked");
        }
    }
}

/// One connection's view of the engine.
struct Connection {
    engine: Arc<Engine>,
    generation: u64,
}

impl Sink for Connection {
    fn cursor(&self) -> Option<u64> {
        self.engine.state().tracker.resumable_cursor()
    }

    fn connected(&self) {
        let mut state = self.engine.state();
        if state.accepts(self.generation) {
            state.connected = true;
            let relay = self.engine.label(&state.active).as_str();
            tracing::info!(relay, "[Firehose] Connected");
        }
    }

    fn disconnected(&self) {
        let mut state = self.engine.state();
        if state.accepts(self.generation) && std::mem::take(&mut state.connected) {
            tracing::warn!("[Firehose] Disconnected; relay will reconnect");
        }
    }

    fn failed(&self, kind: ingest::Failure, _: &anyhow::Error) {
        let engine = &self.engine;
        let mut state = engine.state();
        if !state.accepts(self.generation) {
            return;
        }
        let relay = engine.label(&state.active).as_str();
        tracing::error!(relay, errorKind = ERROR_KIND, "[Firehose] Connection error");
        let bad_frame = kind == ingest::Failure::Frame;
        if bad_frame && state.tracker.resumable_cursor().is_none() {
            // Ingest cannot restart from the live head without losing this frame.
            tracing::error!(
                relay,
                "[Firehose] Cannot replay frame without a safe cursor"
            );
            state.give_up();
            return;
        }
        if state.relays.record_error(bad_frame) < ERRORS_BEFORE_FAILOVER {
            return;
        }
        let alternate = engine.alternate(&state.active);
        if let Some(alternate) = alternate
            && state.relays.take_failover()
        {
            tracing::warn!(
                from = relay,
                to = engine.label(alternate).as_str(),
                "[Firehose] Relay failures reached threshold; failing over"
            );
            state.signal(Signal::FailOver {
                generation: self.generation,
            });
            return;
        }
        if alternate.is_some() {
            tracing::error!(relay, "[Firehose] Both configured relays are failing");
        } else {
            tracing::warn!(relay, "[Firehose] Relay failures reached threshold");
        }
        state.give_up();
    }

    /// Waits for room in the bounded cursor queue, which slows intake instead
    /// of queueing work without limit.
    fn deliver(&self, event: Event) -> impl Future<Output = ()> + Send {
        let engine = &self.engine;
        async move {
            let Event { seq, time, commits } = event;
            let time_ms = time.as_deref().and_then(crate::progress::parse_time);
            let (reservation, stop) = loop {
                let room = engine.room.notified();
                {
                    let mut state = engine.state();
                    if !state.accepts(self.generation) {
                        return;
                    }
                    match state.tracker.admit(seq, time_ms, commits.len() as u32) {
                        Admission::Ignored => return,
                        Admission::Full => state.held_back = true,
                        Admission::Reserved(reservation) => {
                            state.observe(seq, time.as_deref(), engine.options.source_mode);
                            break (reservation, state.stop.clone());
                        }
                    }
                }
                room.await;
            };
            for commit in commits {
                engine.dispatch(commit, reservation, self.generation, stop.clone());
            }
        }
    }
}

impl State {
    fn observe(&mut self, seq: u64, time: Option<&str>, mode: SourceMode) {
        let now = now_ms();
        self.last_event_ms = now;
        self.held_back = false;
        match mode {
            SourceMode::Relay => self.relays.record_event(self.progress.relay, seq),
            SourceMode::DevPds => self.relays.record_quiet_event(self.progress.relay, seq),
        }
        if let Some(age_ms) = self.progress.observe(seq, time, now) {
            tracing::warn!(
                relay = self.progress.relay.as_str(),
                sourceTime = self.progress.source_time_ms.and_then(iso_time),
                replayAgeMs = age_ms,
                "[Firehose] Relay is replaying events older than the readiness threshold"
            );
        }
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

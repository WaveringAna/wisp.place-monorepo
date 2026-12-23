//! The worker process: who may consume the firehose, and the order in which it stops.

use std::{
    future::pending,
    panic::AssertUnwindSafe,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Result, anyhow};
use futures_util::{FutureExt, future::BoxFuture};
use serde::Serialize;
use tokio::{sync::watch, task::JoinHandle, time::timeout};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{error, info, warn};
use wisp_relay::{DrainResult, FailureCallback, Relay};
use wisp_repair::{StopResult, Worker, WorkerState};

use crate::{
    checkpoint::Checkpointer,
    config::Config,
    cursor::DurableCursors,
    error_kind,
    health::{HealthServer, Ingest, Revalidation},
    ipc::SupervisorState,
    leader::{LeaderWork, Lease, RedisLease, Term, run_election},
    supervisor::{SupervisorClient, ensure_signallable_worker_pid},
};

/// Firehose intake.
pub trait Intake: Send + Sync + 'static {
    fn start(&self, cursor: Option<u64>, on_failure: FailureCallback);
    /// Stops intake before returning; the future resolves once accepted work drained.
    fn stop(&self) -> BoxFuture<'static, DrainResult>;
    fn checkpoint(&self) -> Option<(String, u64)>;
    fn health(&self) -> wisp_relay::Health;
}

impl Intake for Relay {
    fn start(&self, cursor: Option<u64>, on_failure: FailureCallback) {
        Relay::start(self, cursor, on_failure);
    }

    fn stop(&self) -> BoxFuture<'static, DrainResult> {
        self.stop_and_drain(None).boxed()
    }

    fn checkpoint(&self) -> Option<(String, u64)> {
        Relay::checkpoint(self)
    }

    fn health(&self) -> wisp_relay::Health {
        Relay::health(self)
    }
}

/// The revalidation worker, which only the active instance runs.
pub trait Revalidator: Send + Sync + 'static {
    fn start(&self);
    fn stop(&self, grace: Duration) -> BoxFuture<'static, StopResult>;
    fn state(&self) -> WorkerState;
}

impl Revalidator for Worker {
    fn start(&self) {
        Worker::start(self);
    }

    fn stop(&self, grace: Duration) -> BoxFuture<'static, StopResult> {
        let worker = self.clone();
        async move { Worker::stop(&worker, grace).await }.boxed()
    }

    fn state(&self) -> WorkerState {
        Worker::state(self)
    }
}

/// What allows this process to consume the firehose.
pub enum Authority {
    /// A single instance needs no authority and keeps no checkpoint.
    Standalone,
    Election(Box<RedisLease>),
    Supervisor,
}

pub type Backfill = Box<dyn FnOnce(CancellationToken) -> BoxFuture<'static, Result<()>> + Send>;
/// Closes connections that no work uses any more.
pub type Close = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;

pub struct Parts {
    pub config: Config,
    pub intake: Arc<dyn Intake>,
    pub revalidator: Arc<dyn Revalidator>,
    pub cursors: DurableCursors,
    pub authority: Authority,
    pub backfill: Option<Backfill>,
    pub close: Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Starting,
    Running,
    Draining,
}

#[derive(Clone)]
struct Service(Arc<Inner>);

struct Inner {
    config: Config,
    intake: Arc<dyn Intake>,
    revalidator: Arc<dyn Revalidator>,
    checkpointer: Checkpointer,
    cursors: DurableCursors,
    authority: Authority,
    supervisor: OnceLock<SupervisorClient>,
    /// Held while protected work starts, so that a shutdown sees either all or none of it.
    phase: Mutex<Phase>,
    /// Cancelled once intake first started.
    intake_started: CancellationToken,
    shutdown_reason: watch::Sender<Option<&'static str>>,
    election_stop: CancellationToken,
    election: Mutex<Option<JoinHandle<Result<()>>>>,
    backfill_stop: CancellationToken,
    backfill: TaskTracker,
    /// Set before the backfill task ends, unless shutdown had already cancelled it.
    backfill_failed: AtomicBool,
}

/// Runs the worker until `signal` resolves or it cannot continue. Returns the exit code.
pub async fn run_service(parts: Parts, signal: impl Future<Output = &'static str>) -> i32 {
    let Parts {
        config,
        intake,
        revalidator,
        cursors,
        authority,
        backfill,
        close,
    } = parts;
    let service = Service(Arc::new(Inner {
        checkpointer: Checkpointer::new(intake.clone(), Arc::new(cursors.clone())),
        config,
        intake,
        revalidator,
        cursors,
        authority,
        supervisor: OnceLock::new(),
        phase: Mutex::new(Phase::Starting),
        intake_started: CancellationToken::new(),
        shutdown_reason: watch::Sender::new(None),
        election_stop: CancellationToken::new(),
        election: Mutex::default(),
        backfill_stop: CancellationToken::new(),
        backfill: TaskTracker::new(),
        backfill_failed: AtomicBool::new(false),
    }));

    info!("Mode: {}", service.0.config.mode());
    let port = service.0.config.health_port;
    let reporter = service.clone();
    let health = match HealthServer::bind(port, move || reporter.report()).await {
        Ok(health) => health,
        Err(error) => {
            error!(errorKind = %error.kind(), "Fatal startup error");
            return 1;
        }
    };
    info!(port, "Health server listening");

    let work = async {
        match service.start(backfill).await {
            Ok(()) => pending().await,
            Err(error) => error,
        }
    };
    let reason = tokio::select! {
        reason = signal => reason,
        reason = service.shutdown_requested() => reason,
        error = work => {
            error!(errorKind = %error, "Fatal startup error");
            return 1;
        }
    };
    service.shutdown(reason, health, close).await
}

impl Service {
    fn phase(&self) -> std::sync::MutexGuard<'_, Phase> {
        self.0.phase.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn request_shutdown(&self, reason: &'static str) {
        self.0.shutdown_reason.send_if_modified(|current| {
            let is_first = current.is_none();
            if is_first {
                *current = Some(reason);
            }
            is_first
        });
    }

    async fn shutdown_requested(&self) -> &'static str {
        let mut reason = self.0.shutdown_reason.subscribe();
        let requested = reason.wait_for(Option::is_some).await;
        requested
            .ok()
            .and_then(|reason| *reason)
            .expect("the sender outlives this borrow and a reason was set")
    }

    /// Obtains authority, starts intake and then the backfill, if any. Fails only before intake
    /// started; a later failure requests a shutdown.
    async fn start(&self, backfill: Option<Backfill>) -> Result<()> {
        match &self.0.authority {
            Authority::Standalone => {
                let service = self.clone();
                self.start_protected(
                    None,
                    Arc::new(move || {
                        warn!("[Firehose] Failure threshold reached; draining service");
                        let service = service.clone();
                        tokio::spawn(async move {
                            if service.0.intake.stop().await.forced {
                                service.request_shutdown("firehose drain grace period expired");
                            }
                        });
                    }),
                    || true,
                );
            }
            Authority::Election(lease) => self.spawn_election(RedisLease::clone(lease)),
            Authority::Supervisor => self.start_supervised().await?,
        }

        // A standby must not backfill before it leads.
        self.0.intake_started.cancelled().await;
        if let Some(backfill) = backfill {
            info!("Running backfill after firehose intake started");
            let service = self.clone();
            let stop = self.0.backfill_stop.clone();
            self.0.backfill.spawn(async move {
                let result = AssertUnwindSafe(async { backfill(stop.clone()).await })
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| Err(anyhow!("Backfill panicked")));
                if stop.is_cancelled() {
                    return;
                }
                match result {
                    Ok(()) => info!("Backfill complete; continuing firehose consumption"),
                    Err(error) => {
                        error!(errorKind = %error_kind(&error), "Fatal backfill error");
                        service.0.backfill_failed.store(true, Ordering::SeqCst);
                        service.request_shutdown("backfill failure");
                    }
                }
            });
        }
        Ok(())
    }

    async fn start_supervised(&self) -> Result<()> {
        ensure_signallable_worker_pid(std::process::id())?;
        let path = self.0.config.leader.supervisor_path.as_deref();
        let started = SupervisorClient::start(path).await?;
        let supervisor = self.0.supervisor.get_or_init(|| started);

        let service = self.clone();
        tokio::spawn(async move {
            if let Some(supervisor) = service.0.supervisor.get() {
                let error = supervisor.failed().await;
                error!(errorKind = %error, "[Supervisor] Leadership supervisor failed");
                service.request_shutdown("leadership supervisor failure");
            }
        });

        let Ok(acquired) = supervisor.wait_for_acquired().await else {
            // Reported by the task above, which also starts the shutdown.
            return pending().await;
        };
        info!(
            epoch = acquired.epoch,
            "[Supervisor] Acquired firehose authority"
        );
        let cursor = self
            .0
            .cursors
            .startup_cursor(&self.0.config.firehose_service)
            .await;
        let cursor = match cursor {
            Ok(cursor) => cursor,
            Err(error) => {
                error!(errorKind = %error, "[Supervisor] Durable cursor read failed");
                self.request_shutdown("durable cursor read failed");
                return pending().await;
            }
        };
        let service = self.clone();
        self.start_protected(
            cursor,
            Arc::new(move || {
                warn!("[Supervisor] Firehose failure threshold reached; draining before release");
                service.request_shutdown("firehose failure threshold reached");
            }),
            || true,
        );
        info!(
            epoch = acquired.epoch,
            "[Supervisor] Protected worker started"
        );
        Ok(())
    }

    fn spawn_election(&self, lease: RedisLease) {
        info!(
            "In-process leader election enabled; waiting for leadership before starting firehose"
        );
        let service = self.clone();
        let election = tokio::spawn(async move {
            let config = &service.0.config.leader;
            let result = run_election(&lease, &service, config, &service.0.election_stop).await;
            if let Err(error) = &result {
                error!(errorKind = %error, "[Leader] Election loop fatal error");
                service.request_shutdown("leader election fatal error");
            }
            result
        });
        *self
            .0
            .election
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(election);
    }

    /// Starts everything that authority protects, unless a shutdown began or the authority ended.
    fn start_protected(
        &self,
        cursor: Option<u64>,
        on_failure: FailureCallback,
        is_active: impl Fn() -> bool,
    ) {
        let mut phase = self.phase();
        if *phase == Phase::Draining || !is_active() {
            return;
        }
        self.0.revalidator.start();
        let leader = &self.0.config.leader;
        if leader.has_authority() {
            self.0.checkpointer.start(leader.cursor_save_interval);
        }
        self.0.intake.start(cursor, on_failure);
        *phase = Phase::Running;
        self.0.intake_started.cancel();
    }

    /// Stops in the order that keeps every accepted event either applied or replayable: intake,
    /// accepted work, final checkpoint, authority, and only then shared connections.
    async fn shutdown(&self, reason: &str, health: HealthServer, close: Close) -> i32 {
        *self.phase() = Phase::Draining;
        info!("Received {reason}; stopping intake and draining work");
        health.stop();
        let inner = &self.0;
        let grace = inner.config.drain_grace;

        inner.backfill_stop.cancel();
        inner.backfill.close();
        let (drain, backfill, ()) = tokio::join!(
            inner.intake.stop(),
            timeout(grace, inner.backfill.wait()),
            inner.checkpointer.stop(),
        );
        // Its callbacks must not touch shared dependencies once authority is handed off.
        let revalidation = inner.revalidator.stop(grace).await;
        let has_authority = inner.config.leader.has_authority();
        let final_cursor_saved = !has_authority || inner.checkpointer.save().await;

        inner.election_stop.cancel();
        let election = inner
            .election
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(election) = election
            && let Err(error) = election.await.map_err(anyhow::Error::from).flatten()
        {
            error!(errorKind = %error, "[Leader] Election loop stopped with an error");
        }

        if drain.forced || backfill.is_err() || !revalidation.stopped || !final_cursor_saved {
            // Work may still use shared dependencies. Exiting ends it, and only then do the
            // supervisor's end of file or the lease's expiry hand authority over.
            error!(
                remainingWork = drain.remaining_work,
                activeHandlers = drain.active_handlers,
                pendingCursorEvents = drain.pending_cursor_events,
                backfillDrained = backfill.is_ok(),
                revalidationWorkerDrained = revalidation.stopped,
                finalCursorSaved = final_cursor_saved,
                "[Shutdown] Work drain or final cursor save did not complete safely; terminating without closing shared dependencies"
            );
            return 1;
        }

        let released = self.release_authority(grace).await;
        if let Err(error) = &released {
            error!(errorKind = %error, "[Supervisor] Release acknowledgement failed");
        }
        health.closed().await;
        close().await;
        info!("Shutdown complete");
        i32::from(released.is_err() || inner.backfill_failed.load(Ordering::SeqCst))
    }

    async fn release_authority(&self, grace: Duration) -> Result<()> {
        if let Authority::Election(lease) = &self.0.authority {
            lease.release().await;
        }
        if let Some(supervisor) = self.0.supervisor.get() {
            timeout(grace, supervisor.release()).await.map_err(|_| {
                anyhow!("Leadership supervisor release acknowledgement timed out")
            })??;
        }
        Ok(())
    }

    fn report(&self) -> (bool, HealthReport) {
        let inner = &self.0;
        let config = &inner.config;
        let phase = *self.phase();
        let firehose = inner.intake.health();
        let state = inner.revalidator.state();
        let leadership = config
            .leader
            .supervised
            .then(|| self.leadership(phase == Phase::Draining));

        let state_is = |state| leadership.as_ref().is_some_and(|l| l.state == state);
        let is_standby = state_is(LeadershipState::Standby);
        let worker_expected = leadership.is_none() || state_is(LeadershipState::Acquired);
        let configured = config.redis_url.is_some();
        let revalidation = Revalidation::resolve(worker_expected, configured, &state);
        let ingest = Ingest {
            draining: phase == Phase::Draining || firehose.draining,
            is_healthy_standby: is_standby,
            worker_expected,
            firehose_healthy: firehose.healthy,
            firehose_ready: firehose.ready,
            revalidation,
        };
        let (healthy, ready) = (ingest.is_healthy(), ingest.is_ready());

        let lifecycle = if ingest.draining {
            Phase::Draining
        } else if is_standby {
            Phase::Running
        } else {
            phase
        };
        let report = HealthReport {
            status: if healthy { "healthy" } else { "degraded" },
            lifecycle,
            ready,
            readiness: if ready {
                "ready"
            } else if is_standby {
                "standby"
            } else {
                "not-ready"
            },
            mode: config.mode(),
            firehose,
            revalidation: RevalidationReport {
                enabled: configured && worker_expected,
                configured,
                healthy: revalidation.live,
                ready: revalidation.ready,
                reconnecting: revalidation.reconnecting,
                state,
            },
            leader: match &inner.authority {
                Authority::Election(lease) => Some(Leader {
                    instance_id: lease.instance_id().to_owned(),
                }),
                _ => None,
            },
            leadership,
        };
        (healthy, report)
    }

    fn leadership(&self, draining: bool) -> Leadership {
        let status = self.0.supervisor.get().and_then(SupervisorClient::status);
        let state = match status.as_ref().map(|status| status.state) {
            Some(SupervisorState::Released) => LeadershipState::Released,
            Some(SupervisorState::Fatal) => LeadershipState::Fatal,
            _ if draining => LeadershipState::Releasing,
            Some(SupervisorState::Standby) => LeadershipState::Standby,
            Some(SupervisorState::Acquired) => LeadershipState::Acquired,
            Some(SupervisorState::Releasing) => LeadershipState::Releasing,
            None => LeadershipState::Starting,
        };
        Leadership {
            state,
            epoch: status.as_ref().and_then(|status| status.epoch),
            supervisor_pid: status.map(|status| status.pid),
        }
    }
}

impl LeaderWork for Service {
    async fn start(&self, cursor: Option<u64>, term: Term) -> Result<()> {
        let failed = term.clone();
        self.start_protected(
            cursor,
            Arc::new(move || {
                warn!(
                    "[Leader] Firehose failure threshold reached; requesting drain-aware step-down"
                );
                failed.step_down();
            }),
            || term.is_active(),
        );
        Ok(())
    }

    async fn stop(&self) -> bool {
        let inner = &self.0;
        let drain = inner.intake.stop().await;
        let revalidation = inner.revalidator.stop(inner.config.drain_grace).await;
        inner.checkpointer.stop().await;
        if drain.forced || revalidation.forced {
            // Handlers may still use shared dependencies, so this process has to end.
            self.request_shutdown("firehose drain grace period expired");
            return false;
        }
        inner.checkpointer.save().await
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthReport {
    status: &'static str,
    lifecycle: Phase,
    ready: bool,
    readiness: &'static str,
    mode: &'static str,
    firehose: wisp_relay::Health,
    revalidation: RevalidationReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    leader: Option<Leader>,
    #[serde(skip_serializing_if = "Option::is_none")]
    leadership: Option<Leadership>,
}

#[derive(Serialize)]
struct RevalidationReport {
    enabled: bool,
    configured: bool,
    healthy: bool,
    ready: bool,
    reconnecting: bool,
    #[serde(flatten)]
    state: WorkerState,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Leader {
    instance_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Leadership {
    state: LeadershipState,
    #[serde(skip_serializing_if = "Option::is_none")]
    epoch: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    supervisor_pid: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum LeadershipState {
    Starting,
    Standby,
    Acquired,
    Releasing,
    Released,
    Fatal,
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
        sync::Notify,
    };
    use wisp_relay::{Health, Lifecycle, RelayLabel, Replay, ReplayStatus};
    use wisp_runtime::Env;

    use super::*;
    use crate::bounded_redis::BoundedRedis;

    #[derive(Default)]
    struct Fake {
        log: Mutex<Vec<&'static str>>,
        drain_is_forced: AtomicBool,
        worker_is_stuck: AtomicBool,
        started: Notify,
        on_failure: Mutex<Option<FailureCallback>>,
    }

    impl Fake {
        fn record(&self, event: &'static str) {
            self.log.lock().unwrap().push(event);
        }

        fn log(&self) -> Vec<&'static str> {
            self.log.lock().unwrap().clone()
        }
    }

    struct FakeIntake(Arc<Fake>);

    impl Intake for FakeIntake {
        fn start(&self, cursor: Option<u64>, on_failure: FailureCallback) {
            assert_eq!(cursor, None);
            self.0.record("intake started");
            *self.0.on_failure.lock().unwrap() = Some(on_failure);
            self.0.started.notify_one();
        }

        fn stop(&self) -> BoxFuture<'static, DrainResult> {
            self.0.record("intake stopped");
            let forced = self.0.drain_is_forced.load(Ordering::SeqCst);
            async move {
                DrainResult {
                    forced,
                    remaining_work: 0,
                    active_handlers: 0,
                    pending_cursor_events: 0,
                    replay_required: false,
                    service: String::new(),
                    cursor: None,
                }
            }
            .boxed()
        }

        fn checkpoint(&self) -> Option<(String, u64)> {
            Some(("wss://relay".into(), 7))
        }

        fn health(&self) -> Health {
            Health {
                connected: true,
                last_event_time: 0,
                time_since_last_event: 0,
                queue_size: 0,
                active_handlers: 0,
                pending_cursor_events: 0,
                lifecycle: Lifecycle::Running,
                draining: false,
                consecutive_failures: 0,
                healthy: true,
                ready: true,
                replay: Replay {
                    status: ReplayStatus::CaughtUp,
                    replay_age_ms: Some(0),
                    last_source_event_time: None,
                    last_accepted_sequence: Some(7),
                    relay: RelayLabel::Primary,
                    invalid_timestamps: 0,
                },
            }
        }
    }

    struct FakeRevalidator(Arc<Fake>);

    impl Revalidator for FakeRevalidator {
        fn start(&self) {
            self.0.record("revalidator started");
        }

        fn stop(&self, _: Duration) -> BoxFuture<'static, StopResult> {
            self.0.record("revalidator stopped");
            let forced = self.0.worker_is_stuck.load(Ordering::SeqCst);
            async move {
                StopResult {
                    stopped: !forced,
                    forced,
                }
            }
            .boxed()
        }

        fn state(&self) -> WorkerState {
            WorkerState {
                running: true,
                has_redis_client: true,
                has_loop: true,
            }
        }
    }

    fn free_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    fn parts(fake: &Arc<Fake>, vars: &[(&str, &str)], backfill: Option<Backfill>) -> Parts {
        let env: Env = vars
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let mut config = Config::resolve(&env, &[]).unwrap();
        if !env.contains_key("HEALTH_PORT") {
            // The system assigns a port at bind, so that parallel tests cannot take it first.
            config.health_port = 0;
        }
        let closing = fake.clone();
        Parts {
            intake: Arc::new(FakeIntake(fake.clone())),
            revalidator: Arc::new(FakeRevalidator(fake.clone())),
            cursors: DurableCursors::new(&config, None),
            authority: if config.leader.supervised {
                Authority::Supervisor
            } else {
                Authority::Standalone
            },
            config,
            backfill,
            close: Box::new(move || async move { closing.record("connections closed") }.boxed()),
        }
    }

    async fn after_start(fake: &Fake) -> &'static str {
        fake.started.notified().await;
        "SIGTERM"
    }

    #[tokio::test]
    async fn stops_intake_before_its_worker_and_closes_connections_last() {
        let fake = Arc::<Fake>::default();
        let code = run_service(parts(&fake, &[], None), after_start(&fake)).await;
        assert_eq!(code, 0);
        assert_eq!(
            fake.log(),
            [
                "revalidator started",
                "intake started",
                "intake stopped",
                "revalidator stopped",
                "connections closed"
            ]
        );
    }

    #[tokio::test]
    async fn unsettled_work_exits_nonzero_without_closing_its_connections() {
        for (drain_is_forced, worker_is_stuck) in [(true, false), (false, true)] {
            let fake = Arc::new(Fake {
                drain_is_forced: drain_is_forced.into(),
                worker_is_stuck: worker_is_stuck.into(),
                ..Fake::default()
            });
            let code = run_service(parts(&fake, &[], None), after_start(&fake)).await;
            assert_eq!(code, 1);
            assert!(!fake.log().contains(&"connections closed"));
        }
    }

    #[tokio::test]
    async fn shutdown_waits_for_a_cancelled_backfill_but_only_for_the_grace_period() {
        for (vars, settles, expected) in [
            (&[][..], true, 0),
            (&[("FIREHOSE_DRAIN_GRACE_MS", "50")], false, 1),
        ] {
            let fake = Arc::<Fake>::default();
            let begun = Arc::new(Notify::new());
            let (running, record) = (begun.clone(), fake.clone());
            let backfill: Backfill = Box::new(move |cancel| {
                async move {
                    running.notify_one();
                    cancel.cancelled().await;
                    if !settles {
                        pending::<()>().await;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    record.record("backfill settled");
                    Ok(())
                }
                .boxed()
            });
            let signal = async {
                begun.notified().await;
                "SIGTERM"
            };
            let code = run_service(parts(&fake, vars, Some(backfill)), signal).await;
            assert_eq!(code, expected);
            assert_eq!(fake.log().contains(&"backfill settled"), settles);
            assert_eq!(fake.log().contains(&"connections closed"), settles);
        }
    }

    /// A Redis that answers each cursor save with `reply` and records it.
    async fn recording_redis(fake: &Arc<Fake>, reply: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        let fake = fake.clone();
        tokio::spawn(async move {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            while let Some(count) = read_length(&mut stream).await {
                let mut command = Vec::new();
                for _ in 0..count {
                    let mut argument = vec![0; read_length(&mut stream).await.unwrap() + 2];
                    stream.read_exact(&mut argument).await.unwrap();
                    command.push(argument);
                }
                let answer = if command[0] == b"EVAL\r\n" {
                    assert_eq!(command.last().unwrap(), b"7\r\n");
                    fake.record("cursor sent");
                    reply
                } else {
                    "+OK\r\n"
                };
                stream.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        url
    }

    /// Reads a `*<count>` or `$<length>` line, or `None` once the client disconnected.
    async fn read_length(stream: &mut BufReader<TcpStream>) -> Option<usize> {
        let mut line = String::new();
        stream.read_line(&mut line).await.ok()?;
        line.get(1..)?.trim_end().parse().ok()
    }

    /// Parts that checkpoint to `redis_url`, as an elected or supervised worker does.
    fn checkpointed_parts(fake: &Arc<Fake>, redis_url: &str, backfill: Backfill) -> Parts {
        let vars = [
            ("LEADER_ELECTION", "true"),
            ("LEADERSHIP_SUPERVISOR_ENABLED", "false"),
            ("REDIS_URL", redis_url),
        ];
        let mut parts = parts(fake, &vars, Some(backfill));
        let redis = BoundedRedis::new(redis_url, Duration::from_secs(2)).unwrap();
        parts.cursors = DurableCursors::new(&parts.config, Some(redis));
        parts
    }

    fn failing_backfill() -> Backfill {
        Box::new(|_| async { Err(anyhow!("hydrant is unreachable")) }.boxed())
    }

    #[tokio::test]
    async fn a_failed_backfill_drains_and_checkpoints_before_exiting_nonzero() {
        let panicking: Backfill = Box::new(|_| async { panic!("backfill bug") }.boxed());
        let panicking_at_once: Backfill = Box::new(|_| panic!("backfill bug"));
        for backfill in [failing_backfill(), panicking, panicking_at_once] {
            let fake = Arc::<Fake>::default();
            let redis = recording_redis(&fake, ":1\r\n").await;
            let parts = checkpointed_parts(&fake, &redis, backfill);
            assert_eq!(run_service(parts, pending()).await, 1);
            assert_eq!(
                fake.log(),
                [
                    "revalidator started",
                    "intake started",
                    "intake stopped",
                    "revalidator stopped",
                    "cursor sent",
                    "connections closed"
                ]
            );
        }
    }

    #[tokio::test]
    async fn a_failed_backfill_keeps_connections_open_when_shutdown_is_unsafe() {
        for (drain_is_forced, worker_is_stuck, reply) in [
            (true, false, ":1\r\n"),
            (false, true, ":1\r\n"),
            (false, false, "-ERR read only\r\n"),
        ] {
            let fake = Arc::new(Fake {
                drain_is_forced: drain_is_forced.into(),
                worker_is_stuck: worker_is_stuck.into(),
                ..Fake::default()
            });
            let redis = recording_redis(&fake, reply).await;
            let parts = checkpointed_parts(&fake, &redis, failing_backfill());
            assert_eq!(run_service(parts, pending()).await, 1);
            assert!(fake.log().contains(&"cursor sent"));
            assert!(!fake.log().contains(&"connections closed"));
        }
    }

    #[tokio::test]
    async fn a_signal_hides_only_backfill_errors_that_follow_it() {
        for (fails_first, expected) in [(true, 1), (false, 0)] {
            let fake = Arc::<Fake>::default();
            let signalled = Arc::new(Notify::new());
            let send_signal = signalled.clone();
            let backfill: Backfill = Box::new(move |cancel| {
                async move {
                    // Without a yield, the signal is seen only after the failure below.
                    send_signal.notify_one();
                    if !fails_first {
                        cancel.cancelled().await;
                    }
                    Err(anyhow!("backfill interrupted"))
                }
                .boxed()
            });
            let signal = async {
                signalled.notified().await;
                "SIGTERM"
            };
            let code = run_service(parts(&fake, &[], Some(backfill)), signal).await;
            assert_eq!(code, expected);
            assert_eq!(
                fake.log(),
                [
                    "revalidator started",
                    "intake started",
                    "intake stopped",
                    "revalidator stopped",
                    "connections closed"
                ]
            );
        }
    }

    #[tokio::test]
    async fn a_completed_backfill_leaves_intake_running_until_a_signal() {
        let fake = Arc::<Fake>::default();
        let finished = fake.clone();
        let backfill: Backfill = Box::new(move |_| {
            async move {
                finished.record("backfill finished");
                Ok(())
            }
            .boxed()
        });
        let signal = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                fake.log(),
                ["revalidator started", "intake started", "backfill finished"]
            );
            "SIGTERM"
        };
        let code = run_service(parts(&fake, &[], Some(backfill)), signal).await;
        assert_eq!(code, 0);
        assert!(fake.log().contains(&"connections closed"));
    }

    #[tokio::test]
    async fn a_standalone_relay_failure_drains_and_stays_up_unless_the_drain_is_forced() {
        let fake = Arc::<Fake>::default();
        fake.drain_is_forced.store(true, Ordering::SeqCst);
        let failing = fake.clone();
        tokio::spawn(async move {
            failing.started.notified().await;
            let on_failure = failing.on_failure.lock().unwrap().clone().unwrap();
            on_failure();
        });
        assert_eq!(run_service(parts(&fake, &[], None), pending()).await, 1);
    }

    #[tokio::test]
    async fn an_occupied_health_port_is_fatal() {
        let listener = std::net::TcpListener::bind("[::]:0")
            .or_else(|_| std::net::TcpListener::bind("0.0.0.0:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let fake = Arc::<Fake>::default();
        let parts = parts(&fake, &[("HEALTH_PORT", &port)], None);
        assert_eq!(run_service(parts, pending()).await, 1);
        assert!(fake.log().is_empty());
    }

    #[tokio::test]
    async fn a_missing_supervisor_never_starts_protected_work() {
        let fake = Arc::<Fake>::default();
        let vars = [
            ("LEADERSHIP_SUPERVISOR_ENABLED", "true"),
            ("FIREHOSE_SUPERVISOR_PATH", "/nonexistent/supervisor"),
        ];
        assert_eq!(run_service(parts(&fake, &vars, None), pending()).await, 1);
        assert!(fake.log().is_empty());
    }

    async fn get(port: u16, path: &str) -> (u16, String) {
        let response = reqwest::get(format!("http://127.0.0.1:{port}{path}"))
            .await
            .unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    }

    #[tokio::test]
    async fn health_keeps_the_typescript_payload() {
        wisp_runtime::init();
        let fake = Arc::<Fake>::default();
        let port = free_port();
        let vars = [
            ("HEALTH_PORT", port.to_string()),
            ("REDIS_URL", "redis://localhost".into()),
        ];
        let vars = vars.each_ref().map(|(name, value)| (*name, value.as_str()));
        let checks = async {
            fake.started.notified().await;
            let (status, body) = get(port, "/health").await;
            assert_eq!(status, 200);
            let mut body: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["firehose"]["replay"]["status"], "caught-up");
            body["firehose"] = serde_json::Value::Null;
            assert_eq!(
                body,
                serde_json::json!({
                    "status": "healthy",
                    "lifecycle": "running",
                    "ready": true,
                    "readiness": "ready",
                    "mode": "firehose",
                    "firehose": null,
                    "revalidation": {
                        "enabled": true,
                        "configured": true,
                        "healthy": true,
                        "ready": true,
                        "reconnecting": false,
                        "running": true,
                        "hasRedisClient": true,
                        "hasLoop": true
                    }
                })
            );
            assert_eq!(get(port, "/").await, (404, "404 Not Found".into()));
            "SIGTERM"
        };
        assert_eq!(run_service(parts(&fake, &vars, None), checks).await, 0);
    }
}

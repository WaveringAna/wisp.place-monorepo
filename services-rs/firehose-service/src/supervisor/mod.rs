//! The leadership supervisor: a separate process that owns the authority to consume the firehose.
//!
//! It holds a Redis lease and then a Postgres advisory lock on behalf of the worker. Because it
//! shares no runtime with the worker, a stalled worker cannot stop it from noticing a lost lock.
//! Its fatal path kills the worker before either authority is released, so a worker can never write
//! after another instance took over.

mod authority;
mod client;
mod config;

use std::{future::Future, time::Duration};

use anyhow::{Context, Result, anyhow, bail, ensure};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc::{self, UnboundedReceiver, UnboundedSender},
    time::{sleep, timeout},
};
use wisp_runtime::Env;

pub use authority::AdvisorySession;
pub use client::SupervisorClient;
pub use config::{SupervisorConfig, advisory_lock_id, ensure_signallable_worker_pid};

use crate::{
    ipc::{
        FrameOutput, FrameReader, SupervisorCommand, SupervisorState, SupervisorStatus,
        kill_worker, pid_option,
    },
    watchdog::WatchdogProcess,
};

pub trait RedisLease {
    /// The new epoch, or `None` while another candidate holds the lease.
    fn acquire(&mut self) -> impl Future<Output = Result<Option<i64>>>;
    fn renew(&mut self) -> impl Future<Output = Result<bool>>;
    fn release(&mut self) -> impl Future<Output = Result<bool>>;
    fn close(&mut self) -> impl Future<Output = ()>;
}

pub trait PrimarySession {
    /// Takes the session lock, but only on a writable primary.
    fn acquire(&mut self) -> impl Future<Output = Result<bool>>;
    /// Whether the same backend, role, primary state and lock still hold.
    fn verify(&mut self) -> impl Future<Output = Result<bool>>;
    fn release(&mut self) -> impl Future<Output = Result<()>>;
    /// Drops an uncertain session so that a partially acquired lock cannot survive.
    fn reset(&mut self);
    fn close(&mut self) -> impl Future<Output = ()>;
}

/// The supervisor's effects on the worker process.
pub trait Worker {
    fn send_status(&mut self, status: &SupervisorStatus) -> Result<()>;
    fn kill(&mut self);
}

pub trait Watchdog {
    fn start(&mut self) -> impl Future<Output = Result<()>>;
    fn stop(&mut self) -> impl Future<Output = Result<()>>;
    /// Closes the pipe, which the watchdog answers by killing the worker.
    fn close(&mut self);
}

#[derive(Clone, Debug)]
pub enum Event {
    Command(SupervisorCommand),
    Failed(&'static str),
}

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub renew_interval: Duration,
    pub poll_interval: Duration,
    pub command_timeout: Duration,
}

/// What the worker has asked for so far.
struct Requests {
    parent_pid: u32,
    events: UnboundedReceiver<Event>,
    greeted: bool,
    release: bool,
}

impl Requests {
    fn apply(&mut self, event: Option<Event>) -> Result<()> {
        match event {
            None => bail!("parent IPC pipe closed"),
            Some(Event::Failed(reason)) => bail!(reason),
            Some(Event::Command(SupervisorCommand::Hello { parent_pid, .. })) => {
                ensure!(parent_pid == self.parent_pid, "parent PID changed");
                self.greeted = true;
            }
            Some(Event::Command(SupervisorCommand::Release { .. })) => {
                ensure!(self.greeted, "parent release arrived before handshake");
                self.release = true;
            }
        }
        Ok(())
    }

    /// Runs `work` while watching the worker. A lost worker or watchdog abandons it at once.
    async fn during<T>(&mut self, work: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                event = self.events.recv() => self.apply(event)?,
                result = &mut work => return result,
            }
        }
    }

    /// Waits out an interval, or less when the worker asks for a release.
    async fn pause(&mut self, interval: Duration) -> Result<()> {
        let interval = sleep(interval);
        tokio::pin!(interval);
        while !self.release {
            tokio::select! {
                biased;
                event = self.events.recv() => self.apply(event)?,
                () = &mut interval => break,
            }
        }
        Ok(())
    }
}

pub struct Supervisor<R, P, W, D> {
    redis: R,
    postgres: P,
    worker: W,
    watchdog: D,
    timing: Timing,
    epoch: Option<u64>,
    has_lease: bool,
    has_lock: bool,
}

impl<R: RedisLease, P: PrimarySession, W: Worker, D: Watchdog> Supervisor<R, P, W, D> {
    pub fn new(redis: R, postgres: P, worker: W, watchdog: D, timing: Timing) -> Self {
        Self {
            redis,
            postgres,
            worker,
            watchdog,
            timing,
            epoch: None,
            has_lease: false,
            has_lock: false,
        }
    }

    /// Runs until the worker requested a release (true) or authority was lost (false).
    pub async fn run(&mut self, parent_pid: u32, events: UnboundedReceiver<Event>) -> bool {
        let requests = Requests {
            parent_pid,
            events,
            greeted: false,
            release: false,
        };
        match self.supervise(requests).await {
            Ok(()) => true,
            Err(error) => {
                self.fail(&error).await;
                false
            }
        }
    }

    async fn supervise(&mut self, mut requests: Requests) -> Result<()> {
        requests
            .during(self.watchdog.start())
            .await
            .context("watchdog startup failed")?;
        self.announce(SupervisorState::Standby, None)?;
        loop {
            if requests.release {
                return requests.during(self.release_voluntarily()).await;
            }
            requests.during(self.tick()).await?;
            let interval = if self.owns_authority() {
                self.timing.renew_interval
            } else {
                self.timing.poll_interval
            };
            requests.pause(interval).await?;
        }
    }

    fn owns_authority(&self) -> bool {
        self.has_lease && self.has_lock
    }

    async fn tick(&mut self) -> Result<()> {
        if self.owns_authority() {
            self.renew_authority().await
        } else {
            self.try_acquire().await
        }
    }

    /// Takes the Redis lease and then the Postgres lock; every candidate uses this order.
    async fn try_acquire(&mut self) -> Result<()> {
        // Set first: an abandoned acquisition may still have taken the lease.
        self.has_lease = true;
        let epoch = match timeout(self.timing.command_timeout, self.redis.acquire()).await {
            Ok(Ok(Some(epoch))) => u64::try_from(epoch)
                .ok()
                .filter(|epoch| *epoch > 0)
                .context("Redis returned an invalid epoch")?,
            Ok(Ok(None)) => {
                self.has_lease = false;
                return Ok(());
            }
            Ok(Err(_)) | Err(_) => {
                self.has_lease = false;
                return self.announce(SupervisorState::Standby, Some("redis-unavailable"));
            }
        };

        let refusal = match timeout(self.timing.command_timeout, self.postgres.acquire()).await {
            Ok(Ok(true)) => None,
            Ok(Ok(false)) => Some("postgres-not-primary-or-lock-held"),
            Ok(Err(_)) | Err(_) => Some("postgres-unavailable"),
        };
        if refusal.is_some() {
            self.discard_lease().await;
            return self.announce(SupervisorState::Standby, refusal);
        }
        self.has_lock = true;
        self.epoch = Some(epoch);
        self.announce(SupervisorState::Acquired, None)
    }

    /// Gives up before any authority was announced, so an unconfirmed release may just expire.
    async fn discard_lease(&mut self) {
        // Reset first: a hidden session lock must not outlive the Redis lease.
        self.postgres.reset();
        let _ = timeout(self.timing.command_timeout, self.redis.release()).await;
        self.has_lease = false;
    }

    async fn renew_authority(&mut self) -> Result<()> {
        let renewed = timeout(self.timing.command_timeout, self.redis.renew())
            .await
            .ok()
            .and_then(Result::ok)
            .context("Redis lease deadline or connection failure")?;
        ensure!(renewed, "Redis lease lost");
        let valid = timeout(self.timing.command_timeout, self.postgres.verify())
            .await
            .ok()
            .and_then(Result::ok)
            .context("Postgres session deadline or connection failure")?;
        ensure!(
            valid,
            "Postgres primary, role, session, or advisory lock lost"
        );
        Ok(())
    }

    /// The worker has drained. Confirms both authorities once more, then releases in reverse.
    async fn release_voluntarily(&mut self) -> Result<()> {
        if self.owns_authority() {
            self.renew_authority().await?;
            self.announce(SupervisorState::Releasing, None)?;
            self.release_authority()
                .await
                .context("graceful release failed")?;
        }
        self.redis.close().await;
        self.postgres.close().await;
        // Closing the pipe would look like supervisor loss and kill the worker.
        self.watchdog
            .stop()
            .await
            .context("graceful release failed")?;
        self.announce(SupervisorState::Released, None)
    }

    /// Releases whatever is held, trying both even when one fails.
    async fn release_authority(&mut self) -> Result<()> {
        let mut result = Ok(());
        if std::mem::take(&mut self.has_lock) {
            result = timeout(self.timing.command_timeout, self.postgres.release())
                .await
                .map_err(|_| anyhow!("Postgres release timed out"))
                .flatten();
        }
        if std::mem::take(&mut self.has_lease) {
            let released = timeout(self.timing.command_timeout, self.redis.release())
                .await
                .map_err(|_| anyhow!("Redis release timed out"))
                .flatten()
                .and_then(|released| {
                    ensure!(released, "Redis release was not confirmed");
                    Ok(())
                });
            result = result.and(released);
        }
        result
    }

    async fn fail(&mut self, reason: &anyhow::Error) {
        // A broken pipe is itself a lost worker, which the kill below settles.
        let _ = self.announce(SupervisorState::Fatal, Some(&reason.to_string()));
        // Safety invariant: the worker dies before either authority is released.
        self.worker.kill();
        let _ = self.release_authority().await;
        self.redis.close().await;
        self.postgres.close().await;
        self.watchdog.close();
    }

    fn announce(&mut self, state: SupervisorState, reason: Option<&str>) -> Result<()> {
        let status = SupervisorStatus::new(state, self.epoch, reason.map(str::to_owned));
        self.worker.send_status(&status)
    }
}

struct WorkerProcess {
    pid: u32,
    output: FrameOutput,
}

impl Worker for WorkerProcess {
    fn send_status(&mut self, status: &SupervisorStatus) -> Result<()> {
        self.output.send(status)
    }

    fn kill(&mut self) {
        // The nonzero exit still reports a worker which could not be killed.
        let _ = kill_worker(self.pid);
    }
}

struct WatchdogHandle {
    executable: Option<String>,
    worker_pid: u32,
    command_timeout: Duration,
    events: UnboundedSender<Event>,
    process: Option<WatchdogProcess>,
}

impl Watchdog for WatchdogHandle {
    async fn start(&mut self) -> Result<()> {
        let events = self.events.clone();
        let process = WatchdogProcess::start(
            self.executable.as_deref(),
            self.worker_pid,
            self.command_timeout,
            move || {
                let _ = events.send(Event::Failed("watchdog process exited or lost its pipe"));
            },
        )
        .await?;
        self.process = Some(process);
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        match self.process.take() {
            Some(process) => process.stop().await,
            None => Ok(()),
        }
    }

    fn close(&mut self) {
        self.process = None;
    }
}

/// Runs the supervisor process and returns its exit code.
pub async fn supervisor_main(env: &Env, args: &[String]) -> i32 {
    match supervise_worker(env, args).await {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(_) => {
            // A worker without a supervisor must not keep waiting for authority.
            let parent = env.get("SUPERVISOR_PARENT_PID").cloned();
            if let Some(pid) = pid_option(args, "--parent-pid", parent) {
                let _ = kill_worker(pid);
            }
            1
        }
    }
}

async fn supervise_worker(env: &Env, args: &[String]) -> Result<bool> {
    let config = SupervisorConfig::resolve(env, args)?;
    let (events, receiver) = mpsc::unbounded_channel();
    for (kind, reason) in [
        (SignalKind::terminate(), "supervisor received SIGTERM"),
        (SignalKind::interrupt(), "supervisor received SIGINT"),
    ] {
        let mut signals = signal(kind)?;
        let events = events.clone();
        tokio::spawn(async move {
            while signals.recv().await.is_some() {
                let _ = events.send(Event::Failed(reason));
            }
        });
    }
    tokio::spawn(forward_commands(events.clone()));

    let worker = WorkerProcess {
        pid: config.parent_pid,
        output: FrameOutput::stdout()?,
    };
    let watchdog = WatchdogHandle {
        executable: config.watchdog_path.clone(),
        worker_pid: config.parent_pid,
        command_timeout: config.command_timeout,
        events,
        process: None,
    };
    let session = AdvisorySession::new(
        &config.database_url,
        config.advisory_lock_id,
        config.command_timeout,
    )?;
    let timing = Timing {
        renew_interval: config.renew_interval,
        poll_interval: config.poll_interval,
        command_timeout: config.command_timeout,
    };
    let lease = authority::Lease::new(&config)?;
    Ok(Supervisor::new(lease, session, worker, watchdog, timing)
        .run(config.parent_pid, receiver)
        .await)
}

async fn forward_commands(events: UnboundedSender<Event>) {
    let mut commands = FrameReader::new(tokio::io::stdin());
    loop {
        let event = match commands.next().await {
            Ok(Some(command)) => Event::Command(command),
            Ok(None) => Event::Failed("parent IPC pipe closed"),
            Err(_) => Event::Failed("malformed parent IPC command"),
        };
        let ended = matches!(event, Event::Failed(_));
        if events.send(event).is_err() || ended {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, future::pending, rc::Rc};

    use super::*;

    #[derive(Default)]
    struct Shared {
        redis_owner: Option<&'static str>,
        postgres_owner: Option<&'static str>,
        epoch: i64,
        redis_unavailable: bool,
        renewal_hangs: bool,
        verify_fails: bool,
        release_unconfirmed: bool,
        watchdog_fails: bool,
        log: Vec<String>,
        statuses: Vec<SupervisorStatus>,
        /// Sent when the named call happens, to script worker behavior.
        on_call: Vec<(&'static str, Event, UnboundedSender<Event>)>,
    }

    #[derive(Clone)]
    struct Fake {
        shared: Rc<RefCell<Shared>>,
        token: &'static str,
    }

    impl Fake {
        fn call(&self, name: &str) {
            let mut shared = self.shared.borrow_mut();
            shared.log.push(name.to_owned());
            for (_, event, events) in shared.on_call.extract_if(.., |(call, ..)| *call == name) {
                events.send(event).unwrap();
            }
        }
    }

    impl RedisLease for Fake {
        async fn acquire(&mut self) -> Result<Option<i64>> {
            self.call("redis-acquire");
            let mut shared = self.shared.borrow_mut();
            ensure!(!shared.redis_unavailable, "unavailable");
            if shared.redis_owner.is_some() {
                return Ok(None);
            }
            shared.redis_owner = Some(self.token);
            shared.epoch += 1;
            Ok(Some(shared.epoch))
        }

        async fn renew(&mut self) -> Result<bool> {
            self.call("redis-renew");
            if self.shared.borrow().renewal_hangs {
                pending::<()>().await;
            }
            Ok(self.shared.borrow().redis_owner == Some(self.token))
        }

        async fn release(&mut self) -> Result<bool> {
            self.call("redis-release");
            let mut shared = self.shared.borrow_mut();
            let owned = shared.redis_owner == Some(self.token);
            if owned {
                shared.redis_owner = None;
            }
            Ok(owned && !shared.release_unconfirmed)
        }

        async fn close(&mut self) {
            self.call("redis-close");
        }
    }

    struct FakeSession(Fake);

    impl PrimarySession for FakeSession {
        async fn acquire(&mut self) -> Result<bool> {
            self.0.call("postgres-acquire");
            let mut shared = self.0.shared.borrow_mut();
            if shared.postgres_owner.is_some() {
                return Ok(false);
            }
            shared.postgres_owner = Some(self.0.token);
            Ok(true)
        }

        async fn verify(&mut self) -> Result<bool> {
            self.0.call("postgres-verify");
            Ok(!self.0.shared.borrow().verify_fails)
        }

        async fn release(&mut self) -> Result<()> {
            self.0.call("postgres-release");
            self.0.shared.borrow_mut().postgres_owner = None;
            Ok(())
        }

        fn reset(&mut self) {
            self.0.call("postgres-reset");
        }

        async fn close(&mut self) {
            self.0.call("postgres-close");
        }
    }

    struct FakeWorker(Fake);

    impl Worker for FakeWorker {
        fn send_status(&mut self, status: &SupervisorStatus) -> Result<()> {
            let state = serde_json::to_value(status.state)?;
            self.0.shared.borrow_mut().statuses.push(status.clone());
            self.0.call(state.as_str().unwrap());
            Ok(())
        }

        fn kill(&mut self) {
            self.0.call("kill");
        }
    }

    struct FakeWatchdog(Fake);

    impl Watchdog for FakeWatchdog {
        async fn start(&mut self) -> Result<()> {
            ensure!(!self.0.shared.borrow().watchdog_fails, "no watchdog");
            Ok(())
        }

        async fn stop(&mut self) -> Result<()> {
            self.0.call("watchdog-stop");
            Ok(())
        }

        fn close(&mut self) {
            self.0.call("watchdog-close");
        }
    }

    struct Scenario {
        shared: Rc<RefCell<Shared>>,
        events: UnboundedSender<Event>,
        receiver: UnboundedReceiver<Event>,
    }

    const PARENT: u32 = 101;

    impl Scenario {
        fn new(shared: Shared) -> Self {
            let (events, receiver) = mpsc::unbounded_channel();
            events
                .send(Event::Command(SupervisorCommand::hello(PARENT)))
                .unwrap();
            Self {
                shared: Rc::new(RefCell::new(shared)),
                events,
                receiver,
            }
        }

        fn on(&self, call: &'static str, event: Event) {
            self.shared
                .borrow_mut()
                .on_call
                .push((call, event, self.events.clone()));
        }

        async fn run(self) -> (bool, Vec<String>) {
            let fake = Fake {
                shared: self.shared.clone(),
                token: "one",
            };
            let timing = Timing {
                renew_interval: Duration::from_millis(100),
                poll_interval: Duration::from_millis(100),
                command_timeout: Duration::from_millis(100),
            };
            let released = Supervisor::new(
                fake.clone(),
                FakeSession(fake.clone()),
                FakeWorker(fake.clone()),
                FakeWatchdog(fake),
                timing,
            )
            .run(PARENT, self.receiver)
            .await;
            let log = self.shared.borrow().log.clone();
            (released, log)
        }
    }

    fn release() -> Event {
        Event::Command(SupervisorCommand::release())
    }

    /// Every fatal path must end with these calls, in this order.
    const FATAL: [&str; 7] = [
        "fatal",
        "kill",
        "postgres-release",
        "redis-release",
        "redis-close",
        "postgres-close",
        "watchdog-close",
    ];

    #[tokio::test(start_paused = true)]
    async fn acquires_in_order_and_releases_in_reverse_after_a_final_check() {
        let scenario = Scenario::new(Shared::default());
        scenario.on("acquired", release());
        let shared = scenario.shared.clone();
        let (released, log) = scenario.run().await;
        assert!(released);
        assert_eq!(
            log,
            [
                "standby",
                "redis-acquire",
                "postgres-acquire",
                "acquired",
                "redis-renew",
                "postgres-verify",
                "releasing",
                "postgres-release",
                "redis-release",
                "redis-close",
                "postgres-close",
                "watchdog-stop",
                "released",
            ]
        );
        assert_eq!(shared.borrow().statuses[1].epoch, Some(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_standby_releases_its_watchdog_instead_of_simulating_supervisor_loss() {
        let scenario = Scenario::new(Shared {
            redis_owner: Some("leader"),
            ..Shared::default()
        });
        scenario.on("redis-acquire", release());
        let (released, log) = scenario.run().await;
        assert!(released);
        assert_eq!(
            log,
            [
                "standby",
                "redis-acquire",
                "redis-close",
                "postgres-close",
                "watchdog-stop",
                "released"
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_occupied_or_unavailable_authority_keeps_a_healthy_standby() {
        let scenario = Scenario::new(Shared {
            postgres_owner: Some("leader"),
            ..Shared::default()
        });
        scenario.on("redis-release", release());
        let shared = scenario.shared.clone();
        let (released, log) = scenario.run().await;
        assert!(released);
        assert!(
            log.windows(2)
                .any(|calls| calls == ["postgres-reset", "redis-release"])
        );
        assert_eq!(shared.borrow().redis_owner, None);
        let reason = shared.borrow().statuses[1].reason.clone();
        assert_eq!(reason.as_deref(), Some("postgres-not-primary-or-lock-held"));

        let scenario = Scenario::new(Shared {
            redis_unavailable: true,
            ..Shared::default()
        });
        scenario.on("redis-acquire", release());
        let shared = scenario.shared.clone();
        assert!(scenario.run().await.0);
        let reason = shared.borrow().statuses[1].reason.clone();
        assert_eq!(reason.as_deref(), Some("redis-unavailable"));
    }

    #[tokio::test(start_paused = true)]
    async fn lost_authority_kills_the_worker_before_releasing_anything() {
        for shared in [
            Shared {
                renewal_hangs: true,
                ..Shared::default()
            },
            Shared {
                verify_fails: true,
                ..Shared::default()
            },
        ] {
            let (released, log) = Scenario::new(shared).run().await;
            assert!(!released);
            assert_eq!(log[log.len() - FATAL.len()..], FATAL);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_or_misbehaving_worker_is_fatal() {
        for event in [
            Event::Failed("parent IPC pipe closed"),
            Event::Failed("watchdog process exited or lost its pipe"),
            Event::Command(SupervisorCommand::hello(PARENT + 1)),
        ] {
            let scenario = Scenario::new(Shared::default());
            scenario.on("acquired", event);
            let (released, log) = scenario.run().await;
            assert!(!released);
            assert_eq!(log[log.len() - FATAL.len()..], FATAL);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn losing_the_worker_mid_acquisition_still_drops_the_lease() {
        let scenario = Scenario::new(Shared::default());
        scenario.on("postgres-acquire", Event::Failed("parent IPC pipe closed"));
        let shared = scenario.shared.clone();
        let (released, log) = scenario.run().await;
        assert!(!released);
        assert!(log.iter().any(|call| call == "kill"));
        assert_eq!(shared.borrow().redis_owner, None);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_release_or_missing_watchdog_fails_closed() {
        let scenario = Scenario::new(Shared {
            release_unconfirmed: true,
            ..Shared::default()
        });
        scenario.on("acquired", release());
        let (released, log) = scenario.run().await;
        assert!(!released);
        assert!(log.iter().any(|call| call == "kill"));

        let scenario = Scenario::new(Shared {
            watchdog_fails: true,
            ..Shared::default()
        });
        let (released, log) = scenario.run().await;
        assert!(!released);
        assert_eq!(log[..2], ["fatal", "kill"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_release_before_the_handshake_is_fatal() {
        let mut scenario = Scenario::new(Shared::default());
        scenario.receiver.recv().await.unwrap();
        scenario.on("standby", release());
        assert!(!scenario.run().await.0);
    }
}

//! In-process leader election for local multi-replica setups.
//!
//! Production uses the separate supervisor process instead. Only one instance consumes the
//! firehose at a time; a term is fenced by a monotonic deadline that a hung renewal cannot extend.

use std::{future::Future, time::Duration};

use anyhow::{Result, bail};
use redis::Value;
use tokio::time::{Instant, sleep, sleep_until};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{
    bounded_redis::{BoundedRedis, integer_reply, string_reply},
    config::LeaderConfig,
    cursor::DurableCursors,
};

const LEADER_KEY: &str = "wisp:firehose-leader";
const MIN_OPERATION_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_OPERATION_TIMEOUT: Duration = Duration::from_secs(5);
const MIN_LEASE_SAFETY_MARGIN: Duration = Duration::from_millis(100);

const RENEW_SCRIPT: &str = "
if redis.call('get', KEYS[1]) == ARGV[1] then
  return redis.call('set', KEYS[1], ARGV[1], 'XX', 'PX', tonumber(ARGV[2]))
else
  return 0
end
";

const RELEASE_SCRIPT: &str = "
if redis.call('get', KEYS[1]) == ARGV[1] then
  return redis.call('del', KEYS[1])
else
  return 0
end
";

/// Every Redis operation leaves a substantial part of the lease unused.
pub fn redis_operation_timeout(ttl: Duration) -> Duration {
    (ttl / 8).clamp(MIN_OPERATION_TIMEOUT, MAX_OPERATION_TIMEOUT)
}

/// The lease and checkpoint operations an election needs.
pub trait Lease: Send + Sync {
    fn acquire(&self) -> impl Future<Output = Result<bool>> + Send;
    fn renew(&self) -> impl Future<Output = Result<bool>> + Send;
    fn release(&self) -> impl Future<Output = ()> + Send;
    fn read_cursor(&self) -> impl Future<Output = Result<Option<u64>>> + Send;
}

/// The work a leader protects.
pub trait LeaderWork: Send + Sync {
    fn start(&self, cursor: Option<u64>, term: Term) -> impl Future<Output = Result<()>> + Send;
    /// Stops the work. Returns true only when it drained safely.
    fn stop(&self) -> impl Future<Output = bool> + Send;
}

/// One period of leadership, as seen by the work it protects.
#[derive(Clone, Default)]
pub struct Term {
    ended: CancellationToken,
    step_down: CancellationToken,
}

impl Term {
    pub fn is_active(&self) -> bool {
        !self.ended.is_cancelled()
    }

    /// Asks the election to drain the work and then hand the lease over.
    pub fn step_down(&self) {
        self.step_down.cancel();
    }
}

#[derive(Clone)]
pub struct RedisLease {
    redis: BoundedRedis,
    cursors: DurableCursors,
    service: String,
    ttl: Duration,
    instance_id: String,
}

impl RedisLease {
    pub fn new(
        redis: BoundedRedis,
        cursors: DurableCursors,
        service: String,
        ttl: Duration,
    ) -> Self {
        Self {
            redis,
            cursors,
            service,
            ttl,
            instance_id: Uuid::new_v4().to_string(),
        }
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }
}

impl Lease for RedisLease {
    async fn acquire(&self) -> Result<bool> {
        let mut command = redis::cmd("SET");
        command
            .arg(LEADER_KEY)
            .arg(&self.instance_id)
            .arg("PX")
            .arg(self.ttl.as_millis() as u64)
            .arg("NX");
        Ok(matches!(self.redis.command(command).await?, Value::Okay))
    }

    async fn renew(&self) -> Result<bool> {
        let ttl = self.ttl.as_millis().to_string();
        let reply = self
            .redis
            .eval(RENEW_SCRIPT, &[LEADER_KEY], &[&self.instance_id, &ttl])
            .await?;
        Ok(string_reply(&reply) == Some("OK"))
    }

    async fn release(&self) {
        let reply = self
            .redis
            .eval(RELEASE_SCRIPT, &[LEADER_KEY], &[&self.instance_id])
            .await;
        match reply {
            Ok(reply) if integer_reply(&reply) == Some(1) => {
                info!("[Leader] Released leader key for standby takeover");
            }
            Ok(_) => {}
            Err(error) => warn!(errorKind = %error, "[Leader] Failed to release leader key"),
        }
    }

    async fn read_cursor(&self) -> Result<Option<u64>> {
        self.cursors.startup_cursor(&self.service).await
    }
}

/// Campaigns until cancelled. Fails when protected work could not be drained safely, because a
/// later term must not overlap it.
///
/// Cancelling stops the work but leaves the lease for the caller to release after its own
/// shutdown completed.
pub async fn run_election(
    lease: &impl Lease,
    work: &impl LeaderWork,
    config: &LeaderConfig,
    cancel: &CancellationToken,
) -> Result<()> {
    info!("[Leader] Starting election loop");
    while !cancel.is_cancelled() {
        let won = lease.acquire().await.unwrap_or_else(|error| {
            error!(errorKind = %error, "[Leader] Election attempt failed");
            false
        });
        if won {
            if cancel.is_cancelled() {
                lease.release().await;
                break;
            }
            lead(lease, work, config, cancel).await?;
        }
        tokio::select! {
            () = sleep(config.poll_interval) => {}
            () = cancel.cancelled() => {}
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum TermEnd {
    Cancelled,
    LeaseLost,
    StepDown,
}

/// Runs one term from winning the lease to having stopped the work it protected.
async fn lead(
    lease: &impl Lease,
    work: &impl LeaderWork,
    config: &LeaderConfig,
    cancel: &CancellationToken,
) -> Result<()> {
    let term = Term::default();
    let keep = keep_lease(lease, config);
    tokio::pin!(keep);

    let read = lease.read_cursor();
    tokio::pin!(read);
    let cursor = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(TermEnd::Cancelled),
        () = &mut keep => Err(TermEnd::LeaseLost),
        result = &mut read => result.map_err(|error| {
            error!(errorKind = %error, "[Leader] Failed to start leader work");
            TermEnd::StepDown
        }),
    };

    // Once started, the start callback always runs to completion: abandoning it halfway could
    // leave protected work running that stop() does not know about.
    let start = async {
        let Ok(cursor) = cursor else { return Ok(()) };
        info!(hasCursor = cursor.is_some(), "[Leader] Won leadership");
        work.start(cursor, term.clone()).await
    };
    tokio::pin!(start);
    let mut starting = cursor.is_ok();

    let end = match cursor {
        Err(end) => end,
        Ok(_) => loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break TermEnd::Cancelled,
                () = &mut keep => break TermEnd::LeaseLost,
                result = &mut start, if starting => {
                    starting = false;
                    if let Err(error) = result {
                        error!(errorKind = %error, "[Leader] Failed to start leader work");
                        break TermEnd::StepDown;
                    }
                }
                () = term.step_down.cancelled() => break TermEnd::StepDown,
            }
        },
    };

    let stop = async {
        let finish_start = async {
            if starting && let Err(error) = start.await {
                error!(errorKind = %error, "[Leader] Failed to start leader work");
            }
        };
        tokio::join!(work.stop(), finish_start).0
    };

    match end {
        TermEnd::Cancelled => {
            term.ended.cancel();
            if !stop.await {
                bail!("Leader election stopped after an unsafe shutdown drain");
            }
        }
        TermEnd::LeaseLost => {
            warn!("[Leader] Lease safety deadline reached; stopping intake without waiting");
            term.ended.cancel();
            if !stop.await {
                bail!("Leader election stopped after an unsafe leadership drain");
            }
        }
        TermEnd::StepDown => {
            warn!("[Leader] Stepping down voluntarily after drain");
            // The lease keeps renewing while accepted work drains.
            tokio::pin!(stop);
            let still_owned = tokio::select! {
                biased;
                () = &mut keep => None,
                drained = &mut stop => Some(drained),
            };
            term.ended.cancel();
            match still_owned {
                Some(true) => lease.release().await,
                Some(false) => {
                    error!(
                        "[Leader] Drain was forced; leaving lease to expire instead of releasing it"
                    );
                    bail!("Leader election stopped after a forced leadership drain");
                }
                None => {
                    if !stop.await {
                        bail!("Leader election stopped after an unsafe leadership drain");
                    }
                }
            }
        }
    }
    Ok(())
}

/// Renews the lease until its local safety deadline passes without a confirmed renewal.
async fn keep_lease(lease: &impl Lease, config: &LeaderConfig) {
    let validity = config
        .ttl
        .saturating_sub((config.ttl / 4).max(MIN_LEASE_SAFETY_MARGIN))
        .max(Duration::from_millis(1));
    let mut deadline = Instant::now() + validity;
    loop {
        let next_renewal = (Instant::now() + config.renew_interval).min(deadline);
        sleep_until(next_renewal).await;
        if Instant::now() >= deadline {
            return;
        }
        let renewed = tokio::select! {
            biased;
            () = sleep_until(deadline) => return,
            renewed = lease.renew() => renewed,
        };
        match renewed {
            // The response arrived in time, so a new window starts at its receipt.
            Ok(true) => deadline = Instant::now() + validity,
            Ok(false) => warn!("[Leader] Renewal failed before the lease deadline; retrying"),
            Err(error) => error!(errorKind = %error, "[Leader] Renewal error"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::pending,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };

    use tokio::sync::Notify;

    use super::*;

    #[derive(Default)]
    struct Fake {
        events: Mutex<Vec<&'static str>>,
        term: Mutex<Option<Term>>,
        started: Notify,
        cursor_fails: bool,
        cursor_hangs: bool,
        renewal_hangs: AtomicBool,
        drain_is_forced: bool,
        drain_takes: Duration,
        /// Ends the election once this many terms have stopped.
        stop_after: Option<(usize, CancellationToken)>,
    }

    impl Fake {
        fn record(&self, event: &'static str) {
            self.events.lock().unwrap().push(event);
        }

        fn events(&self) -> Vec<&'static str> {
            self.events.lock().unwrap().clone()
        }

        fn count(&self, event: &str) -> usize {
            self.events().iter().filter(|e| **e == event).count()
        }

        fn term(&self) -> Term {
            self.term.lock().unwrap().clone().unwrap()
        }
    }

    impl Lease for Fake {
        async fn acquire(&self) -> Result<bool> {
            self.record("acquire");
            Ok(true)
        }

        async fn renew(&self) -> Result<bool> {
            if self.renewal_hangs.load(Ordering::SeqCst) {
                pending::<()>().await;
            }
            self.record("renew");
            Ok(true)
        }

        async fn release(&self) {
            self.record("release");
        }

        async fn read_cursor(&self) -> Result<Option<u64>> {
            if self.cursor_hangs {
                pending::<()>().await;
            }
            if self.cursor_fails {
                bail!("cursor store unavailable");
            }
            Ok(None)
        }
    }

    impl LeaderWork for Fake {
        async fn start(&self, cursor: Option<u64>, term: Term) -> Result<()> {
            // A confirmed missing checkpoint starts live, not from a synthetic zero.
            assert_eq!(cursor, None);
            self.record("start");
            *self.term.lock().unwrap() = Some(term);
            self.started.notify_one();
            Ok(())
        }

        async fn stop(&self) -> bool {
            self.record("stop");
            sleep(self.drain_takes).await;
            self.record("stopped");
            if let Some((terms, cancel)) = &self.stop_after
                && self.count("stopped") >= *terms
            {
                cancel.cancel();
            }
            !self.drain_is_forced
        }
    }

    fn config() -> LeaderConfig {
        LeaderConfig {
            election: true,
            supervised: false,
            supervisor_path: None,
            ttl: Duration::from_millis(400),
            renew_interval: Duration::from_millis(50),
            poll_interval: Duration::from_millis(5),
            cursor_save_interval: Duration::from_secs(5),
        }
    }

    fn spawn(fake: &Arc<Fake>, cancel: &CancellationToken) -> tokio::task::JoinHandle<Result<()>> {
        let (fake, cancel) = (fake.clone(), cancel.clone());
        tokio::spawn(async move { run_election(&*fake, &*fake, &config(), &cancel).await })
    }

    #[tokio::test(start_paused = true)]
    async fn step_down_keeps_renewing_until_the_drain_settles_then_releases() {
        let cancel = CancellationToken::new();
        let fake = Arc::new(Fake {
            drain_takes: Duration::from_secs(2),
            stop_after: Some((1, cancel.clone())),
            ..Fake::default()
        });
        let election = spawn(&fake, &cancel);
        fake.started.notified().await;
        fake.term().step_down();
        assert!(fake.term().is_active());
        election.await.unwrap().unwrap();

        let events = fake.events();
        let stop = events.iter().position(|e| *e == "stop").unwrap();
        assert!(events[stop..].iter().filter(|e| **e == "renew").count() >= 30);
        assert_eq!(events[events.len() - 2..], ["stopped", "release"]);
        assert!(!fake.term().is_active());
    }

    #[tokio::test(start_paused = true)]
    async fn an_unavailable_cursor_store_never_starts_work_and_hands_the_lease_back() {
        let cancel = CancellationToken::new();
        let fake = Arc::new(Fake {
            cursor_fails: true,
            stop_after: Some((1, cancel.clone())),
            ..Fake::default()
        });
        spawn(&fake, &cancel).await.unwrap().unwrap();
        assert_eq!(fake.events(), ["acquire", "stop", "stopped", "release"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lease_lost_during_the_cursor_read_never_starts_work() {
        let cancel = CancellationToken::new();
        let fake = Arc::new(Fake {
            cursor_hangs: true,
            renewal_hangs: true.into(),
            stop_after: Some((1, cancel.clone())),
            ..Fake::default()
        });
        spawn(&fake, &cancel).await.unwrap().unwrap();
        // The lease is lost, so it is not ours to release.
        assert_eq!(fake.events(), ["acquire", "stop", "stopped"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_renewal_is_fenced_at_the_safety_deadline() {
        let cancel = CancellationToken::new();
        let fake = Arc::new(Fake {
            renewal_hangs: true.into(),
            stop_after: Some((2, cancel.clone())),
            ..Fake::default()
        });
        let begun = Instant::now();
        spawn(&fake, &cancel).await.unwrap().unwrap();
        // Two terms, each fenced after 300 of its 400 ms, with one poll interval between.
        assert_eq!(begun.elapsed(), Duration::from_millis(605));
        assert_eq!(fake.count("start"), 2);
        assert_eq!(fake.count("release"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_forced_drain_leaves_the_lease_to_expire_and_ends_the_election() {
        let cancel = CancellationToken::new();
        let fake = Arc::new(Fake {
            drain_is_forced: true,
            ..Fake::default()
        });
        let election = spawn(&fake, &cancel);
        fake.started.notified().await;
        fake.term().step_down();
        let error = election.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("forced leadership drain"));
        assert_eq!(fake.count("release"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_stops_work_and_leaves_the_release_to_the_caller() {
        for (drain_is_forced, succeeds) in [(false, true), (true, false)] {
            let cancel = CancellationToken::new();
            let fake = Arc::new(Fake {
                drain_is_forced,
                ..Fake::default()
            });
            let election = spawn(&fake, &cancel);
            fake.started.notified().await;
            cancel.cancel();
            assert_eq!(election.await.unwrap().is_ok(), succeeds);
            assert_eq!(fake.count("stop"), 1);
            assert_eq!(fake.count("release"), 0);
        }
    }
}

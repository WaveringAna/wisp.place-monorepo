//! Per-site write locks: session-scoped PostgreSQL advisory locks on their own connections.
//!
//! A holder keeps its session for a whole site sync, minutes of downloads included, so these
//! sessions never come from the query pool. A session is reused only after the server confirmed
//! the unlock; in every other case it is closed, because closing is what surely frees the lock.

use std::{
    future::Future,
    pin::pin,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::Result;
use sha2::{Digest, Sha256};
use sqlx::{Connection, Executor, PgConnection, PgPool};
use tokio::{
    runtime::Handle,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{sleep, timeout, timeout_at},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::error_kind;

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    /// The lock was never held and the work never started.
    #[error("Failed to acquire site-write lock")]
    Acquire { kind: String },
    /// Mutual exclusion ended while the work ran, so it was stopped and must be retried.
    #[error("Site write lock session was lost while the callback ran")]
    Lost { kind: String },
}

/// The advisory-lock id every writer of a site's cache agrees on, in any language.
pub fn site_lock_id(did: &str, rkey: &str) -> i64 {
    let hash = Sha256::digest(format!("site-write:{did}:{rkey}"));
    let high = hash
        .iter()
        .take(8)
        .fold(0, |id, byte| id << 8 | u64::from(*byte));
    (high & i64::MAX as u64) as i64
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LockTiming {
    sessions: usize,
    /// Longest wait for a free session, connecting included.
    reserve: Duration,
    connect: Duration,
    /// Server-side bound on waiting for another holder. Proxies cut sessions silent for 60 s and a
    /// blocked session cannot send a probe, so a longer wait would only die less clearly.
    acquire: Duration,
    /// Gap between probes of a held session, for the same proxies.
    heartbeat: Duration,
    /// A slower answer than this presumes the session, and the lock with it, lost.
    answer: Duration,
    retire: Duration,
}

impl Default for LockTiming {
    fn default() -> Self {
        Self {
            sessions: 10,
            reserve: Duration::from_secs(30),
            connect: Duration::from_secs(10),
            acquire: Duration::from_secs(45),
            heartbeat: Duration::from_secs(15),
            answer: Duration::from_secs(10),
            retire: Duration::from_secs(1),
        }
    }
}

#[derive(Clone)]
pub(crate) struct LockPool(Arc<Inner>);

struct Inner {
    /// Supplies connection options and carries cancel requests; never holds a lock itself.
    queries: PgPool,
    timing: LockTiming,
    slots: Arc<Semaphore>,
    idle: Mutex<Vec<Session>>,
    closed: CancellationToken,
    retiring: TaskTracker,
}

struct Session {
    connection: PgConnection,
    backend: i32,
    used: Instant,
}

/// A session on loan. Dropping it closes the session; only [`Lease::release`] makes it reusable.
struct Lease {
    pool: Arc<Inner>,
    lock: i64,
    /// Set while the server may still be waiting for the lock on this session's behalf.
    waiting: bool,
    held: Option<(Session, OwnedSemaphorePermit)>,
}

impl LockPool {
    pub(crate) fn new(queries: PgPool, timing: LockTiming) -> Self {
        Self(Arc::new(Inner {
            queries,
            timing,
            slots: Arc::new(Semaphore::new(timing.sessions)),
            idle: Mutex::default(),
            closed: CancellationToken::new(),
            retiring: TaskTracker::new(),
        }))
    }

    pub(crate) async fn with<T, F, Fut>(
        &self,
        did: &str,
        rkey: &str,
        cancel: Option<&CancellationToken>,
        body: F,
    ) -> Result<T>
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let fence = cancel.map_or_else(CancellationToken::new, CancellationToken::child_token);
        // Tasks that outlive the body must see that the lock is gone, however this call ends.
        let _expire = fence.clone().drop_guard();
        let mut lease = self
            .acquire(site_lock_id(did, rkey), &fence)
            .await
            .map_err(|kind| {
                tracing::error!(did, rkey, errorKind = %kind, "[DB] Failed to acquire site-write lock");
                LockError::Acquire { kind }
            })?;

        let settled = CancellationToken::new();
        let outcome = {
            let mut probes = pin!(lease.probe_until(&settled));
            let mut body = pin!(body(fence.clone()));
            tokio::select! {
                biased;
                result = &mut body => {
                    // Let a probe already on the wire finish, so the unlock reads its own answer.
                    settled.cancel();
                    Ok((result, probes.await))
                }
                lost = &mut probes => {
                    fence.cancel();
                    Err(lost)
                }
            }
        };
        match outcome {
            Ok((result, session)) => {
                // A failed unlock never replaces the outcome of work that ran under the lock.
                let unlocked = match session {
                    Ok(()) => lease.unlock().await,
                    Err(kind) => Err(kind),
                };
                match unlocked {
                    Ok(()) => lease.release(),
                    Err(kind) => tracing::error!(
                        did, rkey, errorKind = %kind,
                        "[DB] Failed to release site write lock; quarantining connection"
                    ),
                }
                result
            }
            Err(lost) => {
                let kind = lost.err().unwrap_or_else(|| "Error".into());
                tracing::error!(did, rkey, errorKind = %kind, "[DB] Site write lock session was lost");
                Err(LockError::Lost { kind }.into())
            }
        }
    }

    pub(crate) async fn close(&self) {
        self.0.closed.cancel();
        self.0.slots.close();
        for session in self.0.idle().drain(..) {
            self.0.retire(session, None, None);
        }
        self.0.retiring.close();
        self.0.retiring.wait().await;
    }

    async fn acquire(&self, lock: i64, cancel: &CancellationToken) -> Result<Lease, String> {
        let pool = &self.0;
        let acquire = async {
            let deadline = tokio::time::Instant::now() + pool.timing.reserve;
            let permit = timeout_at(deadline, pool.slots.clone().acquire_owned())
                .await
                .map_err(|_| "ReserveTimedOut")?
                .map_err(|_| "LockPoolClosed")?;
            let mut lease = Lease {
                pool: pool.clone(),
                lock,
                waiting: false,
                held: None,
            };
            let reused = pool.reusable();
            let was_reused = reused.is_some();
            let session = match reused {
                Some(session) => session,
                None => pool.connect(deadline).await?,
            };
            let (session, permit) = match lease.lock(session, permit).await {
                Ok(()) => return Ok(lease),
                // An idle session can die unnoticed; its lock, if granted, died with it.
                Err(LockFailure::Broken(kind, permit)) if was_reused => {
                    tracing::debug!(errorKind = %kind, "[DB] Replacing a dead site-write session");
                    (pool.connect(deadline).await?, permit)
                }
                Err(LockFailure::Broken(kind, _) | LockFailure::Refused(kind)) => return Err(kind),
            };
            match lease.lock(session, permit).await {
                Ok(()) => Ok(lease),
                Err(LockFailure::Broken(kind, _) | LockFailure::Refused(kind)) => Err(kind),
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err("Cancelled".into()),
            () = pool.closed.cancelled() => Err("LockPoolClosed".into()),
            lease = acquire => lease,
        }
    }
}

enum LockFailure {
    /// The session is unusable; its slot is still ours.
    Broken(String, OwnedSemaphorePermit),
    /// Another holder outlasted the lock timeout. The session is healthy and back in the pool.
    Refused(String),
}

impl Lease {
    async fn lock(
        &mut self,
        session: Session,
        permit: OwnedSemaphorePermit,
    ) -> Result<(), LockFailure> {
        let timing = self.pool.timing;
        let (session, _) = self.held.insert((session, permit));
        self.waiting = true;
        let query = sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(self.lock)
            .execute(&mut session.connection);
        // The server times out first; the outer bound is for a server that stopped answering.
        let kind = match timeout(timing.acquire + timing.answer, query).await {
            Ok(Ok(_)) => {
                self.waiting = false;
                return Ok(());
            }
            Ok(Err(error)) if lock_timed_out(&error) => {
                self.waiting = false;
                self.give_back();
                return Err(LockFailure::Refused(error_kind(&error)));
            }
            Ok(Err(error)) => error_kind(&error),
            Err(_) => "AnswerTimedOut".into(),
        };
        self.waiting = false;
        match self.held.take() {
            Some((_, permit)) => Err(LockFailure::Broken(kind, permit)),
            None => Err(LockFailure::Refused(kind)),
        }
    }

    /// Keep the session alive until `settled`. An error means the session can no longer be trusted.
    async fn probe_until(&mut self, settled: &CancellationToken) -> Result<(), String> {
        let timing = self.pool.timing;
        let session = self.session()?;
        loop {
            tokio::select! {
                biased;
                () = settled.cancelled() => return Ok(()),
                () = sleep(timing.heartbeat) => {}
            }
            answered(timing.answer, session.connection.ping()).await?;
        }
    }

    async fn unlock(&mut self) -> Result<(), String> {
        let (answer, lock) = (self.pool.timing.answer, self.lock);
        let query = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
            .bind(lock)
            .fetch_one(&mut self.session()?.connection);
        match answered(answer, query).await? {
            true => Ok(()),
            false => Err("NotHeld".into()),
        }
    }

    fn session(&mut self) -> Result<&mut Session, String> {
        let held = self.held.as_mut().map(|(session, _)| session);
        held.ok_or_else(|| "NoSession".into())
    }

    fn release(mut self) {
        self.give_back();
    }

    fn give_back(&mut self) {
        if let Some((mut session, permit)) = self.held.take() {
            // Checked under the list's lock, so closing the pool cannot miss this session.
            let mut idle = self.pool.idle();
            if self.pool.closed.is_cancelled() {
                drop(idle);
                self.pool.retire(session, Some(permit), None);
                return;
            }
            session.used = Instant::now();
            idle.push(session);
            // Only now may the next holder look for a session.
            drop(idle);
            drop(permit);
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some((session, permit)) = self.held.take() {
            let waiting_for = self.waiting.then_some(self.lock);
            self.pool.retire(session, Some(permit), waiting_for);
        }
    }
}

impl Inner {
    fn idle(&self) -> std::sync::MutexGuard<'_, Vec<Session>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The most recently used idle session, unless a proxy may have cut it already.
    fn reusable(&self) -> Option<Session> {
        let mut idle = self.idle();
        let session = idle.pop()?;
        if session.used.elapsed() < self.timing.acquire {
            return Some(session);
        }
        // The rest are older still.
        let stale = std::mem::take(&mut *idle);
        drop(idle);
        for session in stale.into_iter().chain([session]) {
            self.retire(session, None, None);
        }
        None
    }

    async fn connect(&self, deadline: tokio::time::Instant) -> Result<Session, String> {
        let options = self.queries.connect_options();
        let connect = async {
            let mut connection = PgConnection::connect_with(&options).await?;
            // Set per session rather than as a startup option, which some poolers refuse.
            let limit = self.timing.acquire.as_millis();
            connection
                .execute(format!("SET lock_timeout = {limit}").as_str())
                .await?;
            let backend = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut connection)
                .await?;
            Ok(Session {
                connection,
                backend,
                used: Instant::now(),
            })
        };
        let within = timeout_at(deadline, answered(self.timing.connect, connect));
        within.await.map_err(|_| "ReserveTimedOut".to_string())?
    }

    /// Close a session, keeping its slot taken until the socket is gone. A backend still waiting
    /// for a lock does not notice a closed socket, so its query is cancelled first.
    fn retire(
        &self,
        session: Session,
        permit: Option<OwnedSemaphorePermit>,
        waiting_for: Option<i64>,
    ) {
        // Without a runtime the socket still closes as the session drops.
        let Ok(runtime) = Handle::try_current() else {
            return;
        };
        let (queries, limit) = (self.queries.clone(), self.timing.retire);
        let close = async move {
            if let Some(lock) = waiting_for {
                // Matching the exact ungranted lock keeps a reused process id out of harm's way.
                let cancel = sqlx::query(
                    "SELECT pg_cancel_backend(pid) FROM pg_locks
                     WHERE pid = $1 AND locktype = 'advisory' AND NOT granted
                       AND classid::bigint = $2 >> 32 AND objid::bigint = $2 & 4294967295",
                )
                .bind(session.backend)
                .bind(lock)
                .execute(&queries);
                let _ = timeout(limit, cancel).await;
            }
            let _ = timeout(limit, session.connection.close()).await;
            drop(permit);
        };
        self.retiring.spawn_on(close, &runtime);
    }
}

fn lock_timed_out(error: &sqlx::Error) -> bool {
    let code = error.as_database_error().and_then(|error| error.code());
    code.as_deref() == Some("55P03")
}

async fn answered<T>(
    limit: Duration,
    query: impl Future<Output = Result<T, sqlx::Error>>,
) -> Result<T, String> {
    match timeout(limit, query).await {
        Ok(result) => result.map_err(|error| error_kind(&error)),
        Err(_) => Err("AnswerTimedOut".into()),
    }
}

#[cfg(test)]
mod tests;

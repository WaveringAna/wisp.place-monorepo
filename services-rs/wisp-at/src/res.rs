//! One deadline, one transfer budget and one abort signal for a unit of work.
use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{task::AbortHandle, time::Instant};
use tokio_util::sync::CancellationToken;

/// Why the work had to stop. The first reason to occur is the one reported.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Aborted {
    #[error("Revalidation wall deadline exceeded")]
    Deadline,
    #[error("Revalidation transfer byte budget exceeded")]
    TransferBudget {
        max: u64,
        consumed: u64,
        attempted: u64,
    },
    #[error("Revalidation aborted")]
    Cancelled,
}

const ARMED: u8 = 0;
const EXPIRED: u8 = 1;
const LIFTED: u8 = 2;

struct Shared {
    /// Cancelled on deadline, on an exceeded budget and with the parent.
    token: CancellationToken,
    reason: OnceLock<Aborted>,
    deadline: Option<Instant>,
    /// Whether the deadline expired or was lifted, whichever came first.
    clock: AtomicU8,
    budget: Option<u64>,
    consumed: AtomicU64,
}

impl Shared {
    fn abort(&self, reason: Aborted) -> Aborted {
        let reason = self.reason.get_or_init(|| reason).clone();
        self.token.cancel();
        reason
    }

    /// Leave `ARMED` for `next`, unless the deadline was already decided otherwise.
    fn decide(&self, next: u8) -> bool {
        let decided = self
            .clock
            .compare_exchange(ARMED, next, Ordering::AcqRel, Ordering::Acquire);
        decided.is_ok() || decided == Err(next)
    }

    fn expire(&self) -> Result<(), Aborted> {
        if self.decide(EXPIRED) {
            return Err(self.abort(Aborted::Deadline));
        }
        Ok(())
    }
}

/// Stops a helper task when the last handle using it is gone.
struct TaskGuard(AbortHandle);

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Cheap to clone; clones share everything.
#[derive(Clone)]
pub struct Resources {
    shared: Arc<Shared>,
    token: CancellationToken,
    /// Tokens this handle is additionally bound to, checked directly because
    /// the tasks forwarding them to `token` may not have run yet.
    linked: Vec<CancellationToken>,
    tasks: Vec<Arc<TaskGuard>>,
}

impl Resources {
    /// Must be called inside a tokio runtime when there is a deadline.
    pub fn new(
        deadline: Option<Duration>,
        budget: Option<u64>,
        parent: Option<&CancellationToken>,
    ) -> Self {
        let token = parent.map_or_else(CancellationToken::new, CancellationToken::child_token);
        let shared = Arc::new(Shared {
            token: token.clone(),
            reason: OnceLock::new(),
            deadline: deadline.map(|after| Instant::now() + after),
            clock: AtomicU8::new(ARMED),
            budget,
            consumed: AtomicU64::new(0),
        });
        let timer = shared.deadline.map(|at| {
            let shared = Arc::downgrade(&shared);
            let timer = tokio::spawn(async move {
                tokio::time::sleep_until(at).await;
                if let Some(shared) = shared.upgrade() {
                    let _ = shared.expire();
                }
            });
            Arc::new(TaskGuard(timer.abort_handle()))
        });
        Self {
            shared,
            token,
            linked: Vec::new(),
            tasks: timer.into_iter().collect(),
        }
    }

    pub fn check(&self) -> Result<(), Aborted> {
        if let Some(reason) = self.shared.reason.get() {
            return Err(reason.clone());
        }
        if self.token.is_cancelled() || self.linked.iter().any(CancellationToken::is_cancelled) {
            return Err(Aborted::Cancelled);
        }
        match self.shared.deadline {
            Some(at) if Instant::now() >= at => self.shared.expire(),
            _ => Ok(()),
        }
    }

    /// Finish without a deadline, for every handle that shares it. Fails if the
    /// work was stopped first. Budget and cancellation still apply.
    pub fn lift_deadline(&self) -> Result<(), Aborted> {
        self.check()?;
        if self.shared.decide(LIFTED) {
            return Ok(());
        }
        Err(self.shared.abort(Aborted::Deadline))
    }

    /// Charge transferred bytes before accepting them. Exceeding the budget
    /// aborts everything that shares it.
    pub fn consume(&self, bytes: u64) -> Result<(), Aborted> {
        let max = self.shared.budget.unwrap_or(u64::MAX);
        self.shared
            .consumed
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |consumed| {
                consumed.checked_add(bytes).filter(|total| *total <= max)
            })
            .map(|_| ())
            .map_err(|consumed| {
                self.shared.abort(Aborted::TransferBudget {
                    max,
                    consumed,
                    attempted: bytes,
                })
            })
    }

    pub fn consumed(&self) -> u64 {
        self.shared.consumed.load(Ordering::Relaxed)
    }

    /// `None` when transfers are only counted.
    pub fn remaining(&self) -> Option<u64> {
        self.shared.budget.map(|max| max - self.consumed())
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.shared.deadline
    }

    pub fn token(&self) -> &CancellationToken {
        &self.token
    }

    /// The same deadline and budget, also bound to `other` (a lost lock, say).
    /// `other` stops only the returned handle, not the one it came from.
    pub fn with_cancel(&self, other: &CancellationToken) -> Self {
        let mut bound = self.clone();
        bound.token = self.token.child_token();
        bound.linked.push(other.clone());
        if other.is_cancelled() {
            bound.token.cancel();
        } else {
            let (token, other) = (bound.token.clone(), other.clone());
            let link = tokio::spawn(async move {
                other.cancelled().await;
                token.cancel();
            });
            bound.tasks.push(Arc::new(TaskGuard(link.abort_handle())));
        }
        bound
    }

    /// Run `work` until it finishes or the resources are gone, whichever is
    /// first. Losing work is dropped.
    pub async fn run<T>(&self, work: impl Future<Output = T>) -> Result<T, Aborted> {
        self.check()?;
        tokio::select! {
            biased;
            () = self.token.cancelled() => Err(self.check().err().unwrap_or(Aborted::Cancelled)),
            output = work => Ok(output),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_lifted_deadline_never_expires_but_an_expired_one_stays() {
        let late = Duration::from_secs(6);
        let stop = CancellationToken::new();
        let res = Resources::new(Some(Duration::from_secs(5)), None, Some(&stop));
        let bound = res.with_cancel(&CancellationToken::new());
        bound.lift_deadline().unwrap();
        tokio::time::sleep(late).await;
        assert_eq!((res.check(), bound.check()), (Ok(()), Ok(())));
        assert!(!res.token().is_cancelled());
        stop.cancel();
        assert_eq!(res.check(), Err(Aborted::Cancelled));

        let res = Resources::new(Some(Duration::from_secs(5)), None, None);
        tokio::time::sleep(late).await;
        assert_eq!(res.lift_deadline(), Err(Aborted::Deadline));
        assert_eq!(res.check(), Err(Aborted::Deadline));
    }

    #[tokio::test(start_paused = true)]
    async fn the_deadline_stops_running_and_later_work() {
        let res = Resources::new(Some(Duration::from_secs(5)), None, None);
        assert_eq!(res.run(async { 7 }).await, Ok(7));
        let started = Instant::now();
        assert_eq!(
            res.run(std::future::pending::<()>()).await,
            Err(Aborted::Deadline)
        );
        assert_eq!(started.elapsed().as_secs(), 5);
        assert!(res.token().is_cancelled());
        assert_eq!(res.run(async { 7 }).await, Err(Aborted::Deadline));
    }

    #[tokio::test]
    async fn the_budget_is_shared_inclusive_and_keeps_its_reason() {
        let res = Resources::new(Some(Duration::from_secs(60)), Some(10), None);
        let clone = res.clone();
        res.consume(6).unwrap();
        clone.consume(4).unwrap();
        assert_eq!((res.consumed(), res.remaining()), (10, Some(0)));
        let exceeded = Aborted::TransferBudget {
            max: 10,
            consumed: 10,
            attempted: 1,
        };
        assert_eq!(clone.consume(1), Err(exceeded.clone()));
        assert_eq!(res.check(), Err(exceeded.clone()));
        assert!(res.token().is_cancelled());
        assert_eq!(res.consumed(), 10);
        res.token().cancel();
        assert_eq!(res.check(), Err(exceeded));
    }

    #[tokio::test]
    async fn without_a_budget_bytes_are_only_counted() {
        let res = Resources::new(None, None, None);
        res.consume(1 << 40).unwrap();
        assert_eq!((res.consumed(), res.remaining()), (1 << 40, None));
        assert!(res.deadline().is_none());
    }

    #[tokio::test]
    async fn cancellation_flows_down_only() {
        let parent = CancellationToken::new();
        let res = Resources::new(None, Some(10), Some(&parent));
        let lock = CancellationToken::new();
        let bound = res.with_cancel(&lock);
        lock.cancel();
        // Before the forwarding task had a chance to run.
        assert_eq!(bound.check(), Err(Aborted::Cancelled));
        bound.token().cancelled().await;
        assert_eq!(res.check(), Ok(()));
        assert!(!parent.is_cancelled());

        let other = res.with_cancel(&CancellationToken::new());
        assert!(other.consume(11).is_err());
        assert!(matches!(res.check(), Err(Aborted::TransferBudget { .. })));
        assert!(!parent.is_cancelled());

        let res = Resources::new(None, None, Some(&parent));
        parent.cancel();
        assert_eq!(res.check(), Err(Aborted::Cancelled));
        assert_eq!(
            res.with_cancel(&CancellationToken::new()).check(),
            res.check()
        );
    }
}

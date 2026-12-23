//! Site work in arrival order per site, bounded across sites.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use futures_util::future::BoxFuture;
use tokio::sync::Notify;

/// A unit of site work. It reports its own outcome and must not panic.
pub type Job = BoxFuture<'static, ()>;

#[derive(Clone)]
pub struct SiteScheduler {
    shared: Arc<Shared>,
}

struct Shared {
    max_concurrency: usize,
    lanes: Mutex<Lanes>,
    idle: Notify,
}

#[derive(Default)]
struct Lanes {
    /// Later work of every site that has a job ready or running.
    waiting: HashMap<Arc<str>, VecDeque<Job>>,
    /// The next job of each site, in the order they became ready.
    ready: VecDeque<(Arc<str>, Job)>,
    active: usize,
    unfinished: usize,
}

impl SiteScheduler {
    pub fn new(max_concurrency: usize) -> Self {
        Self {
            shared: Arc::new(Shared {
                max_concurrency: max_concurrency.max(1),
                lanes: Mutex::default(),
                idle: Notify::new(),
            }),
        }
    }

    /// Jobs accepted and not finished, running ones included.
    pub fn unfinished(&self) -> usize {
        self.shared.lanes().unfinished
    }

    pub fn active(&self) -> usize {
        self.shared.lanes().active
    }

    pub fn schedule(&self, site: Arc<str>, job: Job) {
        let mut lanes = self.shared.lanes();
        lanes.unfinished += 1;
        if let Some(queue) = lanes.waiting.get_mut(&site) {
            queue.push_back(job);
            return;
        }
        lanes.waiting.insert(site.clone(), VecDeque::new());
        lanes.ready.push_back((site, job));
        self.shared.fill(&mut lanes);
    }

    /// Wait for all accepted work. False when the grace period ended first;
    /// the remaining work keeps running.
    pub async fn drain(&self, grace: Duration) -> bool {
        let idle = async {
            loop {
                let notified = self.shared.idle.notified();
                if self.unfinished() == 0 {
                    return;
                }
                notified.await;
            }
        };
        if grace.is_zero() {
            return self.unfinished() == 0;
        }
        tokio::time::timeout(grace, idle).await.is_ok()
    }
}

impl Shared {
    fn lanes(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap()
    }

    fn fill(self: &Arc<Self>, lanes: &mut Lanes) {
        while lanes.active < self.max_concurrency
            && let Some((site, job)) = lanes.ready.pop_front()
        {
            lanes.active += 1;
            let shared = self.clone();
            tokio::spawn(async move {
                job.await;
                shared.finish(site);
            });
        }
    }

    fn finish(self: &Arc<Self>, site: Arc<str>) {
        let mut lanes = self.lanes();
        lanes.active -= 1;
        lanes.unfinished -= 1;
        match lanes.waiting.get_mut(&site).and_then(VecDeque::pop_front) {
            // Behind other sites already waiting for a slot.
            Some(next) => lanes.ready.push_back((site, next)),
            None => {
                lanes.waiting.remove(&site);
            }
        }
        self.fill(&mut lanes);
        if lanes.unfinished == 0 {
            self.idle.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use tokio::sync::Semaphore;

    struct Bench {
        scheduler: SiteScheduler,
        order: Arc<Mutex<Vec<String>>>,
    }

    impl Bench {
        fn new(max: usize) -> Self {
            Self {
                scheduler: SiteScheduler::new(max),
                order: Arc::default(),
            }
        }

        fn schedule(&self, site: &str, name: &'static str) -> Arc<Semaphore> {
            let gate = Arc::new(Semaphore::new(0));
            let (order, wait) = (self.order.clone(), gate.clone());
            let job = async move {
                order.lock().unwrap().push(format!("{name}:start"));
                wait.acquire().await.unwrap().forget();
                order.lock().unwrap().push(format!("{name}:end"));
            };
            self.scheduler.schedule(site.into(), job.boxed());
            gate
        }

        async fn settled(&self) -> Vec<String> {
            tokio::time::sleep(Duration::from_millis(1)).await;
            self.order.lock().unwrap().clone()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_a_site_in_order_while_others_run() {
        let bench = Bench::new(2);
        let a1 = bench.schedule("did/a", "a1");
        let a2 = bench.schedule("did/a", "a2");
        let b1 = bench.schedule("did/b", "b1");
        assert_eq!(bench.settled().await, ["a1:start", "b1:start"]);
        assert_eq!(bench.scheduler.active(), 2);
        assert_eq!(bench.scheduler.unfinished(), 3);

        a1.add_permits(1);
        assert_eq!(bench.settled().await[2..], ["a1:end", "a2:start"]);
        a2.add_permits(1);
        b1.add_permits(1);
        assert!(bench.scheduler.drain(Duration::from_secs(1)).await);
        assert_eq!(bench.scheduler.active(), 0);
        assert!(bench.scheduler.shared.lanes().waiting.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_busy_site_does_not_starve_waiting_ones() {
        let bench = Bench::new(1);
        for (site, name) in [("a", "a1"), ("a", "a2"), ("b", "b1")] {
            bench.schedule(site, name).add_permits(1);
        }
        let order = bench.settled().await;
        let starts: Vec<_> = order.iter().filter(|e| e.ends_with("start")).collect();
        assert_eq!(starts, ["a1:start", "b1:start", "a2:start"]);
    }

    #[tokio::test(start_paused = true)]
    async fn drain_reports_unfinished_work_without_dropping_it() {
        let bench = Bench::new(1);
        let gate = bench.schedule("a", "a1");
        assert!(!bench.scheduler.drain(Duration::ZERO).await);
        assert!(!bench.scheduler.drain(Duration::from_secs(1)).await);
        gate.add_permits(1);
        assert!(bench.scheduler.drain(Duration::from_secs(1)).await);
        assert_eq!(bench.settled().await, ["a1:start", "a1:end"]);
    }
}

//! Keeps what is stored in line with takedowns: the copies of a taken-down site go, its bodies go
//! once nothing else uses them, and a site whose takedown was lifted is read again.
//!
//! Events already do the first for sites whose owner publishes again. This job finds the rest, a
//! few at a time, so that a long list of old takedowns never crowds out live updates.

use std::time::Duration;

use anyhow::Result;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use wisp_at::Resources;
use wisp_projection::TakenDownSites;

use crate::pause;
use crate::policy::error_kind;
use crate::queue::{
    EnqueueResult, Queue, SETTINGS_UPDATE_FAILURE_REASON, SITE_UPDATE_FAILURE_REASON,
};
use crate::work::SharedWork;

const SWEEP_INTERVAL: Duration = Duration::from_secs(30);
const SITES_PER_SWEEP: i64 = 20;
const LIFTED_PER_SWEEP: i64 = 50;
const BODIES_PER_SWEEP: i64 = 500;

pub(crate) struct Sweeper {
    work: SharedWork,
    /// `None` without Redis, and so without revalidation.
    queue: Option<Queue>,
    /// How long an unfinished update may count on a body, as for the ordinary collector.
    claim_seconds: i64,
    stop: CancellationToken,
    /// From when every unfinished update is known to have claimed its bodies.
    collect_from: Option<Instant>,
    /// Sites last reported as waiting for the operator.
    reported: i64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Sweep {
    pub purged: usize,
    pub failed: usize,
    pub lifted: usize,
    pub bodies: u64,
}

impl Sweeper {
    pub fn new(
        work: SharedWork,
        queue: Option<Queue>,
        claim_seconds: i64,
        stop: CancellationToken,
    ) -> Self {
        Self {
            work,
            queue,
            claim_seconds,
            stop,
            collect_from: None,
            reported: 0,
        }
    }

    /// This process has just taken the lead, so no update runs that began before it. If the tables
    /// are there already, every update claims its bodies.
    pub async fn begin(&mut self) {
        if self.work.claims_bodies().await.unwrap_or(false) {
            self.collect_from = Some(Instant::now());
        }
    }

    pub async fn run(mut self) {
        self.begin().await;
        while pause(&self.stop, SWEEP_INTERVAL).await {
            match self.sweep().await {
                Ok(sweep) if sweep != Sweep::default() => {
                    let Sweep {
                        purged,
                        failed,
                        lifted,
                        bodies,
                    } = sweep;
                    info!(purged, failed, lifted, bodies, "[Takedowns] Sweep complete");
                }
                Ok(_) => {}
                Err(error) => warn!(errorKind = error_kind(&error), "[Takedowns] Sweep failed"),
            }
        }
    }

    pub async fn sweep(&mut self) -> Result<Sweep> {
        let mut sweep = Sweep::default();
        self.purge_sites(&mut sweep).await?;
        self.read_lifted(&mut sweep).await?;
        sweep.bodies = self.collect_bodies().await?;
        Ok(sweep)
    }

    async fn purge_sites(&mut self, sweep: &mut Sweep) -> Result<()> {
        let TakenDownSites { sites, waiting } = self.work.taken_down_sites(SITES_PER_SWEEP).await?;
        if !self.work.may_purge() {
            if waiting != self.reported {
                self.reported = waiting;
                warn!(
                    waiting,
                    "[Takedowns] Taken-down sites are not fetched, but their copies stay until WISP_TAKEDOWN_PURGE=on"
                );
            }
            return Ok(());
        }
        for (did, rkey) in sites {
            if self.stop.is_cancelled() {
                break;
            }
            let resources = Resources::new(None, None, Some(&self.stop));
            // The writer looks at the takedown, and for a hold, again under the site lock.
            match self.work.enforce_takedown(&did, &rkey, resources).await {
                Ok(()) => sweep.purged += 1,
                Err(error) => {
                    sweep.failed += 1;
                    warn!(
                        did,
                        rkey,
                        errorKind = error_kind(&error),
                        "[Takedowns] Could not purge a site; will retry"
                    );
                }
            }
        }
        Ok(())
    }

    async fn read_lifted(&self, sweep: &mut Sweep) -> Result<()> {
        let Some(queue) = &self.queue else {
            return Ok(());
        };
        for site in self.work.lifted_sites(LIFTED_PER_SWEEP).await? {
            // The reasons of missed events, which a fence postpones instead of swallowing.
            for reason in [SITE_UPDATE_FAILURE_REASON, SETTINGS_UPDATE_FAILURE_REASON] {
                let queued = queue
                    .enqueue_site_revalidation(&site.did, &site.rkey, reason, "")
                    .await;
                if !matches!(
                    queued,
                    EnqueueResult::Enqueued | EnqueueResult::Deduplicated
                ) {
                    // Full or away: this site and the rest wait for the next sweep.
                    return Ok(());
                }
            }
            self.work.forget_missed(&site).await?;
            sweep.lifted += 1;
        }
        Ok(())
    }

    async fn collect_bodies(&mut self) -> Result<u64> {
        if !self.work.claims_bodies().await? {
            return Ok(0);
        }
        // Tables that only appeared now leave updates under way without claims. Those get as long
        // as the ordinary collector gives them.
        let grace = Duration::from_secs(self.claim_seconds as u64);
        let from = *self
            .collect_from
            .get_or_insert_with(|| Instant::now() + grace);
        if Instant::now() < from {
            return Ok(0);
        }
        let result = self
            .work
            .collect_purged(self.claim_seconds, BODIES_PER_SWEEP)
            .await?;
        Ok(result.deleted)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::tests::{DID, FakeWork};

    fn sweeper(fake: &Arc<FakeWork>) -> Sweeper {
        Sweeper::new(fake.clone(), None, 86_400, CancellationToken::new())
    }

    fn taken_down(rkeys: &[&str]) -> Arc<FakeWork> {
        let fake = Arc::new(FakeWork::default());
        let sites = rkeys.iter().map(|rkey| (DID.into(), rkey.to_string()));
        fake.taken_down.lock().unwrap().extend(sites);
        fake
    }

    #[tokio::test]
    async fn nothing_goes_without_the_operators_word() {
        let fake = taken_down(&["a", "b"]);
        let mut sweeper = sweeper(&fake);
        assert_eq!(sweeper.sweep().await.unwrap(), Sweep::default());
        assert_eq!((fake.count("enforce"), sweeper.reported), (0, 2));
    }

    #[tokio::test]
    async fn one_site_that_fails_does_not_keep_the_others() {
        let fake = taken_down(&["a", "b", "c"]);
        fake.may_purge
            .store(true, std::sync::atomic::Ordering::SeqCst);
        fake.delete_errors.lock().unwrap().push("b".into());
        let sweep = sweeper(&fake).sweep().await.unwrap();
        assert_eq!((sweep.purged, sweep.failed), (2, 1));
        assert_eq!(fake.calls_to("enforce"), ["a", "b", "c"]);
    }

    #[tokio::test(start_paused = true)]
    async fn bodies_wait_for_updates_that_began_before_the_tables() {
        let fake = Arc::new(FakeWork::default());
        let mut late = sweeper(&fake);
        late.sweep().await.unwrap();
        tokio::time::advance(Duration::from_secs(86_399)).await;
        late.sweep().await.unwrap();
        assert_eq!(fake.count("collect-purged"), 0);
        tokio::time::advance(Duration::from_secs(1)).await;
        late.sweep().await.unwrap();
        assert_eq!(fake.count("collect-purged"), 1);

        let stop = CancellationToken::new();
        let early = Sweeper::new(fake.clone(), None, 86_400, stop.clone());
        let job = tokio::spawn(early.run());
        tokio::time::sleep(SWEEP_INTERVAL + Duration::from_secs(1)).await;
        stop.cancel();
        job.await.unwrap();
        assert_eq!(fake.count("collect-purged"), 2);
    }
}

//! Schedule of the content-addressed store's garbage collection and reference repair.

use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use wisp_projection::{CasGcResult, CasReconcileResult};
use wisp_runtime::Env;

use crate::pause;
use crate::work::SharedWork;

const FIRST_RUN_DELAY: Duration = Duration::from_secs(15 * 60);
const MAX_PASSES_PER_TICK: usize = 20;
const RECONCILE_BATCH: i64 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Config {
    /// How long an object must be unreferenced before it may be deleted. Must outlast any update.
    grace_seconds: i64,
    collect_interval: Duration,
    reconcile_interval: Duration,
    batch: i64,
}

impl Config {
    /// Never accepts a value that could shorten the grace period into a data-loss risk.
    fn from_env(env: &Env) -> Self {
        let read = |name: &str, fallback: i64, minimum: i64, maximum: i64| {
            env.get(name)
                .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
                .and_then(|value| value.parse().ok())
                .filter(|value| (minimum..=maximum).contains(value))
                .unwrap_or(fallback)
        };
        let ms = |name, fallback, minimum, maximum| {
            Duration::from_millis(read(name, fallback, minimum, maximum) as u64)
        };
        Self {
            grace_seconds: read("CAS_GC_GRACE_SECONDS", 86_400, 3_600, 30 * 86_400),
            collect_interval: ms("CAS_GC_INTERVAL_MS", 3_600_000, 60_000, 86_400_000),
            reconcile_interval: ms(
                "CAS_GC_RECONCILE_INTERVAL_MS",
                86_400_000,
                3_600_000,
                604_800_000,
            ),
            batch: read("CAS_GC_BATCH", 500, 10, 5_000),
        }
    }
}

/// How long an unfinished update may count on a body nothing references yet.
pub(crate) fn grace_seconds(env: &Env) -> i64 {
    Config::from_env(env).grace_seconds
}

/// The two periodic jobs. Each ends at the next pass boundary once `stop` is cancelled: a pass
/// deletes under row locks and is never dropped.
pub(crate) fn jobs(
    env: &Env,
    work: SharedWork,
    stop: CancellationToken,
) -> [BoxFuture<'static, ()>; 2] {
    let config = Config::from_env(env);
    let (collect_work, collect_stop) = (work.clone(), stop.clone());
    [
        Box::pin(async move {
            let mut delay = FIRST_RUN_DELAY;
            while pause(&collect_stop, delay).await {
                collect(&collect_work, &config, &collect_stop).await;
                delay = config.collect_interval;
            }
        }),
        Box::pin(async move {
            let mut delay = FIRST_RUN_DELAY;
            while pause(&stop, delay).await {
                reconcile(&work, &stop).await;
                delay = config.reconcile_interval;
            }
        }),
    ]
}

/// Repeats only while each pass deletes a full batch, so skipped or failing rows never spin it.
async fn collect(work: &SharedWork, config: &Config, stop: &CancellationToken) -> CasGcResult {
    let mut total = CasGcResult::default();
    let mut passes = 0;
    while passes < MAX_PASSES_PER_TICK && !stop.is_cancelled() {
        let Ok(pass) = work
            .collect_garbage(config.grace_seconds, config.batch)
            .await
        else {
            warn!(passes, "[CasGc] Collection failed");
            return total;
        };
        passes += 1;
        total.deleted += pass.deleted;
        total.skipped += pass.skipped;
        total.failed += pass.failed;
        if pass.deleted < config.batch as u64 {
            break;
        }
    }
    let CasGcResult {
        deleted,
        skipped,
        failed,
    } = total;
    info!(
        passes,
        deleted, skipped, failed, "[CasGc] Collection complete"
    );
    total
}

/// Repeats while passes keep repairing; counts that merely raced with updates wait for next time.
async fn reconcile(work: &SharedWork, stop: &CancellationToken) -> CasReconcileResult {
    let mut total = CasReconcileResult::default();
    let mut passes = 0;
    while passes < MAX_PASSES_PER_TICK && !stop.is_cancelled() {
        let Ok(pass) = work.reconcile_cas(RECONCILE_BATCH).await else {
            warn!(passes, "[CasGc] Reconcile failed");
            return total;
        };
        passes += 1;
        total.repaired += pass.repaired;
        total.raced += pass.raced;
        if pass.repaired == 0 {
            break;
        }
    }
    let CasReconcileResult { repaired, raced } = total;
    info!(passes, repaired, raced, "[CasGc] Reconcile complete");
    total
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::tests::FakeWork;

    fn config(name: &str, value: &str) -> Config {
        Config::from_env(&Env::from([(name.into(), value.into())]))
    }

    #[test]
    fn a_bad_value_never_shortens_the_grace_period() {
        let defaults = Config::from_env(&Env::new());
        assert_eq!(defaults.grace_seconds, 86_400);
        assert_eq!(defaults.collect_interval, Duration::from_secs(3_600));
        assert_eq!(defaults.reconcile_interval, Duration::from_secs(86_400));
        assert_eq!(defaults.batch, 500);
        for value in ["0", "-5", "59", "3599", "soon", "", "1e3", "31536000"] {
            assert_eq!(config("CAS_GC_GRACE_SECONDS", value), defaults, "{value}");
        }
        assert_eq!(config("CAS_GC_GRACE_SECONDS", "3600").grace_seconds, 3_600);
        assert_eq!(config("CAS_GC_INTERVAL_MS", "10"), defaults);
        assert_eq!(
            config("CAS_GC_INTERVAL_MS", "120000").collect_interval,
            Duration::from_secs(120)
        );
        assert_eq!(config("CAS_GC_BATCH", "0"), defaults);
        assert_eq!(config("CAS_GC_BATCH", "100000"), defaults);
    }

    async fn collected(deletions: &[Option<u64>]) -> (CasGcResult, usize) {
        let fake = Arc::new(FakeWork::default());
        fake.garbage
            .lock()
            .unwrap()
            .extend(deletions.iter().copied());
        let work: SharedWork = fake.clone();
        let config = Config::from_env(&Env::new());
        let result = collect(&work, &config, &CancellationToken::new()).await;
        (result, fake.count("collect"))
    }

    #[tokio::test]
    async fn collection_repeats_full_passes_within_a_bound() {
        let (result, passes) = collected(&[Some(500), Some(500), Some(3)]).await;
        assert_eq!((result.deleted, passes), (1_003, 3));
        assert_eq!(collected(&[Some(500); 30]).await.1, MAX_PASSES_PER_TICK);
        assert_eq!(collected(&[Some(0)]).await.1, 1);
        let (result, passes) = collected(&[Some(500), None, Some(500)]).await;
        assert_eq!((result.deleted, passes), (500, 2));
    }

    #[tokio::test]
    async fn reconcile_repeats_while_it_repairs() {
        let fake = Arc::new(FakeWork::default());
        fake.repairs
            .lock()
            .unwrap()
            .extend([Some(4), Some(2), Some(0), Some(9)]);
        let work: SharedWork = fake.clone();
        let result = reconcile(&work, &CancellationToken::new()).await;
        assert_eq!((result.repaired, fake.count("reconcile")), (6, 3));
    }

    #[tokio::test]
    async fn a_stopped_job_starts_no_pass() {
        let fake = Arc::new(FakeWork::default());
        let work: SharedWork = fake.clone();
        let stop = CancellationToken::new();
        stop.cancel();
        collect(&work, &Config::from_env(&Env::new()), &stop).await;
        reconcile(&work, &stop).await;
        for job in jobs(&Env::new(), work, stop) {
            job.await;
        }
        assert_eq!(fake.count("collect") + fake.count("reconcile"), 0);
    }
}

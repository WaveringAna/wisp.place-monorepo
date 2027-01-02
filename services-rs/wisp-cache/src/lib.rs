//! Hosting's in-memory view of public sites and everything that keeps it fresh: manifest and settings
//! lookups, the cache-invalidation subscriber, the revalidation queue, repairs of sites the firehose never
//! delivered, HTML prewarming and the warm mirror.

mod acks;
mod backfill;
mod cursor;
mod env;
mod invalidation;
mod lookup;
mod manifest;
pub mod message;
mod mirror;
mod prewarm;
pub mod revalidate;
mod sites;
#[cfg(test)]
mod testing;
mod tiers;
mod updating;

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use wisp_at::{At, SiteState};
use wisp_runtime::Runtime;
use wisp_store::{ReadHealth, Store};

pub use backfill::request_client;
pub use cursor::state_path;
pub use invalidation::{InvalidationHealth, ReplayState, UpdateListener};
pub use lookup::{Keep, LookupCache, SharedError, Stats};
pub use manifest::Manifest;
pub use revalidate::EnqueueResult;
pub use sites::{LoadedSite, Settings, retry_read};

use backfill::{Allowance, Backfill};
use cursor::Cursor;
use invalidation::Invalidator;
use mirror::{EdgeCatalog, Mirror};
use prewarm::Prewarm;
use revalidate::{BACKFILL_REASON, MANIFEST_MISS_REASON, Queue};
use sites::Sites;
use tiers::Tiers;
use updating::UpdatingSites;

/// Expired lookups are released this often. Most live 10 s, and manifests are large.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// What the edge owns and this crate has to reach.
pub trait EdgeHooks: Send + Sync + 'static {
    /// `domain` is trimmed and lowercase; `kind` is `wisp`, `custom` or unknown.
    fn domain_changed(&self, domain: &str, kind: Option<&str>, custom_domain_id: Option<&str>);
    /// The DID's claims, default claim or site pins changed.
    fn addresses_changed(&self, did: &str);
    /// Invalidations were lost: forget every lookup.
    fn clear_all(&self);
    fn is_taken_down(&self, did: &str, rkey: &str) -> bool;
    /// Sites visitors read here, most recent first, as (did, rkey).
    fn recent_visits(&self) -> Vec<(String, String)>;
}

/// Something that caches per-site state derived from its files or settings.
pub trait Invalidated: Send + Sync {
    /// The site changed; with `settings_only` its files did not.
    fn site(&self, did: &str, rkey: &str, settings_only: bool);
    /// Invalidations were lost: forget everything.
    fn all(&self);
}

/// How to answer a request for a site with no cached row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unknown {
    /// It does not exist: a 404.
    Absent,
    /// It may, so the visitor should retry: a 503. `revalidate` says what became of its repair.
    Miss { revalidate: &'static str },
}

struct Inner {
    sites: Sites,
    updating: Arc<UpdatingSites>,
    prewarm: Prewarm,
    queue: Queue,
    backfill: Option<Backfill>,
    /// Repairs of unknown sites one client may ask for.
    repairs: Allowance,
    hooks: Arc<dyn EdgeHooks>,
    tiers: Arc<dyn Tiers>,
    invalidator: Arc<Invalidator>,
    mirror_config: Option<mirror::Config>,
    redis: Option<redis::Client>,
    stop: CancellationToken,
    /// None until started.
    tasks: Mutex<Option<JoinSet<()>>>,
}

#[derive(Clone)]
pub struct Cache(Arc<Inner>);

impl Cache {
    pub fn new(
        rt: &Runtime,
        store: Store,
        at: At,
        hooks: Arc<dyn EdgeHooks>,
    ) -> anyhow::Result<Self> {
        let lookup: backfill::Lookup = Arc::new(move |did, rkey| {
            let at = at.clone();
            Box::pin(async move { at.lookup_site(&did, &rkey).await })
        });
        Self::with(rt, Arc::new(store), lookup, hooks)
    }

    fn with(
        rt: &Runtime,
        tiers: Arc<dyn Tiers>,
        lookup: backfill::Lookup,
        hooks: Arc<dyn EdgeHooks>,
    ) -> anyhow::Result<Self> {
        let env = &rt.env;
        let sites = Sites::new(rt.db.clone(), env);
        let max_updating = env::leading_positive(env, "WISP_MAX_UPDATING_SITES", 10_000);
        let updating = Arc::new(UpdatingSites::new(max_updating as usize));
        let prewarm = Prewarm::new(tiers.clone());
        let invalidator = Invalidator::new(
            invalidation::Config::from_env(env)?,
            Cursor::new(cursor::path_from_env(env)),
            tiers.clone(),
            sites.clone(),
            updating.clone(),
            prewarm.clone(),
            hooks.clone(),
        );
        Ok(Self(Arc::new(Inner {
            sites,
            updating,
            prewarm,
            queue: Queue::new(rt),
            backfill: Backfill::new(env, lookup),
            repairs: Allowance::new(3, 3, 10_000),
            hooks,
            tiers,
            invalidator: Arc::new(invalidator),
            mirror_config: mirror::Config::from_env(env),
            redis: rt.redis_client.clone(),
            stop: CancellationToken::new(),
            tasks: Mutex::default(),
        })))
    }

    /// The site's manifest, or None when it has no cached row. A row its owner deleted is an empty manifest.
    pub async fn site(&self, did: &str, rkey: &str) -> Result<Option<Arc<Manifest>>, SharedError> {
        self.0.sites.manifest(did, rkey).await
    }

    pub async fn settings(
        &self,
        did: &str,
        rkey: &str,
    ) -> Result<Option<Arc<Settings>>, SharedError> {
        self.0.sites.settings(did, rkey).await
    }

    /// [`Self::site`] and [`Self::settings`] together, waiting for one round trip where possible.
    pub async fn load(&self, did: &str, rkey: &str) -> Result<Option<LoadedSite>, SharedError> {
        self.0.sites.load(did, rkey).await
    }

    /// Whether the firehose service is replacing the site's files right now.
    pub fn is_updating(&self, did: &str, rkey: &str) -> bool {
        self.0.updating.contains(did, rkey)
    }

    pub fn is_taken_down(&self, did: &str, rkey: &str) -> bool {
        self.0.hooks.is_taken_down(did, rkey)
    }

    /// Ask the firehose service to fetch the site again.
    pub async fn enqueue(&self, did: &str, rkey: &str, reason: &str) -> EnqueueResult {
        self.0.queue.enqueue(did, rkey, reason).await
    }

    /// Decide about a site with no cached row, on behalf of `client` (see [`request_client`]).
    ///
    /// The owner's PDS decides where it can be asked: a record it has is repaired while the visitor retries,
    /// one it lacks is a 404. When it cannot be asked, the repair goes out unchecked.
    pub async fn unknown_site(&self, did: &str, rkey: &str, client: &str) -> Unknown {
        // A did:web names a host its owner chooses, free to mint and slow to answer, so it gets no repair.
        if did.starts_with("did:web:") {
            return Unknown::Absent;
        }
        let backfill = self.0.backfill.as_ref();
        let known = match backfill {
            Some(_) if self.is_taken_down(did, rkey) => Some(SiteState::Absent),
            Some(backfill) => backfill.known(did, rkey),
            None => None,
        };
        if known == Some(SiteState::Absent) {
            return Unknown::Absent;
        }
        if !self.0.repairs.allow(client) {
            return Unknown::Miss { revalidate: "none" };
        }
        let state = match (known, backfill) {
            (Some(state), _) => state,
            (None, Some(backfill)) => backfill.check(did, rkey).await,
            (None, None) => SiteState::Unknown,
        };
        let reason = match state {
            SiteState::Absent => return Unknown::Absent,
            SiteState::Present => BACKFILL_REASON,
            SiteState::Unknown => MANIFEST_MISS_REASON,
        };
        let revalidate = self.enqueue(did, rkey, reason).await.as_str();
        Unknown::Miss { revalidate }
    }

    /// Read a visited site's HTML into the hot tier in the background, once until the site changes.
    pub fn warm_html(&self, did: &str, rkey: &str, manifest: &Arc<Manifest>) {
        self.0.prewarm.trigger(did, rkey, manifest);
    }

    /// Tell `listener` about every invalidation of a site. Register before [`Self::start`].
    pub fn on_invalidate(&self, listener: Arc<dyn Invalidated>) {
        let mut listeners = self.0.invalidator.invalidated.write();
        listeners.as_mut().expect("not poisoned").push(listener);
    }

    /// Call `listener` with each site whose update finished, once its old files are purged.
    pub fn on_site_updated(&self, listener: UpdateListener) {
        let mut listeners = self.0.invalidator.updated.write();
        listeners.as_mut().expect("not poisoned").push(listener);
    }

    /// Start the background work; later calls do nothing. The warm mirror waits for `ready`, so it knows
    /// which sites are taken down and which are visited. Without a mirror `ready` is dropped unpolled, so it
    /// must only wait for work that runs elsewhere. `cancel` stops only the mirror: its reads have no client
    /// waiting, so a shutdown aborts them before draining requests.
    pub fn start(
        &self,
        ready: impl Future<Output = ()> + Send + 'static,
        cancel: CancellationToken,
    ) {
        let mut tasks = self.0.tasks.lock().unwrap_or_else(|p| p.into_inner());
        if tasks.is_some() || self.0.stop.is_cancelled() {
            return;
        }
        let tasks = tasks.insert(JoinSet::new());
        let (this, stop) = (self.clone(), self.0.stop.clone());
        tasks.spawn(async move {
            stop.run_until_cancelled(this.sweep()).await;
        });
        match &self.0.redis {
            Some(client) => {
                let (this, client, stop) = (self.clone(), client.clone(), self.0.stop.clone());
                tasks.spawn(async move {
                    let invalidator = this.0.invalidator.clone();
                    tokio::join!(
                        invalidator.run(client, stop.clone()),
                        stop.run_until_cancelled(this.0.queue.keep_alive()),
                    );
                });
            }
            None => tracing::warn!(
                target: "cache-invalidation",
                "[CacheInvalidation] Redis is not configured; cache invalidation disabled"
            ),
        }
        if let Some(mirror) = self.start_mirror(cancel) {
            tasks.spawn(mirror.run(ready));
        }
    }

    fn start_mirror(&self, cancel: CancellationToken) -> Option<Arc<Mirror>> {
        let config = self.0.mirror_config.clone()?;
        if self.0.tiers.warm_usage().is_none() {
            tracing::warn!(
                target: "warm-mirror",
                "WARM_MIRROR needs an object-store cold tier with a warm disk tier; leaving it off"
            );
            return None;
        }
        // Stopped by either: the caller's early abort, or our own shutdown.
        let stopped = self.0.stop.child_token();
        let stop = stopped.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = cancel.cancelled() => stop.cancel(),
                () = stop.cancelled() => {}
            }
        });
        let catalog = EdgeCatalog {
            sites: self.0.sites.clone(),
            updating: self.0.updating.clone(),
            hooks: self.0.hooks.clone(),
        };
        let mirror = Mirror::new(self.0.tiers.clone(), Arc::new(catalog), config, stopped);
        let queue = mirror.clone();
        self.on_site_updated(Arc::new(move |did, rkey| queue.queue_site(did, rkey)));
        tracing::info!(target: "warm-mirror", "Warm mirror enabled");
        Some(mirror)
    }

    async fn sweep(&self) {
        loop {
            tokio::time::sleep(SWEEP_INTERVAL).await;
            self.0.sites.sweep();
            if let Some(backfill) = &self.0.backfill {
                backfill.sweep();
            }
        }
    }

    /// Stop the background work and wait for it: an invalidation being applied finishes, and the replay
    /// cursor is written.
    pub async fn shutdown(&self) {
        self.0.stop.cancel();
        let tasks = self
            .0
            .tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(mut tasks) = tasks {
            while tasks.join_next().await.is_some() {}
        }
        self.0.queue.close().await;
    }

    /// Whether Redis, and so invalidation, is configured.
    pub fn configured(&self) -> bool {
        self.0.redis.is_some()
    }

    /// Invalidation state, without any I/O.
    pub fn health(&self) -> InvalidationHealth {
        self.0.invalidator.health()
    }
}

/// The `/health` body, and whether it is healthy. It fails closed: both the live subscriber and replay must
/// be attached, since replay alone would hide a dead subscriber.
pub fn health_json(
    cache: &InvalidationHealth,
    configured: bool,
    storage: &ReadHealth,
) -> (bool, serde_json::Value) {
    let replaying = cache.replay_connected && cache.replay_state == ReplayState::Healthy;
    let fresh = !configured || (cache.subscriber_connected && replaying);
    let ok = fresh && matches!(storage.status, "healthy" | "not-configured");
    let body = json!({
        "status": if ok { "ok" } else { "degraded" },
        "cacheInvalidation": {
            "configured": configured,
            "subscriberConnected": cache.subscriber_connected,
            "replayConnected": cache.replay_connected,
            "replayState": cache.replay_state,
            "retrying": cache.retrying,
            "gapCount": cache.gap_count,
            "lastGapAt": cache.last_gap_at,
            "lastGapRecoveryAt": cache.last_gap_recovery_at,
            "subscriberRecreations": cache.subscriber_recreations,
        },
        "storage": {
            "configured": storage.configured,
            "status": storage.status,
            "breaker": storage.breaker,
            "consecutiveFailures": storage.consecutive_failures,
            "circuitRejections": storage.circuit_rejections,
            "lastSuccessAgeMs": storage.last_success_age_ms,
            "lastErrorKind": storage.last_error_kind,
        },
    });
    (ok, body)
}

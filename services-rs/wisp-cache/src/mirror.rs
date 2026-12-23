//! Keeps this edge's warm disk holding public sites' files, so first reads stop paying the object store's
//! cold-read latency.
//!
//! A pass copies every body not already on disk, sites this edge's visitors read first and then the rest of
//! `site_cache`, up to a share of the warm tier. It runs at startup and again daily, and each site update
//! mirrors just that site. Copies are written as never accessed, so when visitors need room the warm tier
//! evicts unread copies first, and they skip the hot tier, whose memory is left to visitors.
//!
//! Only content-addressed bodies are mirrored: their name is their content, so a copy never goes stale and
//! invalidation has nothing to purge.

use std::collections::HashSet;
use std::future::Future;
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use futures_util::future::BoxFuture;
use lru::LruCache;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use wisp_runtime::Env;
use wisp_store::{Fill, Kind};

use crate::env::bounded;
use crate::manifest::Manifest;
use crate::sites::{ListedSite, Sites};
use crate::tiers::Tiers;
use crate::updating::site_key;

const SITE_PAGE: usize = 25;
/// Long enough for the read replica to catch up with the row the update just wrote, and for a burst of
/// updates to one site to collapse into one mirror.
const UPDATE_DELAY: Duration = Duration::from_secs(10);
/// After the cold tier's breaker opened or the site listing failed. Bodies already warm cost no S3 read.
const RETRY_DELAY: Duration = Duration::from_secs(5 * 60);
/// Visitors evict copies as the warm tier fills, and new visits change what comes first.
const REPASS_DELAY: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_PENDING_SITES: usize = 10_000;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Config {
    concurrency: usize,
    fill_percent: u64,
}

impl Config {
    /// The mirror is off unless WARM_MIRROR is exactly `true`.
    pub fn from_env(env: &Env) -> Option<Self> {
        if env.get("WARM_MIRROR").map(|v| v.trim()) != Some("true") {
            return None;
        }
        let number = |name, fallback, max| bounded(env.get(name), fallback, 1, max);
        Some(Self {
            concurrency: number("WARM_MIRROR_CONCURRENCY", 2, 16) as usize,
            fill_percent: number("WARM_MIRROR_FILL_PERCENT", 80, 95),
        })
    }
}

/// Where the mirror reads its sites from.
pub(crate) trait Catalog: Send + Sync + 'static {
    fn list<'a>(
        &'a self,
        after: &'a (String, String),
        limit: usize,
    ) -> BoxFuture<'a, sqlx::Result<Vec<ListedSite>>>;
    fn read<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
    ) -> BoxFuture<'a, sqlx::Result<Option<Arc<Manifest>>>>;
    /// Sites this edge's visitors read, most recent first.
    fn recent(&self) -> Vec<(String, String)>;
    fn is_taken_down(&self, did: &str, rkey: &str) -> bool;
    fn is_updating(&self, did: &str, rkey: &str) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Budget,
    ColdUnavailable,
}

impl Stop {
    fn as_str(self) -> &'static str {
        match self {
            Self::Budget => "budget",
            Self::ColdUnavailable => "cold-unavailable",
        }
    }
}

/// One pass or one site update: what it has seen and done.
#[derive(Default)]
struct Run {
    sites: AtomicU64,
    skipped_sites: AtomicU64,
    keys: AtomicU64,
    fetched: AtomicU64,
    already_warm: AtomicU64,
    skipped: AtomicU64,
    failed: AtomicU64,
    bytes: AtomicU64,
    /// The first reason to end early.
    stop: OnceLock<Stop>,
}

impl Run {
    fn count(&self, outcome: &'static str, bytes: u64) {
        let counter = match outcome {
            "fetched" => &self.fetched,
            "already-warm" => &self.already_warm,
            "skipped" => &self.skipped,
            _ => &self.failed,
        };
        add(counter, 1);
        add(&self.bytes, bytes);
        metrics::counter!("hosting_warm_mirror_objects_total", "outcome" => outcome).increment(1);
        if bytes > 0 {
            metrics::counter!("hosting_warm_mirror_bytes_total").increment(bytes);
        }
    }

    fn log(&self, message: &str, site: Option<(&str, &str)>, outcome: &str, started: Instant) {
        let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        tracing::info!(
            target: "warm-mirror",
            did = site.map(|(did, _)| did),
            rkey = site.map(|(_, rkey)| rkey),
            outcome,
            sites = get(&self.sites),
            skippedSites = get(&self.skipped_sites),
            keys = get(&self.keys),
            fetched = get(&self.fetched),
            alreadyWarm = get(&self.already_warm),
            skipped = get(&self.skipped),
            failed = get(&self.failed),
            bytes = get(&self.bytes),
            durationMs = started.elapsed().as_millis() as u64,
            "{message}"
        );
    }
}

fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}

/// The bodies a run has already looked at, by hash: a pass sees every public file, and holding their keys
/// would take hundreds of megabytes. Two keys sharing a hash only leaves one of them to be read on demand.
#[derive(Default)]
struct Visited {
    hasher: RandomState,
    hashes: HashSet<u64>,
}

impl Visited {
    fn insert(&mut self, key: &str) -> bool {
        self.hashes.insert(self.hasher.hash_one(key))
    }
}

pub(crate) struct Mirror {
    tiers: Arc<dyn Tiers>,
    catalog: Arc<dyn Catalog>,
    config: Config,
    /// Shared by the pass and site updates, so together they never exceed the configured fetches.
    slots: Arc<Semaphore>,
    /// Updated sites by when they are due. All wait the same delay, so insertion order is due order.
    pending: Mutex<LruCache<String, (String, String, Instant)>>,
    queued: Notify,
    cancel: CancellationToken,
    budget_logged: AtomicBool,
}

impl Mirror {
    pub fn new(
        tiers: Arc<dyn Tiers>,
        catalog: Arc<dyn Catalog>,
        config: Config,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            tiers,
            catalog,
            slots: Arc::new(Semaphore::new(config.concurrency)),
            config,
            pending: Mutex::new(LruCache::unbounded()),
            queued: Notify::new(),
            cancel,
            budget_logged: AtomicBool::new(false),
        })
    }

    /// Run passes and site updates until cancelled. The first pass waits for `ready`.
    pub async fn run(self: Arc<Self>, ready: impl Future<Output = ()> + Send) {
        let passes = async {
            ready.await;
            loop {
                let delay = self.run_pass().await;
                tokio::time::sleep(delay).await;
            }
        };
        let updates = self.run_updates();
        // Dropping the work is what aborts it: a copy cut short leaves nothing behind.
        tokio::select! {
            () = self.cancel.cancelled() => {}
            _ = async { tokio::join!(passes, updates) } => {}
        }
    }

    fn pending(&self) -> MutexGuard<'_, LruCache<String, (String, String, Instant)>> {
        self.pending.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Mirror one site's current files after the update delay; repeats within it coalesce.
    pub fn queue_site(&self, did: &str, rkey: &str) {
        let key = site_key(did, rkey);
        let due = Instant::now() + UPDATE_DELAY;
        let mut pending = self.pending();
        pending.pop(&key);
        pending.put(key, (did.to_owned(), rkey.to_owned(), due));
        if pending.len() > MAX_PENDING_SITES {
            pending.pop_lru();
        }
        drop(pending);
        self.queued.notify_one();
    }

    fn has_room_for(&self, size: u64) -> bool {
        let Some(usage) = self.tiers.warm_usage() else {
            return false;
        };
        let budget =
            (u128::from(usage.max_bytes) * u128::from(self.config.fill_percent) / 100) as u64;
        if usage.used_bytes.saturating_add(size) <= budget {
            self.budget_logged.store(false, Ordering::Relaxed);
            return true;
        }
        if !self.budget_logged.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                target: "warm-mirror",
                usedBytes = usage.used_bytes,
                budgetBytes = budget,
                fillPercent = self.config.fill_percent,
                "Warm mirror reached its share of the warm tier; not filling further"
            );
        }
        false
    }

    /// Copy one body into warm unless it is there already.
    async fn mirror_key(&self, key: &str, run: &Run) -> Option<Stop> {
        let result: anyhow::Result<Option<Fill>> = async {
            // Checked apart from the copy, which would count as a visit and reorder the LRU.
            if self.tiers.warm_has(key).await? {
                return Ok(Some(Fill::AlreadyWarm));
            }
            if !self.has_room_for(0) {
                return Ok(None);
            }
            let admit = |size| self.has_room_for(size);
            self.tiers.fill_warm(key, &admit).await.map(Some)
        }
        .await;
        let (outcome, bytes, stop) = match result {
            Ok(None) => return Some(Stop::Budget),
            Ok(Some(Fill::Copied(bytes))) => ("fetched", bytes, None),
            Ok(Some(Fill::AlreadyWarm)) => ("already-warm", 0, None),
            // Not in the object store either: serving repairs it on demand.
            Ok(Some(Fill::Missing)) => ("skipped", 0, None),
            Ok(Some(Fill::Rejected)) => ("skipped", 0, Some(Stop::Budget)),
            Err(error) => {
                tracing::debug!(target: "warm-mirror", key, "Warm mirror could not copy a key");
                // An open breaker means every read would fail; one key's failure is just that key.
                let breaker_open =
                    wisp_store::unavailable(&error).is_some_and(|e| e.kind == Kind::CircuitOpen);
                ("failed", 0, breaker_open.then_some(Stop::ColdUnavailable))
            }
        };
        run.count(outcome, bytes);
        stop
    }

    fn is_skipped(&self, did: &str, rkey: &str) -> bool {
        // An updating site is mirrored by its own update event once the download finishes.
        self.catalog.is_taken_down(did, rkey) || self.catalog.is_updating(did, rkey)
    }

    /// Start copying the manifest's bodies, waiting for a free slot before each.
    async fn mirror_site(
        self: &Arc<Self>,
        manifest: &Manifest,
        run: &Arc<Run>,
        visited: &mut Visited,
        copies: &mut JoinSet<()>,
    ) {
        for key in manifest.served_objects() {
            if run.stop.get().is_some() {
                return;
            }
            if !visited.insert(key) {
                continue;
            }
            let slot = self.slot().await;
            while copies.try_join_next().is_some() {}
            if run.stop.get().is_some() {
                return;
            }
            add(&run.keys, 1);
            let (this, run, key) = (self.clone(), run.clone(), key.to_owned());
            copies.spawn(async move {
                let _slot = slot;
                if let Some(stop) = this.mirror_key(&key, &run).await {
                    let _ = run.stop.set(stop);
                }
            });
        }
    }

    async fn slot(&self) -> OwnedSemaphorePermit {
        let slots = self.slots.clone();
        slots.acquire_owned().await.expect("never closed")
    }

    /// Mirror every public site once. Returns how long to wait before the next pass.
    async fn run_pass(self: &Arc<Self>) -> Duration {
        let started = Instant::now();
        let run = Arc::new(Run::default());
        let mut copies = JoinSet::new();
        let listed = self.pass_over_sites(&run, &mut copies).await;
        while copies.join_next().await.is_some() {}
        // Database errors can carry connection details; the outcome says enough.
        let outcome = match (listed, run.stop.get()) {
            (Err(_), _) => "database-unavailable",
            (Ok(()), Some(stop)) => stop.as_str(),
            (Ok(()), None) => "complete",
        };
        run.log("Warm mirror pass finished", None, outcome, started);
        match outcome {
            "database-unavailable" | "cold-unavailable" => RETRY_DELAY,
            _ => REPASS_DELAY,
        }
    }

    async fn pass_over_sites(
        self: &Arc<Self>,
        run: &Arc<Run>,
        copies: &mut JoinSet<()>,
    ) -> sqlx::Result<()> {
        let mut visited = Visited::default();
        // Visited sites go first, so a warm tier too small for every site holds the ones people here open.
        let mut done = HashSet::new();
        for (did, rkey) in self.catalog.recent() {
            if run.stop.get().is_some() {
                return Ok(());
            }
            if !done.insert(site_key(&did, &rkey)) {
                continue;
            }
            let manifest = self.catalog.read(&did, &rkey).await?;
            match manifest.filter(|m| !m.is_empty() && !self.is_skipped(&did, &rkey)) {
                Some(manifest) => {
                    add(&run.sites, 1);
                    self.mirror_site(&manifest, run, &mut visited, copies).await;
                }
                None => add(&run.skipped_sites, 1),
            }
        }
        let mut after = (String::new(), String::new());
        while run.stop.get().is_none() {
            let page = self.catalog.list(&after, SITE_PAGE).await?;
            let is_last = page.len() < SITE_PAGE;
            for site in page {
                after = (site.did, site.rkey);
                let (did, rkey) = (&after.0, &after.1);
                if done.contains(&site_key(did, rkey)) {
                    continue;
                }
                match site.manifest.filter(|_| !self.is_skipped(did, rkey)) {
                    Some(manifest) => {
                        add(&run.sites, 1);
                        self.mirror_site(&manifest, run, &mut visited, copies).await;
                    }
                    None => add(&run.skipped_sites, 1),
                }
                if run.stop.get().is_some() {
                    break;
                }
            }
            if is_last {
                break;
            }
        }
        Ok(())
    }

    async fn run_updates(self: &Arc<Self>) {
        loop {
            let next = self.pending().peek_lru().map(|(_, (_, _, due))| *due);
            match next {
                None => self.queued.notified().await,
                Some(due) if due > Instant::now() => tokio::time::sleep_until(due).await,
                Some(_) => {
                    let site = self.pending().pop_lru();
                    if let Some((_, (did, rkey, _))) = site {
                        self.update_site(&did, &rkey).await;
                    }
                }
            }
        }
    }

    async fn update_site(self: &Arc<Self>, did: &str, rkey: &str) {
        if self.catalog.is_updating(did, rkey) {
            self.queue_site(did, rkey);
            return;
        }
        if self.catalog.is_taken_down(did, rkey) {
            return;
        }
        let started = Instant::now();
        let manifest = match self.catalog.read(did, rkey).await {
            Ok(Some(manifest)) => manifest,
            Ok(None) => return,
            Err(_) => {
                tracing::warn!(
                    target: "warm-mirror",
                    did,
                    rkey,
                    "Warm mirror could not load an updated site"
                );
                return;
            }
        };
        let run = Arc::new(Run::default());
        add(&run.sites, 1);
        let mut copies = JoinSet::new();
        self.mirror_site(&manifest, &run, &mut Visited::default(), &mut copies)
            .await;
        while copies.join_next().await.is_some() {}
        let outcome = run.stop.get().map_or("complete", |stop| stop.as_str());
        run.log(
            "Warm mirror site update finished",
            Some((did, rkey)),
            outcome,
            started,
        );
    }
}

/// The real catalog: the database, and what the rest of the edge knows about each site.
pub(crate) struct EdgeCatalog {
    pub sites: Sites,
    pub updating: Arc<crate::updating::UpdatingSites>,
    pub hooks: Arc<dyn crate::EdgeHooks>,
}

impl Catalog for EdgeCatalog {
    fn list<'a>(
        &'a self,
        after: &'a (String, String),
        limit: usize,
    ) -> BoxFuture<'a, sqlx::Result<Vec<ListedSite>>> {
        Box::pin(self.sites.list(&after.0, &after.1, limit))
    }

    fn read<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
    ) -> BoxFuture<'a, sqlx::Result<Option<Arc<Manifest>>>> {
        Box::pin(self.sites.read_manifest(did, rkey, None))
    }

    fn recent(&self) -> Vec<(String, String)> {
        self.hooks.recent_visits()
    }

    fn is_taken_down(&self, did: &str, rkey: &str) -> bool {
        self.hooks.is_taken_down(did, rkey)
    }

    fn is_updating(&self, did: &str, rkey: &str) -> bool {
        self.updating.contains(did, rkey)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FakeTiers, html_site, key_for};

    /// A record key and its files; None is a deleted site.
    type FakeSite = (&'static str, Option<Vec<&'static str>>);

    /// Sites in key order.
    #[derive(Default)]
    struct FakeCatalog {
        sites: Mutex<Vec<FakeSite>>,
        recent: Vec<&'static str>,
        taken_down: Vec<&'static str>,
        updating: Mutex<Vec<&'static str>>,
        fails: AtomicBool,
    }

    impl Catalog for FakeCatalog {
        fn list<'a>(
            &'a self,
            after: &'a (String, String),
            limit: usize,
        ) -> BoxFuture<'a, sqlx::Result<Vec<ListedSite>>> {
            Box::pin(async move {
                if self.fails.load(Ordering::SeqCst) {
                    return Err(sqlx::Error::PoolTimedOut);
                }
                let sites = self.sites.lock().unwrap();
                let page = sites
                    .iter()
                    .filter(|(rkey, _)| *rkey > &*after.1)
                    .take(limit);
                Ok(page
                    .map(|(rkey, files)| ListedSite {
                        did: "d".into(),
                        rkey: rkey.to_string(),
                        manifest: files.as_ref().map(|files| html_site(files)),
                    })
                    .collect())
            })
        }

        fn read<'a>(
            &'a self,
            _: &'a str,
            rkey: &'a str,
        ) -> BoxFuture<'a, sqlx::Result<Option<Arc<Manifest>>>> {
            Box::pin(async move {
                let sites = self.sites.lock().unwrap();
                let site = sites.iter().find(|(name, _)| *name == rkey);
                Ok(site.map(|(_, files)| Arc::new(html_site(files.as_deref().unwrap_or(&[])))))
            })
        }

        fn recent(&self) -> Vec<(String, String)> {
            self.recent
                .iter()
                .map(|rkey| ("d".into(), rkey.to_string()))
                .collect()
        }

        fn is_taken_down(&self, _: &str, rkey: &str) -> bool {
            self.taken_down.contains(&rkey)
        }

        fn is_updating(&self, _: &str, rkey: &str) -> bool {
            self.updating.lock().unwrap().contains(&rkey)
        }
    }

    fn tiers(files: &[(&str, u64)]) -> Arc<FakeTiers> {
        let tiers = FakeTiers::default();
        *tiers.cold.lock().unwrap() = files.iter().map(|(n, size)| (key_for(n), *size)).collect();
        Arc::new(tiers)
    }

    fn catalog(sites: &[(&'static str, &[&'static str])]) -> FakeCatalog {
        let sites = sites
            .iter()
            .map(|(rkey, files)| (*rkey, Some(files.to_vec())));
        FakeCatalog {
            sites: Mutex::new(sites.collect()),
            ..FakeCatalog::default()
        }
    }

    struct Running {
        mirror: Arc<Mirror>,
        task: tokio::task::JoinHandle<()>,
    }

    fn start(tiers: &Arc<FakeTiers>, catalog: Arc<FakeCatalog>) -> Running {
        let config = Config {
            concurrency: 2,
            fill_percent: 50,
        };
        let mirror = Mirror::new(tiers.clone(), catalog, config, CancellationToken::new());
        let task = tokio::spawn(mirror.clone().run(async {}));
        Running { mirror, task }
    }

    impl Running {
        async fn stop(self) {
            self.mirror.cancel.cancel();
            self.task.await.unwrap();
        }
    }

    /// With time paused this lets everything that is not waiting longer finish.
    async fn settle() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    fn warm(tiers: &FakeTiers) -> Vec<String> {
        let mut keys: Vec<_> = tiers.warm.lock().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    }

    #[test]
    fn is_off_unless_asked_for_exactly() {
        let config = |pairs: &[(&str, &str)]| {
            Config::from_env(
                &pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )
        };
        assert_eq!(config(&[]), None);
        assert_eq!(config(&[("WARM_MIRROR", "1")]), None);
        let read = |concurrency, fill| {
            let config = config(&[
                ("WARM_MIRROR", " true "),
                ("WARM_MIRROR_CONCURRENCY", concurrency),
                ("WARM_MIRROR_FILL_PERCENT", fill),
            ]);
            config.map(|c| (c.concurrency, c.fill_percent))
        };
        assert_eq!(read("16", "95"), Some((16, 95)));
        assert_eq!(read("17", "96"), Some((2, 80)));
        assert_eq!(read("0", "0"), Some((2, 80)));
    }

    #[tokio::test(start_paused = true)]
    async fn copies_what_is_missing_once_with_bounded_concurrency() {
        let tiers = tiers(&[("a", 1), ("b", 1), ("c", 1), ("shared", 1)]);
        tiers.warm.lock().unwrap().insert(key_for("a"), 1);
        let sites = catalog(&[
            ("s1", &["a", "b", "shared"]),
            ("s2", &["c", "shared", "gone"]),
        ]);
        let running = start(&tiers, Arc::new(sites));
        settle().await;
        assert_eq!(warm(&tiers), ["a", "b", "c", "shared"].map(key_for));
        assert_eq!(tiers.fills.load(Ordering::SeqCst), 4);
        assert_eq!(tiers.peak_fills.load(Ordering::SeqCst), 2);

        // The daily pass puts back only what visitors evicted.
        tiers.take_reads();
        tiers.warm.lock().unwrap().remove(&key_for("b"));
        tokio::time::sleep(REPASS_DELAY).await;
        let mut reads = tiers.take_reads();
        reads.sort();
        assert_eq!(reads, [key_for("b"), key_for("gone")]);
        running.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn walks_every_page_and_skips_sites_serving_would_not_read() {
        const NAMES: [&str; 30] = [
            "s00", "s01", "s02", "s03", "s04", "s05", "s06", "s07", "s08", "s09", "s10", "s11",
            "s12", "s13", "s14", "s15", "s16", "s17", "s18", "s19", "s20", "s21", "s22", "s23",
            "s24", "s25", "s26", "s27", "s28", "s29",
        ];
        let tiers = tiers(&NAMES.map(|name| (name, 1)));
        let mut sites = FakeCatalog::default();
        *sites.sites.get_mut().unwrap() = NAMES.map(|name| (name, Some(vec![name]))).into();
        sites.sites.get_mut().unwrap()[3].1 = None;
        sites.taken_down = vec!["s04"];
        sites.updating = Mutex::new(vec!["s05"]);
        let running = start(&tiers, Arc::new(sites));
        settle().await;
        let expected: Vec<_> = NAMES
            .iter()
            .filter(|name| !["s03", "s04", "s05"].contains(name))
            .map(|name| key_for(name))
            .collect();
        assert_eq!(warm(&tiers), expected);
        running.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn visited_sites_fill_a_small_share_first() {
        // Half of 1000 bytes may be filled.
        let tiers = tiers(&[("a", 300), ("b", 300), ("c", 300)]);
        let mut sites = catalog(&[("a", &["a"]), ("b", &["b"]), ("c", &["c"])]);
        sites.recent = vec!["gone", "b", "b"];
        let running = start(&tiers, Arc::new(sites));
        settle().await;
        assert_eq!(warm(&tiers), [key_for("b")]);
        running.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn one_bad_body_is_skipped_and_an_open_breaker_retries_later() {
        let tiers = tiers(&[("a", 1), ("b", 1)]);
        tiers.fail(&key_for("a"));
        let sites = Arc::new(catalog(&[("s", &["a", "b"])]));
        let running = start(&tiers, sites.clone());
        settle().await;
        assert_eq!(warm(&tiers), [key_for("b")]);
        running.stop().await;

        sites.fails.store(true, Ordering::SeqCst);
        tiers.recover();
        let running = start(&tiers, sites.clone());
        settle().await;
        sites.fails.store(false, Ordering::SeqCst);
        tokio::time::sleep(RETRY_DELAY).await;
        assert_eq!(warm(&tiers), ["a", "b"].map(key_for));
        running.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_updates_mirrors_the_site_once_after_it_settles() {
        let tiers = tiers(&[("new", 1), ("hidden", 1)]);
        let mut sites = catalog(&[]);
        sites.taken_down = vec!["bad"];
        let sites = Arc::new(sites);
        let running = start(&tiers, sites.clone());
        settle().await;
        sites
            .sites
            .lock()
            .unwrap()
            .extend([("bad", Some(vec!["hidden"])), ("s", Some(vec!["new"]))]);
        sites.updating.lock().unwrap().push("s");
        for _ in 0..3 {
            running.mirror.queue_site("d", "s");
            running.mirror.queue_site("d", "bad");
        }
        tokio::time::sleep(UPDATE_DELAY - Duration::from_secs(1)).await;
        assert_eq!(tiers.fills.load(Ordering::SeqCst), 0);
        // Still downloading when due, so it waits another delay.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(tiers.fills.load(Ordering::SeqCst), 0);
        sites.updating.lock().unwrap().clear();
        tokio::time::sleep(UPDATE_DELAY).await;
        assert_eq!(warm(&tiers), [key_for("new")]);
        assert_eq!(tiers.fills.load(Ordering::SeqCst), 1);
        running.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_aborts_copies_in_flight() {
        let tiers = tiers(&[("a", 1), ("b", 1), ("c", 1)]);
        let gate = tiers.hold_reads();
        let running = start(&tiers, Arc::new(catalog(&[("s", &["a", "b", "c"])])));
        settle().await;
        assert_eq!(tiers.fills.load(Ordering::SeqCst), 2);
        running.stop().await;
        drop(gate);
        settle().await;
        assert!(warm(&tiers).is_empty());
        assert_eq!(tiers.fills.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_pass_waits_until_ready() {
        let tiers = tiers(&[("a", 1)]);
        let config = Config {
            concurrency: 1,
            fill_percent: 50,
        };
        let sites = Arc::new(catalog(&[("s", &["a"])]));
        let mirror = Mirror::new(tiers.clone(), sites, config, CancellationToken::new());
        let (ready, wait) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(mirror.clone().run(async move {
            let _ = wait.await;
        }));
        settle().await;
        assert_eq!(tiers.fills.load(Ordering::SeqCst), 0);
        ready.send(()).unwrap();
        settle().await;
        assert_eq!(warm(&tiers), [key_for("a")]);
        Running { mirror, task }.stop().await;
    }
}

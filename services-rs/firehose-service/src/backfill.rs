//! Backfill of sites that already exist, run beside live intake.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::{task::JoinSet, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use url::form_urlencoded;
use wisp_at::{At, Lookup, Opts, Resources};
use wisp_projection::Db;
use wisp_runtime::Env;
use wisp_writer::{UpdateOptions, Writer, is_taken_down};

use crate::{config::Config, error_kind};

const OPERATION_DEADLINE: Duration = Duration::from_secs(5 * 60);
const TRANSFER_BUDGET_BYTES: u64 = 1024 * 1024 * 1024;

const HYDRANT_LIMITS: ScanLimits = ScanLimits {
    page_size: 1000,
    max_pages: 10_000,
    max_dids: 5_000_000,
};

/// The backfill was cancelled by shutdown, which is not a failure.
#[derive(Debug, thiserror::Error)]
#[error("Backfill cancelled")]
pub struct Cancelled;

/// Everything a backfill reads and writes.
pub trait Repos: Clone + Send + Sync + 'static {
    fn known_dids(&self) -> impl Future<Output = Result<Vec<String>>> + Send;
    fn hydrant_page(
        &self,
        base_url: &str,
        cursor: Option<&str>,
        limit: usize,
        resources: &Resources,
    ) -> impl Future<Output = Result<Vec<Value>>> + Send;
    fn site_keys(
        &self,
        did: &str,
        resources: &Resources,
    ) -> impl Future<Output = Result<Vec<String>>> + Send;
    /// The CID of the current record, or `None` when the site is gone or cannot be read.
    fn record_cid(
        &self,
        site: &Site,
        resources: &Resources,
    ) -> impl Future<Output = Option<String>> + Send;
    /// The CID of the record whose files are all in cold storage.
    fn synced_cid(&self, site: &Site) -> impl Future<Output = Result<Option<String>>> + Send;
    fn update_site(
        &self,
        site: &Site,
        options: UpdateOptions,
    ) -> impl Future<Output = Result<()>> + Send;
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Site {
    pub did: Arc<str>,
    pub rkey: String,
}

#[derive(Clone)]
pub struct LiveRepos {
    /// For the indexer; a PDS is only ever read through the writer.
    pub at: At,
    pub db: Db,
    pub writer: Writer,
}

impl Repos for LiveRepos {
    async fn known_dids(&self) -> Result<Vec<String>> {
        self.db.list_all_known_dids().await
    }

    async fn hydrant_page(
        &self,
        base_url: &str,
        cursor: Option<&str>,
        limit: usize,
        resources: &Resources,
    ) -> Result<Vec<Value>> {
        let options = Opts {
            allow_localhost: true,
            ..Opts::accept_json()
        };
        let url = hydrant_url(base_url, cursor, limit);
        let page = self
            .at
            .client
            .json::<Value>(&url, &options, Some(resources))
            .await?;
        match page {
            Value::Array(rows) => Ok(rows),
            _ => bail!("Hydrant pagination failed: INVALID_PAGE"),
        }
    }

    async fn site_keys(&self, did: &str, resources: &Resources) -> Result<Vec<String>> {
        match self.writer.list_sites(did, Some(resources)).await {
            Ok(sites) => Ok(sites.into_iter().map(|site| site.rkey).collect()),
            Err(error) if is_taken_down(&error) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    async fn record_cid(&self, site: &Site, resources: &Resources) -> Option<String> {
        let Site { did, rkey } = site;
        let lookup = self
            .writer
            .fetch_site_record_outcome(did, rkey, Some(resources))
            .await;
        match lookup {
            Ok(Lookup::Present { cid, .. }) => Some(cid),
            Ok(Lookup::Absent { .. }) => None,
            Err(error) if is_taken_down(&error) => None,
            Err(error) => {
                error!(
                    did = %did,
                    rkey,
                    errorKind = %error_kind(&error),
                    "Failed to fetch site record"
                );
                None
            }
        }
    }

    async fn synced_cid(&self, site: &Site) -> Result<Option<String>> {
        let cache = self.db.get_site_cache(&site.did, &site.rkey).await?;
        Ok(cache
            .filter(|cache| cache.cold_synced)
            .map(|cache| cache.record_cid))
    }

    async fn update_site(&self, site: &Site, options: UpdateOptions) -> Result<()> {
        self.writer
            .update_site(&site.did, &site.rkey, options)
            .await
    }
}

fn hydrant_url(base_url: &str, cursor: Option<&str>, limit: usize) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    query.append_pair("limit", &limit.to_string());
    if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
        query.append_pair("cursor", cursor);
    }
    let base_url = base_url.strip_suffix('/').unwrap_or(base_url);
    format!("{base_url}/repos?{}", query.finish())
}

#[derive(Clone, Copy)]
struct ScanLimits {
    page_size: usize,
    max_pages: usize,
    max_dids: usize,
}

/// Enumerates every repo an indexer tracks, including ones we have never seen.
///
/// The cursor is the last DID of a page. A broken upstream cursor cannot make the scan endless.
async fn scan_hydrant<R: Repos>(
    repos: &R,
    base_url: &str,
    limits: ScanLimits,
    cancel: &CancellationToken,
) -> Result<Vec<Arc<str>>> {
    let resources = Resources::new(None, None, Some(cancel));
    let mut seen = HashSet::<Arc<str>>::new();
    let mut dids = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..limits.max_pages {
        ensure_active(cancel)?;
        let page = repos
            .hydrant_page(base_url, cursor.as_deref(), limits.page_size, &resources)
            .await;
        ensure_active(cancel)?;
        let rows = page?;

        let did_of = |row: &Value| {
            let did = row.get("did")?.as_str()?;
            (!did.is_empty()).then(|| did.to_owned())
        };
        for did in rows.iter().filter_map(did_of) {
            let did: Arc<str> = did.into();
            if seen.insert(did.clone()) {
                dids.push(did);
            }
            if dids.len() > limits.max_dids {
                bail!("Hydrant pagination failed: DID_LIMIT");
            }
        }

        let last = rows.last().and_then(did_of);
        if last.is_none() || rows.len() < limits.page_size {
            return Ok(dids);
        }
        if last == cursor {
            bail!("Hydrant pagination failed: REPEATED_CURSOR");
        }
        cursor = last;
    }
    bail!("Hydrant pagination failed: PAGE_LIMIT")
}

fn ensure_active(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    Ok(())
}

/// Runs a fixed number of workers over `items`. Cancelling admits nothing new but waits for
/// admitted work, so shared dependencies can be closed safely afterwards.
async fn run_window<T, F, W>(
    items: Vec<T>,
    concurrency: usize,
    cancel: &CancellationToken,
    worker: F,
) -> Result<()>
where
    T: Send + 'static,
    F: Fn(T) -> W + Clone + Send + 'static,
    W: Future<Output = ()> + Send,
{
    let workers = concurrency.min(items.len());
    let items = Arc::new(Mutex::new(items.into_iter()));
    let mut tasks = JoinSet::new();
    for _ in 0..workers {
        let (items, cancel, worker) = (items.clone(), cancel.clone(), worker.clone());
        tasks.spawn(async move {
            while !cancel.is_cancelled() {
                let item = items.lock().expect("item queue is never poisoned").next();
                let Some(item) = item else { return };
                worker(item).await;
            }
        });
    }
    let mut result = Ok(());
    while let Some(finished) = tasks.join_next().await {
        result = result.and(finished.context("Backfill worker panicked"));
    }
    result
}

#[derive(Clone, Debug)]
pub struct BackfillOptions {
    pub hydrant_url: Option<String>,
    pub concurrency: usize,
    pub discover_only: bool,
    pub force_rewrite_html: bool,
    pub force_download: bool,
}

impl BackfillOptions {
    pub fn new(config: &Config, env: &Env) -> Self {
        let is_enabled = |name: &str| env.get(name).is_some_and(|value| value == "true");
        Self {
            hydrant_url: config.hydrant_url.clone(),
            concurrency: config.backfill_concurrency,
            discover_only: config.is_db_fill_only,
            force_rewrite_html: is_enabled("BACKFILL_FORCE_REWRITE_HTML"),
            force_download: is_enabled("BACKFILL_FORCE_DOWNLOAD"),
        }
    }
}

/// Runs a whole backfill. Single repos and sites may fail without failing it.
pub async fn run_backfill<R: Repos>(
    repos: R,
    options: BackfillOptions,
    cancel: CancellationToken,
) -> Result<()> {
    info!("Starting backfill mode");
    let begun = Instant::now();
    if options.force_rewrite_html {
        info!("Forcing HTML rewrite for all sites");
    }
    if options.force_download {
        info!("Forcing full file download/write for all backfilled sites");
    }
    let sites = discover_sites(&repos, &options, &cancel).await?;
    if options.discover_only {
        info!("DB fill only mode enabled; skipping phase 3/3 cache backfill");
        return Ok(());
    }
    let counts = backfill_sites(repos, sites, &options, &cancel).await?;
    if cancel.is_cancelled() {
        info!("Backfill cancelled after admitted work drained");
        return Ok(());
    }
    let seconds = begun.elapsed().as_secs_f64().round() as u64;
    let elapsed = match seconds / 60 {
        0 => format!("{seconds}s"),
        minutes => format!("{minutes}m {}s", seconds % 60),
    };
    info!(
        "Complete: {} processed, {} skipped, {} failed ({elapsed} elapsed)",
        counts.processed, counts.skipped, counts.failed
    );
    Ok(())
}

#[derive(Default)]
struct Discovery {
    dids_processed: usize,
    dids_failed: usize,
    sites: HashMap<Arc<str>, Vec<String>>,
    site_count: usize,
}

async fn discover_sites<R: Repos>(
    repos: &R,
    options: &BackfillOptions,
    cancel: &CancellationToken,
) -> Result<Vec<Site>> {
    let dids: Vec<Arc<str>> = if let Some(url) = &options.hydrant_url {
        info!("Phase 1/3: Collecting DIDs from configured hydrant");
        let dids = scan_hydrant(repos, url, HYDRANT_LIMITS, cancel).await?;
        info!("Collected {} DIDs from hydrant", dids.len());
        dids
    } else {
        info!("Phase 1/3: Collecting known DIDs");
        let dids = repos.known_dids().await?;
        ensure_active(cancel)?;
        info!("Collected {} known DIDs", dids.len());
        dids.into_iter().map(Arc::from).collect()
    };
    if dids.is_empty() {
        warn!("No known DIDs found; skipping site discovery");
        return Ok(Vec::new());
    }

    info!("Phase 2/3: Discovering place.wisp.fs records from known DIDs");
    let total = dids.len();
    let discovery = Arc::new(Mutex::new(Discovery::default()));
    let worker = {
        let (repos, discovery, cancel) = (repos.clone(), discovery.clone(), cancel.clone());
        move |did: Arc<str>| {
            let (repos, discovery, cancel) = (repos.clone(), discovery.clone(), cancel.clone());
            async move {
                let resources = Resources::new(
                    Some(OPERATION_DEADLINE),
                    Some(TRANSFER_BUDGET_BYTES),
                    Some(&cancel),
                );
                let keys = repos.site_keys(&did, &resources).await;
                if cancel.is_cancelled() {
                    return;
                }
                let mut discovery = discovery.lock().expect("discovery is never poisoned");
                match keys {
                    Ok(mut keys) => {
                        discovery.dids_processed += 1;
                        keys.sort_unstable();
                        keys.dedup();
                        discovery.site_count += keys.len();
                        if !keys.is_empty() {
                            discovery.sites.insert(did, keys);
                        }
                    }
                    Err(error) => {
                        discovery.dids_failed += 1;
                        error!(
                            errorKind = %error_kind(&error),
                            "[Backfill:sites] Failed to list records for DID {did}"
                        );
                    }
                }
                info!(
                    "[Backfill:sites] Progress {}/{total} DIDs ({} sites discovered)",
                    discovery.dids_processed + discovery.dids_failed,
                    discovery.site_count
                );
            }
        }
    };
    run_window(dids, options.concurrency, cancel, worker).await?;
    ensure_active(cancel)?;

    let discovery = std::mem::take(&mut *discovery.lock().expect("discovery is never poisoned"));
    info!(
        "Phase 2/3 complete: {} DIDs processed, {} DIDs failed, {} unique sites discovered",
        discovery.dids_processed, discovery.dids_failed, discovery.site_count
    );
    let sites = discovery.sites.into_iter().flat_map(|(did, keys)| {
        keys.into_iter().map(move |rkey| Site {
            did: did.clone(),
            rkey,
        })
    });
    Ok(sites.collect())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    processed: usize,
    skipped: usize,
    failed: usize,
}

enum SiteResult {
    Processed,
    Skipped,
}

async fn backfill_sites<R: Repos>(
    repos: R,
    sites: Vec<Site>,
    options: &BackfillOptions,
    cancel: &CancellationToken,
) -> Result<Counts> {
    info!("Phase 3/3: Backfilling site blobs into S3");
    let total = sites.len();
    info!(
        "Found {total} sites to process (concurrency: {})",
        options.concurrency
    );
    let counts = Arc::new(Mutex::new(Counts::default()));
    let worker = {
        let (counts, options, cancel) = (counts.clone(), options.clone(), cancel.clone());
        move |site: Site| {
            let (repos, counts) = (repos.clone(), counts.clone());
            let (options, cancel) = (options.clone(), cancel.clone());
            async move {
                let result = backfill_site(&repos, &site, &options, &cancel).await;
                if cancel.is_cancelled() {
                    return;
                }
                let mut counts = counts.lock().expect("counts are never poisoned");
                match result {
                    Ok(SiteResult::Processed) => counts.processed += 1,
                    Ok(SiteResult::Skipped) => counts.skipped += 1,
                    Err(error) => {
                        counts.failed += 1;
                        error!(
                            errorKind = %error_kind(&error),
                            "Failed to process {}/{}", site.did, site.rkey
                        );
                    }
                }
                info!(
                    "Progress: {}/{total} ({} processed, {} skipped, {} failed)",
                    counts.processed + counts.skipped + counts.failed,
                    counts.processed,
                    counts.skipped,
                    counts.failed
                );
            }
        }
    };
    run_window(sites, options.concurrency, cancel, worker).await?;
    let counts = *counts.lock().expect("counts are never poisoned");
    Ok(counts)
}

async fn backfill_site<R: Repos>(
    repos: &R,
    site: &Site,
    options: &BackfillOptions,
    cancel: &CancellationToken,
) -> Result<SiteResult> {
    let resources = Resources::new(
        Some(OPERATION_DEADLINE),
        Some(TRANSFER_BUDGET_BYTES),
        Some(cancel),
    );
    let Some(cid) = repos.record_cid(site, &resources).await else {
        info!("Site not found on PDS: {}/{}", site.did, site.rkey);
        return Ok(SiteResult::Skipped);
    };
    ensure_active(cancel)?;
    let is_forced = options.force_rewrite_html || options.force_download;
    if !is_forced && repos.synced_cid(site).await? == Some(cid) {
        info!("Site already up to date: {}/{}", site.did, site.rkey);
        return Ok(SiteResult::Skipped);
    }
    ensure_active(cancel)?;
    let update = UpdateOptions {
        force_rewrite_html: options.force_rewrite_html,
        force_download: options.force_download,
        resources: Some(resources),
        ..UpdateOptions::default()
    };
    repos.update_site(site, update).await?;
    Ok(SiteResult::Processed)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::sync::Semaphore;

    use super::*;

    /// Repos `did:N` have one site `N`; page and site behavior is scripted per test.
    #[derive(Clone)]
    struct Fake(Arc<State>);

    struct State {
        pages: Mutex<Vec<Value>>,
        cursors: Mutex<Vec<Option<String>>>,
        updated: Mutex<Vec<String>>,
        gate: Semaphore,
        cancel_on_page: Option<CancellationToken>,
    }

    impl Fake {
        fn new(pages: Vec<Value>) -> Self {
            Self(Arc::new(State {
                pages: Mutex::new(pages),
                cursors: Mutex::default(),
                updated: Mutex::default(),
                gate: Semaphore::new(Semaphore::MAX_PERMITS),
                cancel_on_page: None,
            }))
        }
    }

    impl Repos for Fake {
        async fn known_dids(&self) -> Result<Vec<String>> {
            Ok([
                "did:new",
                "did:synced",
                "did:gone",
                "did:broken",
                "did:unlisted",
            ]
            .map(String::from)
            .to_vec())
        }

        async fn hydrant_page(
            &self,
            _: &str,
            cursor: Option<&str>,
            _: usize,
            _: &Resources,
        ) -> Result<Vec<Value>> {
            self.0
                .cursors
                .lock()
                .unwrap()
                .push(cursor.map(str::to_owned));
            if let Some(cancel) = &self.0.cancel_on_page {
                cancel.cancel();
            }
            let mut pages = self.0.pages.lock().unwrap();
            let page = if pages.len() > 1 {
                pages.remove(0)
            } else {
                pages[0].clone()
            };
            Ok(page.as_array().unwrap().clone())
        }

        async fn site_keys(&self, did: &str, _: &Resources) -> Result<Vec<String>> {
            match did {
                "did:unlisted" => bail!("unlisted"),
                // The same key twice, as an unstable listing can return.
                _ => Ok(vec!["site".into(), "site".into()]),
            }
        }

        async fn record_cid(&self, site: &Site, _: &Resources) -> Option<String> {
            (&*site.did != "did:gone").then(|| "current".into())
        }

        async fn synced_cid(&self, site: &Site) -> Result<Option<String>> {
            Ok(Some(
                if &*site.did == "did:synced" {
                    "current"
                } else {
                    "old"
                }
                .into(),
            ))
        }

        async fn update_site(&self, site: &Site, options: UpdateOptions) -> Result<()> {
            let _permit = self.0.gate.acquire().await?;
            assert!(options.resources.is_some());
            if &*site.did == "did:broken" {
                bail!("write failed");
            }
            self.0.updated.lock().unwrap().push(site.did.to_string());
            Ok(())
        }
    }

    fn page(dids: &[&str]) -> Value {
        dids.iter().map(|did| json!({ "did": did })).collect()
    }

    async fn scan(fake: &Fake, limits: (usize, usize, usize)) -> Result<Vec<Arc<str>>> {
        let limits = ScanLimits {
            page_size: limits.0,
            max_pages: limits.1,
            max_dids: limits.2,
        };
        scan_hydrant(fake, "http://hydrant", limits, &CancellationToken::new()).await
    }

    #[tokio::test]
    async fn scanning_deduplicates_pages_and_advances_an_exclusive_cursor() {
        let fake = Fake::new(vec![page(&["a", "b"]), page(&["b", "c"]), page(&[])]);
        let dids = scan(&fake, (2, 3, 3)).await.unwrap();
        assert_eq!(dids, ["a", "b", "c"].map(Arc::from));
        assert_eq!(
            *fake.0.cursors.lock().unwrap(),
            [None, Some("b".into()), Some("c".into())]
        );
    }

    #[tokio::test]
    async fn scanning_stops_on_broken_cursors_and_at_its_limits() {
        for (pages, limits, code) in [
            (vec![page(&["same"])], (1, 5, 5), "REPEATED_CURSOR"),
            (
                vec![page(&["a"]), page(&["b"]), page(&["c"])],
                (1, 2, 10),
                "PAGE_LIMIT",
            ),
            (vec![page(&["a", "b"])], (3, 2, 1), "DID_LIMIT"),
        ] {
            let error = scan(&Fake::new(pages), limits).await.unwrap_err();
            assert!(error.to_string().ends_with(code), "{error}");
        }
    }

    #[tokio::test]
    async fn cancelling_a_scan_is_reported_as_cancellation() {
        let cancel = CancellationToken::new();
        let mut fake = Fake::new(vec![page(&[])]);
        Arc::get_mut(&mut fake.0).unwrap().cancel_on_page = Some(cancel.clone());
        let error = scan_hydrant(&fake, "http://hydrant", HYDRANT_LIMITS, &cancel)
            .await
            .unwrap_err();
        assert!(error.is::<Cancelled>());
    }

    #[test]
    fn hydrant_urls_encode_the_cursor() {
        assert_eq!(
            hydrant_url("https://h.example/", Some("did:plc:a"), 1000),
            "https://h.example/repos?limit=1000&cursor=did%3Aplc%3Aa"
        );
        assert_eq!(
            hydrant_url("https://h.example", None, 2),
            "https://h.example/repos?limit=2"
        );
    }

    fn options(force_download: bool) -> BackfillOptions {
        BackfillOptions {
            hydrant_url: None,
            concurrency: 2,
            discover_only: false,
            force_rewrite_html: false,
            force_download,
        }
    }

    #[tokio::test]
    async fn updates_only_sites_that_differ_and_survives_single_failures() {
        for (force, expected) in [
            (false, &["did:new"][..]),
            (true, &["did:new", "did:synced"]),
        ] {
            let fake = Fake::new(vec![]);
            let cancel = CancellationToken::new();
            let sites = discover_sites(&fake, &options(force), &cancel)
                .await
                .unwrap();
            assert_eq!(sites.len(), 4);
            let counts = backfill_sites(fake.clone(), sites, &options(force), &cancel)
                .await
                .unwrap();
            let mut updated = fake.0.updated.lock().unwrap().clone();
            updated.sort();
            assert_eq!(updated, expected);
            assert_eq!(counts.failed, 1);
            assert_eq!(counts.processed + counts.skipped, 3);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_admits_no_new_site_but_waits_for_admitted_ones() {
        let mut fake = Fake::new(vec![]);
        Arc::get_mut(&mut fake.0).unwrap().gate = Semaphore::new(0);
        let sites = (0..10)
            .map(|index| Site {
                did: format!("did:{index}").into(),
                rkey: "site".into(),
            })
            .collect();
        let cancel = CancellationToken::new();
        let options = options(false);
        let run = backfill_sites(fake.clone(), sites, &options, &cancel);
        let stop = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            cancel.cancel();
            assert!(fake.0.updated.lock().unwrap().is_empty());
            fake.0.gate.add_permits(10);
        };
        let (result, ()) = tokio::join!(run, stop);
        result.unwrap();
        assert_eq!(fake.0.updated.lock().unwrap().len(), 2);
    }
}

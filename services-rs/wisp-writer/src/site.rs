//! The locked site update: validate, plan, store, commit, publish.
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use chrono::Utc;
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::json;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wisp_at::{BlobSource, FsRecord, Lookup, Pds, Resources, Settings};
use wisp_projection::{Action, Deployment, SiteCache, SiteSettings, Standing};
use wisp_runtime::takedowns::site_subject;
use wispplace_core::{
    cas::{FileMap, parse_cas_key},
    constants::{DELETED_SITE_RECORD_CID, MAX_FILE_COUNT, MAX_SITE_SIZE, MAX_SITE_SIZE_SUPPORTER},
    html::{is_rewritten_path, rewritten_storage_key},
    subfs::{ExpansionError, ExpansionLimits, expand_subfs_for_ingest},
};

use crate::{
    UpdateOptions, VerifiedRepairProof, VerifiedRepairRequest, VerifiedSitePreflight,
    backend::Backend,
    budget::SizeBudget,
    config::Config,
    error::{WriteError, backoff_until, is_blob_integrity, is_http_500, is_terminal, iso},
    manifest::{
        FileInfo, check_repair_paths, collect_files, fingerprint_site_manifest, plan_changes,
        within_limits,
    },
    memory::{Held, Memory},
    transform::{self, Prepared},
};

const PROBE_CONCURRENCY: usize = 20;
const DELETE_CONCURRENCY: usize = 50;
const TOUCH_BATCH: usize = 1_000;
/// How long an update that is already downloading may go on after a takedown.
const STANDING_INTERVAL: Duration = Duration::from_secs(5);
/// Below this many bytes a transform costs less than a thread hop.
const INLINE_WORK_BYTES: usize = 32 * 1024;

pub(crate) struct Engine<B> {
    shared: Arc<Shared<B>>,
}

impl<B> Clone for Engine<B> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
        }
    }
}

struct Shared<B> {
    backend: B,
    config: Config,
    /// Held for the whole life of a blob in memory: download, decode, rewrite
    /// and store.
    memory: Memory,
    /// `did:cid` of blobs whose PDS answered 500, until when (epoch ms).
    backoff: Mutex<HashMap<String, i64>>,
}

struct SiteId {
    did: String,
    rkey: String,
}

impl SiteId {
    fn new(did: &str, rkey: &str) -> Self {
        Self {
            did: did.into(),
            rkey: rkey.into(),
        }
    }

    /// What a label or a hold may name to cover the site.
    fn subjects(&self) -> Vec<String> {
        vec![self.did.clone(), site_subject(&self.did, &self.rkey)]
    }
}

/// The site's record as its PDS has it now.
struct Current {
    record: FsRecord,
    cid: String,
    pds: Pds,
}

fn same_snapshot(old: &SiteCache, record_cid: &str, files: &[FileInfo]) -> bool {
    let Some(objects) = &old.file_objects else {
        return false;
    };
    old.cold_synced
        && old.record_cid == record_cid
        && old.file_cids.len() == files.len()
        && objects.len() == files.len()
        && files.iter().all(|file| {
            objects.get(&file.path) == Some(&file.key)
                && old.file_cids.get(&file.path) == Some(&file.cid)
        })
}

/// Hosting can fall back to the old CAS body if a shared HTML copy has a
/// different source CID. It cannot distinguish two interpretations of one CID.
fn can_serve_previous(previous: &SiteCache, files: &[FileInfo]) -> bool {
    let Some(objects) = &previous.file_objects else {
        return false;
    };
    let cids = &previous.file_cids;
    previous.cold_synced
        && previous.record_cid != DELETED_SITE_RECORD_CID
        && !cids.is_empty()
        && cids.len() == objects.len()
        && cids
            .iter()
            .zip(objects)
            .all(|((path, cid), (mapped, key))| {
                path == mapped
                    && !is_rewritten_path(path)
                    && parse_cas_key(key).is_some_and(|parsed| parsed.cid == cid)
            })
        && files.iter().all(|file| {
            !file.is_html()
                || cids.get(&file.path) != Some(&file.cid)
                || objects.get(&file.path) == Some(&file.key)
        })
}

/// One site being written, under its lock.
struct Site<'a> {
    did: &'a str,
    rkey: &'a str,
    record_cid: &'a str,
    res: &'a Resources,
    endpoints: Endpoints,
    size_limit: u64,
    files: Vec<FileInfo>,
    /// Set for a verified repair: a stale rewritten copy is then a failure.
    strict: bool,
    /// Pairs the closing invalidation with the `updating` marker.
    token: Option<String>,
    budget: SizeBudget,
    completed: AtomicUsize,
}

/// PDS endpoints of the repositories one site draws blobs from.
struct Endpoints {
    known: Mutex<HashMap<String, Arc<OnceCell<Pds>>>>,
}

impl Endpoints {
    fn new(root_did: &str, root: Pds) -> Self {
        let root = (
            root_did.to_owned(),
            Arc::new(OnceCell::new_with(Some(root))),
        );
        Self {
            known: Mutex::new(HashMap::from([root])),
        }
    }

    async fn get<B: Backend>(&self, backend: &B, did: &str, res: &Resources) -> Result<Pds> {
        let cell = {
            let mut known = self.known.lock().unwrap();
            known.entry(did.to_owned()).or_default().clone()
        };
        let resolve = async || {
            require_clear(backend, &[did.to_owned()]).await?;
            let pds = backend.pds(did, res).await?;
            pds.ok_or_else(|| anyhow!(ExpansionError::FetchFailed))
        };
        cell.get_or_try_init(resolve).await.cloned()
    }
}

/// A site that passed every check that must hold before anything is written.
struct Admitted {
    endpoints: Endpoints,
    size_limit: u64,
    files: Vec<FileInfo>,
    fingerprint: Option<String>,
}

type Failures<'a> = Vec<(&'a FileInfo, anyhow::Error)>;

impl<B: Backend> Engine<B> {
    pub fn new(backend: B, config: Config) -> Self {
        Self {
            shared: Arc::new(Shared {
                backend,
                config,
                memory: Memory::new(config.download_concurrency, config.memory_window),
                backoff: Mutex::default(),
            }),
        }
    }

    pub fn backend(&self) -> &B {
        &self.shared.backend
    }

    /// Run `work` under the site's lock. The resources it gets are the caller's,
    /// also bound to the lock: losing it must stop the work.
    ///
    /// `work` owns its inputs because futures that borrow through the lock's
    /// generic signature cannot be proven `Send`.
    async fn locked<F, Fut>(
        &self,
        did: &str,
        rkey: &str,
        resources: Option<Resources>,
        work: F,
    ) -> Result<()>
    where
        F: FnOnce(Self, SiteId, Resources) -> Fut + Send,
        Fut: Future<Output = Result<()>> + Send,
    {
        let (engine, id) = (self.clone(), SiteId::new(did, rkey));
        let cancel = resources.as_ref().map(|res| res.token().clone());
        self.backend()
            .locked(did, rkey, cancel.as_ref(), move |fence| async move {
                let res = match resources {
                    Some(resources) => resources.with_cancel(&fence),
                    None => Resources::new(None, None, Some(&fence)),
                };
                res.check()?;
                // Keep the full publication future out of the database lock state machine.
                Box::pin(work(engine, id, res)).await
            })
            .await
    }

    pub async fn update_site(&self, did: &str, rkey: &str, options: UpdateOptions) -> Result<()> {
        let resources = options.resources.clone();
        let work = async move |engine: Self, id: SiteId, res: Resources| {
            if options.verified_repair.is_some() {
                engine.require_clear(&id).await?;
            } else if engine.settle_forbidden(&id, &res).await? {
                return Ok(());
            }
            let Some(current) = engine.current(&id, &res).await? else {
                ensure!(
                    options.verified_repair.is_none(),
                    "Verified repair site is absent"
                );
                tracing::info!(
                    did = %id.did,
                    rkey = %id.rkey,
                    "[CacheWriter] Site is absent during update reconciliation; leaving existing cache unchanged"
                );
                return Ok(());
            };
            engine.materialize(&id, current, &options, &res).await
        };
        self.locked(did, rkey, resources, work).await
    }

    /// See [`crate::Writer::enforce_takedown`].
    pub async fn enforce_takedown(
        &self,
        did: &str,
        rkey: &str,
        resources: Option<Resources>,
    ) -> Result<()> {
        let work = async move |engine: Self, id: SiteId, res: Resources| {
            let forbidden = engine.settle_forbidden(&id, &res).await?;
            ensure!(forbidden, "Site is not taken down any more");
            Ok(())
        };
        self.locked(did, rkey, resources, work).await
    }

    /// Whether the site is taken down or on hold, in which case all there is to do about it has
    /// been done: its PDS is not asked for anything, and its copies go or stay.
    async fn settle_forbidden(&self, id: &SiteId, res: &Resources) -> Result<bool> {
        let backend = self.backend();
        let standing = backend.standing(&id.subjects()).await?;
        if standing == Standing::Clear {
            return Ok(false);
        }
        backend.save_missed(&id.did, &id.rkey).await?;
        if standing == Standing::Purge && backend.has_copies(&id.did, &id.rkey).await? {
            self.remove_site(id, Removal::Purged, res).await?;
        }
        Ok(true)
    }

    async fn require_clear(&self, id: &SiteId) -> Result<()> {
        require_clear(self.backend(), &id.subjects()).await
    }

    /// Fail unless the site's PDS may be asked about it, for reads outside this engine.
    pub async fn require_readable(&self, did: &str, rkey: &str) -> Result<()> {
        self.require_clear(&SiteId::new(did, rkey)).await
    }

    /// Fail unless an account's repository may be read at all.
    pub async fn require_readable_account(&self, did: &str) -> Result<()> {
        require_clear(self.backend(), &[did.to_owned()]).await
    }

    /// Cancel `stop` once the site, or an account it draws files from, is taken down. Never
    /// returns: it runs beside the work that `stop` ends.
    async fn watch_standing(&self, id: &SiteId, files: &[FileInfo], stop: &CancellationToken) {
        let owners: BTreeSet<_> = files.iter().map(|file| &file.owner).collect();
        let mut subjects = id.subjects();
        subjects.extend(owners.into_iter().filter(|did| **did != id.did).cloned());
        loop {
            tokio::time::sleep(STANDING_INTERVAL).await;
            // Permission was given at the start; only an answer can take it back.
            if let Ok(Standing::Purge | Standing::Keep) = self.backend().standing(&subjects).await {
                stop.cancel();
                return std::future::pending().await;
            }
        }
    }

    pub async fn delete_site(
        &self,
        did: &str,
        rkey: &str,
        resources: Option<Resources>,
    ) -> Result<()> {
        let work = async move |engine: Self, id: SiteId, res: Resources| {
            if engine.settle_forbidden(&id, &res).await? {
                return Ok(());
            }
            let current = engine.current(&id, &res).await?;
            res.check()?;
            let Some(current) = current else {
                // A hold may have been placed while the PDS answered.
                if engine.settle_forbidden(&id, &res).await? {
                    return Ok(());
                }
                return engine.remove_site(&id, Removal::Deleted, &res).await;
            };
            tracing::info!(
                did = %id.did,
                rkey = %id.rkey,
                "[CacheWriter] Site exists during delete reconciliation; materializing current record instead"
            );
            let options = UpdateOptions {
                force_download: true,
                ..Default::default()
            };
            engine.materialize(&id, current, &options, &res).await
        };
        self.locked(did, rkey, resources, work).await
    }

    /// `None` once the PDS says there is no such record.
    async fn current(&self, id: &SiteId, res: &Resources) -> Result<Option<Current>> {
        let lookup = self.backend().site_record(&id.did, &id.rkey, res).await?;
        Ok(match lookup {
            Lookup::Present { record, cid, pds } => Some(Current { record, cid, pds }),
            Lookup::Absent { confirmed: true } => None,
            Lookup::Absent { confirmed: false } => bail!("Site record absence is unconfirmed"),
        })
    }

    /// The `updating` marker goes out before the first deletion and is cleared
    /// by the matching `delete` only once files and ledger are gone. A failure
    /// leaves it standing for the retry.
    async fn remove_site(&self, id: &SiteId, removal: Removal, res: &Resources) -> Result<()> {
        let (did, rkey, backend) = (&*id.did, &*id.rkey, self.backend());
        res.lift_deadline()?;
        let (doing, done) = removal.verbs();
        tracing::info!("{doing} site {did}/{rkey}");
        let token = Uuid::new_v4().to_string();
        backend
            .publish(did, rkey, Action::Updating, Some(&token))
            .await;
        res.check()?;
        let keys = backend.list(&format!("{did}/{rkey}/")).await?;
        try_run(&keys, DELETE_CONCURRENCY, async |key| {
            res.check()?;
            backend.delete(key).await
        })
        .await?;
        res.check()?;
        match removal {
            Removal::Deleted => backend.save_deleted(did, rkey).await?,
            Removal::Purged => backend.save_purged(did, rkey).await?,
        }
        res.check()?;
        backend
            .publish(did, rkey, Action::Delete, Some(&token))
            .await;
        tracing::info!("{done} site {did}/{rkey} ({} files)", keys.len());
        Ok(())
    }

    pub async fn reconcile_settings(
        &self,
        did: &str,
        rkey: &str,
        resources: Option<Resources>,
    ) -> Result<()> {
        let work = async move |engine: Self, id: SiteId, res: Resources| {
            if engine.settle_forbidden(&id, &res).await? {
                return Ok(());
            }
            let (did, rkey, backend) = (&*id.did, &*id.rkey, engine.backend());
            let lookup = backend
                .settings_record(did, rkey, None, &res)
                .await
                .inspect_err(|error| {
                    tracing::warn!(
                        did,
                        rkey,
                        %error,
                        "[CacheWriter] Settings lookup remains retryable during locked reconciliation"
                    );
                })?;
            res.check()?;
            match lookup {
                Lookup::Present { record, cid, .. } => {
                    engine.save_settings(did, rkey, &cid, record).await?;
                    res.check()?;
                }
                Lookup::Absent { confirmed: false } => {
                    bail!("Settings record absence is unconfirmed")
                }
                Lookup::Absent { confirmed: true } => {
                    tracing::info!("Deleting settings for {did}/{rkey}");
                    backend.delete_settings(did, rkey).await?;
                }
            }
            backend.publish(did, rkey, Action::Settings, None).await;
            Ok(())
        };
        self.locked(did, rkey, resources, work).await
    }

    async fn save_settings(
        &self,
        did: &str,
        rkey: &str,
        record_cid: &str,
        settings: Settings,
    ) -> Result<()> {
        tracing::info!("Updating settings for {did}/{rkey}");
        let row = SiteSettings {
            directory_listing: settings.directory_listing,
            spa_mode: settings.spa_mode,
            custom_404: settings.custom404,
            index_files: settings.index_files,
            clean_urls: settings.clean_urls,
            headers: settings.headers.map(|headers| json!(headers)),
        };
        self.backend()
            .save_settings(did, rkey, record_cid, &row)
            .await
    }

    pub async fn preflight(
        &self,
        did: &str,
        rkey: &str,
        res: &Resources,
    ) -> Result<VerifiedSitePreflight> {
        let id = SiteId::new(did, rkey);
        self.require_clear(&id).await?;
        let stop = CancellationToken::new();
        let res = &res.with_cancel(&stop);
        let current = self
            .current(&id, res)
            .await?
            .context("Canonical site record is absent; no repair is safe")?;
        let record_cid = current.cid.clone();
        let Admitted {
            endpoints,
            files,
            fingerprint,
            ..
        } = self
            .admit(&id, current, Admission::Preflight, res)
            .await?
            .context("Site failed repair admission")?;
        let downloads = try_run(
            &files,
            self.shared.config.download_concurrency,
            async |file| {
                let pds = endpoints.get(self.backend(), &file.owner, res).await?;
                let size = file.size.max(0) as u64;
                let _held = self.shared.memory.admit(size, res).await?;
                let source = blob_source(file, &pds, &record_cid);
                self.backend().blob(&source, res).await.map(drop)
            },
        );
        let verified = tokio::select! {
            result = downloads => result,
            () = self.watch_standing(&id, &files, &stop) => unreachable!(),
        };
        ensure!(!stop.is_cancelled(), WriteError::TakenDown);
        verified?;
        res.check()?;
        Ok(VerifiedSitePreflight {
            record_cid,
            manifest_fingerprint: fingerprint.unwrap_or_default(),
            file_count: files.len(),
            total_bytes: files.iter().map(|file| file.size).sum(),
        })
    }

    /// Everything that must hold before a site may change. `None` means the
    /// record breaks a plan limit, which retrying cannot help.
    async fn admit(
        &self,
        id: &SiteId,
        current: Current,
        admission: Admission<'_>,
        res: &Resources,
    ) -> Result<Option<Admitted>> {
        let (did, rkey, backend) = (&*id.did, &*id.rkey, self.backend());
        res.check()?;
        let endpoints = Endpoints::new(did, current.pds);
        let limits = ExpansionLimits {
            max_entries: MAX_FILE_COUNT * 4,
            max_files: MAX_FILE_COUNT,
            ..Default::default()
        };
        let endpoints_ref = &endpoints;
        let expanded =
            expand_subfs_for_ingest(current.record.root, did, limits, |subject| async move {
                let fetched = async {
                    let pds = endpoints_ref.get(backend, &subject.repo, res).await?;
                    backend.subfs_record(&pds, &subject, res).await
                };
                fetched.await.map_err(|_| ExpansionError::FetchFailed)
            })
            .await
            .inspect_err(|error| {
                tracing::warn!(
                    did,
                    rkey,
                    code = error.code(),
                    "SubFS expansion failed; site update aborted"
                );
            })?;
        let supporter = res.run(backend.is_supporter(did)).await??;
        let size_limit = if supporter {
            MAX_SITE_SIZE_SUPPORTER
        } else {
            MAX_SITE_SIZE
        };
        if !within_limits(&expanded.root, size_limit) {
            return Ok(None);
        }

        let owners = &expanded.owner_did_by_file_path;
        let fingerprint = match admission {
            Admission::Update => None,
            Admission::Preflight | Admission::Repair(_) => Some(fingerprint_site_manifest(
                &current.cid,
                &expanded.root,
                owners,
            )?),
        };
        if let Admission::Repair(request) = admission {
            ensure!(
                request.record_cid == current.cid
                    && fingerprint.as_ref() == Some(&request.manifest_fingerprint),
                "Verified repair source changed"
            );
        }
        let files = collect_files(&expanded.root, owners)?;
        if fingerprint.is_some() {
            check_repair_paths(&files)?;
        }
        Ok(Some(Admitted {
            endpoints,
            size_limit,
            files,
            fingerprint,
        }))
    }

    async fn materialize(
        &self,
        id: &SiteId,
        current: Current,
        options: &UpdateOptions,
        res: &Resources,
    ) -> Result<()> {
        let (did, rkey, backend) = (&*id.did, &*id.rkey, self.backend());
        let stop = CancellationToken::new();
        let stoppable = res.with_cancel(&stop);
        let record_cid = current.cid.clone();
        let repair = options.verified_repair.as_ref();
        let force_download = options.force_download || repair.is_some();
        tracing::info!(
            recordCid = %record_cid,
            forceRewriteHtml = options.force_rewrite_html,
            forceDownload = force_download,
            "Processing site {did}/{rkey}"
        );
        let admission = repair.map_or(Admission::Update, Admission::Repair);
        let admitted = match self.admit(id, current, admission, res).await {
            Ok(Some(site)) => site,
            Ok(None) => {
                backend
                    .progress(
                        did,
                        rkey,
                        &record_cid,
                        Deployment::Rejected {
                            reason: "siteTooLarge",
                        },
                    )
                    .await;
                ensure!(repair.is_none(), "Site failed repair admission");
                return Ok(());
            }
            Err(error) => {
                if error
                    .downcast_ref::<ExpansionError>()
                    .is_some_and(|e| e.code() != "FETCH_FAILED")
                {
                    backend
                        .progress(
                            did,
                            rkey,
                            &record_cid,
                            Deployment::Rejected {
                                reason: "invalidManifest",
                            },
                        )
                        .await;
                }
                return Err(error);
            }
        };

        let ledger = backend.site_cache(did, rkey).await?;
        let unsynced = ledger.as_ref().is_some_and(|ledger| !ledger.cold_synced);
        if unsynced {
            tracing::info!(
                did,
                rkey,
                "Cold tier not yet synced for {did}/{rkey}; forcing full download"
            );
        }
        // A rewrite miss queued by an old reader can reach the lock after a
        // failed deploy. It may skip invalidation only for the same snapshot.
        let skip = options.skip_invalidation
            && repair.is_none()
            && ledger
                .as_ref()
                .is_some_and(|old| same_snapshot(old, &record_cid, &admitted.files));
        let defer = options.serve_previous
            && !skip
            && !force_download
            && ledger
                .as_ref()
                .is_some_and(|old| can_serve_previous(old, &admitted.files));
        let mut site = Site {
            did,
            rkey,
            record_cid: &record_cid,
            res: &stoppable,
            endpoints: admitted.endpoints,
            size_limit: admitted.size_limit,
            files: admitted.files,
            strict: repair.is_some(),
            token: None,
            budget: SizeBudget::new(admitted.size_limit),
            completed: AtomicUsize::new(0),
        };
        let force = Force {
            download: force_download || unsynced,
            rewrite_html: options.force_rewrite_html,
        };
        if !skip && !defer {
            self.mark_updating(&mut site).await;
        }
        let previous = ledger
            .as_ref()
            .map(|old| old.record_cid.clone())
            .filter(|cid| cid != &record_cid && cid != DELETED_SITE_RECORD_CID);
        let storing = self.store_files(&site, ledger, force);
        let result = tokio::select! {
            result = storing => result,
            () = self.report_progress(&site), if !skip => unreachable!(),
            () = self.watch_standing(id, &site.files, &stop) => unreachable!(),
        };
        let stale = match result {
            Ok(stale) => stale,
            Err(_) if stop.is_cancelled() => {
                if self.settle_forbidden(id, res).await? {
                    return Ok(());
                }
                return Err(WriteError::TakenDown.into());
            }
            Err(error) => {
                if !skip {
                    self.report_failure(id, &record_cid, &error, res).await;
                }
                return Err(error);
            }
        };
        res.check()?;
        // Committing would release the version that a hold placed meanwhile has to keep.
        if repair.is_some() {
            self.require_clear(id).await?;
        } else if self.settle_forbidden(id, res).await? {
            return Ok(());
        }
        // Finish network reads under the site lock but outside the cutover.
        let pds = site.endpoints.get(backend, did, res).await?;
        let settings = backend.settings_record(did, rkey, Some(&pds), res).await;
        // Everything is stored, so finishing now costs less than starting again.
        res.lift_deadline()?;
        if defer {
            self.mark_updating(&mut site).await;
        }
        self.delete_outputs(&site, stale).await?;
        self.commit(&site, settings.ok()).await?;

        if let Some(request) = repair {
            res.check()?;
            let invalidation_stream_id = backend
                .publish_strict(did, rkey, Action::Update, site.token.as_deref())
                .await?;
            res.check()?;
            if let Some(complete) = &options.on_verified_repair_complete {
                complete(VerifiedRepairProof {
                    record_cid: record_cid.clone(),
                    manifest_fingerprint: request.manifest_fingerprint.clone(),
                    invalidation_stream_id,
                })
                .await?;
            }
        } else {
            self.publish_update(&site).await;
        }
        if let Some(token) = site.token.as_deref() {
            let total = site.files.len();
            backend
                .progress(
                    did,
                    rkey,
                    &record_cid,
                    Deployment::Propagating {
                        token,
                        files_completed: total,
                        files_total: total,
                    },
                )
                .await;
            if let Some(previous) = previous {
                backend
                    .progress(did, rkey, &previous, Deployment::Superseded)
                    .await;
            }
        }
        tracing::info!("Successfully cached site {did}/{rkey}");
        Ok(())
    }

    /// Sample within the write future, never spawning work that could outlive
    /// the lock. A slow Redis cannot stall a download or queue one task per file.
    async fn report_progress(&self, site: &Site<'_>) {
        let mut reported = None;
        loop {
            let completed = site.completed.load(Ordering::Relaxed);
            if reported != Some(completed) {
                let state = Deployment::Processing {
                    files_completed: completed,
                    files_total: site.files.len(),
                };
                self.backend()
                    .progress(site.did, site.rkey, site.record_cid, state)
                    .await;
                reported = Some(completed);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Say why this version will never be live, if that is what the failure means.
    async fn report_failure(
        &self,
        id: &SiteId,
        record_cid: &str,
        error: &anyhow::Error,
        res: &Resources,
    ) {
        let state = if is_terminal(error) {
            Deployment::Rejected {
                reason: "siteTooLarge",
            }
        } else if is_blob_integrity(error) {
            // A PDS drops the blobs of a record that was replaced or deleted, so
            // a missing one is only the owner's mistake while the record stands.
            match self.current(id, res).await {
                Ok(Some(current)) if current.cid == record_cid => Deployment::Rejected {
                    reason: "invalidBlob",
                },
                Ok(_) => Deployment::Superseded,
                Err(_) => return,
            }
        } else {
            return;
        };
        self.backend()
            .progress(&id.did, &id.rkey, record_cid, state)
            .await;
    }

    async fn mark_updating(&self, site: &mut Site<'_>) {
        let token = Uuid::new_v4().to_string();
        self.backend()
            .publish(site.did, site.rkey, Action::Updating, Some(&token))
            .await;
        site.token = Some(token);
    }

    /// Store the replacements and return the per-site outputs to remove under the marker.
    async fn store_files(
        &self,
        site: &Site<'_>,
        ledger: Option<SiteCache>,
        force: Force,
    ) -> Result<Vec<String>> {
        let (old_cids, old_objects) = ledger.map_or_else(Default::default, |ledger| {
            (ledger.file_cids, ledger.file_objects)
        });
        let changes = plan_changes(
            &site.files,
            &old_cids,
            old_objects.as_ref(),
            force.download,
            force.rewrite_html,
        );
        // The references this site already has outlast the update.
        let referenced: HashSet<_> = old_objects.iter().flat_map(FileMap::values).collect();
        let keys: BTreeSet<_> = site.files.iter().map(|file| &file.key).collect();
        let claims: Vec<_> = keys
            .into_iter()
            .filter(|key| !referenced.contains(key))
            .cloned()
            .collect();
        if !claims.is_empty() {
            self.backend()
                .claim_objects(site.did, site.rkey, &claims)
                .await?;
        }
        let (mut download, mut reused) = if force.download {
            (site.files.iter().collect(), Vec::new())
        } else {
            self.find_stored(site, old_objects.as_ref()).await?
        };
        reused.retain(|file| file.is_html() && changes.changed.contains(&file.path));
        tracing::info!(
            "Files reused: {}, to rewrite from storage: {}, to download: {}, to delete: {}",
            site.files.len() - download.len(),
            reused.len(),
            download.len(),
            changes.removed.len()
        );

        download.extend(self.rewrite_stored(site, &reused).await?);
        site.completed
            .store(site.files.len() - download.len(), Ordering::Relaxed);
        self.download_all(site, &download).await?;

        let current: HashSet<_> = site.files.iter().map(|file| file.path.as_str()).collect();
        let stale: Vec<_> = changes
            .removed
            .iter()
            .filter(|path| {
                wispplace_core::html::is_html_content(path, None)
                    && !current.contains(path.as_str())
            })
            .map(|path| rewritten_storage_key(site.did, site.rkey, path))
            .collect();
        Ok(stale)
    }

    /// Split the files into those to download and those whose body storage
    /// already has with trustworthy size metadata, whoever stored it.
    async fn find_stored<'a>(
        &self,
        site: &'a Site<'_>,
        previous: Option<&FileMap>,
    ) -> Result<(Vec<&'a FileInfo>, Vec<&'a FileInfo>)> {
        let backend = self.backend();
        let mut sizes = HashMap::new();
        run(
            &site.files,
            PROBE_CONCURRENCY,
            async |file| {
                site.res.check()?;
                Ok(match backend.head(&file.key).await {
                    Ok(metadata) => {
                        metadata.and_then(|found| transform::stored_logical_size(&found, file))
                    }
                    Err(_) => {
                        tracing::warn!(
                            did = site.did,
                            rkey = site.rkey,
                            path = %file.path,
                            "Could not read cached logical size; fetching file again for safe accounting"
                        );
                        None
                    }
                })
            },
            |file, size: Result<_>| match size {
                Ok(size) => {
                    sizes.extend(size.map(|size| (file.path.as_str(), size)));
                    true
                }
                Err(_) => false,
            },
        )
        .await;
        site.res.check()?;

        // Reused objects this site does not reference yet may be unreferenced
        // altogether. Touching them keeps the collector away until the commit;
        // one it already took has to be downloaded like any missing body.
        let referenced: HashSet<_> = previous.into_iter().flat_map(FileMap::values).collect();
        let claims: BTreeSet<_> = site
            .files
            .iter()
            .filter(|file| {
                sizes.contains_key(file.path.as_str()) && !referenced.contains(&file.key)
            })
            .map(|file| &file.key)
            .collect();
        let claims: Vec<_> = claims.into_iter().cloned().collect();
        let mut lost: HashSet<_> = claims.iter().map(String::as_str).collect();
        for batch in claims.chunks(TOUCH_BATCH) {
            site.res.check()?;
            for alive in backend.touch_objects(batch).await? {
                lost.remove(alive.as_str());
            }
        }

        let (mut download, mut reused) = (Vec::new(), Vec::new());
        for file in &site.files {
            match sizes.get(file.path.as_str()) {
                Some(size) if !lost.contains(file.key.as_str()) => {
                    site.budget.reserve(&file.path, *size)?;
                    reused.push(file);
                }
                _ => download.push(file),
            }
        }
        Ok((download, reused))
    }

    /// Rebuild this site's HTML copies from bodies already stored. Returns the
    /// files whose stored body turned out unusable, to be downloaded instead.
    async fn rewrite_stored<'a>(
        &self,
        site: &Site<'_>,
        files: &[&'a FileInfo],
    ) -> Result<Vec<&'a FileInfo>> {
        let backend = self.backend();
        let mut fallback = Vec::new();
        run(
            files,
            self.shared.config.download_concurrency,
            async |file| {
                let size = site.budget.size_of(&file.path).unwrap_or_default();
                let memory = &self.shared.memory;
                let mut held = memory.admit(0, site.res).await?;
                // The stored body, its decoded form and the rewritten copy.
                memory.grow(&mut held, size * 3, site.res).await?;
                let (data, metadata) = backend
                    .get(&file.key)
                    .await?
                    .context("Stored body is missing")?;
                let gzip = metadata
                    .get("encoding")
                    .is_some_and(|value| value == "gzip");
                let html = if gzip {
                    let input = data.clone();
                    offload(&held, &input, move || transform::decompress(&data, size)).await?
                } else {
                    data
                };
                ensure!(html.len() as u64 == size, "Stored body has another size");
                site.res.check()?;
                self.write_html(site, file, Some(html), &held).await
            },
            |file, result| {
                if result.is_err() && site.res.check().is_ok() {
                    tracing::warn!(
                        did = site.did,
                        rkey = site.rkey,
                        path = %file.path,
                        "Could not rebuild HTML from the stored body; fetching it again"
                    );
                    site.budget.release(&file.path);
                    fallback.push(*file);
                }
                site.res.check().is_ok()
            },
        )
        .await;
        // A stopped update must end here rather than turn into downloads.
        site.res.check()?;
        Ok(fallback)
    }

    /// Download and store files, trying the ones that failed once more.
    async fn download_all(&self, site: &Site<'_>, files: &[&FileInfo]) -> Result<()> {
        let (did, rkey) = (site.did, site.rkey);
        let failures = self.download_pass(site, files).await?;
        if let Some(until_ms) = all_backed_off(&failures) {
            tracing::warn!(
                did,
                rkey,
                downloadFailures = failures.len(),
                backoffUntil = %iso(until_ms),
                "Incremental sync blocked by blob backoff for {did}/{rkey}"
            );
            return Err(site.backed_off(until_ms, failures.len()));
        }
        if failures.is_empty() {
            return Ok(());
        }
        tracing::warn!(
            did,
            rkey,
            downloadFailures = failures.len(),
            "Incremental sync had failures for {did}/{rkey}; retrying failed operations"
        );
        let retry: Vec<_> = failures.into_iter().map(|(file, _)| file).collect();
        let failures = self.download_pass(site, &retry).await?;
        if failures.is_empty() {
            return Ok(());
        }
        let sample: Vec<_> = failures
            .iter()
            .take(5)
            .map(|(file, _)| &file.path)
            .collect();
        tracing::error!(
            did,
            rkey,
            retryDownloadFailures = failures.len(),
            samplePaths = ?sample,
            "Retry of failed downloads failed for {did}/{rkey}"
        );
        self.publish_update(site).await;
        if let Some(until_ms) = all_backed_off(&failures) {
            return Err(site.backed_off(until_ms, failures.len()));
        }
        let broken = failures
            .into_iter()
            .map(|(_, error)| error)
            .find(is_blob_integrity);
        Err(broken.unwrap_or_else(|| anyhow!("Failed to download files for {did}/{rkey}")))
    }

    /// One attempt at each file. A size limit stops the pass once the downloads
    /// already running have settled.
    async fn download_pass<'a>(
        &self,
        site: &Site<'_>,
        files: &[&'a FileInfo],
    ) -> Result<Failures<'a>> {
        let mut failures = Vec::new();
        let mut terminal = None;
        run(
            files,
            self.shared.config.download_concurrency,
            async |file| self.download(site, file).await,
            |file, result| {
                match result {
                    Err(error) if is_terminal(&error) => {
                        terminal.get_or_insert(error);
                    }
                    Err(error) => failures.push((*file, error)),
                    Ok(()) => {
                        site.completed.fetch_add(1, Ordering::Relaxed);
                    }
                }
                terminal.is_none() && site.res.check().is_ok()
            },
        )
        .await;
        if let Some(error) = terminal {
            if let Some(WriteError::SiteLogicalQuota { total, limit, .. }) = error.downcast_ref() {
                tracing::error!(
                    did = site.did,
                    rkey = site.rkey,
                    sizeLimit = limit,
                    totalBeforeReserve = total,
                    "Site logical quota reached before storage write; update left pending for repair"
                );
            }
            return Err(error);
        }
        site.res.check()?;
        Ok(failures)
    }

    async fn download(&self, site: &Site<'_>, file: &FileInfo) -> Result<()> {
        let (backend, res) = (self.backend(), site.res);
        res.check()?;
        let pds = site.endpoints.get(backend, &file.owner, res).await?;
        let blob_key = format!("{}:{}", file.owner, file.cid);
        if let Some(until_ms) = self.backoff_until(&blob_key) {
            return Err(WriteError::BlobBackoff { until_ms }.into());
        }

        let memory = &self.shared.memory;
        let mut held = memory.admit(transform::download_size(file), res).await?;
        tracing::debug!("Downloading {}", file.path);
        let source = blob_source(file, &pds, site.record_cid);
        let blob = match backend.blob(&source, res).await {
            Ok(blob) => blob,
            Err(error) if is_http_500(&error) => {
                let until_ms = self.back_off(&blob_key);
                tracing::warn!(
                    did = site.did,
                    rkey = site.rkey,
                    path = %file.path,
                    cid = %file.cid,
                    sourceDid = %file.owner,
                    backoffUntil = %iso(until_ms),
                    "Caching blob HTTP 500 for {}ms",
                    self.shared.config.blob_500_backoff.as_millis()
                );
                return Err(WriteError::BlobBackoff { until_ms }.into());
            }
            Err(error) => return Err(error),
        };

        let (owned, keep) = (file.clone(), memory.light());
        let (upload, logical_size) = offload(&held, &blob.clone(), move || {
            let mut upload = transform::unwrap(&owned, blob)?;
            let logical_size = upload.measure(&owned, keep)?;
            Ok((upload, logical_size))
        })
        .await?;
        let copies = upload.copies(file, logical_size);
        memory.grow(&mut held, copies, res).await?;
        let prepared = if copies <= keep {
            upload.finish(file, logical_size)?
        } else {
            let (owned, input) = (file.clone(), upload.content.clone());
            offload(&held, &input, move || upload.finish(&owned, logical_size)).await?
        };
        res.check()?;
        site.budget.reserve(&file.path, logical_size)?;
        let metadata = transform::body_metadata(file, &prepared);
        let Prepared { content, html, .. } = prepared;
        let stored_size = content.len();
        // Registered before the object exists: the collector leaves a row with
        // a fresh clock alone, so the body survives until the site commits.
        backend.register_object(&file.key, stored_size).await?;
        backend.put(&file.key, content, metadata).await?;
        self.write_html(site, file, html, &held).await?;
        tracing::debug!(
            "Stored {} ({stored_size} stored bytes, {logical_size} logical bytes)",
            file.path
        );
        Ok(())
    }

    /// Store the copy of an HTML file that works under the shared host's path
    /// prefix. Hosting can serve without it, so only a verified repair fails.
    async fn write_html(
        &self,
        site: &Site<'_>,
        file: &FileInfo,
        html: Option<Bytes>,
        held: &Held,
    ) -> Result<()> {
        let backend = self.backend();
        let key = rewritten_storage_key(site.did, site.rkey, &file.path);
        let Some(html) = html else {
            if site.strict {
                // Hosting also rewrites files that are HTML by MIME type only.
                // Without the stale copy it falls back to the verified body.
                site.res.check()?;
                backend.delete(&key).await?;
            }
            return Ok(());
        };
        let write = async {
            site.res.check()?;
            let (did, rkey) = (site.did.to_owned(), site.rkey.to_owned());
            let input = html.clone();
            let rewrite = move || transform::rewrite_html(&html, &did, &rkey);
            let rewritten = offload(held, &input, rewrite).await?;
            site.res.check()?;
            backend
                .put(&key, rewritten, transform::rewritten_metadata(file))
                .await
        };
        match write.await {
            Err(error) if site.strict => Err(error),
            Err(_) => {
                tracing::error!(
                    did = site.did,
                    rkey = site.rkey,
                    path = %file.path,
                    "Failed to cache rewritten HTML for {}; continuing with original",
                    file.path
                );
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    /// Only per-site outputs are deleted here. Other sites may still use the
    /// shared bodies; the garbage collector removes those nobody references.
    async fn delete_outputs(&self, site: &Site<'_>, mut keys: Vec<String>) -> Result<()> {
        for _ in 0..2 {
            let mut failed = Vec::new();
            run(
                &keys,
                DELETE_CONCURRENCY,
                async |key| self.backend().delete(key).await,
                |key, result| {
                    if result.is_err() {
                        failed.push(key.clone());
                    }
                    true
                },
            )
            .await;
            keys = failed;
        }
        if keys.is_empty() {
            return Ok(());
        }
        let (did, rkey) = (site.did, site.rkey);
        tracing::error!(
            did,
            rkey,
            retryDeleteFailures = keys.len(),
            sampleKeys = ?&keys[..keys.len().min(5)],
            "Retry of failed deletes failed for {did}/{rkey}"
        );
        self.publish_update(site).await;
        bail!("Failed to delete files for {did}/{rkey}")
    }

    /// The point of no return: resources are checked around every write so an
    /// aborted update never starts the next one.
    async fn commit(&self, site: &Site<'_>, settings: Option<Lookup<Settings>>) -> Result<()> {
        let (backend, res) = (self.backend(), site.res);
        let (did, rkey) = (site.did, site.rkey);
        res.check()?;
        tracing::info!(
            totalUncompressedSize = site.budget.total(),
            sizeLimit = site.size_limit,
            "Validated uncompressed site size for {did}/{rkey}"
        );
        let map = |value: fn(&FileInfo) -> &String| -> FileMap {
            site.files
                .iter()
                .map(|file| (file.path.clone(), value(file).clone()))
                .collect()
        };
        let (cids, objects) = (map(|file| &file.cid), map(|file| &file.key));
        backend
            .save_site(did, rkey, site.record_cid, &cids, &objects)
            .await?;
        res.check()?;

        // Settings have their own events, so a failed lookup is theirs to retry.
        if let Some(Lookup::Present { record, cid, .. }) = settings {
            self.save_settings(did, rkey, &cid, record).await?;
            res.check()?;
        }
        Ok(())
    }

    async fn publish_update(&self, site: &Site<'_>) {
        if let Some(token) = &site.token {
            self.backend()
                .publish(site.did, site.rkey, Action::Update, Some(token))
                .await;
        }
    }

    fn backoff_until(&self, blob_key: &str) -> Option<i64> {
        let backoff = self.shared.backoff.lock().unwrap();
        let until = *backoff.get(blob_key)?;
        (Utc::now().timestamp_millis() < until).then_some(until)
    }

    fn back_off(&self, blob_key: &str) -> i64 {
        let now = Utc::now().timestamp_millis();
        let until = now + self.shared.config.blob_500_backoff.as_millis() as i64;
        let mut backoff = self.shared.backoff.lock().unwrap();
        backoff.retain(|_, until| *until > now);
        backoff.insert(blob_key.into(), until);
        until
    }
}

/// Why a site's copies are thrown away.
#[derive(Clone, Copy)]
enum Removal {
    Deleted,
    Purged,
}

impl Removal {
    fn verbs(self) -> (&'static str, &'static str) {
        match self {
            Self::Deleted => ("Deleting", "Deleted"),
            Self::Purged => ("Purging taken-down", "Purged taken-down"),
        }
    }
}

#[derive(Clone, Copy)]
enum Admission<'a> {
    Update,
    Preflight,
    Repair(&'a VerifiedRepairRequest),
}

#[derive(Clone, Copy)]
struct Force {
    download: bool,
    rewrite_html: bool,
}

impl Site<'_> {
    fn backed_off(&self, until_ms: i64, failures: usize) -> anyhow::Error {
        WriteError::SiteBlobBackoff {
            did: self.did.into(),
            rkey: self.rkey.into(),
            until_ms,
            failures,
        }
        .into()
    }
}

/// When every failure is a backoff, the time the last of them ends.
fn all_backed_off(failures: &Failures<'_>) -> Option<i64> {
    let until: Option<Vec<_>> = failures
        .iter()
        .map(|(_, error)| backoff_until(error))
        .collect();
    until?.into_iter().max()
}

async fn require_clear<B: Backend>(backend: &B, subjects: &[String]) -> Result<()> {
    let standing = backend.standing(subjects).await?;
    ensure!(standing == Standing::Clear, WriteError::TakenDown);
    Ok(())
}

fn blob_source(file: &FileInfo, pds: &Pds, record_cid: &str) -> BlobSource {
    BlobSource {
        pds: pds.endpoint.clone(),
        record_cid: record_cid.into(),
        path: file.path.clone(),
        blob_cid: file.cid.clone(),
        owner_did: file.owner.clone(),
        expected_size: file.size,
    }
}

/// Run CPU-heavy `work` on `input` away from the async threads. Gzip always
/// goes there: its size says little about the output.
async fn offload<T: Send + 'static>(
    held: &Held,
    input: &Bytes,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    if input.len() <= INLINE_WORK_BYTES && !transform::is_gzipped(input) {
        return work();
    }
    let held = held.clone();
    let work = move || {
        let _held = held;
        work()
    };
    tokio::task::spawn_blocking(work).await?
}

/// [`run`] until the first error, which is returned once running work settled.
async fn try_run<'a, T, Fut>(
    items: &'a [T],
    limit: usize,
    work: impl Fn(&'a T) -> Fut,
) -> Result<()>
where
    Fut: Future<Output = Result<()>>,
{
    let mut outcome = Ok(());
    run(items, limit, work, |_, result| {
        if outcome.is_ok() {
            outcome = result;
        }
        outcome.is_ok()
    })
    .await;
    outcome
}

/// Run `work` on every item, `limit` at a time. Once `visit` returns false no
/// further item starts, but those already running are awaited.
async fn run<'a, T, R, Fut>(
    items: &'a [T],
    limit: usize,
    work: impl Fn(&'a T) -> Fut,
    mut visit: impl FnMut(&'a T, R) -> bool,
) where
    Fut: Future<Output = R>,
{
    let mut waiting = items.iter();
    let mut running = FuturesUnordered::new();
    let mut open = true;
    loop {
        while open && running.len() < limit {
            let Some(item) = waiting.next() else { break };
            let task = work(item);
            running.push(async move { (item, task.await) });
        }
        let Some((item, result)) = running.next().await else {
            return;
        };
        open &= visit(item, result);
    }
}

//! Site file storage shared by hosting and the firehose.
//!
//! S3 (or a disk directory, on a single node) is the cold tier and the source of truth. Hosting
//! reads through two caches in front of it, memory (hot) and disk (warm), and never writes to S3.
//! The firehose writes the cold tier only. Keys, metadata and the disk layout are those of the
//! TypeScript services, so both can run against the same bucket and cache directory.
//!
//! Dropping a future or a body is how a caller cancels. Nothing partial is ever cached.
mod body;
mod config;
mod disk;
mod fence;
mod fill;
mod flight;
mod health;
mod hot;
mod metadata;
mod range;
mod s3;
mod source;
mod stats;

pub use body::{Body, ByteStream, WarmFile};
pub use config::{EvictionPolicy, FirehoseConfig, HostingConfig, S3Config};
pub use health::{Kind, ReadHealth, StorageUnavailable, unavailable};
pub use metadata::{Metadata, Object, Source};
pub use range::RangeReader;
pub use stats::{AccessStats, Stats, TierSize, TierStats, WarmUsage};

use anyhow::{Result, anyhow};
use bytes::Bytes;
use disk::{Disk, DiskBody, DiskObject, Payload, StagedWriter};
use fence::{Fences, Hold, Scope, Stamp};
use fill::{Promotion, WarmCopy, belongs_in_hot};
use flight::{Fetched, Flights, Lane};
use hot::Hot;
use metadata::now_ms;
use parking_lot::Mutex;
use s3::{Opened, S3};
use source::{Cold, report};
use stats::AccessCounters;
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
    io,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::sync::{RwLock, Semaphore};
use tokio_util::task::TaskTracker;
use wisp_runtime::{Env, Runtime};

const LOG: &str = "hosting-storage";
/// Bodies up to this size are read whole even when they are not for the hot tier.
const SMALL_BODY: u64 = 64 * 1024;
const DEFAULT_TTL_MS: i64 = 14 * 24 * 60 * 60 * 1000;
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(30);
const ACCESS_FLUSH_BATCH: usize = 1_000;
/// KiB of bodies that may wait in memory for their warm copy to be written after the read that
/// fetched them was answered. Beyond it a read waits for its own copy.
const MAX_WAITING_KIB: usize = 64 * 1024;
/// Checksums over more than this leave the async threads.
const INLINE_HASH_BYTES: usize = 256 * 1024;

/// A streamed read: the fields of [`Object`], with a body that may still be arriving.
/// `info.size` is the length of that body.
pub struct StreamObject {
    pub body: Body,
    pub metadata: Arc<HashMap<String, String>>,
    pub info: Arc<Metadata>,
    pub source: Source,
    /// For a body arriving from the object store, a way to read a distant part of it instead.
    pub ranges: Option<RangeReader>,
}

/// What an invalidation removed. Both tiers are always attempted.
#[derive(Debug, Default)]
pub struct Invalidation {
    pub hot_deleted: u64,
    pub warm_deleted: u64,
    pub failures: Vec<(&'static str, anyhow::Error)>,
}

/// How [`Store::fill_warm`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fill {
    Copied(u64),
    AlreadyWarm,
    Missing,
    Rejected,
}

struct Inner {
    cold: Cold,
    warm: Option<Arc<Disk>>,
    hot: Option<Hot>,
    hot_max_object_bytes: u64,
    /// Lifetime of what `put` stores; only hosting's own writes expire.
    ttl_ms: Option<i64>,
    fences: Arc<Fences>,
    /// Shared by promotions into the caches, exclusive for invalidations of them.
    upper: RwLock<()>,
    flights: Arc<Flights>,
    /// Keys whose stream is already being copied into the caches.
    copying: Arc<Mutex<HashSet<Arc<str>>>>,
    waiting: Arc<Semaphore>,
    promotions: TaskTracker,
    access: AccessCounters,
    /// Hits and last access of warm keys since they were last written to disk.
    warm_reads: Mutex<HashMap<Arc<str>, (u32, i64)>>,
    private: Option<Store>,
    config: Option<HostingConfig>,
}

/// Handle to one storage namespace; clones share it.
#[derive(Clone)]
pub struct Store(Arc<Inner>);

/// Describe the body actually in hand: under the key it was read by, at its real length.
fn describe(mut info: Metadata, key: &str, len: u64) -> Arc<Metadata> {
    if info.key != key {
        info.key = key.to_owned();
    }
    info.size = len;
    Arc::new(info)
}

impl Store {
    pub async fn new(rt: &Runtime, hosting: bool) -> Result<Self> {
        Self::from_env(&rt.env, hosting).await
    }

    /// Validate the storage settings and open the namespace they describe. For hosting this also
    /// creates `CACHE_DIR` and starts indexing it; reads do not wait for that.
    pub async fn from_env(env: &Env, hosting: bool) -> Result<Self> {
        if hosting {
            Self::hosting(HostingConfig::resolve(env)?).await
        } else {
            Ok(Self::firehose(FirehoseConfig::resolve(env)?).await)
        }
    }

    async fn firehose(config: FirehoseConfig) -> Self {
        let cold = match config {
            FirehoseConfig::S3(config) => {
                let endpoint = config.endpoint.is_some();
                tracing::info!(
                    endpointConfigured = endpoint,
                    mode = "s3",
                    "[Storage] Using S3 cold tier"
                );
                Cold::S3 {
                    s3: S3::new(&config, false).await,
                    health: None,
                }
            }
            // Untouched until a first operation: verification tools open the store read-only.
            FirehoseConfig::Disk {
                cache_dir,
                max_bytes,
            } => {
                tracing::info!(mode = "disk", "[Storage] Using disk fallback");
                Cold::Disk(Arc::new(Disk::new(
                    cache_dir,
                    max_bytes,
                    EvictionPolicy::Lru,
                )))
            }
        };
        Self(Arc::new(Inner::cold_only(cold)))
    }

    async fn hosting(config: HostingConfig) -> Result<Self> {
        std::fs::create_dir_all(&config.cache_dir)
            .map_err(|e| anyhow!("CACHE_DIR cannot be created: {}", e.kind()))?;
        let disk = Arc::new(Disk::new(
            config.cache_dir.clone(),
            config.warm_bytes,
            config.warm_policy,
        ));
        let private = match &config.private_s3 {
            Some(s3) => Cold::S3 {
                s3: S3::new(s3, false).await,
                health: Some(Arc::default()),
            },
            // Private keys stay under their own `private/` directory of the one shared tier.
            None => Cold::Disk(disk.clone()),
        };
        let (cold, warm) = match &config.s3 {
            Some(s3) => {
                tracing::info!(target: LOG, mode = "s3", "Configured S3 as the read-only cold tier");
                let cold = Cold::S3 {
                    s3: S3::new(s3, true).await,
                    health: Some(Arc::default()),
                };
                (cold, Some(disk.clone()))
            }
            None => {
                tracing::info!(target: LOG, mode = "disk", "Configured disk as the single-node cold tier");
                (Cold::Disk(disk.clone()), None)
            }
        };
        tracing::info!(target: LOG, ttlSeconds = config.hot_ttl_seconds, "Configured hot cache TTL");
        let store = Self(Arc::new(Inner {
            warm,
            hot: Some(Hot::new(
                config.hot_bytes,
                config.hot_items,
                Duration::from_secs(config.hot_ttl_seconds),
            )),
            hot_max_object_bytes: config.hot_max_object_bytes,
            ttl_ms: Some(DEFAULT_TTL_MS),
            private: Some(Self(Arc::new(Inner::cold_only(private)))),
            config: Some(config),
            ..Inner::cold_only(cold)
        }));
        tokio::spawn(async move {
            if let Err(error) = disk.ready().await {
                tracing::error!(target: LOG, errorKind = ?error.kind(), "Warm tier index could not be built");
            }
        });
        tokio::spawn(maintain(Arc::downgrade(&store.0)));
        Ok(store)
    }

    /// Hosting's private-site namespace. It is read-only, has its own breaker, and nothing read
    /// through it enters a shared cache, which would outlive the authorization decision.
    pub fn private(&self) -> Self {
        self.0.private.clone().unwrap_or_else(|| self.clone())
    }

    // Reads

    /// Read an object from memory only.
    pub fn get_hot(&self, key: &str) -> Option<Object> {
        let hot = self.0.hot.as_ref()?;
        let (data, info) = hot.get(key, &self.0.access)?;
        if info.is_expired() {
            hot.remove(key);
            return None;
        }
        // A hot page should not become the oldest disk entry just because it stays in memory.
        if let Some(warm) = &self.0.warm {
            warm.touch_cached(key);
        }
        Some(Object::from_parts(data, info, Source::Hot))
    }

    pub fn is_hot(&self, key: &str) -> bool {
        self.0.hot.as_ref().is_some_and(|hot| hot.contains(key))
    }

    /// Read ahead into spare memory only. Speculation must not count as a visit,
    /// displace a visitor's data or make a partial body visible to another reader.
    pub async fn prewarm(&self, key: &str) -> Result<bool> {
        let Some(hot) = &self.0.hot else {
            return Ok(false);
        };
        if !belongs_in_hot(key) || !hot.can_prefetch(key) || self.0.copying.lock().contains(key) {
            return Ok(false);
        }
        let hold = self.0.fences.hold(key);
        let stamp = hold.stamp();
        let found = self
            .fly(Lane::DiskStream, &hold, stamp)
            .await
            .map_err(report)?;
        let (data, info) = match found {
            Some(Fetched::Full(data, info)) => (data, info),
            None if self.0.warm.is_some() => {
                // Only small S3 bodies: the warm mirror owns bulk downloads.
                let Some(Fetched::Page(object, _)) = self
                    .fly(Lane::S3Stream, &hold, stamp)
                    .await
                    .map_err(report)?
                else {
                    return Ok(false);
                };
                (object.data, object.info)
            }
            _ => return Ok(false),
        };
        let (Ok(_turn), Ok(_upper)) = (hold.fence.turn.try_lock(), self.0.upper.try_read()) else {
            return Ok(false);
        };
        Ok(hold.is_current(stamp)
            && !info.is_expired()
            && self.fits_hot(key, data.len(), true)
            && hot.prefetch(key, data, info))
    }

    /// Read a whole object, copying it into the caches in front of the tier that had it.
    /// `None` means the source of truth says it does not exist.
    pub async fn get(&self, key: &str) -> Result<Option<Object>> {
        if let Some(object) = self.get_hot(key) {
            return Ok(Some(object));
        }
        let hold = self.0.fences.hold(key);
        let stamp = hold.stamp();
        if self.0.warm.is_some()
            && let Some(found) = self.warm_answer(Lane::Warm, &hold, stamp).await?
        {
            return self.found_warm(hold, stamp, found, false).await;
        }
        let Some(found) = self.fly(Lane::Cold, &hold, stamp).await.map_err(report)? else {
            return Ok(None);
        };
        self.found_cold(hold, stamp, found, false).await
    }

    /// Read an object without buffering a large body. Caches fill as its bytes pass through.
    pub async fn get_stream(&self, key: &str) -> Result<Option<StreamObject>> {
        if let Some(object) = self.get_hot(key) {
            return Ok(Some(object.into()));
        }
        let hold = self.0.fences.hold(key);
        let stamp = hold.stamp();
        if self.0.warm.is_some()
            && let Some(found) = self.warm_answer(Lane::DiskStream, &hold, stamp).await?
        {
            return self.disk_stream(hold, stamp, found, Source::Warm).await;
        }
        match &self.0.cold {
            Cold::Disk(_) => {
                // Private disk reads are isolated even across simultaneous requests.
                let read = if self.0.hot.is_some() {
                    self.fly(Lane::DiskStream, &hold, stamp).await
                } else {
                    self.fetch(Lane::DiskStream, &hold.key).await
                };
                let Some(found) = read.map_err(report)? else {
                    return Ok(None);
                };
                self.disk_stream(hold, stamp, found, Source::Cold).await
            }
            Cold::S3 { .. } => {
                let opened = self.open_stream(&hold, stamp).await;
                let mut object = match opened.map_err(report)? {
                    None => return Ok(None),
                    Some(Opened::Full(object)) => {
                        // The cold reader handles promotion. Followers must not restart the TTL.
                        if object.source == Source::Coalesced {
                            return Ok((!object.info.is_expired()).then(|| object.into()));
                        }
                        let found = Fetched::Full(object.data, object.info);
                        return Ok(self
                            .found_cold(hold, stamp, found, true)
                            .await?
                            .map(Into::into));
                    }
                    Some(Opened::Stream(object)) => *object,
                };
                if object.info.is_expired() {
                    self.delete(key).await?;
                    return Ok(None);
                }
                let size = object.len.unwrap_or(object.info.size);
                let info = describe(std::mem::take(&mut object.info), key, size);
                // Only a strong ETag promises the same bytes.
                let etag = object.etag.take().filter(|etag| etag.starts_with('"'));
                let ranges = etag
                    .filter(|_| object.len.is_some())
                    .map(|etag| RangeReader {
                        store: self.clone(),
                        info: info.clone(),
                        etag,
                    });
                Ok(Some(StreamObject {
                    ranges,
                    metadata: info.custom.clone(),
                    info: info.clone(),
                    source: Source::Cold,
                    body: Body::Stream(self.tee(object, info, hold, stamp)),
                }))
            }
        }
    }

    /// Metadata from the source of truth, without reading the body.
    pub async fn head(&self, key: &str) -> Result<Option<Arc<Metadata>>> {
        let info = match &self.0.cold {
            Cold::S3 { s3, .. } => self
                .guarded("getMetadata", Some(None), s3.metadata(key))
                .await
                .map_err(report)?,
            Cold::Disk(disk) => {
                let key = key.to_owned();
                disk.run(move |disk| disk.metadata(&key)).await?
            }
        };
        Ok(info.map(Arc::new))
    }

    /// Whether any tier holds an unexpired object.
    pub async fn exists(&self, key: &str) -> Result<bool> {
        if self.is_hot(key) {
            return Ok(true);
        }
        if let Some(warm) = &self.0.warm {
            let key = key.to_owned();
            if let Ok(Some(info)) = warm.run(move |disk| disk.metadata(&key)).await
                && !info.is_expired()
            {
                return Ok(true);
            }
        }
        Ok(self.head(key).await?.is_some_and(|info| !info.is_expired()))
    }

    /// Every key under `prefix` in the source of truth.
    pub async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        match &self.0.cold {
            Cold::S3 { s3, .. } => self
                .guarded("listKeys", None, s3.list(prefix))
                .await
                .map_err(report),
            Cold::Disk(disk) => {
                let prefix = prefix.to_owned();
                Ok(disk.run(move |disk| disk.list(&prefix)).await?)
            }
        }
    }

    // Writes

    /// Store an object, the source of truth first. Against hosting's S3 only its caches are written.
    pub async fn put(
        &self,
        key: &str,
        data: Bytes,
        metadata: HashMap<String, String>,
    ) -> Result<()> {
        let mut info = if data.len() <= INLINE_HASH_BYTES {
            Metadata::for_body(key, &data, metadata)
        } else {
            let (key, data) = (key.to_owned(), data.clone());
            tokio::task::spawn_blocking(move || Metadata::for_body(&key, &data, metadata)).await?
        };
        info.ttl = self.0.ttl_ms.map(|ttl| info.created_at + ttl);
        let hold = self.0.fences.hold(key);
        let _write = hold.write();
        let _turn = hold.fence.turn.lock().await;
        match &self.0.cold {
            Cold::S3 {
                health: Some(_), ..
            } => log_write_skip("set"),
            Cold::S3 { s3, .. } => s3.put(&info, data.clone()).await?,
            Cold::Disk(disk) => store_on(disk, info.clone(), Payload::Bytes(data.clone())).await?,
        }
        if let Some(hot) = &self.0.hot
            && belongs_in_hot(key)
        {
            hot.set(key, data.clone(), Arc::new(info.clone()));
        }
        if let Some(warm) = &self.0.warm
            && let Err(error) = store_on(warm, info, Payload::Bytes(data)).await
        {
            // The write is committed; only its cache copies are taken back.
            if let Some(hot) = &self.0.hot {
                hot.remove(key);
            }
            return Err(error.into());
        }
        Ok(())
    }

    /// Delete an object everywhere this store may write. Deleting an absent one succeeds.
    pub async fn delete(&self, key: &str) -> Result<()> {
        let hold = self.0.fences.hold(key);
        let _write = hold.write();
        let _turn = hold.fence.turn.lock().await;
        if let Some(hot) = &self.0.hot {
            hot.remove(key);
        }
        if let Some(warm) = &self.0.warm {
            remove_on(warm, key).await?;
        }
        match &self.0.cold {
            Cold::S3 {
                health: Some(_), ..
            } => log_write_skip("delete"),
            Cold::S3 { s3, .. } => s3.delete(key).await?,
            Cold::Disk(disk) => remove_on(disk, key).await?,
        }
        Ok(())
    }

    /// Delete many objects, batching requests to S3.
    pub async fn delete_many(&self, keys: &[String]) -> Result<()> {
        match &self.0.cold {
            Cold::S3 { s3, health: None } => {
                let holds: Vec<_> = keys.iter().map(|key| self.0.fences.hold(key)).collect();
                let _writes: Vec<_> = holds.iter().map(Hold::write).collect();
                Ok(s3.delete_many(keys).await?)
            }
            _ => {
                for key in keys {
                    self.delete(key).await?;
                }
                Ok(())
            }
        }
    }

    /// Copy an object under another key with new metadata. False, with nothing copied, when the
    /// source is gone or is no longer the one with `expected_checksum`.
    pub async fn copy(
        &self,
        from: &str,
        to: &str,
        metadata: &Metadata,
        expected_checksum: &str,
    ) -> Result<bool> {
        let info = Metadata {
            key: to.to_owned(),
            ..metadata.clone()
        };
        let hold = self.0.fences.hold(to);
        let _write = hold.write();
        let _turn = hold.fence.turn.lock().await;
        match &self.0.cold {
            Cold::S3 {
                health: Some(_), ..
            } => {
                log_write_skip("copyObject");
                Ok(false)
            }
            Cold::S3 { s3, .. } => Ok(s3.copy(from, &info, expected_checksum).await?),
            Cold::Disk(disk) => {
                disk.ready().await?;
                let (from, expected) = (from.to_owned(), expected_checksum.to_owned());
                let copy = move |disk: &Disk| match disk.read(&from, u64::MAX, false)? {
                    Some(DiskObject {
                        info: current,
                        body: DiskBody::Full(data),
                        ..
                    }) if current.checksum == expected => {
                        disk.store(&info, Payload::Bytes(data)).map(|()| true)
                    }
                    _ => Ok(false),
                };
                Ok(disk.run(copy).await?)
            }
        }
    }

    /// Record which source CID an object's bytes were verified against, unless they have changed.
    /// Always false on hosting's read-only S3.
    pub async fn add_source_cid(
        &self,
        key: &str,
        expected_checksum: &str,
        cid: &str,
    ) -> Result<bool> {
        let hold = self.0.fences.hold(key);
        let _write = hold.write();
        let _turn = hold.fence.turn.lock().await;
        let with_cid = {
            let (expected, cid) = (expected_checksum.to_owned(), cid.to_owned());
            move |current: &Metadata| {
                (current.checksum == expected).then(|| {
                    let mut custom = (*current.custom).clone();
                    custom.insert("sourceCid".into(), cid);
                    Metadata {
                        custom: custom.into(),
                        ..current.clone()
                    }
                })
            }
        };
        let updated = match &self.0.cold {
            Cold::S3 {
                health: Some(_), ..
            } => return Ok(false),
            Cold::S3 { s3, .. } => {
                let Some(updated) = s3.metadata(key).await?.as_ref().and_then(with_cid) else {
                    return Ok(false);
                };
                if !s3.copy(key, &updated, expected_checksum).await? {
                    return Ok(false);
                }
                updated
            }
            Cold::Disk(disk) => {
                disk.ready().await?;
                let name = key.to_owned();
                let update = move |disk: &Disk| {
                    let mut updated = None;
                    disk.update_metadata(&name, |current| {
                        updated = with_cid(current);
                        updated.clone()
                    })?;
                    Ok(updated)
                };
                let Some(updated) = disk.run(update).await? else {
                    return Ok(false);
                };
                updated
            }
        };
        if let Some(hot) = &self.0.hot {
            hot.set_info(key, expected_checksum, &Arc::new(updated));
        }
        Ok(true)
    }

    // Caches

    /// Drop one key from the caches, leaving the source of truth alone.
    pub async fn evict(&self, key: &str) -> Result<()> {
        let _invalidation = self.0.fences.invalidate(Scope::Key(key.to_owned()));
        let _upper = self.0.upper.write().await;
        if let Some(hot) = &self.0.hot {
            hot.remove(key);
        }
        if let Some(warm) = &self.0.warm {
            remove_on(warm, key)
                .await
                .map_err(|_| anyhow!("Failed to evict local cache tier: warm"))?;
        }
        Ok(())
    }

    /// Drop every key under `prefix` from the caches.
    pub async fn invalidate_prefix(&self, prefix: &str) -> Invalidation {
        let _invalidation = self.0.fences.invalidate(Scope::Prefix(prefix.to_owned()));
        let _upper = self.0.upper.write().await;
        let mut result = Invalidation::default();
        if let Some(hot) = &self.0.hot {
            result.hot_deleted = hot.remove_prefix(prefix);
        }
        if let Some(warm) = &self.0.warm {
            match remove_prefix_on(warm, prefix).await {
                Ok(deleted) => result.warm_deleted = deleted,
                Err(error) => result.failures.push(("warm", error.into())),
            }
        }
        result
    }

    /// Empty the memory tier, including what reads under way would have put there.
    pub async fn clear_hot(&self) {
        let _invalidation = self.0.fences.invalidate(Scope::Prefix(String::new()));
        let _upper = self.0.upper.write().await;
        if let Some(hot) = &self.0.hot {
            hot.clear();
        }
    }

    /// Whether the warm tier holds the key. Neither a read of it nor a visit to the source.
    pub async fn warm_has(&self, key: &str) -> Result<bool> {
        let Some(warm) = &self.0.warm else {
            return Ok(false);
        };
        let key = key.to_owned();
        Ok(warm.run(move |disk| disk.exists(&key)).await?)
    }

    /// The warm tier's fill, or `None` when the disk is the source of truth.
    pub fn warm_usage(&self) -> Option<WarmUsage> {
        self.0.warm.as_ref().map(|warm| WarmUsage {
            used_bytes: warm.used_bytes(),
            max_bytes: warm.max_bytes(),
        })
    }

    /// Copy one object from S3 into the warm tier for later visitors, without buffering it or
    /// touching memory. `admit` decides once the size is known. The copy counts as never read, so
    /// it is evicted before anything a visitor asked for.
    pub async fn fill_warm(&self, key: &str, admit: impl Fn(u64) -> bool + Send) -> Result<Fill> {
        let (Some(warm), Cold::S3 { s3, .. }) = (&self.0.warm, &self.0.cold) else {
            return Ok(Fill::Rejected);
        };
        warm.ready().await?;
        if self.warm_has(key).await? {
            return Ok(Fill::AlreadyWarm);
        }
        let hold = self.0.fences.hold(key);
        let stamp = hold.stamp();
        let opened = self.guarded("getStream", Some(None), s3.get(key)).await;
        let Some(mut object) = opened.map_err(report)? else {
            return Ok(Fill::Missing);
        };
        let size = object.len.unwrap_or(object.info.size);
        if !admit(size) {
            return Ok(Fill::Rejected);
        }
        let mut staged = StagedWriter::new(warm.clone());
        let mut copied = 0;
        while let Some(chunk) = object.chunk().await? {
            copied += chunk.len() as u64;
            staged.write(chunk).await?;
        }
        if copied != size {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        self.promote(Promotion {
            info: describe(object.info, key, size),
            hold,
            stamp,
            hot: None,
            warm: Some(WarmCopy::Staged(staged)),
            accessed: 0,
            slot: None,
            waiting: None,
        })
        .await?;
        Ok(Fill::Copied(copied))
    }

    /// Load the most read warm objects into memory, best first, up to `limit`.
    pub async fn bootstrap_hot(&self, limit: usize) -> Result<usize> {
        let (Some(hot), Some(warm)) = (&self.0.hot, &self.0.warm) else {
            return Ok(0);
        };
        warm.ready().await?;
        let limit = limit.min(hot.max_items());
        let max = self.0.hot_max_object_bytes;
        let ranked = warm
            .run(move |disk| {
                let mut best = BinaryHeap::with_capacity(limit + 1);
                for key in disk.keys() {
                    if let Ok(Some(info)) = disk.metadata(&key)
                        && info.size <= max
                    {
                        let score =
                            u128::from(info.access_count) * info.last_accessed.max(0) as u128;
                        best.push(Reverse((score, key)));
                        if best.len() > limit {
                            best.pop();
                        }
                    }
                }
                Ok(best.into_sorted_vec())
            })
            .await?;
        let mut loaded = 0;
        // Worst first, so the best end up most recent and the byte cap costs the least read.
        for Reverse((_, key)) in ranked.into_iter().rev() {
            let hold = self.0.fences.hold(&key);
            let stamp = hold.stamp();
            if let Ok(Some(Fetched::Full(data, info))) = self.fly(Lane::Warm, &hold, stamp).await
                && !info.is_expired()
                && self.set_hot(&hold, stamp, &data, &info)
            {
                loaded += 1;
            }
        }
        Ok(loaded)
    }

    // Operations

    /// The source's read health, without any I/O.
    pub fn read_health(&self) -> ReadHealth {
        match &self.0.cold {
            Cold::S3 {
                health: Some(health),
                ..
            } => health.snapshot(),
            _ => ReadHealth::not_configured(),
        }
    }

    /// Per-tier totals. For S3 this lists the whole namespace.
    pub async fn stats(&self) -> Result<Stats> {
        let cold = match &self.0.cold {
            Cold::S3 { s3, .. } => self
                .guarded("getStats", None, s3.size())
                .await
                .map_err(report)?,
            Cold::Disk(disk) => {
                disk.ready().await?;
                disk.size()
            }
        };
        let hot = self.0.hot.as_ref().map(Hot::stats);
        let (hits, misses) = hot.map_or((0, 0), |s| (s.hits, s.misses));
        Ok(Stats {
            hot,
            warm: self.0.warm.as_ref().map(|warm| warm.size()),
            cold,
            total_hits: hits,
            total_misses: misses,
            hit_rate: if hits + misses > 0 {
                hits as f64 / (hits + misses) as f64
            } else {
                0.0
            },
        })
    }

    pub fn access_stats(&self) -> AccessStats {
        self.0.access.stats()
    }

    /// Write every buffered read count now; the warm tier rebuilds its eviction order from them.
    pub async fn flush_access_stats(&self) {
        while self.0.flush_access(ACCESS_FLUSH_BATCH).await {}
    }

    /// Wait until every cache copy under way is written.
    pub async fn settle(&self) {
        self.0.promotions.close();
        self.0.promotions.wait().await;
        self.0.promotions.reopen();
    }

    /// Finish what outlives a request: cache copies being written, then the read counts.
    pub async fn shutdown(&self) {
        self.settle().await;
        self.flush_access_stats().await;
        let stats = self.access_stats();
        tracing::info!(
            pendingKeys = stats.pending_keys,
            flushedKeys = stats.flushed_keys,
            droppedReads = stats.dropped_reads,
            "Flushed access statistics"
        );
    }

    /// Log modes and capacities. Bucket, endpoint and prefix would reveal the deployment.
    pub fn log_config(&self) {
        let Some(config) = &self.0.config else { return };
        tracing::info!(
            coldStorageMode = if config.s3.is_some() { "s3" } else { "disk" },
            diskSourceAllowed = config.allow_disk_source,
            hotCacheCount = config.hot_items,
            hotCacheMaxObjectSize = format!("{:.0}KB", config.hot_max_object_bytes as f64 / 1024.0),
            hotCacheSize = format!("{:.0}MB", config.hot_bytes as f64 / 1_048_576.0),
            s3EndpointConfigured = config
                .s3
                .as_ref()
                .or(config.private_s3.as_ref())
                .is_some_and(|s3| s3.endpoint.is_some()),
            warmCacheSize = format!("{:.1}GB", config.warm_bytes as f64 / 1_073_741_824.0),
            warmEvictionPolicy = config.warm_policy.as_str(),
            "Hosting storage configured"
        );
    }

    // Internals

    /// Bodies up to this size are read whole on the streaming path.
    fn small_limit(&self, key: &str) -> u64 {
        if self.0.hot.is_some() && belongs_in_hot(key) {
            self.0.hot_max_object_bytes.max(SMALL_BODY)
        } else {
            SMALL_BODY
        }
    }

    async fn disk_stream(
        &self,
        hold: Hold,
        stamp: Stamp,
        found: Fetched,
        source: Source,
    ) -> Result<Option<StreamObject>> {
        let Fetched::File(file, info) = found else {
            let object = if source == Source::Warm {
                self.found_warm(hold, stamp, found, true).await?
            } else {
                self.found_cold(hold, stamp, found, true).await?
            };
            return Ok(object.map(Into::into));
        };
        if info.is_expired() {
            self.delete(&hold.key).await?;
            return Ok(None);
        }
        if source == Source::Warm {
            self.note_warm_read(&hold.key);
        }
        Ok(Some(StreamObject {
            body: Body::File(file),
            metadata: info.custom.clone(),
            info,
            source,
            ranges: None,
        }))
    }

    async fn found_warm(
        &self,
        hold: Hold,
        stamp: Stamp,
        found: Fetched,
        placed: bool,
    ) -> Result<Option<Object>> {
        let (data, info) = found.into_full();
        if info.is_expired() {
            self.delete(&hold.key).await?;
            return Ok(None);
        }
        self.note_warm_read(&hold.key);
        if self.fits_hot(&hold.key, data.len(), placed) {
            self.set_hot(&hold, stamp, &data, &info);
        }
        Ok(Some(Object::from_parts(data, info, Source::Warm)))
    }

    async fn found_cold(
        &self,
        hold: Hold,
        stamp: Stamp,
        found: Fetched,
        placed: bool,
    ) -> Result<Option<Object>> {
        let (data, info) = found.into_full();
        if info.is_expired() {
            self.delete(&hold.key).await?;
            return Ok(None);
        }
        let object = Object::from_parts(data.clone(), info.clone(), Source::Cold);
        let hot = self.fits_hot(&hold.key, data.len(), placed)
            && !self.set_hot(&hold, stamp, &data, &info);
        // Callers that shared this read each get here; one of them writes the copy.
        let slot = self.0.warm.as_ref().and_then(|_| self.claim(&hold.key));
        if !hot && slot.is_none() {
            return Ok(Some(object));
        }
        let kib = (data.len() / 1024 + 1).min(MAX_WAITING_KIB) as u32;
        let waiting = self.0.waiting.clone().try_acquire_many_owned(kib).ok();
        let must_wait = waiting.is_none();
        let written = self.promote(Promotion {
            hold,
            stamp,
            info,
            hot: hot.then(|| data.clone()),
            warm: slot.is_some().then_some(WarmCopy::Bytes(data)),
            accessed: now_ms(),
            slot,
            waiting,
        });
        if must_wait {
            let _ = written.await;
        }
        Ok(Some(object))
    }

    fn note_warm_read(&self, key: &Arc<str>) {
        let now = now_ms();
        if let Some(warm) = &self.0.warm {
            warm.touch(key, now);
        }
        let mut reads = self.0.warm_reads.lock();
        if let Some((hits, at)) = reads.get_mut(key) {
            *hits += 1;
            *at = now;
        } else if self.0.access.reserve() {
            reads.insert(key.clone(), (1, now));
        }
    }
}

fn log_write_skip(operation: &'static str) {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    LOGGED.call_once(
        || tracing::info!(target: LOG, operation, "Skipping S3 mutation in read-only tier"),
    );
}

async fn store_on(disk: &Arc<Disk>, info: Metadata, payload: Payload) -> io::Result<()> {
    disk.ready().await?;
    disk.run(move |disk| disk.store(&info, payload)).await
}

async fn remove_on(disk: &Arc<Disk>, key: &str) -> io::Result<()> {
    disk.ready().await?;
    let key = key.to_owned();
    disk.run(move |disk| disk.remove(&key)).await
}

async fn remove_prefix_on(disk: &Arc<Disk>, prefix: &str) -> io::Result<u64> {
    disk.ready().await?;
    let prefix = prefix.to_owned();
    let (deleted, detached) = disk.run(move |disk| disk.remove_prefix(&prefix)).await?;
    if let Some(detached) = detached {
        // The keys are gone already; reclaiming the space can happen behind the caller.
        tokio::task::spawn_blocking(move || Disk::discard(&detached));
    }
    Ok(deleted)
}

/// Periodic upkeep: expired bodies leave memory, and read counts reach the disk.
async fn maintain(inner: Weak<Inner>) {
    let mut ticks = tokio::time::interval(MAINTENANCE_INTERVAL);
    ticks.tick().await;
    loop {
        ticks.tick().await;
        let Some(inner) = inner.upgrade() else { return };
        inner.flush_access(ACCESS_FLUSH_BATCH).await;
    }
}

impl Inner {
    /// A namespace without caches.
    fn cold_only(cold: Cold) -> Self {
        Self {
            cold,
            warm: None,
            hot: None,
            hot_max_object_bytes: 0,
            ttl_ms: None,
            fences: Arc::default(),
            upper: RwLock::default(),
            flights: Arc::default(),
            copying: Arc::default(),
            waiting: Arc::new(Semaphore::new(MAX_WAITING_KIB)),
            promotions: TaskTracker::new(),
            access: AccessCounters::default(),
            warm_reads: Mutex::default(),
            private: None,
            config: None,
        }
    }

    /// Write one batch of read counts per tier; returns whether more are waiting.
    async fn flush_access(&self, limit: usize) -> bool {
        if let Some(hot) = &self.hot {
            hot.maintain(&self.access, limit);
        }
        let batch: Vec<_> = self
            .warm_reads
            .lock()
            .extract_if(|_, _| true)
            .take(limit)
            .collect();
        if let Some(warm) = &self.warm
            && !batch.is_empty()
        {
            let count = batch.len();
            let update = move |disk: &Disk| {
                let written = batch.iter().filter(|(key, (hits, at))| {
                    let counted = |info: &Metadata| {
                        Some(Metadata {
                            access_count: info.access_count + u64::from(*hits),
                            last_accessed: info.last_accessed.max(*at),
                            ..info.clone()
                        })
                    };
                    disk.update_metadata(key, counted).unwrap_or(false)
                });
                Ok(written.count())
            };
            // Statistics are best effort: what cannot be written now is dropped.
            let written = match warm.ready().await {
                Ok(()) => warm.run(update).await.unwrap_or(0),
                Err(_) => 0,
            };
            (0..count).for_each(|index| self.access.release(index < written));
        }
        self.access.stats().pending_keys > 0
    }
}

impl From<Object> for StreamObject {
    fn from(object: Object) -> Self {
        Self {
            body: Body::Full(object.data),
            metadata: object.metadata,
            info: object.info,
            source: object.source,
            ranges: None,
        }
    }
}

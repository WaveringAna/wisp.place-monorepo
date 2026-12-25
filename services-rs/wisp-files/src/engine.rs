//! Reading a site's stored files, checked against the manifest that names them.
use std::{collections::HashMap, path::Path, sync::Arc, time::Duration};

use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use wisp_cache::{Invalidated, Keep, LookupCache, SharedError};
use wisp_runtime::{Env, bounded_integer};
use wisp_store::{Metadata, Object, Source, StreamObject, unavailable};

use crate::{
    backend::{Sites, Storage},
    content::{Content, Spool},
    rules::{self, Rules},
    unavailable::UnavailableLog,
};

/// Bounds stale answers when an invalidation cannot be delivered; delivery itself is immediate.
const SAFETY_TTL: Duration = Duration::from_secs(10);
const MAX_MARKERS: usize = 10_000;
const RULES_TTL: Duration = Duration::from_secs(30);
const MAX_RULES: usize = 1_000;
const MAX_RULES_BYTES: usize = 10 * 1024 * 1024;
const REPAIR_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_REPAIRS: usize = 1_024;
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60);

const DEFAULT_CACHE_DIR: &str = "./cache/sites";

/// Why a file could not be served.
pub(crate) enum Fail {
    /// Storage is down, which says nothing about whether the file exists.
    Unavailable,
    /// The stored bodies are not from the manifest version that names this path.
    Mismatch(String),
    Other(anyhow::Error),
}

impl From<anyhow::Error> for Fail {
    fn from(error: anyhow::Error) -> Self {
        if unavailable(&error).is_some() {
            Self::Unavailable
        } else {
            Self::Other(error)
        }
    }
}

impl From<std::io::Error> for Fail {
    fn from(error: std::io::Error) -> Self {
        anyhow::Error::from(error).into()
    }
}

impl From<SharedError> for Fail {
    fn from(error: SharedError) -> Self {
        if unavailable(&error).is_some() {
            Self::Unavailable
        } else {
            Self::Other(anyhow::anyhow!("{error:#}"))
        }
    }
}

pub(crate) struct Stored {
    pub content: Content,
    /// What the writer recorded: `mimeType`, `encoding`, `sourceCid` and `uncompressedSize`.
    pub metadata: Arc<HashMap<String, String>>,
    pub info: Arc<Metadata>,
    pub source: Source,
    /// The whole body was in memory when the request came.
    pub buffered: bool,
}

impl From<StreamObject> for Stored {
    fn from(object: StreamObject) -> Self {
        Self {
            content: Content::new(object.body, object.info.size, object.ranges),
            metadata: object.metadata,
            info: object.info,
            buffered: object.source == Source::Hot,
            source: object.source,
        }
    }
}

impl Stored {
    /// A copy that shares the body, when it is in memory.
    fn shareable(&self) -> Option<Object> {
        let Content::Full(data) = &self.content else {
            return None;
        };
        Some(Object {
            data: data.clone(),
            metadata: self.metadata.clone(),
            info: self.info.clone(),
            source: self.source,
        })
    }
}

impl From<Object> for Stored {
    fn from(object: Object) -> Self {
        Self {
            content: Content::Full(object.data),
            metadata: object.metadata,
            info: object.info,
            buffered: object.source == Source::Hot,
            source: object.source,
        }
    }
}

/// One stored body: where it is, and the source CID the manifest expects it to come from.
#[derive(Clone, Copy)]
pub(crate) struct Wanted<'a> {
    pub did: &'a str,
    pub rkey: &'a str,
    pub path: &'a str,
    pub key: &'a str,
    pub cid: &'a str,
}

pub(crate) enum Read {
    Found(Stored),
    Missing,
    Mismatch,
}

/// The outcome of replacing local copies that did not match the manifest.
#[derive(Clone)]
enum Refetch {
    /// Storage has the right body; it comes along when it is small enough to share.
    Matched(Option<Object>),
    Mismatched,
}

pub(crate) struct Engine<S, C> {
    pub storage: S,
    pub sites: C,
    pub gzip: Arc<Semaphore>,
    pub spool: Spool,
    pub unavailable: UnavailableLog,
    pub trace_requests: bool,
    rules: LookupCache<Rules>,
    /// Fallback files the manifest names but storage lacks, so repeated 404s do not ask again.
    missing: LookupCache<()>,
    mismatches: LookupCache<Refetch>,
    /// Objects whose source CID metadata was repaired recently.
    repairs: LookupCache<()>,
}

/// `HOSTING_GZIP_PROCESSING_CONCURRENCY` (1-4) bounds gzip work across the whole process.
fn gzip_concurrency(env: &Env) -> usize {
    let configured = env.get("HOSTING_GZIP_PROCESSING_CONCURRENCY");
    bounded_integer(configured.map(String::as_str), 2, 1, 4) as usize
}

impl<S: Storage, C: Sites> Engine<S, C> {
    pub fn new(env: &Env, storage: S, sites: C) -> Self {
        let cache_dir = env
            .get("CACHE_DIR")
            .map(|dir| dir.trim())
            .filter(|dir| !dir.is_empty())
            .unwrap_or(DEFAULT_CACHE_DIR);
        Self {
            storage,
            sites,
            gzip: Arc::new(Semaphore::new(gzip_concurrency(env))),
            spool: Spool::beside(Path::new(cache_dir)),
            unavailable: UnavailableLog::default(),
            trace_requests: env
                .get("TRACE_REQUESTS")
                .is_some_and(|value| value == "true"),
            rules: LookupCache::weighted(RULES_TTL, MAX_RULES, MAX_RULES_BYTES, rules::weigh),
            missing: LookupCache::new(SAFETY_TTL, MAX_MARKERS),
            mismatches: LookupCache::new(SAFETY_TTL, MAX_MARKERS),
            repairs: LookupCache::new(REPAIR_TTL, MAX_REPAIRS),
        }
    }

    /// Flush the 503 summary and release expired lookups every minute until cancelled.
    pub async fn maintain(&self, cancel: CancellationToken) {
        let mut ticks = tokio::time::interval(MAINTENANCE_INTERVAL);
        ticks.tick().await;
        while cancel.run_until_cancelled(ticks.tick()).await.is_some() {
            self.unavailable.flush();
            self.rules.sweep();
            self.missing.sweep();
            self.mismatches.sweep();
            self.repairs.sweep();
        }
        self.unavailable.flush();
    }

    /// The site's redirect rules, given the storage key of its `_redirects`.
    pub async fn rules(&self, did: &str, rkey: &str, key: Option<&str>) -> Result<Rules, Fail> {
        let fetch = || {
            let (storage, key) = (self.storage.clone(), key.map(str::to_owned));
            async move { Ok((rules::load(&storage, key.as_deref()).await?, Keep::Default)) }
        };
        // A request holding the previous manifest can arrive here after the purge.
        let version = format!("{did}:{rkey}:{}", key.unwrap_or_default());
        Ok(self.rules.get_or_fetch(&version, fetch).await?)
    }

    /// [`Self::read`], remembering for a moment that storage lacks the file.
    pub async fn read_remembered(self: &Arc<Self>, wanted: Wanted<'_>) -> Result<Read, Fail> {
        if marked(&self.missing, wanted).is_some() {
            return Ok(Read::Missing);
        }
        let read = self.read(wanted).await?;
        if matches!(read, Read::Missing) {
            self.missing.set(&marker(wanted), ());
        }
        Ok(read)
    }

    /// Open a stored body and check that it comes from the expected blob before any byte is
    /// served. A local copy that does not is replaced from cold storage once; a second mismatch
    /// is remembered, so a stale database replica cannot make the caches thrash.
    pub async fn read(self: &Arc<Self>, wanted: Wanted<'_>) -> Result<Read, Fail> {
        if marked(&self.mismatches, wanted).is_some() {
            return Ok(Read::Mismatch);
        }
        let Some(stored) = self.storage.open(wanted.key).await? else {
            return Ok(Read::Missing);
        };
        let tier = stored.source.as_str();
        if let Some(stored) = self.verified(wanted, stored.into()).await? {
            let Wanted {
                did, rkey, path, ..
            } = wanted;
            let size = stored.content.len();
            tracing::debug!(target: "file-serving", did, rkey, size, tier, "Served {path} from {tier} tier");
            return Ok(Read::Found(stored));
        }
        // Rare and large: boxed, so the futures of ordinary requests stay small.
        Box::pin(self.replaced(wanted, tier)).await
    }

    /// The body from cold storage, after the copy in `tier` did not match the manifest.
    async fn replaced(
        self: &Arc<Self>,
        wanted: Wanted<'_>,
        tier: &'static str,
    ) -> Result<Read, Fail> {
        warn(
            wanted,
            Some(tier),
            "Stored file source CID does not match the manifest; retrying cold storage",
        );

        let fetch = || {
            let this = self.clone();
            let [did, rkey, path, key, cid] =
                [wanted.did, wanted.rkey, wanted.path, wanted.key, wanted.cid].map(str::to_owned);
            async move {
                let wanted = Wanted {
                    did: &did,
                    rkey: &rkey,
                    path: &path,
                    key: &key,
                    cid: &cid,
                };
                let refetch = this.refetch(wanted).await?;
                let keep = match refetch {
                    Refetch::Matched(_) => Keep::No,
                    Refetch::Mismatched => Keep::Default,
                };
                Ok((refetch, keep))
            }
        };
        match self.mismatches.get_or_fetch(&marker(wanted), fetch).await? {
            Refetch::Mismatched => Ok(Read::Mismatch),
            Refetch::Matched(Some(object)) => Ok(Read::Found(object.into())),
            Refetch::Matched(None) => {
                let Some(stored) = self.storage.open(wanted.key).await? else {
                    return Ok(Read::Mismatch);
                };
                let verified = self.verified(wanted, stored.into()).await?;
                Ok(verified.map_or(Read::Mismatch, Read::Found))
            }
        }
    }

    /// Drop the local copies of a key and look at what cold storage has. Only an outage is an
    /// error: it is no evidence that the manifest and storage disagree.
    async fn refetch(self: &Arc<Self>, wanted: Wanted<'_>) -> anyhow::Result<Refetch> {
        if let Err(error) = self.storage.evict(wanted.key).await {
            if unavailable(&error).is_some() {
                return Err(error);
            }
            warn(
                wanted,
                None,
                "Failed to evict mismatched local file cache entry",
            );
            return Ok(Refetch::Mismatched);
        }
        let stored = match self.storage.open(wanted.key).await {
            Ok(stored) => stored,
            Err(error) if unavailable(&error).is_some() => return Err(error),
            Err(_) => {
                warn(
                    wanted,
                    None,
                    "Failed to retry cold storage after a source CID mismatch",
                );
                return Ok(Refetch::Mismatched);
            }
        };
        let verified = match stored {
            Some(stored) => self.verified(wanted, stored.into()).await?,
            None => None,
        };
        let Some(stored) = verified else {
            warn(
                wanted,
                None,
                "Cold file source CID does not match the manifest",
            );
            return Ok(Refetch::Mismatched);
        };
        Ok(Refetch::Matched(stored.shareable()))
    }

    /// The object, if it comes from the expected blob.
    async fn verified(
        self: &Arc<Self>,
        wanted: Wanted<'_>,
        stored: Stored,
    ) -> std::io::Result<Option<Stored>> {
        if let Some(source) = stored.metadata.get("sourceCid") {
            return Ok((source == wanted.cid).then_some(stored));
        }
        Box::pin(self.verified_by_hash(wanted, stored)).await
    }

    /// Objects written before source CIDs were recorded are hashed instead, and their metadata
    /// repaired behind the response.
    async fn verified_by_hash(
        self: &Arc<Self>,
        wanted: Wanted<'_>,
        mut stored: Stored,
    ) -> std::io::Result<Option<Stored>> {
        let Some(content) = stored.content.verified(wanted.cid, &self.spool).await? else {
            return Ok(None);
        };
        stored.content = content;
        if self.repairs.get(wanted.key).is_none() {
            self.repairs.set(wanted.key, ());
            let this = self.clone();
            let [did, rkey, key, cid] =
                [wanted.did, wanted.rkey, wanted.key, wanted.cid].map(str::to_owned);
            let checksum = stored.info.checksum.clone();
            tokio::spawn(async move {
                match this.storage.add_source_cid(&key, &checksum, &cid).await {
                    Ok(true) => return,
                    Ok(false) => {}
                    Err(_) => tracing::warn!(
                        target: "file-serving",
                        did,
                        rkey,
                        "Conditional legacy source CID metadata repair failed"
                    ),
                }
                // Storage that cannot update metadata conditionally needs the file written again.
                let reason = "storage-miss:legacy-source-cid-backfill";
                this.sites.enqueue(&did, &rkey, reason).await;
            });
        }
        Ok(Some(stored))
    }
}

/// Starts with the site, so its invalidation clears the marker.
fn marker(wanted: Wanted<'_>) -> String {
    let Wanted {
        did,
        rkey,
        path,
        key,
        cid,
    } = wanted;
    format!("{did}:{rkey}:{path}:{cid}:{key}")
}

/// What `cache` holds for a file. Usually it is empty, and then no key is built.
fn marked<V: Clone + Send + Sync + 'static>(
    cache: &LookupCache<V>,
    wanted: Wanted<'_>,
) -> Option<V> {
    if cache.stats().entries == 0 {
        return None;
    }
    cache.get(&marker(wanted))
}

fn warn(wanted: Wanted<'_>, tier: Option<&str>, message: &str) {
    let Wanted {
        did, rkey, path, ..
    } = wanted;
    tracing::warn!(target: "file-serving", did, rkey, filePath = path, tier, "{message}");
}

impl<S: Storage, C: Sites> Invalidated for Engine<S, C> {
    fn site(&self, did: &str, rkey: &str, _settings_only: bool) {
        let prefix = format!("{did}:{rkey}:");
        self.rules.remove_prefix(&prefix);
        self.missing.remove_prefix(&prefix);
        self.mismatches.remove_prefix(&prefix);
    }

    fn all(&self) {
        self.rules.clear();
        self.missing.clear();
        self.mismatches.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_concurrency_is_bounded() {
        for (value, expected) in [("1", 1), ("4", 4), ("0", 2), ("5", 2), ("x", 2), ("", 2)] {
            let env = Env::from([(
                "HOSTING_GZIP_PROCESSING_CONCURRENCY".into(),
                value.to_owned(),
            )]);
            assert_eq!(gzip_concurrency(&env), expected, "{value:?}");
        }
        assert_eq!(gzip_concurrency(&Env::new()), 2);
    }
}

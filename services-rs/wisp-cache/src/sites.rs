//! Cached reads of a site's manifest and settings.

use std::future::Future;
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use sqlx::types::Json;
use sqlx::{PgPool, Row};
use wisp_runtime::Env;

use crate::env::positive;
use crate::lookup::{Keep, LookupCache, SharedError};
use crate::manifest::{FileCids, FileObjects, Manifest};

/// Bounds stale data when an invalidation cannot be delivered; invalidation itself is immediate.
const SAFETY_TTL: Duration = Duration::from_secs(10);
const MAX_SETTINGS: usize = 1000;
const DEFAULT_MANIFEST_COUNT: u64 = 5000;
/// Sized for a 1 GiB edge; raise it with MANIFEST_CACHE_SIZE.
const DEFAULT_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

/// Waits before each retry; their sum is the most a request can be held up.
const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(50), Duration::from_millis(200)];
const ADMIN_SHUTDOWN: &str = "57P01";

/// A site's `place.wisp.settings`, as the firehose service cached it.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub directory_listing: bool,
    pub spa_mode: Option<String>,
    pub custom_404: Option<String>,
    pub index_files: Option<Value>,
    pub clean_urls: bool,
    pub headers: Option<Value>,
}

/// One row of the walk over every site; `manifest` is None for a site its owner deleted.
pub(crate) struct ListedSite {
    pub did: String,
    pub rkey: String,
    pub manifest: Option<Manifest>,
}

pub type LoadedSite = (Arc<Manifest>, Option<Arc<Settings>>);

#[derive(Clone)]
pub(crate) struct Sites {
    db: PgPool,
    manifests: LookupCache<Option<Arc<Manifest>>>,
    settings: LookupCache<Option<Arc<Settings>>>,
}

pub(crate) fn lookup_key(did: &str, rkey: &str) -> String {
    format!("{did}:{rkey}")
}

impl Sites {
    pub fn new(db: PgPool, env: &Env) -> Self {
        let max_bytes = positive(env, "MANIFEST_CACHE_SIZE", DEFAULT_MANIFEST_BYTES);
        let max_entries = positive(env, "MANIFEST_CACHE_COUNT", DEFAULT_MANIFEST_COUNT);
        Self {
            db,
            manifests: LookupCache::weighted(
                SAFETY_TTL,
                usize::try_from(max_entries).unwrap_or(usize::MAX),
                usize::try_from(max_bytes).unwrap_or(usize::MAX),
                |site| site.as_ref().map_or(0, |manifest| manifest.heap_bytes()),
            ),
            settings: LookupCache::new(SAFETY_TTL, MAX_SETTINGS),
        }
    }

    pub async fn manifest(
        &self,
        did: &str,
        rkey: &str,
    ) -> Result<Option<Arc<Manifest>>, SharedError> {
        self.fetch_manifest(did, rkey, false).await
    }

    async fn fetch_manifest(
        &self,
        did: &str,
        rkey: &str,
        with_settings: bool,
    ) -> Result<Option<Arc<Manifest>>, SharedError> {
        self.manifests
            .get_or_fetch(&lookup_key(did, rkey), || {
                let (this, did, rkey) = (self.clone(), did.to_owned(), rkey.to_owned());
                async move {
                    // An expired manifest only needs its row version compared, not its files sent again.
                    let known = this.manifests.stale(&lookup_key(&did, &rkey)).flatten();
                    let site = if with_settings && known.is_none() {
                        this.read_cold(&did, &rkey).await?
                    } else {
                        this.read_manifest(&did, &rkey, known).await?
                    };
                    let keep = if site.is_some() {
                        Keep::Default
                    } else {
                        Keep::No
                    };
                    Ok((site, keep))
                }
            })
            .await
    }

    pub async fn settings(
        &self,
        did: &str,
        rkey: &str,
    ) -> Result<Option<Arc<Settings>>, SharedError> {
        self.settings
            .get_or_fetch(&lookup_key(did, rkey), || {
                let (db, did, rkey) = (self.db.clone(), did.to_owned(), rkey.to_owned());
                async move {
                    let settings = retry_read(|| read_settings(&db, &did, &rkey)).await?;
                    Ok((settings.map(Arc::new), Keep::Default))
                }
            })
            .await
    }

    /// The manifest and settings of a site, or None when it has no cached row.
    pub async fn load(&self, did: &str, rkey: &str) -> Result<Option<LoadedSite>, SharedError> {
        let key = lookup_key(did, rkey);
        if let Some(Some(manifest)) = self.manifests.cached(&key) {
            let settings = match self.settings.cached(&key) {
                Some(settings) => settings,
                None => self.settings(did, rkey).await?,
            };
            return Ok(Some((manifest, settings)));
        }
        // Refresh expired pairs in parallel. Unknown sites must not displace real settings.
        if self.manifests.stale(&key).is_some() {
            let (manifest, settings) =
                tokio::join!(self.manifest(did, rkey), self.settings(did, rkey));
            return match manifest? {
                Some(manifest) => Ok(Some((manifest, settings?))),
                None => Ok(None),
            };
        }
        let Some(manifest) = self.fetch_manifest(did, rkey, true).await? else {
            return Ok(None);
        };
        Ok(Some((manifest, self.settings(did, rkey).await?)))
    }

    /// The first visit needs both rows. Keep settings in their own cache so a
    /// settings-only invalidation never makes us reload the manifest.
    async fn read_cold(&self, did: &str, rkey: &str) -> sqlx::Result<Option<Arc<Manifest>>> {
        let key = lookup_key(did, rkey);
        let Some(seed) = self.settings.vacancy(&key) else {
            return self.read_manifest(did, rkey, None).await;
        };
        let row = retry_read(|| {
            sqlx::query(
                "SELECT s.xmin::text || s.ctid::text AS version, s.absent_since IS NOT NULL AS absent,
                        CASE WHEN s.absent_since IS NULL THEN s.file_cids END AS file_cids,
                        CASE WHEN s.absent_since IS NULL THEN s.file_objects END AS file_objects,
                        cfg.did IS NOT NULL AS configured, cfg.directory_listing, cfg.spa_mode,
                        cfg.custom_404, cfg.index_files, cfg.clean_urls, cfg.headers
                 FROM site_cache s LEFT JOIN site_settings_cache cfg USING (did, rkey)
                 WHERE s.did = $1 AND s.rkey = $2",
            )
            .bind(did)
            .bind(rkey)
            .fetch_optional(&self.db)
        })
        .await?;
        let Some(row) = row else { return Ok(None) };
        let manifest = manifest_from(&row, row.try_get("version")?)?;
        let configured: bool = row.try_get("configured")?;
        seed(
            configured
                .then(|| settings_from(&row))
                .transpose()?
                .map(Arc::new),
        );
        Ok(Some(Arc::new(manifest)))
    }

    /// The current manifest straight from the database, for work that must not fill the lookup cache.
    /// `known` is returned as is while its row has not changed.
    pub async fn read_manifest(
        &self,
        did: &str,
        rkey: &str,
        known: Option<Arc<Manifest>>,
    ) -> sqlx::Result<Option<Arc<Manifest>>> {
        let version = known.as_ref().map_or("", |manifest| &manifest.version);
        let row = retry_read(|| {
            // xmin and ctid change with every update of the row. CASE keeps an unchanged row's files from
            // even being read from TOAST.
            sqlx::query(
                "SELECT version, absent,
                        CASE WHEN version = $3 OR absent THEN NULL ELSE file_cids END AS file_cids,
                        CASE WHEN version = $3 OR absent THEN NULL ELSE file_objects END AS file_objects
                 FROM (
                   SELECT xmin::text || ctid::text AS version, absent_since IS NOT NULL AS absent,
                          file_cids, file_objects
                   FROM site_cache
                   WHERE did = $1 AND rkey = $2
                   LIMIT 1
                 ) site",
            )
            .bind(did)
            .bind(rkey)
            .bind(version)
            .fetch_optional(&self.db)
        })
        .await?;
        let Some(row) = row else { return Ok(None) };
        let current: String = row.try_get("version")?;
        if let Some(known) = known
            && *known.version == *current
        {
            return Ok(Some(known));
        }
        Ok(Some(Arc::new(manifest_from(&row, current)?)))
    }

    /// Up to `limit` sites in key order after `(after_did, after_rkey)`, bypassing the lookup cache so the
    /// walk does not fill it with sites nobody is requesting.
    pub async fn list(
        &self,
        after_did: &str,
        after_rkey: &str,
        limit: usize,
    ) -> sqlx::Result<Vec<ListedSite>> {
        let rows = retry_read(|| {
            sqlx::query(
                "SELECT did, rkey, '' AS version, absent_since IS NOT NULL AS absent, file_cids, file_objects
                 FROM site_cache
                 WHERE (did, rkey) > ($1, $2)
                 ORDER BY did, rkey
                 LIMIT $3",
            )
            .bind(after_did)
            .bind(after_rkey)
            .bind(limit as i64)
            .fetch_all(&self.db)
        })
        .await?;
        rows.into_iter()
            .map(|row| {
                let manifest = match row.try_get("absent")? {
                    true => None,
                    false => Some(manifest_from(&row, String::new())?),
                };
                Ok(ListedSite {
                    did: row.try_get("did")?,
                    rkey: row.try_get("rkey")?,
                    manifest,
                })
            })
            .collect()
    }

    pub fn forget_settings(&self, did: &str, rkey: &str) {
        self.settings.remove(&lookup_key(did, rkey));
    }

    pub fn forget(&self, did: &str, rkey: &str) {
        let key = lookup_key(did, rkey);
        self.settings.remove(&key);
        self.manifests.remove(&key);
    }

    pub fn clear(&self) {
        self.manifests.clear();
        self.settings.clear();
    }

    pub fn sweep(&self) {
        self.manifests.sweep();
        self.settings.sweep();
    }
}

/// A site whose owner's PDS confirmed the record is gone gets an empty manifest: every path is a 404 while
/// its files await the sweeper.
fn manifest_from(row: &sqlx::postgres::PgRow, version: String) -> sqlx::Result<Manifest> {
    let (cids, objects) = if row.try_get("absent")? {
        (FileCids::default(), None)
    } else {
        let cids: Option<Json<FileCids>> = row.try_get("file_cids")?;
        let objects: Option<Json<FileObjects>> = row.try_get("file_objects")?;
        (
            cids.map(|json| json.0).unwrap_or_default(),
            objects.map(|json| json.0),
        )
    };
    Ok(Manifest::new(cids, objects, version))
}

async fn read_settings(db: &PgPool, did: &str, rkey: &str) -> sqlx::Result<Option<Settings>> {
    let row = sqlx::query(
        "SELECT directory_listing, spa_mode, custom_404, index_files, clean_urls, headers
         FROM site_settings_cache
         WHERE did = $1 AND rkey = $2
         LIMIT 1",
    )
    .bind(did)
    .bind(rkey)
    .fetch_optional(db)
    .await?;
    row.as_ref().map(settings_from).transpose()
}

fn settings_from(row: &sqlx::postgres::PgRow) -> sqlx::Result<Settings> {
    // A jsonb null and a SQL null both mean the setting is absent.
    let json = |column| {
        let value: Option<Json<Value>> = row.try_get(column)?;
        Ok::<_, sqlx::Error>(value.map(|json| json.0).filter(|value| !value.is_null()))
    };
    Ok(Settings {
        directory_listing: row.try_get("directory_listing")?,
        spa_mode: row.try_get("spa_mode")?,
        custom_404: row.try_get("custom_404")?,
        index_files: json("index_files")?,
        clean_urls: row.try_get("clean_urls")?,
        headers: json("headers")?,
    })
}

/// Whether a read failed because its pooled connection had died: a new one normally works at once. Slow
/// connects and a closed pool are left out, since retrying them only adds delay.
fn is_dropped_connection(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Io(error) => matches!(
            error.kind(),
            ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::NotConnected
                | ErrorKind::UnexpectedEof
        ),
        // The server closed the connection while it sat in the pool; this is its parting message.
        sqlx::Error::Database(error) => error.code().as_deref() == Some(ADMIN_SHUTDOWN),
        _ => false,
    }
}

/// Run an idempotent read, retrying it after a short wait while its connection keeps being dropped.
pub async fn retry_read<T, F, Fut>(mut read: F) -> Result<T, sqlx::Error>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, sqlx::Error>>,
{
    let mut delays = RETRY_DELAYS.iter();
    loop {
        let result = read().await;
        let dropped = matches!(&result, Err(error) if is_dropped_connection(error));
        let retried = delays.len() < RETRY_DELAYS.len();
        let outcome = match (dropped, delays.next()) {
            (true, Some(delay)) => {
                tokio::time::sleep(*delay).await;
                continue;
            }
            (true, None) => "exhausted",
            (false, _) if retried && result.is_ok() => "recovered",
            (false, _) => return result,
        };
        metrics::counter!("hosting_db_read_retries_total", "outcome" => outcome).increment(1);
        return result;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;
    use std::cell::Cell;
    use tokio::time::Instant;

    fn dropped() -> sqlx::Error {
        sqlx::Error::Io(ErrorKind::ConnectionReset.into())
    }

    #[tokio::test(start_paused = true)]
    async fn retries_only_dropped_connections() {
        let calls = Cell::new(0);
        let started = Instant::now();
        let result = retry_read(|| {
            calls.set(calls.get() + 1);
            let n = calls.get();
            async move { if n < 3 { Err(dropped()) } else { Ok(n) } }
        });
        assert_eq!(result.await.unwrap(), 3);
        assert_eq!(started.elapsed(), Duration::from_millis(250));

        calls.set(0);
        let failed: Result<(), _> = retry_read(|| {
            calls.set(calls.get() + 1);
            async { Err(dropped()) }
        })
        .await;
        assert!(matches!(failed, Err(sqlx::Error::Io(_))) && calls.get() == 3);

        for error in [
            sqlx::Error::PoolClosed,
            sqlx::Error::PoolTimedOut,
            sqlx::Error::RowNotFound,
            sqlx::Error::Io(ErrorKind::ConnectionRefused.into()),
        ] {
            calls.set(0);
            let mut error = Some(error);
            let failed: Result<(), _> = retry_read(|| {
                calls.set(calls.get() + 1);
                let error = error.take().expect("not retried");
                async { Err(error) }
            })
            .await;
            assert!(failed.is_err() && calls.get() == 1);
        }
    }

    async fn live_sites() -> Option<Sites> {
        let url = testing::live(testing::LIVE_DATABASE)?;
        let db = PgPool::connect(&url).await.unwrap();
        testing::create_tables(&db).await;
        Some(Sites::new(db, &Env::new()))
    }

    async fn execute(sites: &Sites, sql: &str, did: &str, rkey: &str) {
        let query = sqlx::query(sql).bind(did).bind(rkey);
        query.execute(&sites.db).await.unwrap();
    }

    const INSERT: &str = r#"INSERT INTO site_cache (did, rkey, record_cid, file_cids, file_objects)
        VALUES ($1, $2, 'c', '{"index.html": "bafya"}', '{"index.html": "cas/bafya.0123abcd.html"}')"#;

    #[tokio::test]
    async fn live_an_unchanged_row_keeps_its_manifest_and_a_changed_one_does_not() {
        let Some(sites) = live_sites().await else {
            return;
        };
        let did = testing::unique("did:plc:");
        let read = |known| sites.read_manifest(&did, "s", known);
        assert!(read(None).await.unwrap().is_none());
        execute(&sites, INSERT, &did, "s").await;
        let first = read(None).await.unwrap().unwrap();
        assert_eq!(first.cid("index.html"), Some("bafya"));
        assert_eq!(first.object("index.html"), Some("cas/bafya.0123abcd.html"));
        let again = read(Some(first.clone())).await.unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &again));

        // Converting a site to content-addressed storage touches neither its CID nor its timestamps.
        let unmap = "UPDATE site_cache SET file_objects = NULL WHERE did = $1 AND rkey = $2";
        execute(&sites, unmap, &did, "s").await;
        let changed = read(Some(first.clone())).await.unwrap().unwrap();
        assert_eq!(
            (changed.cid("index.html"), changed.object("index.html")),
            (Some("bafya"), None)
        );

        let delete = "UPDATE site_cache SET absent_since = 5 WHERE did = $1 AND rkey = $2";
        execute(&sites, delete, &did, "s").await;
        let absent = read(Some(changed)).await.unwrap().unwrap();
        assert!(absent.is_empty() && !absent.has("index.html"));
        assert!(Arc::ptr_eq(
            &absent,
            &read(Some(absent.clone())).await.unwrap().unwrap()
        ));
    }

    #[tokio::test]
    async fn live_settings_invalidated_during_a_cold_read_are_not_seeded() {
        let Some(url) = testing::live(testing::LIVE_DATABASE) else {
            return;
        };
        let db = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        testing::create_tables(&db).await;
        let sites = Sites::new(db, &Env::new());
        let did = testing::unique("did:plc:");
        execute(&sites, INSERT, &did, "s").await;

        // Hold the only connection so the seed has been reserved but the query cannot finish.
        let connection = sites.db.acquire().await.unwrap();
        let mut read = Box::pin(sites.read_cold(&did, "s"));
        assert!(futures_util::poll!(&mut read).is_pending());
        sites.forget_settings(&did, "s");
        drop(connection);
        assert!(read.await.unwrap().is_some());
        assert_eq!(sites.settings.stats().entries, 0);
    }

    #[tokio::test]
    async fn live_loads_are_cached_until_forgotten_and_missing_sites_never_are() {
        let Some(sites) = live_sites().await else {
            return;
        };
        let did = testing::unique("did:plc:");
        assert!(sites.load(&did, "s").await.unwrap().is_none());
        assert_eq!(sites.settings.stats().entries, 0);
        execute(&sites, INSERT, &did, "s").await;
        let (manifest, settings) = sites.load(&did, "s").await.unwrap().unwrap();
        assert!(settings.is_none());
        assert_eq!(
            sites.settings.stats().misses,
            0,
            "no second query on a cold visit"
        );
        let insert = r#"INSERT INTO site_settings_cache
            (did, rkey, record_cid, directory_listing, spa_mode, index_files, headers)
            VALUES ($1, $2, 'c', true, 'app.html', '["a.html"]', 'null')"#;
        execute(&sites, insert, &did, "s").await;
        // The absence of settings was cached too.
        assert!(sites.load(&did, "s").await.unwrap().unwrap().1.is_none());
        sites.forget_settings(&did, "s");
        let (same, settings) = sites.load(&did, "s").await.unwrap().unwrap();
        assert!(Arc::ptr_eq(&manifest, &same));
        let expected = Settings {
            directory_listing: true,
            spa_mode: Some("app.html".into()),
            custom_404: None,
            index_files: Some(serde_json::json!(["a.html"])),
            clean_urls: true,
            headers: None,
        };
        assert_eq!(*settings.unwrap(), expected);
        sites.forget(&did, "s");
        let before = sites.settings.stats().misses;
        let (_, joined) = sites.load(&did, "s").await.unwrap().unwrap();
        assert_eq!(*joined.unwrap(), expected);
        assert_eq!(sites.settings.stats().misses, before);
        execute(
            &sites,
            "DELETE FROM site_cache WHERE did = $1 AND rkey = $2",
            &did,
            "s",
        )
        .await;
        sites.forget(&did, "s");
        assert!(sites.load(&did, "s").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn live_the_walk_visits_every_site_in_key_order() {
        let Some(sites) = live_sites().await else {
            return;
        };
        let did = testing::unique("did:plc:");
        for rkey in ["c", "a", "b"] {
            execute(&sites, INSERT, &did, rkey).await;
        }
        let delete = "UPDATE site_cache SET absent_since = 5 WHERE did = $1 AND rkey = $2";
        execute(&sites, delete, &did, "b").await;
        let first = sites.list(&did, "", 2).await.unwrap();
        let seen: Vec<_> = first
            .iter()
            .map(|s| (&*s.rkey, s.manifest.is_some()))
            .collect();
        assert_eq!(seen, [("a", true), ("b", false)]);
        let rest = sites.list(&did, "b", 1).await.unwrap();
        assert_eq!((&*rest[0].did, &*rest[0].rkey), (&*did, "c"));
    }

    #[tokio::test]
    async fn live_a_connection_the_server_closed_is_retried() {
        let Some(url) = testing::live(testing::LIVE_DATABASE) else {
            return;
        };
        let options = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .test_before_acquire(false);
        let db = options.connect(&url).await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&db)
            .await
            .unwrap();
        let admin = PgPool::connect(&url).await.unwrap();
        let kill = sqlx::query("SELECT pg_terminate_backend($1)").bind(pid);
        kill.execute(&admin).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let read = || sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&db);
        assert_eq!(retry_read(read).await.unwrap(), 1);
    }
}

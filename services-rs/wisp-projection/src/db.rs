use std::{collections::BTreeSet, future::Future, sync::Arc, time::Duration};

use anyhow::Result;
use serde_json::{Value, json};
use sqlx::{FromRow, PgConnection, PgPool, types::Json};
use tokio_util::sync::CancellationToken;
use wisp_runtime::Runtime;
use wispplace_core::{
    cas::{FileMap, normalize_file_cids, normalize_file_objects},
    constants::DELETED_SITE_RECORD_CID,
};

use crate::{
    cas, error_kind,
    lock::{LockPool, LockTiming},
    takedowns::Takedowns,
};

const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Every table naming an account the service may need to backfill.
const DID_TABLES: [&str; 5] = [
    "site_cache",
    "site_settings_cache",
    "domains",
    "custom_domains",
    "supporter",
];

/// Handle to the projection tables. Clones share one query pool and one site-lock pool.
#[derive(Clone)]
pub struct Db {
    pub(crate) pool: PgPool,
    pub(crate) locks: LockPool,
    pub(crate) takedowns: Arc<Takedowns>,
}

/// One `site_cache` row, with both maps normalized from whatever shape an older writer stored.
#[derive(Clone, Debug, PartialEq)]
pub struct SiteCache {
    pub record_cid: String,
    /// Manifest path to source blob CID.
    pub file_cids: FileMap,
    /// Manifest path to CAS key; `None` until the site is converted.
    pub file_objects: Option<FileMap>,
    pub cached_at: Option<i64>,
    pub updated_at: Option<i64>,
    /// Whether every file reached the cold tier. When false, neither CID map proves a file is stored.
    pub cold_synced: bool,
}

/// A `place.wisp.settings` record as projected. Missing fields take the lexicon defaults.
#[derive(Clone, Debug, Default)]
pub struct SiteSettings {
    pub directory_listing: Option<bool>,
    pub spa_mode: Option<String>,
    pub custom_404: Option<String>,
    pub index_files: Option<Vec<String>>,
    pub clean_urls: Option<bool>,
    /// The record's `headers` array, stored as written.
    pub headers: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct AbsentSiteMark {
    pub did: String,
    pub rkey: String,
    /// Epoch seconds of the first confirmed `RecordNotFound`.
    pub absent_since: i64,
    pub absent_checks: i32,
}

#[derive(FromRow)]
struct SiteCacheRow {
    record_cid: String,
    file_cids: Json<Value>,
    file_objects: Option<Json<Value>>,
    cached_at: Option<i64>,
    updated_at: Option<i64>,
    cold_synced: bool,
}

impl Db {
    pub fn new(runtime: &Runtime) -> Self {
        Self::from_pool(runtime.db.clone(), Takedowns::from_env(&runtime.env))
    }

    pub(crate) fn from_pool(pool: PgPool, takedowns: Arc<Takedowns>) -> Self {
        let locks = LockPool::new(pool.clone(), LockTiming::default());
        Self {
            pool,
            locks,
            takedowns,
        }
    }

    /// Run `body` while holding the site's write lock, which every cache writer shares across
    /// processes. Not reentrant: calling it again for the same site inside `body` deadlocks until
    /// the lock timeout.
    ///
    /// `body` receives a fence that is cancelled when `cancel` is, when the lock session is lost,
    /// and once the lock is given up. After a caller's cancel `body` still runs until it settles.
    /// After a lost session other writers may proceed, so `body` is dropped where it stands and the
    /// call fails with [`crate::LockError::Lost`]; keep mutations inside that future, or in a
    /// `JoinSet` it owns, so that dropping it stops them.
    pub async fn with_site_lock<T, F, Fut>(
        &self,
        did: &str,
        rkey: &str,
        cancel: Option<&CancellationToken>,
        body: F,
    ) -> Result<T>
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.locks.with(did, rkey, cancel, body).await
    }

    pub async fn get_site_cache(&self, did: &str, rkey: &str) -> Result<Option<SiteCache>> {
        let row: Option<SiteCacheRow> = sqlx::query_as(
            "SELECT record_cid, file_cids, file_objects, cached_at, updated_at, cold_synced
             FROM site_cache WHERE did = $1 AND rkey = $2",
        )
        .bind(did)
        .bind(rkey)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| SiteCache {
            record_cid: row.record_cid,
            file_cids: normalize_file_cids(&row.file_cids),
            file_objects: row.file_objects.as_deref().and_then(normalize_file_objects),
            cached_at: row.cached_at,
            updated_at: row.updated_at,
            cold_synced: row.cold_synced,
        }))
    }

    /// Store what a finished site update wrote and move its CAS references, in one transaction:
    /// no reader sees a mapping without its references, and no crash leaves a half-moved count.
    /// `file_objects` of `None` maps nothing and releases every reference the row held.
    pub async fn upsert_site_cache(
        &self,
        did: &str,
        rkey: &str,
        record_cid: &str,
        file_cids: &FileMap,
        cold_synced: bool,
        file_objects: Option<&FileMap>,
    ) -> Result<()> {
        let write = async {
            let keeps_claims = self.keeps_claims().await?;
            let mut tx = self.pool.begin().await?;
            write_site_cache(
                &mut tx,
                did,
                rkey,
                record_cid,
                file_cids,
                cold_synced,
                file_objects,
            )
            .await?;
            if keeps_claims {
                // The references just taken protect the bodies from here on.
                sqlx::query("DELETE FROM cas_claims WHERE did = $1 AND rkey = $2")
                    .bind(did)
                    .bind(rkey)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(())
        };
        write.await.inspect_err(|error: &anyhow::Error| {
            tracing::error!(
                did,
                rkey,
                errorKind = kind_of(error),
                "[DB] upsertSiteCache error"
            );
        })
    }

    /// Replace a deleted site with an empty tombstone and release its CAS references.
    pub async fn mark_site_cache_deleted(&self, did: &str, rkey: &str) -> Result<()> {
        self.upsert_site_cache(
            did,
            rkey,
            DELETED_SITE_RECORD_CID,
            &FileMap::new(),
            true,
            None,
        )
        .await
    }

    /// Record one confirmed `RecordNotFound`. The first mark stops hosting from serving the site;
    /// its files stay until the sweeper's grace period ends. `None` when there is no live row.
    pub async fn mark_site_absent(&self, did: &str, rkey: &str) -> Result<Option<AbsentSiteMark>> {
        Ok(sqlx::query_as(
            "UPDATE site_cache
             SET absent_since = COALESCE(absent_since, EXTRACT(EPOCH FROM NOW())::bigint),
                 absent_checks = absent_checks + 1
             WHERE did = $1 AND rkey = $2 AND record_cid <> $3
             RETURNING did, rkey, absent_since, absent_checks",
        )
        .bind(did)
        .bind(rkey)
        .bind(DELETED_SITE_RECORD_CID)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// The record is back: serve the cached site again. False when it was not marked.
    pub async fn clear_site_absent(&self, did: &str, rkey: &str) -> Result<bool> {
        let cleared = sqlx::query(
            "UPDATE site_cache SET absent_since = NULL, absent_checks = 0
             WHERE did = $1 AND rkey = $2 AND absent_since IS NOT NULL",
        )
        .bind(did)
        .bind(rkey)
        .execute(&self.pool)
        .await?;
        Ok(cleared.rows_affected() > 0)
    }

    /// Marked sites that still have a cache, oldest mark first.
    pub async fn list_absent_sites(&self, limit: i64) -> Result<Vec<AbsentSiteMark>> {
        Ok(sqlx::query_as(
            "SELECT did, rkey, absent_since, absent_checks FROM site_cache
             WHERE absent_since IS NOT NULL AND record_cid <> $1
             ORDER BY absent_since ASC
             LIMIT $2",
        )
        .bind(DELETED_SITE_RECORD_CID)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Tombstone a site that has no row, so hosting answers 404 instead of a manifest miss.
    /// Never touches an existing row or a domain claim; false when a row was already there.
    pub async fn insert_missing_site_tombstone(&self, did: &str, rkey: &str) -> Result<bool> {
        let inserted = sqlx::query(
            "INSERT INTO site_cache
                 (did, rkey, record_cid, file_cids, cached_at, updated_at, cold_synced)
             VALUES ($1, $2, $3, '{}', EXTRACT(EPOCH FROM NOW()), EXTRACT(EPOCH FROM NOW()), true)
             ON CONFLICT (did, rkey) DO NOTHING",
        )
        .bind(did)
        .bind(rkey)
        .bind(DELETED_SITE_RECORD_CID)
        .execute(&self.pool)
        .await?;
        Ok(inserted.rows_affected() > 0)
    }

    pub async fn upsert_site_settings_cache(
        &self,
        did: &str,
        rkey: &str,
        record_cid: &str,
        settings: &SiteSettings,
    ) -> Result<()> {
        let headers = settings.headers.as_ref().filter(|value| !value.is_null());
        sqlx::query(
            "INSERT INTO site_settings_cache
                 (did, rkey, record_cid, directory_listing, spa_mode, custom_404, index_files,
                  clean_urls, headers, cached_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9,
                     EXTRACT(EPOCH FROM NOW()), EXTRACT(EPOCH FROM NOW()))
             ON CONFLICT (did, rkey) DO UPDATE SET
                 record_cid = EXCLUDED.record_cid,
                 directory_listing = EXCLUDED.directory_listing,
                 spa_mode = EXCLUDED.spa_mode,
                 custom_404 = EXCLUDED.custom_404,
                 index_files = EXCLUDED.index_files,
                 clean_urls = EXCLUDED.clean_urls,
                 headers = EXCLUDED.headers,
                 updated_at = EXTRACT(EPOCH FROM NOW())",
        )
        .bind(did)
        .bind(rkey)
        .bind(record_cid)
        .bind(settings.directory_listing.unwrap_or(false))
        .bind(&settings.spa_mode)
        .bind(&settings.custom_404)
        .bind(Json(settings.index_files.as_deref().unwrap_or_default()))
        .bind(settings.clean_urls.unwrap_or(true))
        .bind(Json(headers.unwrap_or(&json!([]))))
        .execute(&self.pool)
        .await
        .inspect_err(|error| {
            let kind = error_kind(error);
            tracing::error!(
                did,
                rkey,
                errorKind = kind,
                "[DB] upsertSiteSettingsCache error"
            );
        })?;
        Ok(())
    }

    pub async fn delete_site_settings_cache(&self, did: &str, rkey: &str) -> Result<()> {
        sqlx::query("DELETE FROM site_settings_cache WHERE did = $1 AND rkey = $2")
            .bind(did)
            .bind(rkey)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn is_supporter(&self, did: &str) -> Result<bool> {
        Ok(
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM supporter WHERE did = $1)")
                .bind(did)
                .fetch_one(&self.pool)
                .await?,
        )
    }

    /// Every account named by any projection, sorted. A table that cannot be read is skipped, so a
    /// partly migrated database can still bootstrap.
    pub async fn list_all_known_dids(&self) -> Result<Vec<String>> {
        let mut dids = BTreeSet::new();
        for table in DID_TABLES {
            let query = format!("SELECT DISTINCT did FROM {table} WHERE did <> ''");
            match sqlx::query_scalar::<_, String>(&query)
                .fetch_all(&self.pool)
                .await
            {
                Ok(rows) => dids.extend(rows),
                Err(error) => {
                    let kind = error_kind(&error);
                    tracing::warn!(errorKind = kind, "[DB] Skipping DID source table {table}");
                }
            }
        }
        Ok(dids.into_iter().collect())
    }

    /// Refuse new work and close every connection, waiting a bounded time for those in use.
    pub async fn close(&self) {
        let closing = async { tokio::join!(self.locks.close(), self.pool.close()) };
        if tokio::time::timeout(CLOSE_TIMEOUT, closing).await.is_err() {
            tracing::warn!("[DB] Connections still in use at shutdown were abandoned");
        }
        tracing::info!("[DB] Database connections closed");
    }
}

/// Replace the site's row and move its CAS references, in the caller's transaction.
pub(crate) async fn write_site_cache(
    tx: &mut PgConnection,
    did: &str,
    rkey: &str,
    record_cid: &str,
    file_cids: &FileMap,
    cold_synced: bool,
    file_objects: Option<&FileMap>,
) -> Result<()> {
    // The upsert locks the row, so the mapping it returns is the one being replaced.
    let (previous,): (Option<Json<Value>>,) = sqlx::query_as(
        "INSERT INTO site_cache
             (did, rkey, record_cid, file_cids, cached_at, updated_at, cold_synced)
         VALUES ($1, $2, $3, $4, EXTRACT(EPOCH FROM NOW()), EXTRACT(EPOCH FROM NOW()), $5)
         ON CONFLICT (did, rkey) DO UPDATE SET
             record_cid = EXCLUDED.record_cid,
             file_cids = EXCLUDED.file_cids,
             updated_at = EXTRACT(EPOCH FROM NOW()),
             cold_synced = EXCLUDED.cold_synced,
             absent_since = NULL,
             absent_checks = 0
         RETURNING file_objects",
    )
    .bind(did)
    .bind(rkey)
    .bind(record_cid)
    .bind(Json(file_cids))
    .bind(cold_synced)
    .fetch_one(&mut *tx)
    .await?;
    cas::replace_mapping(tx, did, rkey, previous.as_deref(), file_objects).await
}

pub(crate) fn kind_of(error: &anyhow::Error) -> String {
    error
        .downcast_ref::<sqlx::Error>()
        .map_or_else(|| "Error".into(), error_kind)
}

#[cfg(test)]
mod tests;

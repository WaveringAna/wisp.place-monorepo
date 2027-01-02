//! What a takedown or a hold forbids, and what is kept of a site once its copies are thrown away.
//!
//! The labeler owns `labeler_labels` and `moderation_holds`; main-app creates the rest in one step.
//! During a release either may still be missing, and until both are there nothing is purged.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::Result;
use serde_json::Value;
use sqlx::{FromRow, types::Json};
use wisp_runtime::{
    Env,
    takedowns::{ACTIVE_TAKEDOWNS, labeler_did},
};
use wispplace_core::{
    cas::{FileMap, normalize_file_cids, normalize_file_objects, parse_cas_key},
    constants::DELETED_SITE_RECORD_CID,
};

use crate::db::{Db, write_site_cache};

/// Subjects on hold. The reason for one is nobody's business here, so it is never read.
const ACTIVE_HOLDS: &str = "SELECT subject FROM moderation_holds WHERE released_at IS NULL";

/// Bodies named by the kept list of a site that was put on hold after it was purged: whatever is
/// left of it stays.
pub(crate) const HELD_PURGED_KEYS: &str = "SELECT f.cas_key FROM takedown_purged_files f
    JOIN takedown_purges p ON p.id = f.purge_id
    JOIN moderation_holds h ON h.released_at IS NULL
        AND h.subject IN (p.did, 'at://' || p.did || '/place.wisp.fs/' || p.rkey)
    WHERE f.cas_key IS NOT NULL";

/// What may be done with a site or an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    Clear,
    /// Taken down: nothing is fetched, and our copies go.
    Purge,
    /// Taken down or on hold: nothing is fetched, and our copies stay exactly as they are.
    Keep,
}

#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct MissedSite {
    pub did: String,
    pub rkey: String,
    /// As PostgreSQL prints it, to compare exactly.
    pub missed_at: String,
}

/// Taken-down sites that still have copies and are not on hold.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TakenDownSites {
    /// Some of them, as (did, rkey).
    pub sites: Vec<(String, String)>,
    /// How many there are.
    pub waiting: i64,
}

/// How the labeler and the operator set takedowns up.
pub(crate) struct Takedowns {
    /// `None` when takedowns are off.
    labeler: Option<String>,
    /// The operator's go-ahead to throw copies away. Without it they only stop being fetched.
    may_purge: bool,
    /// Every table has been seen. Tables never go away, so only that is remembered.
    complete: AtomicBool,
}

impl Takedowns {
    #[cfg(test)]
    pub fn for_tests(labeler: Option<&str>, may_purge: bool) -> Arc<Self> {
        Arc::new(Self {
            labeler: labeler.map(str::to_owned),
            may_purge,
            complete: AtomicBool::new(false),
        })
    }

    pub fn from_env(env: &Env) -> Arc<Self> {
        Arc::new(Self {
            labeler: labeler_did(env).map(str::to_owned),
            may_purge: env.get("WISP_TAKEDOWN_PURGE").map(|value| value.trim()) == Some("on"),
            complete: AtomicBool::new(false),
        })
    }
}

/// Which tables exist.
#[derive(Clone, Copy, FromRow)]
struct Tables {
    labels: bool,
    holds: bool,
    purges: bool,
}

impl Tables {
    fn complete(self) -> bool {
        self.labels && self.holds && self.purges
    }
}

impl Db {
    async fn tables(&self) -> Result<Tables, sqlx::Error> {
        if self.takedowns.complete.load(Ordering::Relaxed) {
            return Ok(Tables {
                labels: true,
                holds: true,
                purges: true,
            });
        }
        let tables: Tables = sqlx::query_as(
            "SELECT to_regclass('labeler_labels') IS NOT NULL AS labels,
                    to_regclass('moderation_holds') IS NOT NULL AS holds,
                    to_regclass('cas_purged') IS NOT NULL AS purges",
        )
        .fetch_one(&self.pool)
        .await?;
        self.takedowns
            .complete
            .store(tables.complete(), Ordering::Relaxed);
        Ok(tables)
    }

    /// Whether takedowns are obeyed at all.
    pub fn obeys_takedowns(&self) -> bool {
        self.takedowns.labeler.is_some()
    }

    /// Whether the operator has allowed purging.
    pub fn may_purge(&self) -> bool {
        self.takedowns.may_purge
    }

    /// Whether every table a purge needs exists.
    pub async fn can_record_purges(&self) -> Result<bool> {
        Ok(self.tables().await?.complete())
    }

    /// The strictest standing of these label subjects: an account's DID, and for a site also its
    /// [`wisp_runtime::takedowns::site_subject`]. A failed read is an error, never `Clear`; only an
    /// installation without the labeler's tables has nothing to obey.
    pub async fn standing(&self, subjects: &[String]) -> Result<Standing> {
        let Some(labeler) = &self.takedowns.labeler else {
            return Ok(Standing::Clear);
        };
        let tables = self.tables().await?;
        if !tables.labels {
            return Ok(Standing::Clear);
        }
        let held = match tables.holds {
            true => format!("EXISTS ({ACTIVE_HOLDS} AND subject = ANY($2))"),
            false => "false".into(),
        };
        let query = format!(
            "SELECT EXISTS (SELECT 1 FROM ({ACTIVE_TAKEDOWNS}) taken WHERE uri = ANY($2)), {held}"
        );
        let (taken, held): (bool, bool) = sqlx::query_as(&query)
            .bind(labeler)
            .bind(subjects)
            .fetch_one(&self.pool)
            .await?;
        let can_purge = self.takedowns.may_purge && tables.complete();
        Ok(match (taken, held) {
            (_, true) => Standing::Keep,
            (true, false) if can_purge => Standing::Purge,
            (true, false) => Standing::Keep,
            (false, false) => Standing::Clear,
        })
    }

    /// Remember to read the site again once nothing forbids it.
    pub async fn record_missed_site(&self, did: &str, rkey: &str) -> Result<()> {
        if !self.tables().await?.purges {
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO takedown_missed (did, rkey) VALUES ($1, $2)
             ON CONFLICT (did, rkey) DO UPDATE SET missed_at = clock_timestamp()",
        )
        .bind(did)
        .bind(rkey)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Up to `limit` missed sites that nothing forbids any more, longest waiting first.
    pub async fn list_lifted_sites(&self, limit: i64) -> Result<Vec<MissedSite>> {
        let Some(labeler) = &self.takedowns.labeler else {
            return Ok(Vec::new());
        };
        if !self.can_record_purges().await? {
            return Ok(Vec::new());
        }
        let query = format!(
            "SELECT did, rkey, missed_at::text AS missed_at FROM takedown_missed m
             WHERE NOT EXISTS (
                 SELECT 1 FROM ({ACTIVE_TAKEDOWNS} UNION ALL {ACTIVE_HOLDS}) forbidden
                 WHERE uri IN (m.did, 'at://' || m.did || '/place.wisp.fs/' || m.rkey))
             ORDER BY m.missed_at LIMIT $2"
        );
        Ok(sqlx::query_as(&query)
            .bind(labeler)
            .bind(limit)
            .fetch_all(&self.pool)
            .await?)
    }

    /// The site's reading is under way. One missed again since it was listed stays.
    pub async fn forget_missed_site(&self, site: &MissedSite) -> Result<()> {
        sqlx::query(
            "DELETE FROM takedown_missed
             WHERE did = $1 AND rkey = $2 AND missed_at = $3::timestamptz",
        )
        .bind(&site.did)
        .bind(&site.rkey)
        .bind(&site.missed_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Up to `limit` taken-down sites that are not on hold and still have copies, in no order, so
    /// that sites which cannot be purged never hold up the others.
    pub async fn list_taken_down_sites(&self, limit: i64) -> Result<TakenDownSites> {
        let Some(labeler) = &self.takedowns.labeler else {
            return Ok(TakenDownSites::default());
        };
        if !self.can_record_purges().await? {
            return Ok(TakenDownSites::default());
        }
        let query = format!(
            "WITH taken AS (
                 SELECT uri, CASE WHEN uri LIKE 'at://%' THEN split_part(uri, '/', 3) ELSE uri END AS did
                 FROM ({ACTIVE_TAKEDOWNS}) active
             ), stored AS (
                 SELECT s.did, s.rkey FROM taken JOIN site_cache s ON s.did = taken.did
                     AND uri IN (s.did, 'at://' || s.did || '/place.wisp.fs/' || s.rkey)
                 WHERE s.record_cid <> $2
                 UNION
                 SELECT c.did, c.rkey FROM taken JOIN cas_claims c ON c.did = taken.did
                     AND uri IN (c.did, 'at://' || c.did || '/place.wisp.fs/' || c.rkey)
             )
             SELECT did, rkey, COUNT(*) OVER () FROM stored WHERE NOT EXISTS (
                 {ACTIVE_HOLDS} AND subject IN (did, 'at://' || did || '/place.wisp.fs/' || rkey))
             ORDER BY random() LIMIT $3"
        );
        let rows: Vec<(String, String, i64)> = sqlx::query_as(&query)
            .bind(labeler)
            .bind(DELETED_SITE_RECORD_CID)
            .bind(limit)
            .fetch_all(&self.pool)
            .await?;
        Ok(TakenDownSites {
            waiting: rows.first().map_or(0, |(_, _, total)| *total),
            sites: rows.into_iter().map(|(did, rkey, _)| (did, rkey)).collect(),
        })
    }

    /// Whether anything is stored for the site, an unfinished update included.
    pub async fn has_copies(&self, did: &str, rkey: &str) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM site_cache WHERE did = $1 AND rkey = $2 AND record_cid <> $3)
                 OR EXISTS (SELECT 1 FROM cas_claims WHERE did = $1 AND rkey = $2)",
        )
        .bind(did)
        .bind(rkey)
        .bind(DELETED_SITE_RECORD_CID)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Replace a taken-down site with an empty tombstone, in one transaction with the list of what
    /// it was. Its bodies, and any an unfinished update of it stored, are marked to go as soon as
    /// nothing references them.
    pub async fn purge_site_cache(&self, did: &str, rkey: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let row: Option<(String, Json<Value>, Option<Json<Value>>)> = sqlx::query_as(
            "SELECT record_cid, file_cids, file_objects FROM site_cache
             WHERE did = $1 AND rkey = $2 AND record_cid <> $3 FOR UPDATE",
        )
        .bind(did)
        .bind(rkey)
        .bind(DELETED_SITE_RECORD_CID)
        .fetch_optional(&mut *tx)
        .await?;
        let claimed: Vec<String> =
            sqlx::query_scalar("DELETE FROM cas_claims WHERE did = $1 AND rkey = $2 RETURNING key")
                .bind(did)
                .bind(rkey)
                .fetch_all(&mut *tx)
                .await?;
        if row.is_none() && claimed.is_empty() {
            tx.rollback().await?;
            return Ok(());
        }
        let (record_cid, cids, objects) = match &row {
            Some((record_cid, cids, objects)) => (
                Some(record_cid),
                normalize_file_cids(cids),
                objects.as_deref().and_then(normalize_file_objects),
            ),
            None => (None, FileMap::new(), None),
        };
        let files = purged_files(&cids, objects.unwrap_or_default(), claimed);

        let keys: Vec<_> = files.keys.iter().flatten().cloned().collect();
        sqlx::query(
            "WITH purge AS (
                 INSERT INTO takedown_purges (did, rkey, record_cid) VALUES ($1, $2, $3)
                 RETURNING id
             )
             INSERT INTO takedown_purged_files (purge_id, path, cid, cas_key)
             SELECT purge.id, file.* FROM purge, UNNEST($4::text[], $5::text[], $6::text[]) file",
        )
        .bind(did)
        .bind(rkey)
        .bind(record_cid)
        .bind(files.paths)
        .bind(files.cids)
        .bind(files.keys)
        .execute(&mut *tx)
        .await?;
        // Rows are locked in the order every writer uses (see `reference_changes`).
        sqlx::query(
            "WITH named AS (
                 SELECT key FROM cas_objects WHERE key = ANY($1)
                 ORDER BY key COLLATE \"C\" FOR UPDATE
             )
             UPDATE cas_objects SET purged_at = EXTRACT(EPOCH FROM NOW())
             FROM named WHERE cas_objects.key = named.key",
        )
        .bind(keys)
        .execute(&mut *tx)
        .await?;
        write_site_cache(
            &mut tx,
            did,
            rkey,
            DELETED_SITE_RECORD_CID,
            &FileMap::new(),
            true,
            None,
        )
        .await?;
        sqlx::query("DELETE FROM site_settings_cache WHERE did = $1 AND rkey = $2")
            .bind(did)
            .bind(rkey)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Columns of the kept list.
#[derive(Default)]
struct PurgedFiles {
    paths: Vec<Option<String>>,
    cids: Vec<Option<String>>,
    keys: Vec<Option<String>>,
}

fn purged_files(cids: &FileMap, mut objects: FileMap, claimed: Vec<String>) -> PurgedFiles {
    let mut files = PurgedFiles::default();
    let mut add = |path: Option<String>, cid: Option<String>, key: Option<String>| {
        files.paths.push(path);
        files.cids.push(cid);
        files.keys.push(key);
    };
    for (path, cid) in cids {
        add(Some(path.clone()), Some(cid.clone()), objects.remove(path));
    }
    let unlisted = objects.into_iter().map(|(path, key)| (Some(path), key));
    for (path, key) in unlisted.chain(claimed.into_iter().map(|key| (None, key))) {
        let cid = parse_cas_key(&key).map(|parsed| parsed.cid.to_owned());
        add(path, cid, Some(key));
    }
    files
}

#[cfg(test)]
mod tests;

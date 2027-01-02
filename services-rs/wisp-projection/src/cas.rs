//! References and garbage collection of content-addressed bodies.
//!
//! `cas_objects` holds one row per stored body; `refs` counts the sites whose `file_objects` name
//! it, once per site however many paths do. An object may be deleted once it has been unreferenced
//! for the grace period, which must outlast the longest site update. Writers register an object
//! before storing it and restart the clock of one they reuse, so a collector that picked it
//! earlier finds it fresh when it takes the row lock.
//!
//! The bodies of a taken-down site do not wait for the grace period, which exists for updates that
//! have stored or reused a body and not committed yet. Those updates name themselves instead: a
//! writer claims every key its site does not reference yet before it looks at any of them, and the
//! commit that takes the references drops the claims. The collector locks the object's row first
//! and looks for claims after, so of a writer and a collector meeting at one body either
//!
//! - the claim is already committed when the collector looks, and the body stays; or
//! - the claim came later, and the writer's own touch or registration waits for the row lock,
//!   finds the row gone, and stores the body again.
//!
//! A reference the writer saw when it touched the key, and which was released afterwards, is the
//! first case: the claim is older than the release that made the key collectable.

use std::{
    fmt::Write,
    future::Future,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, bail, ensure};
use serde::Serialize;
use serde_json::Value;
use sqlx::{Connection, Executor, FromRow, PgConnection, types::Json};
use wispplace_core::{
    cas::{FileMap, distinct_cas_keys, is_cas_key, normalize_file_cids, normalize_file_objects},
    constants::DELETED_SITE_RECORD_CID,
};

use crate::{
    db::{Db, kind_of},
    takedowns::HELD_PURGED_KEYS,
};

/// Reference changes sent per round trip.
const REFERENCE_BATCH: usize = 500;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CasGcResult {
    pub deleted: u64,
    /// No longer collectable once locked, or held by a writer.
    pub skipped: u64,
    /// Storage refused the delete; the row stays and the next pass retries.
    pub failed: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CasReconcileResult {
    pub repaired: u64,
    /// Changed after the snapshot, so left for the next pass.
    pub raced: u64,
}

/// A live site as the CAS migration scanned it.
#[derive(Clone, Debug, PartialEq)]
pub struct MigrationSite {
    pub did: String,
    pub rkey: String,
    pub expected: ExpectedSite,
}

/// Everything about a site that must be unchanged for a migrated mapping to still apply.
#[derive(Clone, Debug, PartialEq)]
pub struct ExpectedSite {
    pub file_cids: FileMap,
    pub file_objects: Option<FileMap>,
    pub record_cid: String,
    pub updated_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationCommit {
    Committed,
    /// A writer changed the site after the scan; its version wins.
    Stale,
}

/// When an unreferenced object may be deleted.
#[derive(Clone, Copy, Debug)]
enum Due {
    /// It has been unreferenced since before this time.
    Before(i64),
    /// A purged site used it, and no update that claimed it since this time is unfinished.
    PurgedUnlessClaimedSince(i64),
}

impl Due {
    fn time(self) -> i64 {
        match self {
            Self::Before(time) | Self::PurgedUnlessClaimedSince(time) => time,
        }
    }

    /// The condition on a `cas_objects` row, with the time as `$1`.
    fn condition(self, knows_purges: bool) -> String {
        match self {
            // Purged bodies are the other collector's: this one does not know about holds.
            Self::Before(_) if knows_purges => {
                "refs = 0 AND unreferenced_at < $1 AND purged_at IS NULL".into()
            }
            Self::Before(_) => "refs = 0 AND unreferenced_at < $1".into(),
            Self::PurgedUnlessClaimedSince(_) => format!(
                "refs = 0 AND purged_at IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM cas_claims c
                                 WHERE c.key = cas_objects.key AND c.claimed_at >= $1)
                 AND key NOT IN ({HELD_PURGED_KEYS})"
            ),
        }
    }
}

#[derive(FromRow)]
struct MigrationRow {
    did: String,
    rkey: String,
    #[sqlx(flatten)]
    state: SiteState,
}

#[derive(FromRow)]
struct SiteState {
    file_cids: Json<Value>,
    file_objects: Option<Json<Value>>,
    record_cid: String,
    updated_at: Option<i64>,
}

impl SiteState {
    fn expected(&self) -> ExpectedSite {
        ExpectedSite {
            file_cids: normalize_file_cids(&self.file_cids),
            file_objects: self
                .file_objects
                .as_deref()
                .and_then(normalize_file_objects),
            record_cid: self.record_cid.clone(),
            updated_at: self.updated_at,
        }
    }
}

#[derive(FromRow)]
struct Mismatch {
    key: String,
    expected: i32,
    actual: Option<i32>,
}

impl Db {
    /// Register a body about to be stored, before any site references it. It starts unreferenced,
    /// so a crash before the site commits leaves garbage to collect, never a dangling reference.
    /// Registering again keeps references, restarts an unreferenced clock and fills a missing size.
    pub async fn register_cas_object(&self, key: &str, size: i64) -> Result<()> {
        ensure!(
            is_cas_key(key),
            "Refusing to record a key that is not a CAS key"
        );
        sqlx::query(
            "INSERT INTO cas_objects (key, refs, size) VALUES ($1, 0, $2)
             ON CONFLICT (key) DO UPDATE SET
                 size = COALESCE(cas_objects.size, EXCLUDED.size),
                 unreferenced_at = CASE
                     WHEN cas_objects.refs = 0 THEN EXTRACT(EPOCH FROM NOW())
                     ELSE cas_objects.unreferenced_at
                 END",
        )
        .bind(key)
        .bind(size)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Restart the clock of unreferenced objects an update is about to reuse, and return the keys
    /// that still have a row. Any other key was collected in the meantime and must not be reused.
    pub async fn touch_cas_objects(&self, keys: &[String]) -> Result<Vec<String>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        ensure!(
            keys.iter().all(|key| is_cas_key(key)),
            "Refusing to touch a key that is not a CAS key"
        );
        // Two statements on purpose. The update waits for a collector holding a row, and only a
        // statement that starts after that sees the row gone.
        // It takes the rows in the order of `reference_changes`, or two writers could deadlock.
        sqlx::query(
            "WITH named AS (
                 SELECT key FROM cas_objects WHERE key = ANY($1) AND refs = 0
                 ORDER BY key COLLATE \"C\" FOR UPDATE
             )
             UPDATE cas_objects SET unreferenced_at = EXTRACT(EPOCH FROM NOW())
             FROM named WHERE cas_objects.key = named.key",
        )
        .bind(keys)
        .execute(&self.pool)
        .await?;
        Ok(
            sqlx::query_scalar("SELECT key FROM cas_objects WHERE key = ANY($1)")
                .bind(keys)
                .fetch_all(&self.pool)
                .await?,
        )
    }

    /// Whether writers must claim the bodies they count on.
    pub async fn keeps_claims(&self) -> Result<bool> {
        Ok(self.obeys_takedowns() && self.can_record_purges().await?)
    }

    /// Say that an update of the site is about to store or reuse these bodies, before it looks at
    /// any of them. Committing the site drops its claims.
    pub async fn claim_cas_objects(&self, did: &str, rkey: &str, keys: &[String]) -> Result<()> {
        if keys.is_empty() || !self.keeps_claims().await? {
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO cas_claims (key, did, rkey) SELECT key, $2, $3 FROM UNNEST($1::text[]) key
             ON CONFLICT (key, did, rkey) DO UPDATE SET claimed_at = EXCLUDED.claimed_at",
        )
        .bind(keys)
        .bind(did)
        .bind(rkey)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// One pass deleting up to `limit` objects unreferenced for longer than `grace_seconds`,
    /// oldest first. Await it to completion: `delete` runs while the object's row is locked, and
    /// abandoning it there could remove a body whose row survives.
    pub async fn collect_garbage<F, Fut>(
        &self,
        delete: F,
        grace_seconds: i64,
        limit: i64,
    ) -> Result<CasGcResult>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let due = Due::Before(epoch_seconds() - grace_seconds);
        let keys = self.collectable(due, limit).await?;
        Ok(self.collect(keys, due, delete).await)
    }

    /// One pass deleting up to `limit` unreferenced bodies of purged sites, without a grace period.
    /// A claim older than `claim_seconds` belongs to an update that failed for good; that must
    /// outlast the longest site update. Await it to completion, as [`Self::collect_garbage`].
    pub async fn collect_purged<F, Fut>(
        &self,
        delete: F,
        claim_seconds: i64,
        limit: i64,
    ) -> Result<CasGcResult>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        if !self.can_record_purges().await? {
            return Ok(CasGcResult::default());
        }
        let oldest_claim = epoch_seconds() - claim_seconds;
        sqlx::query("DELETE FROM cas_claims WHERE claimed_at < $1")
            .bind(oldest_claim)
            .execute(&self.pool)
            .await?;
        let due = Due::PurgedUnlessClaimedSince(oldest_claim);
        let keys = self.collectable(due, limit).await?;
        Ok(self.collect(keys, due, delete).await)
    }

    async fn collectable(&self, due: Due, limit: i64) -> Result<Vec<String>> {
        let condition = due.condition(self.can_record_purges().await?);
        let query = format!(
            "SELECT key FROM cas_objects WHERE {condition} ORDER BY unreferenced_at, key LIMIT $2"
        );
        Ok(sqlx::query_scalar(&query)
            .bind(due.time())
            .bind(limit)
            .fetch_all(&self.pool)
            .await?)
    }

    async fn collect<F, Fut>(&self, keys: Vec<String>, due: Due, delete: F) -> CasGcResult
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let mut result = CasGcResult::default();
        for key in keys {
            match self.collect_one(key, due, &delete).await {
                Ok(true) => result.deleted += 1,
                Ok(false) => result.skipped += 1,
                Err(error) => {
                    result.failed += 1;
                    tracing::warn!(
                        errorKind = kind_of(&error),
                        "[CasGc] Could not delete an object; will retry"
                    );
                }
            }
        }
        result
    }

    async fn collect_one<F, Fut>(&self, key: String, due: Due, delete: &F) -> Result<bool>
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let condition = due.condition(self.can_record_purges().await?);
        let mut tx = self.pool.begin().await?;
        // A row that a writer is registering, touching or referencing is not ours to take.
        let locked = sqlx::query("SELECT 1 FROM cas_objects WHERE key = $1 FOR UPDATE SKIP LOCKED")
            .bind(&key)
            .fetch_optional(&mut *tx)
            .await?;
        // Two statements on purpose: only one that starts under the lock sees every claim older
        // than the change that made the row collectable.
        let is_due = locked.is_some()
            && sqlx::query_scalar(&format!(
                "SELECT EXISTS (SELECT 1 FROM cas_objects WHERE key = $2 AND {condition})"
            ))
            .bind(due.time())
            .bind(&key)
            .fetch_one(&mut *tx)
            .await?;
        if !is_due {
            tx.rollback().await?;
            return Ok(false);
        }
        // Storage first: a refused delete rolls back to a row the next pass retries, and a writer
        // waiting on the row registers and stores the object again after it is gone.
        delete(key.clone()).await?;
        sqlx::query("DELETE FROM cas_objects WHERE key = $1")
            .bind(&key)
            .execute(&mut *tx)
            .await?;
        if matches!(due, Due::PurgedUnlessClaimedSince(_)) {
            // Edges drop their copies once the bucket can no longer give them a new one.
            sqlx::query("INSERT INTO cas_purged (key) VALUES ($1)")
                .bind(&key)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Repair up to `limit` reference counts that disagree with the stored mappings, after a lost
    /// row or a mapping that stopped parsing.
    pub async fn reconcile_cas_references(&self, limit: i64) -> Result<CasReconcileResult> {
        let mismatches = self.reference_mismatches(limit).await?;
        let result = self.repair_references(mismatches).await?;
        if result != CasReconcileResult::default() {
            let CasReconcileResult { repaired, raced } = result;
            tracing::info!(repaired, raced, "[CasGc] Reconciled reference counts");
        }
        Ok(result)
    }

    async fn reference_mismatches(&self, limit: i64) -> Result<Vec<Mismatch>> {
        let mut connection = self.pool.acquire().await?;
        // Counts and mappings must come from one snapshot, or every live update looks like drift.
        let mut tx = connection
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await?;
        let mismatches = sqlx::query_as(
            "WITH expected AS (
                 SELECT m.key, COUNT(*)::int AS refs FROM (
                     SELECT DISTINCT sc.did, sc.rkey, v.value AS key
                     FROM site_cache sc, LATERAL jsonb_each_text(
                         CASE WHEN jsonb_typeof(sc.file_objects) = 'object'
                              THEN sc.file_objects ELSE '{}'::jsonb END
                     ) AS v
                 ) m
                 GROUP BY m.key
             )
             SELECT COALESCE(e.key, o.key) AS key, COALESCE(e.refs, 0) AS expected, o.refs AS actual
             FROM expected e FULL OUTER JOIN cas_objects o ON o.key = e.key
             WHERE o.key IS NULL OR COALESCE(e.refs, 0) <> o.refs
             ORDER BY 1 LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(mismatches)
    }

    /// Each repair applies only while the count is what the snapshot saw, so none can undo a
    /// concurrent update.
    async fn repair_references(&self, mismatches: Vec<Mismatch>) -> Result<CasReconcileResult> {
        let now = epoch_seconds();
        let mut result = CasReconcileResult::default();
        for Mismatch {
            key,
            expected,
            actual,
        } in mismatches
        {
            let repair = match actual {
                None => sqlx::query(
                    "INSERT INTO cas_objects (key, refs, unreferenced_at) VALUES ($1, $2, NULL)
                     ON CONFLICT (key) DO NOTHING",
                )
                .bind(key)
                .bind(expected),
                Some(actual) => sqlx::query(
                    "UPDATE cas_objects SET refs = $2, unreferenced_at = $3
                     WHERE key = $1 AND refs = $4",
                )
                .bind(key)
                .bind(expected)
                .bind((expected == 0).then_some(now))
                .bind(actual),
            };
            if repair.execute(&self.pool).await?.rows_affected() > 0 {
                result.repaired += 1;
            } else {
                result.raced += 1;
            }
        }
        Ok(result)
    }

    /// A page of live sites after `(did, rkey)`, in that order, for the CAS migration.
    pub async fn list_sites_for_migration(
        &self,
        after: Option<(&str, &str)>,
        limit: i64,
    ) -> Result<Vec<MigrationSite>> {
        let (did, rkey) = after.unwrap_or_default();
        let rows: Vec<MigrationRow> = sqlx::query_as(
            "SELECT did, rkey, file_cids, file_objects, record_cid, updated_at FROM site_cache
             WHERE record_cid <> $1 AND absent_since IS NULL AND ($2 OR (did, rkey) > ($3, $4))
             ORDER BY did, rkey LIMIT $5",
        )
        .bind(DELETED_SITE_RECORD_CID)
        .bind(after.is_none())
        .bind(did)
        .bind(rkey)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let sites = rows.into_iter().map(|row| MigrationSite {
            expected: row.state.expected(),
            did: row.did,
            rkey: row.rkey,
        });
        Ok(sites.collect())
    }

    /// Store a migrated mapping with its references, unless anything about the site changed since
    /// it was scanned.
    pub async fn commit_migrated_mapping(
        &self,
        did: &str,
        rkey: &str,
        expected: &ExpectedSite,
        mapping: &FileMap,
    ) -> Result<MigrationCommit> {
        let mut tx = self.pool.begin().await?;
        let row: Option<SiteState> = sqlx::query_as(
            "SELECT file_cids, file_objects, record_cid, updated_at FROM site_cache
             WHERE did = $1 AND rkey = $2 FOR UPDATE",
        )
        .bind(did)
        .bind(rkey)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row.filter(|row| row.expected() == *expected) else {
            tx.rollback().await?;
            return Ok(MigrationCommit::Stale);
        };
        replace_mapping(
            &mut tx,
            did,
            rkey,
            row.file_objects.as_deref(),
            Some(mapping),
        )
        .await?;
        tx.commit().await?;
        Ok(MigrationCommit::Committed)
    }
}

/// Store `next` as the site's mapping and move its references there from `stored`, which the
/// caller must have read under this transaction's lock on the row. A stored mapping that no longer
/// parses counts as empty: its references are drift for the reconcile pass, not ours to release.
pub(crate) async fn replace_mapping(
    tx: &mut PgConnection,
    did: &str,
    rkey: &str,
    stored: Option<&Value>,
    next: Option<&FileMap>,
) -> Result<()> {
    let stored = stored.filter(|value| !value.is_null());
    let previous = stored.and_then(normalize_file_objects);
    let unchanged = match (stored, next) {
        (None, None) => true,
        (Some(stored), Some(next)) => stored.is_object() && previous.as_ref() == Some(next),
        _ => false,
    };
    if unchanged {
        return Ok(());
    }
    for batch in reference_changes(previous.as_ref(), next).chunks(REFERENCE_BATCH) {
        // A bare string goes out unprepared, which is what allows several statements at once.
        tx.execute(reference_sql(batch)?.as_str()).await?;
    }
    let stored =
        sqlx::query("UPDATE site_cache SET file_objects = $3 WHERE did = $1 AND rkey = $2")
            .bind(did)
            .bind(rkey)
            .bind(next.map(Json))
            .execute(&mut *tx)
            .await?;
    ensure!(
        stored.rows_affected() == 1,
        "Cannot apply CAS references: no site_cache row for {did}/{rkey}"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reference {
    Take,
    Release,
}

/// Keys only one of the mappings names, sorted across takes and releases alike. Every writer locks
/// ledger rows in this order, so two sites sharing keys cannot deadlock.
fn reference_changes<'a>(
    previous: Option<&'a FileMap>,
    next: Option<&'a FileMap>,
) -> Vec<(&'a str, Reference)> {
    let (before, after) = (distinct_cas_keys(previous), distinct_cas_keys(next));
    let change = |key: &&'a str| match after.contains(key) {
        true => (*key, Reference::Take),
        false => (*key, Reference::Release),
    };
    before.symmetric_difference(&after).map(change).collect()
}

/// Statements applying `changes` strictly in order, for one simple-protocol round trip. Set-based
/// updates would leave the lock order to the planner. Keys are inlined because that protocol has
/// no parameters; the CAS key alphabet has nothing to escape, and anything else is refused.
fn reference_sql(changes: &[(&str, Reference)]) -> Result<String> {
    let mut sql = String::new();
    for run in changes.chunk_by(|a, b| a.1 == b.1 && a.1 == Reference::Take) {
        if let Some((key, _)) = run.iter().find(|(key, _)| !is_cas_key(key)) {
            bail!(
                "Refusing to reference a key that is not a CAS key (length {})",
                key.len()
            );
        }
        if let [(key, Reference::Release)] = run {
            write!(
                sql,
                "UPDATE cas_objects SET refs = refs - 1, unreferenced_at = CASE WHEN refs - 1 <= 0 \
                 THEN EXTRACT(EPOCH FROM NOW()) ELSE unreferenced_at END \
                 WHERE key = '{key}' AND refs > 0;"
            )?;
            continue;
        }
        sql.push_str("INSERT INTO cas_objects (key, refs, unreferenced_at) VALUES ");
        for (index, (key, _)) in run.iter().enumerate() {
            let separator = if index == 0 { "" } else { "," };
            write!(sql, "{separator}('{key}', 1, NULL)")?;
        }
        sql.push_str(
            " ON CONFLICT (key) DO UPDATE \
             SET refs = cas_objects.refs + 1, unreferenced_at = NULL;",
        );
    }
    Ok(sql)
}

fn epoch_seconds() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |elapsed| elapsed.as_secs() as i64)
}

#[cfg(test)]
mod tests;

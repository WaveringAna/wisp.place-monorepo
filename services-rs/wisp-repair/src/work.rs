use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures_util::future::BoxFuture;
use tokio_util::sync::CancellationToken;
use wisp_at::{FsRecord, Lookup, RepoProbe, Resources};
use wisp_projection::{
    AbsentSiteMark, Action, CasGcResult, CasReconcileResult, MissedSite, TakenDownSites,
};
use wisp_writer::{UpdateOptions, VerifiedSitePreflight, Writer};

pub(crate) type SiteLookup = Result<Lookup<FsRecord>>;

/// Everything the revalidation jobs do outside Redis.
///
/// Mutations are always awaited to completion: cancelling their `Resources` asks them to settle,
/// and dropping one midway could leave a site half written.
pub(crate) trait Work: Send + Sync + 'static {
    /// The record as its PDS has it, or an error for which [`wisp_writer::is_taken_down`] holds.
    fn site_record<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        resources: &'a Resources,
    ) -> BoxFuture<'a, SiteLookup>;

    /// Mirror the site's current record, which is read again under the site lock.
    fn update_site<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        options: UpdateOptions,
    ) -> BoxFuture<'a, Result<()>>;

    /// Delete a site's cached files after re-reading its record under the site lock.
    fn delete_site<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        resources: Resources,
    ) -> BoxFuture<'a, Result<()>>;

    /// Bring cached settings in line with the owner's PDS, whichever event asked for it.
    fn reconcile_settings<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        resources: Resources,
    ) -> BoxFuture<'a, Result<()>>;

    /// Fetch and verify every blob of the current record. Never writes.
    fn preflight<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        cancel: &'a CancellationToken,
        deadline: Duration,
        transfer_budget: u64,
    ) -> BoxFuture<'a, Result<VerifiedSitePreflight>>;

    fn probe_repo<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        resources: &'a Resources,
    ) -> BoxFuture<'a, RepoProbe>;

    /// Count one confirmed `RecordNotFound`. `None` when the site has no live cache row.
    fn mark_absent<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
    ) -> BoxFuture<'a, Result<Option<AbsentSiteMark>>>;

    fn clear_absent<'a>(&'a self, did: &'a str, rkey: &'a str) -> BoxFuture<'a, Result<bool>>;

    fn absent_sites(&self, limit: i64) -> BoxFuture<'_, Result<Vec<AbsentSiteMark>>>;

    fn tombstone_missing<'a>(&'a self, did: &'a str, rkey: &'a str) -> BoxFuture<'a, Result<bool>>;

    /// Tell hosting to drop its caches of a site. Best effort.
    fn publish_update<'a>(&'a self, did: &'a str, rkey: &'a str) -> BoxFuture<'a, ()>;

    fn collect_garbage(&self, grace_seconds: i64, limit: i64)
    -> BoxFuture<'_, Result<CasGcResult>>;

    fn reconcile_cas(&self, limit: i64) -> BoxFuture<'_, Result<CasReconcileResult>>;

    /// Throw away the copies of a taken-down site, unless it is on hold. Fails if it is neither.
    fn enforce_takedown<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        resources: Resources,
    ) -> BoxFuture<'a, Result<()>>;

    /// Whether the operator has allowed copies to be thrown away.
    fn may_purge(&self) -> bool;

    fn taken_down_sites(&self, limit: i64) -> BoxFuture<'_, Result<TakenDownSites>>;

    /// Sites to read again because nothing forbids it any more.
    fn lifted_sites(&self, limit: i64) -> BoxFuture<'_, Result<Vec<MissedSite>>>;

    fn forget_missed<'a>(&'a self, site: &'a MissedSite) -> BoxFuture<'a, Result<()>>;

    /// Whether every update that runs now claims its bodies, if it began after this was true.
    fn claims_bodies(&self) -> BoxFuture<'_, Result<bool>>;

    fn collect_purged(&self, claim_seconds: i64, limit: i64) -> BoxFuture<'_, Result<CasGcResult>>;
}

pub(crate) type SharedWork = Arc<dyn Work>;

impl Work for Writer {
    fn site_record<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        resources: &'a Resources,
    ) -> BoxFuture<'a, SiteLookup> {
        Box::pin(self.fetch_site_record_outcome(did, rkey, Some(resources)))
    }

    fn update_site<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        options: UpdateOptions,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.update_site(did, rkey, options))
    }

    fn delete_site<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        resources: Resources,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.delete_site(did, rkey, Some(resources)))
    }

    fn reconcile_settings<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        resources: Resources,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.update_settings(did, rkey, Some(resources)))
    }

    fn preflight<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        cancel: &'a CancellationToken,
        deadline: Duration,
        transfer_budget: u64,
    ) -> BoxFuture<'a, Result<VerifiedSitePreflight>> {
        Box::pin(self.preflight_verified_repair(did, rkey, cancel, deadline, transfer_budget))
    }

    fn probe_repo<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        resources: &'a Resources,
    ) -> BoxFuture<'a, RepoProbe> {
        Box::pin(self.probe_repo(did, rkey, Some(resources)))
    }

    fn mark_absent<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
    ) -> BoxFuture<'a, Result<Option<AbsentSiteMark>>> {
        Box::pin(self.db().mark_site_absent(did, rkey))
    }

    fn clear_absent<'a>(&'a self, did: &'a str, rkey: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(self.db().clear_site_absent(did, rkey))
    }

    fn absent_sites(&self, limit: i64) -> BoxFuture<'_, Result<Vec<AbsentSiteMark>>> {
        Box::pin(self.db().list_absent_sites(limit))
    }

    fn tombstone_missing<'a>(&'a self, did: &'a str, rkey: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(self.db().insert_missing_site_tombstone(did, rkey))
    }

    fn publish_update<'a>(&'a self, did: &'a str, rkey: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(self.publisher().publish(did, rkey, Action::Update, None))
    }

    fn collect_garbage(
        &self,
        grace_seconds: i64,
        limit: i64,
    ) -> BoxFuture<'_, Result<CasGcResult>> {
        let delete = move |key: String| async move { self.store().delete(&key).await };
        Box::pin(self.db().collect_garbage(delete, grace_seconds, limit))
    }

    fn reconcile_cas(&self, limit: i64) -> BoxFuture<'_, Result<CasReconcileResult>> {
        Box::pin(self.db().reconcile_cas_references(limit))
    }

    fn enforce_takedown<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        resources: Resources,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.enforce_takedown(did, rkey, Some(resources)))
    }

    fn may_purge(&self) -> bool {
        self.db().may_purge()
    }

    fn taken_down_sites(&self, limit: i64) -> BoxFuture<'_, Result<TakenDownSites>> {
        Box::pin(self.db().list_taken_down_sites(limit))
    }

    fn lifted_sites(&self, limit: i64) -> BoxFuture<'_, Result<Vec<MissedSite>>> {
        Box::pin(self.db().list_lifted_sites(limit))
    }

    fn forget_missed<'a>(&'a self, site: &'a MissedSite) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.db().forget_missed_site(site))
    }

    fn claims_bodies(&self) -> BoxFuture<'_, Result<bool>> {
        Box::pin(self.db().keeps_claims())
    }

    fn collect_purged(&self, claim_seconds: i64, limit: i64) -> BoxFuture<'_, Result<CasGcResult>> {
        let delete = move |key: String| async move { self.store().delete(&key).await };
        Box::pin(self.db().collect_purged(delete, claim_seconds, limit))
    }
}

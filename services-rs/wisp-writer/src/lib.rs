//! Mirrors `place.wisp.fs` sites and `place.wisp.settings` records from their
//! PDS into object storage and the Postgres projection that hosting serves.
//!
//! Every write happens under the site's advisory lock and starts by reading the
//! current record from the PDS. Events only say that something may have changed:
//! a delayed one must never overwrite the result of a newer one.
//!
//! It is also the only way to an owner's PDS: every read here first makes sure that neither the site
//! nor its account is taken down or on hold.
mod backend;
mod budget;
mod config;
mod error;
mod manifest;
mod memory;
mod site;
#[cfg(test)]
mod tests;
mod transform;

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use futures_util::future::BoxFuture;
use wisp_at::{At, FsRecord, Listed, Lookup, RepoProbe};
use wisp_projection::Db;
use wisp_runtime::Runtime;
use wisp_store::Store;

pub use error::{WriteError, is_taken_down};
pub use manifest::fingerprint_site_manifest;
pub use wisp_at::Resources;
pub use wisp_projection::{Action, Publisher};

use backend::Live;
use config::Config;
use site::Engine;

/// A repair whose source an earlier preflight verified. It succeeds only
/// against that exact manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedRepairRequest {
    pub token: String,
    pub record_cid: String,
    pub manifest_fingerprint: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedSitePreflight {
    pub record_cid: String,
    pub manifest_fingerprint: String,
    pub file_count: usize,
    pub total_bytes: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedRepairProof {
    pub record_cid: String,
    pub manifest_fingerprint: String,
    pub invalidation_stream_id: String,
}

pub type RepairCallback =
    Arc<dyn Fn(VerifiedRepairProof) -> BoxFuture<'static, Result<()>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct UpdateOptions {
    /// Fetch every blob again even when its stored body looks usable.
    pub force_download: bool,
    pub force_rewrite_html: bool,
    /// A live update may keep serving the previous complete CAS snapshot during download.
    pub serve_previous: bool,
    pub skip_invalidation: bool,
    /// The caller's deadline and transfer budget. Work stops when it aborts,
    /// but a storage or database write that has begun is allowed to settle.
    /// The deadline ends at the cutover: files stored before it are reused by
    /// the next attempt, while a cutover cut short would fetch them all again.
    pub resources: Option<Resources>,
    /// Implies `force_download` and a strict, never skipped, publication.
    pub verified_repair: Option<VerifiedRepairRequest>,
    /// Awaited under the site lock, once the repair is stored and published.
    pub on_verified_repair_complete: Option<RepairCallback>,
}

#[derive(Clone)]
pub struct Writer {
    engine: Engine<Live>,
}

impl Writer {
    pub fn new(rt: &Runtime, store: Store, at: At, db: Db, publisher: Publisher) -> Result<Self> {
        let live = Live {
            at,
            store,
            db,
            publisher,
        };
        Ok(Self {
            engine: Engine::new(live, Config::from_env(&rt.env)),
        })
    }

    fn at(&self) -> &At {
        &self.engine.backend().at
    }

    pub fn store(&self) -> &Store {
        &self.engine.backend().store
    }

    pub fn db(&self) -> &Db {
        &self.engine.backend().db
    }

    pub fn publisher(&self) -> &Publisher {
        &self.engine.backend().publisher
    }

    /// Mirror the site's current record. An absent record changes nothing: only
    /// [`Self::delete_site`] may remove a site.
    pub async fn update_site(&self, did: &str, rkey: &str, options: UpdateOptions) -> Result<()> {
        self.engine.update_site(did, rkey, options).await
    }

    /// Remove a site whose record is gone, or mirror it if it exists after all.
    pub async fn delete_site(
        &self,
        did: &str,
        rkey: &str,
        resources: Option<Resources>,
    ) -> Result<()> {
        self.engine.delete_site(did, rkey, resources).await
    }

    /// Make the stored settings match the PDS, whichever event asked for it. An
    /// uncertain lookup fails with its [`LookupError`] and changes nothing.
    pub async fn update_settings(
        &self,
        did: &str,
        rkey: &str,
        resources: Option<Resources>,
    ) -> Result<()> {
        self.engine.reconcile_settings(did, rkey, resources).await
    }

    /// See [`Self::update_settings`].
    pub async fn delete_settings(
        &self,
        did: &str,
        rkey: &str,
        resources: Option<Resources>,
    ) -> Result<()> {
        self.engine.reconcile_settings(did, rkey, resources).await
    }

    /// Apply a takedown or a hold to what is stored, without fetching anything. Fails, having done
    /// nothing, where neither applies any more: whatever was left unread has to be read then.
    pub async fn enforce_takedown(
        &self,
        did: &str,
        rkey: &str,
        resources: Option<Resources>,
    ) -> Result<()> {
        self.engine.enforce_takedown(did, rkey, resources).await
    }

    /// The site's current record. Fails with [`WriteError::TakenDown`] where it may not be read.
    pub async fn fetch_site_record_outcome(
        &self,
        did: &str,
        rkey: &str,
        resources: Option<&Resources>,
    ) -> Result<Lookup<FsRecord>> {
        self.engine.require_readable(did, rkey).await?;
        Ok(self.at().site_record(did, rkey, resources).await?)
    }

    /// Every site of the account. Fails with [`WriteError::TakenDown`] where it may not be read.
    pub async fn list_sites(
        &self,
        did: &str,
        resources: Option<&Resources>,
    ) -> Result<Vec<Listed>> {
        self.engine.require_readable_account(did).await?;
        Ok(self.at().list_sites(did, resources).await?)
    }

    /// Whether the site's repo still exists. One that may not be asked about is `Unavailable`.
    pub async fn probe_repo(
        &self,
        did: &str,
        rkey: &str,
        resources: Option<&Resources>,
    ) -> RepoProbe {
        match self.engine.require_readable(did, rkey).await {
            Ok(()) => self.at().probe_repo(did, rkey, resources).await,
            Err(error) => RepoProbe::Unavailable {
                reason: if is_taken_down(&error) {
                    "TAKEN_DOWN".into()
                } else {
                    "STANDING_UNKNOWN".into()
                },
            },
        }
    }

    /// Read the current record and verify every blob under one deadline and one
    /// byte budget. Never writes; an error means no quarantine may be lifted.
    pub async fn preflight_verified_repair(
        &self,
        did: &str,
        rkey: &str,
        cancel: &tokio_util::sync::CancellationToken,
        deadline: Duration,
        transfer_budget: u64,
    ) -> Result<VerifiedSitePreflight> {
        let resources = Resources::new(Some(deadline), Some(transfer_budget), Some(cancel));
        self.engine.preflight(did, rkey, &resources).await
    }
}

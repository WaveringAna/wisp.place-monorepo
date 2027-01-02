//! What materializing a site touches outside this crate.
use std::{collections::HashMap, future::Future};

use anyhow::Result;
use bytes::Bytes;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use wisp_at::{At, BlobSource, FsRecord, Lookup, Pds, Resources, Settings};
use wisp_projection::{Action, Db, Deployment, Publisher, SiteCache, SiteSettings, Standing};
use wisp_store::Store;
use wispplace_core::{cas::FileMap, subfs::SubfsSubject};

/// Implemented by the live services and by the in-memory one in tests.
pub(crate) trait Backend: Send + Sync + 'static {
    fn pds(&self, did: &str, res: &Resources) -> impl Future<Output = Result<Option<Pds>>> + Send;
    fn site_record(
        &self,
        did: &str,
        rkey: &str,
        res: &Resources,
    ) -> impl Future<Output = Result<Lookup<FsRecord>>> + Send;
    fn settings_record(
        &self,
        did: &str,
        rkey: &str,
        pds: Option<&Pds>,
        res: &Resources,
    ) -> impl Future<Output = Result<Lookup<Settings>>> + Send;
    fn subfs_record(
        &self,
        pds: &Pds,
        subject: &SubfsSubject,
        res: &Resources,
    ) -> impl Future<Output = Result<Option<Value>>> + Send;
    /// Bytes that match the source's size and CID.
    fn blob(
        &self,
        source: &BlobSource,
        res: &Resources,
    ) -> impl Future<Output = Result<Bytes>> + Send;

    fn head(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<Option<HashMap<String, String>>>> + Send;
    fn get(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<Option<(Bytes, HashMap<String, String>)>>> + Send;
    fn put(
        &self,
        key: &str,
        data: Bytes,
        metadata: HashMap<String, String>,
    ) -> impl Future<Output = Result<()>> + Send;
    fn delete(&self, key: &str) -> impl Future<Output = Result<()>> + Send;
    fn list(&self, prefix: &str) -> impl Future<Output = Result<Vec<String>>> + Send;

    /// Run `work` holding the site's write lock. The token it receives fires
    /// when `cancel` does or when the lock is lost.
    fn locked<T, F, Fut>(
        &self,
        did: &str,
        rkey: &str,
        cancel: Option<&CancellationToken>,
        work: F,
    ) -> impl Future<Output = Result<T>> + Send
    where
        T: Send,
        F: FnOnce(CancellationToken) -> Fut + Send,
        Fut: Future<Output = Result<T>> + Send;
    /// The strictest standing of these label subjects. An error is never permission.
    fn standing(&self, subjects: &[String]) -> impl Future<Output = Result<Standing>> + Send;
    /// Have the site read again once nothing forbids it.
    fn save_missed(&self, did: &str, rkey: &str) -> impl Future<Output = Result<()>> + Send;
    fn has_copies(&self, did: &str, rkey: &str) -> impl Future<Output = Result<bool>> + Send;
    /// The tombstone of a taken-down site, with the list of what it replaces.
    fn save_purged(&self, did: &str, rkey: &str) -> impl Future<Output = Result<()>> + Send;
    fn is_supporter(&self, did: &str) -> impl Future<Output = Result<bool>> + Send;
    fn site_cache(
        &self,
        did: &str,
        rkey: &str,
    ) -> impl Future<Output = Result<Option<SiteCache>>> + Send;
    fn save_site(
        &self,
        did: &str,
        rkey: &str,
        record_cid: &str,
        cids: &FileMap,
        objects: &FileMap,
    ) -> impl Future<Output = Result<()>> + Send;
    fn save_deleted(&self, did: &str, rkey: &str) -> impl Future<Output = Result<()>> + Send;
    /// Keep the collector away from bodies this update is about to store or reuse.
    fn claim_objects(
        &self,
        did: &str,
        rkey: &str,
        keys: &[String],
    ) -> impl Future<Output = Result<()>> + Send;
    fn register_object(&self, key: &str, size: usize) -> impl Future<Output = Result<()>> + Send;
    /// Restart the collection clock of unreferenced objects; returns those that still exist.
    fn touch_objects(&self, keys: &[String]) -> impl Future<Output = Result<Vec<String>>> + Send;
    fn save_settings(
        &self,
        did: &str,
        rkey: &str,
        record_cid: &str,
        settings: &SiteSettings,
    ) -> impl Future<Output = Result<()>> + Send;
    fn delete_settings(&self, did: &str, rkey: &str) -> impl Future<Output = Result<()>> + Send;

    fn progress(
        &self,
        did: &str,
        rkey: &str,
        cid: &str,
        state: Deployment<'_>,
    ) -> impl Future<Output = ()> + Send;
    fn publish(
        &self,
        did: &str,
        rkey: &str,
        action: Action,
        token: Option<&str>,
    ) -> impl Future<Output = ()> + Send;
    /// The stream ID of a durably inserted event.
    fn publish_strict(
        &self,
        did: &str,
        rkey: &str,
        action: Action,
        token: Option<&str>,
    ) -> impl Future<Output = Result<String>> + Send;
}

pub(crate) struct Live {
    pub at: At,
    pub store: Store,
    pub db: Db,
    pub publisher: Publisher,
}

impl Backend for Live {
    async fn pds(&self, did: &str, res: &Resources) -> Result<Option<Pds>> {
        Ok(self.at.pds(did, Some(res)).await?)
    }

    async fn site_record(
        &self,
        did: &str,
        rkey: &str,
        res: &Resources,
    ) -> Result<Lookup<FsRecord>> {
        Ok(self.at.site_record(did, rkey, Some(res)).await?)
    }

    async fn settings_record(
        &self,
        did: &str,
        rkey: &str,
        pds: Option<&Pds>,
        res: &Resources,
    ) -> Result<Lookup<Settings>> {
        Ok(self.at.settings_record(did, rkey, pds, Some(res)).await?)
    }

    async fn subfs_record(
        &self,
        pds: &Pds,
        subject: &SubfsSubject,
        res: &Resources,
    ) -> Result<Option<Value>> {
        Ok(self.at.subfs_record(pds, subject, Some(res)).await?)
    }

    async fn blob(&self, source: &BlobSource, res: &Resources) -> Result<Bytes> {
        Ok(self.at.blob(source, Some(res)).await?)
    }

    async fn head(&self, key: &str) -> Result<Option<HashMap<String, String>>> {
        let metadata = self.store.head(key).await?;
        Ok(metadata.map(|metadata| metadata.custom.as_ref().clone()))
    }

    async fn get(&self, key: &str) -> Result<Option<(Bytes, HashMap<String, String>)>> {
        let object = self.store.get(key).await?;
        Ok(object.map(|object| (object.data, object.metadata.as_ref().clone())))
    }

    async fn put(&self, key: &str, data: Bytes, metadata: HashMap<String, String>) -> Result<()> {
        self.store.put(key, data, metadata).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.store.delete(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        self.store.list(prefix).await
    }

    async fn locked<T, F, Fut>(
        &self,
        did: &str,
        rkey: &str,
        cancel: Option<&CancellationToken>,
        work: F,
    ) -> Result<T>
    where
        T: Send,
        F: FnOnce(CancellationToken) -> Fut + Send,
        Fut: Future<Output = Result<T>> + Send,
    {
        self.db.with_site_lock(did, rkey, cancel, work).await
    }

    async fn standing(&self, subjects: &[String]) -> Result<Standing> {
        self.db.standing(subjects).await
    }

    async fn save_missed(&self, did: &str, rkey: &str) -> Result<()> {
        self.db.record_missed_site(did, rkey).await
    }

    async fn has_copies(&self, did: &str, rkey: &str) -> Result<bool> {
        self.db.has_copies(did, rkey).await
    }

    async fn save_purged(&self, did: &str, rkey: &str) -> Result<()> {
        self.db.purge_site_cache(did, rkey).await
    }

    async fn is_supporter(&self, did: &str) -> Result<bool> {
        self.db.is_supporter(did).await
    }

    async fn site_cache(&self, did: &str, rkey: &str) -> Result<Option<SiteCache>> {
        self.db.get_site_cache(did, rkey).await
    }

    async fn save_site(
        &self,
        did: &str,
        rkey: &str,
        record_cid: &str,
        cids: &FileMap,
        objects: &FileMap,
    ) -> Result<()> {
        // Every file reached cold storage before this commit.
        self.db
            .upsert_site_cache(did, rkey, record_cid, cids, true, Some(objects))
            .await
    }

    async fn save_deleted(&self, did: &str, rkey: &str) -> Result<()> {
        self.db.mark_site_cache_deleted(did, rkey).await
    }

    async fn claim_objects(&self, did: &str, rkey: &str, keys: &[String]) -> Result<()> {
        self.db.claim_cas_objects(did, rkey, keys).await
    }

    async fn register_object(&self, key: &str, size: usize) -> Result<()> {
        self.db.register_cas_object(key, size as i64).await
    }

    async fn touch_objects(&self, keys: &[String]) -> Result<Vec<String>> {
        self.db.touch_cas_objects(keys).await
    }

    async fn save_settings(
        &self,
        did: &str,
        rkey: &str,
        record_cid: &str,
        settings: &SiteSettings,
    ) -> Result<()> {
        self.db
            .upsert_site_settings_cache(did, rkey, record_cid, settings)
            .await
    }

    async fn delete_settings(&self, did: &str, rkey: &str) -> Result<()> {
        self.db.delete_site_settings_cache(did, rkey).await
    }

    async fn progress(&self, did: &str, rkey: &str, cid: &str, state: Deployment<'_>) {
        self.publisher.progress(did, rkey, cid, state).await
    }

    async fn publish(&self, did: &str, rkey: &str, action: Action, token: Option<&str>) {
        self.publisher.publish(did, rkey, action, token).await
    }

    async fn publish_strict(
        &self,
        did: &str,
        rkey: &str,
        action: Action,
        token: Option<&str>,
    ) -> Result<String> {
        self.publisher
            .publish_strict(did, rkey, action, token)
            .await
    }
}

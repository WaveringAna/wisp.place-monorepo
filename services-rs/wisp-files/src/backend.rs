//! What file serving reads and schedules outside the request it is answering.
use std::{future::Future, sync::Arc};

use wisp_cache::{Cache, LoadedSite, Manifest, SharedError, Unknown};
use wisp_store::{Object, Store, StreamObject};

/// Site files. Reads promote into the faster tiers.
pub(crate) trait Storage: Clone + Send + Sync + 'static {
    /// A small object, buffered.
    fn get(&self, key: &str) -> impl Future<Output = anyhow::Result<Option<Object>>> + Send;
    fn open(&self, key: &str) -> impl Future<Output = anyhow::Result<Option<StreamObject>>> + Send;
    /// Drop the local copies of a key, never the source of truth.
    fn evict(&self, key: &str) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Record the source CID of an object that still has this checksum; false when it cannot.
    fn add_source_cid(
        &self,
        key: &str,
        checksum: &str,
        cid: &str,
    ) -> impl Future<Output = anyhow::Result<bool>> + Send;
}

/// Site rows and the repair queue.
pub(crate) trait Sites: Clone + Send + Sync + 'static {
    fn load(
        &self,
        did: &str,
        rkey: &str,
    ) -> impl Future<Output = Result<Option<LoadedSite>, SharedError>> + Send;
    fn is_updating(&self, did: &str, rkey: &str) -> bool;
    /// Ask for a repair; the result names what the queue did.
    fn enqueue(
        &self,
        did: &str,
        rkey: &str,
        reason: &str,
    ) -> impl Future<Output = &'static str> + Send;
    fn unknown_site(
        &self,
        did: &str,
        rkey: &str,
        client: &str,
    ) -> impl Future<Output = Unknown> + Send;
    /// Start loading the site's pages into memory, unless that already happened.
    fn warm_html(&self, did: &str, rkey: &str, manifest: &Arc<Manifest>);
}

impl Storage for Store {
    async fn get(&self, key: &str) -> anyhow::Result<Option<Object>> {
        self.get(key).await
    }
    async fn open(&self, key: &str) -> anyhow::Result<Option<StreamObject>> {
        // Reaches down to the S3 client: boxed, so request futures stay small.
        Box::pin(self.get_stream(key)).await
    }
    async fn evict(&self, key: &str) -> anyhow::Result<()> {
        self.evict(key).await
    }
    async fn add_source_cid(&self, key: &str, checksum: &str, cid: &str) -> anyhow::Result<bool> {
        self.add_source_cid(key, checksum, cid).await
    }
}

impl Sites for Cache {
    async fn load(&self, did: &str, rkey: &str) -> Result<Option<LoadedSite>, SharedError> {
        self.load(did, rkey).await
    }
    fn is_updating(&self, did: &str, rkey: &str) -> bool {
        self.is_updating(did, rkey)
    }
    async fn enqueue(&self, did: &str, rkey: &str, reason: &str) -> &'static str {
        // Rare, and reaches down to Redis: boxed like `open`.
        Box::pin(self.enqueue(did, rkey, reason)).await.as_str()
    }
    async fn unknown_site(&self, did: &str, rkey: &str, client: &str) -> Unknown {
        Box::pin(self.unknown_site(did, rkey, client)).await
    }
    fn warm_html(&self, did: &str, rkey: &str, manifest: &Arc<Manifest>) {
        self.warm_html(did, rkey, manifest);
    }
}

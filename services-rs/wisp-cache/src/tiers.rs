//! What this crate asks of storage, as a trait so its schedules and failure paths can be tested without
//! disks or S3.

use futures_util::future::BoxFuture;
use wisp_store::{Fill, Invalidation, Store, WarmUsage};

pub(crate) trait Tiers: Send + Sync + 'static {
    /// Read a body into the hot tier.
    fn warm_up<'a>(&'a self, key: &'a str) -> BoxFuture<'a, anyhow::Result<bool>>;
    fn invalidate_prefix<'a>(&'a self, prefix: &'a str) -> BoxFuture<'a, Invalidation>;
    fn clear_hot(&self) -> BoxFuture<'_, ()>;
    /// Whether the warm disk holds a key, without counting as a visit or touching the cold tier.
    fn warm_has<'a>(&'a self, key: &'a str) -> BoxFuture<'a, anyhow::Result<bool>>;
    fn warm_usage(&self) -> Option<WarmUsage>;
    /// Copy a body from cold to warm, if `admit` accepts its size.
    fn fill_warm<'a>(
        &'a self,
        key: &'a str,
        admit: &'a (dyn Fn(u64) -> bool + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Fill>>;
}

impl Tiers for Store {
    fn warm_up<'a>(&'a self, key: &'a str) -> BoxFuture<'a, anyhow::Result<bool>> {
        Box::pin(self.prewarm(key))
    }

    fn invalidate_prefix<'a>(&'a self, prefix: &'a str) -> BoxFuture<'a, Invalidation> {
        Box::pin(self.invalidate_prefix(prefix))
    }

    fn clear_hot(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.clear_hot())
    }

    fn warm_has<'a>(&'a self, key: &'a str) -> BoxFuture<'a, anyhow::Result<bool>> {
        Box::pin(self.warm_has(key))
    }

    fn warm_usage(&self) -> Option<WarmUsage> {
        self.warm_usage()
    }

    fn fill_warm<'a>(
        &'a self,
        key: &'a str,
        admit: &'a (dyn Fn(u64) -> bool + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Fill>> {
        Box::pin(self.fill_warm(key, admit))
    }
}

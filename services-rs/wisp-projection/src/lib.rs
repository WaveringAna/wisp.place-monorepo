//! The firehose's view of its durable projections: `site_cache`, `site_settings_cache`, the
//! content-addressed object ledger, the per-site write lock and the cache-invalidation publisher.
//!
//! The schema belongs to main-app's migrations. TypeScript and Rust writers share these tables,
//! lock ids and messages, so none of them may change on one side alone.

mod cas;
mod db;
mod lock;
mod publisher;
mod takedowns;
#[cfg(test)]
mod testing;

pub use cas::{CasGcResult, CasReconcileResult, ExpectedSite, MigrationCommit, MigrationSite};
pub use db::{AbsentSiteMark, Db, SiteCache, SiteSettings};
pub use lock::{LockError, site_lock_id};
pub use publisher::{Action, CHANNEL, Deployment, PublishOptions, Publisher};
pub use takedowns::{MissedSite, Standing, TakenDownSites};
pub use wispplace_core::{cas::FileMap, constants::DELETED_SITE_RECORD_CID};

/// Names a database failure for logs without repeating driver text, which can quote row values.
fn error_kind(error: &sqlx::Error) -> String {
    match error {
        sqlx::Error::Database(error) => match error.code() {
            Some(code) => format!("Database({code})"),
            None => "Database".into(),
        },
        sqlx::Error::Io(error) => format!("Io({:?})", error.kind()),
        sqlx::Error::Tls(_) => "Tls".into(),
        sqlx::Error::Protocol(_) => "Protocol".into(),
        sqlx::Error::PoolTimedOut => "PoolTimedOut".into(),
        sqlx::Error::PoolClosed => "PoolClosed".into(),
        _ => "Error".into(),
    }
}

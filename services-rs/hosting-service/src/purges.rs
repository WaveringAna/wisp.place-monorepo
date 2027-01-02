//! Drops this edge's copies of bodies the bucket lost to a takedown.
//!
//! A site's invalidation reaches only the files stored under its own name. Its bodies are shared, so
//! the firehose service lists each in `cas_purged` once nothing references it and the bucket no
//! longer has it. An edge reads the list from where it last stopped, which also covers the time it
//! was away. Dropping a body that has been published again since only costs a read from the bucket.
use crate::directory::error_code;
use sqlx::PgPool;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use wisp_runtime::Env;
use wisp_store::Store;

const INTERVAL: Duration = Duration::from_secs(30);
/// Between pages while catching up: each body holds up the cache for a moment.
const PAGE_PAUSE: Duration = Duration::from_secs(1);
const PAGE: i64 = 200;
const UNDEFINED_TABLE: &str = "42P01";

pub struct Purges {
    /// Holds the last `cas_purged.id` dropped here.
    path: PathBuf,
}

impl Purges {
    /// The position is kept beside the cache it describes.
    pub fn from_env(env: &Env) -> Self {
        Self::at(wisp_cache::state_path(env, "takedown-purges.lastid"))
    }

    pub fn at(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().into(),
        }
    }

    pub async fn keep_dropping(&self, db: &PgPool, store: &Store, cancel: &CancellationToken) {
        let work = async {
            let mut failing = None;
            // Starting late leaves the connection to the takedown list, which requests wait for.
            let mut delay = INTERVAL;
            loop {
                sleep(delay).await;
                let evict = |key: String| async move { store.evict(&key).await };
                let page = self.drop_page(db, evict).await;
                delay = match page {
                    Ok(dropped) if dropped == PAGE as usize => PAGE_PAUSE,
                    _ => INTERVAL,
                };
                match page {
                    Ok(dropped) => {
                        failing = None;
                        if dropped > 0 {
                            tracing::info!(target: "moderation", dropped, "Dropped purged bodies");
                        }
                    }
                    Err(error) => {
                        let code = error.downcast_ref().and_then(error_code);
                        // The list appears with the first release that purges.
                        if code.as_deref() != Some(UNDEFINED_TABLE)
                            && failing.replace(code.clone()) != Some(code.clone())
                        {
                            tracing::warn!(
                                target: "moderation",
                                code,
                                "Purged bodies could not be dropped; will retry"
                            );
                        }
                    }
                }
            }
        };
        cancel.run_until_cancelled(work).await;
    }

    /// Drop the next page of the list, and say how many bodies it named. A failure leaves the
    /// position where it was: dropping a body twice is harmless.
    pub async fn drop_page<F>(
        &self,
        db: &PgPool,
        evict: impl Fn(String) -> F,
    ) -> anyhow::Result<usize>
    where
        F: Future<Output = anyhow::Result<()>>,
    {
        let last = self.position().await?;
        let rows: Vec<(i64, String)> =
            sqlx::query_as("SELECT id, key FROM cas_purged WHERE id > $1 ORDER BY id LIMIT $2")
                .bind(last)
                .bind(PAGE)
                .fetch_all(db)
                .await?;
        let dropped = rows.len();
        let end = rows.last().map(|(id, _)| *id);
        for (_, key) in rows {
            evict(key).await?;
        }
        if let Some(last) = end {
            let temporary = self.path.with_extension("tmp");
            tokio::fs::write(&temporary, format!("{last}\n")).await?;
            tokio::fs::rename(&temporary, &self.path).await?;
        }
        Ok(dropped)
    }

    /// Zero, the start of the list, for a new cache or an unreadable position.
    async fn position(&self) -> std::io::Result<i64> {
        match tokio::fs::read_to_string(&self.path).await {
            Ok(text) => Ok(text.trim().parse().unwrap_or(0)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(0),
            Err(error) => Err(error),
        }
    }
}

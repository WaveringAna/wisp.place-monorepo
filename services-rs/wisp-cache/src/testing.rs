//! Test doubles for storage, and the servers live tests use when they are named.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::anyhow;
use futures_util::future::BoxFuture;
use serde_json::json;
use tokio::sync::Semaphore;
use wisp_store::{Fill, Invalidation, WarmUsage};

use crate::manifest::Manifest;
use crate::tiers::Tiers;

pub(crate) fn key_for(name: &str) -> String {
    format!("cas/{name}.0123abcd.html")
}

/// A manifest of `{name}.html` files whose bodies are at [`key_for`] each name.
pub(crate) fn html_site(names: &[&str]) -> Manifest {
    let entries = |value: fn(&str) -> String| -> serde_json::Value {
        let entries = names.iter().map(|n| (format!("{n}.html"), json!(value(n))));
        serde_json::Value::Object(entries.collect())
    };
    Manifest::from_json(&entries(|n| n.to_owned()), &entries(key_for))
}

pub(crate) struct FakeTiers {
    pub cold: Mutex<HashMap<String, u64>>,
    pub warm: Mutex<HashMap<String, u64>>,
    pub max_bytes: Mutex<Option<u64>>,
    pub purged: Mutex<Vec<String>>,
    pub hot_clears: AtomicUsize,
    /// Tier purges that still have to fail.
    pub failing_purges: AtomicUsize,
    pub fills: AtomicUsize,
    pub peak_fills: AtomicUsize,
    running_fills: AtomicUsize,
    failing: Mutex<HashSet<String>>,
    reads: Mutex<Vec<String>>,
    gate: Arc<Semaphore>,
}

impl Default for FakeTiers {
    fn default() -> Self {
        Self {
            cold: Mutex::default(),
            warm: Mutex::default(),
            max_bytes: Mutex::new(Some(1_000)),
            purged: Mutex::default(),
            hot_clears: AtomicUsize::new(0),
            failing_purges: AtomicUsize::new(0),
            fills: AtomicUsize::new(0),
            peak_fills: AtomicUsize::new(0),
            running_fills: AtomicUsize::new(0),
            failing: Mutex::default(),
            reads: Mutex::default(),
            gate: Arc::new(Semaphore::new(GATE_OPEN)),
        }
    }
}

const GATE_OPEN: usize = 1_000;

impl FakeTiers {
    pub fn fail(&self, key: &str) {
        self.failing.lock().unwrap().insert(key.into());
    }

    pub fn recover(&self) {
        self.failing.lock().unwrap().clear();
    }

    /// Block reads and fills until the guard is dropped.
    pub fn hold_reads(&self) -> impl Drop + use<> {
        let permits = self.gate.clone().try_acquire_many_owned(GATE_OPEN as u32);
        permits.expect("no reads running")
    }

    pub fn take_reads(&self) -> Vec<String> {
        std::mem::take(&mut self.reads.lock().unwrap())
    }

    fn check(&self, key: &str) -> anyhow::Result<()> {
        match self.failing.lock().unwrap().contains(key) {
            true => Err(anyhow!("cannot read {key}")),
            false => Ok(()),
        }
    }
}

impl Tiers for FakeTiers {
    fn warm_up<'a>(&'a self, key: &'a str) -> BoxFuture<'a, anyhow::Result<bool>> {
        Box::pin(async move {
            let _open = self.gate.acquire().await?;
            self.reads.lock().unwrap().push(key.into());
            self.check(key).map(|()| true)
        })
    }

    fn invalidate_prefix<'a>(&'a self, prefix: &'a str) -> BoxFuture<'a, Invalidation> {
        Box::pin(async move {
            self.purged.lock().unwrap().push(prefix.into());
            let failing = self
                .failing_purges
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
            Invalidation {
                hot_deleted: 1,
                warm_deleted: 0,
                failures: failing
                    .then(|| ("warm", anyhow!("disk is gone")))
                    .into_iter()
                    .collect(),
            }
        })
    }

    fn clear_hot(&self) -> BoxFuture<'_, ()> {
        self.hot_clears.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }

    fn warm_has<'a>(&'a self, key: &'a str) -> BoxFuture<'a, anyhow::Result<bool>> {
        Box::pin(async move { Ok(self.warm.lock().unwrap().contains_key(key)) })
    }

    fn warm_usage(&self) -> Option<WarmUsage> {
        let max_bytes = (*self.max_bytes.lock().unwrap())?;
        let used_bytes = self.warm.lock().unwrap().values().sum();
        Some(WarmUsage {
            used_bytes,
            max_bytes,
        })
    }

    fn fill_warm<'a>(
        &'a self,
        key: &'a str,
        admit: &'a (dyn Fn(u64) -> bool + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Fill>> {
        Box::pin(async move {
            self.fills.fetch_add(1, Ordering::SeqCst);
            self.reads.lock().unwrap().push(key.into());
            let running = self.running_fills.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_fills.fetch_max(running, Ordering::SeqCst);
            let _open = self.gate.acquire().await?;
            tokio::time::sleep(Duration::from_millis(1)).await;
            self.running_fills.fetch_sub(1, Ordering::SeqCst);
            self.check(key)?;
            let Some(size) = self.cold.lock().unwrap().get(key).copied() else {
                return Ok(Fill::Missing);
            };
            if !admit(size) {
                return Ok(Fill::Rejected);
            }
            self.warm.lock().unwrap().insert(key.into(), size);
            Ok(Fill::Copied(size))
        })
    }
}

/// The server named by `name`, or None to skip a live test on a machine without one.
pub(crate) fn live(name: &str) -> Option<String> {
    let url = std::env::var(name).ok().filter(|url| !url.is_empty());
    if url.is_none() {
        eprintln!("skipped: {name} is not set");
    }
    url
}

pub(crate) const LIVE_DATABASE: &str = "WISP_CACHE_TEST_DATABASE_URL";
pub(crate) const LIVE_REDIS: &str = "WISP_CACHE_TEST_REDIS_URL";

/// A name no other test run uses, so runs can share a server.
pub(crate) fn unique(prefix: &str) -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let time = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}{time:x}{next}")
}

/// The columns of the real tables this crate reads.
pub(crate) async fn create_tables(db: &sqlx::PgPool) {
    let sql = include_str!("../tests/schema.sql");
    sqlx::raw_sql(sql).execute(db).await.unwrap();
}

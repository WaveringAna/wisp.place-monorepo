//! When each site was last visited on this edge, so background work can favour what is read here.
use crate::env;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;
use wisp_runtime::Env;

const MAX_SITES: usize = 50_000;
const FLUSH_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Visit {
    pub did: String,
    pub rkey: String,
    /// Epoch milliseconds of the most recent visit.
    pub at: i64,
}

#[derive(Clone, Copy)]
struct Seen {
    at: i64,
    /// Orders visits, also those within one millisecond.
    order: u64,
}

#[derive(Default)]
struct State {
    /// By `{did}/{rkey}`; neither part holds a slash.
    sites: HashMap<Box<str>, Seen>,
    next: u64,
    dirty: bool,
}

pub struct Visits {
    file: PathBuf,
    max_sites: usize,
    state: Mutex<State>,
    writing: tokio::sync::Mutex<()>,
}

impl Visits {
    /// Saved in `WISP_SITE_VISITS_FILE`, or beside the warm cache directory on the same volume.
    pub fn from_env(env: &Env) -> Self {
        let file = match env::value(env, "WISP_SITE_VISITS_FILE") {
            Some(file) => file.into(),
            None => std::path::absolute(env::value(env, "CACHE_DIR").unwrap_or("./cache/sites"))
                .ok()
                .and_then(|cache| cache.parent().map(Path::to_owned))
                .unwrap_or_default()
                .join("site-visits.json"),
        };
        Self::new(file, MAX_SITES)
    }

    pub fn new(file: PathBuf, max_sites: usize) -> Self {
        Self {
            file,
            max_sites,
            state: Mutex::default(),
            writing: tokio::sync::Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Note a visit to one site; cheap enough for every request.
    pub fn record(&self, did: &str, rkey: &str) {
        let key = format!("{did}/{rkey}");
        let mut state = self.state();
        self.put(&mut state, &key, now_ms());
        state.dirty = true;
    }

    fn put(&self, state: &mut State, key: &str, at: i64) {
        state.next += 1;
        let seen = Seen {
            at,
            order: state.next,
        };
        if let Some(entry) = state.sites.get_mut(key) {
            *entry = seen;
            return;
        }
        state.sites.insert(key.into(), seen);
        // Trimmed in batches, so a full map does not cost a scan per new site.
        if state.sites.len() > self.max_sites + self.max_sites / 8 {
            self.trim(state);
        }
    }

    fn trim(&self, state: &mut State) {
        let excess = state.sites.len().saturating_sub(self.max_sites);
        if excess == 0 {
            return;
        }
        let mut orders: Vec<u64> = state.sites.values().map(|seen| seen.order).collect();
        let (_, newest_dropped, _) = orders.select_nth_unstable(excess - 1);
        let newest_dropped = *newest_dropped;
        state.sites.retain(|_, seen| seen.order > newest_dropped);
    }

    /// Visited sites, most recent first.
    pub fn recent(&self) -> Vec<Visit> {
        let mut entries: Vec<(Box<str>, Seen)> = {
            let mut state = self.state();
            self.trim(&mut state);
            state
                .sites
                .iter()
                .map(|(key, seen)| (key.clone(), *seen))
                .collect()
        };
        entries.sort_unstable_by_key(|(_, seen)| std::cmp::Reverse(seen.order));
        entries
            .into_iter()
            .filter_map(|(key, seen)| {
                let (did, rkey) = key.split_once('/')?;
                Some(Visit {
                    did: did.to_owned(),
                    rkey: rkey.to_owned(),
                    at: seen.at,
                })
            })
            .collect()
    }

    /// Read the file an earlier process wrote; a missing or damaged one starts empty.
    pub async fn load(&self) {
        let Ok(text) = tokio::fs::read(&self.file).await else {
            return;
        };
        let Ok(Value::Array(saved)) = serde_json::from_slice(&text) else {
            return;
        };
        let mut loaded: Vec<(String, i64)> = saved
            .iter()
            .filter_map(|entry| {
                let (did, rkey) = (entry["did"].as_str()?, entry["rkey"].as_str()?);
                Some((format!("{did}/{rkey}"), entry["at"].as_f64()? as i64))
            })
            .collect();
        loaded.sort_by_key(|(_, at)| *at);

        let mut state = self.state();
        // Visits recorded before the load stay newest.
        let mut current: Vec<_> = std::mem::take(&mut state.sites).into_iter().collect();
        current.sort_unstable_by_key(|(_, seen)| seen.order);
        for (key, at) in loaded {
            self.put(&mut state, &key, at);
        }
        for (key, seen) in current {
            self.put(&mut state, &key, seen.at);
        }
    }

    /// Write the visits if any changed since the last write. The file is replaced atomically, so a
    /// crash leaves the previous copy.
    pub async fn flush(&self) {
        let _writing = self.writing.lock().await;
        if !std::mem::take(&mut self.state().dirty) {
            return;
        }
        if let Err(error) = self.write().await {
            self.state().dirty = true;
            tracing::warn!(target: "site-visits", errorName = %error.kind(), "Could not save site visits");
        }
    }

    async fn write(&self) -> std::io::Result<()> {
        let mut visits = self.recent();
        visits.reverse();
        let json = serde_json::to_vec(&visits)?;
        if let Some(directory) = self.file.parent() {
            tokio::fs::create_dir_all(directory).await?;
        }
        let mut temporary = self.file.clone().into_os_string();
        temporary.push(format!(".{}.tmp", std::process::id()));
        tokio::fs::write(&temporary, json).await?;
        tokio::fs::rename(&temporary, &self.file).await
    }

    /// Flush every interval until `cancel`; the caller makes the last flush.
    pub async fn keep_flushed(&self, cancel: &CancellationToken) {
        while cancel
            .run_until_cancelled(tokio::time::sleep(FLUSH_INTERVAL))
            .await
            .is_some()
        {
            self.flush().await;
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rkeys(visits: &Visits) -> Vec<String> {
        visits
            .recent()
            .into_iter()
            .map(|visit| visit.rkey)
            .collect()
    }

    fn at(directory: &tempfile::TempDir, max_sites: usize) -> Visits {
        Visits::new(directory.path().join("nested/visits.json"), max_sites)
    }

    #[test]
    fn keeps_the_most_recent_sites_first() {
        let visits = Visits::new("unused".into(), 2);
        for rkey in ["a", "b", "a", "c"] {
            visits.record("did:plc:x", rkey);
        }
        assert_eq!(rkeys(&visits), ["c", "a"]);

        let many = Visits::new("unused".into(), 16);
        for n in 0..1000 {
            many.record("did:plc:x", &n.to_string());
        }
        assert!(many.state().sites.len() <= 18);
        assert_eq!(
            rkeys(&many),
            (984..1000).rev().map(|n| n.to_string()).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn a_restart_keeps_visits_below_newer_ones() {
        let directory = tempfile::tempdir().unwrap();
        let before = at(&directory, 10);
        before.record("did:plc:x", "old");
        before.record("did:plc:x", "both");
        before.flush().await;
        let saved: Value = serde_json::from_slice(&std::fs::read(&before.file).unwrap()).unwrap();
        assert_eq!(saved[0]["rkey"], "old");
        assert!(saved[0]["at"].is_i64());

        let after = at(&directory, 10);
        after.record("did:plc:x", "both");
        after.record("did:plc:x", "new");
        after.load().await;
        assert_eq!(rkeys(&after), ["new", "both", "old"]);
        assert_eq!(
            std::fs::read_dir(before.file.parent().unwrap())
                .unwrap()
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_damaged_file_starts_empty_and_bad_entries_are_skipped() {
        let directory = tempfile::tempdir().unwrap();
        let visits = at(&directory, 10);
        visits.load().await;
        std::fs::create_dir_all(visits.file.parent().unwrap()).unwrap();
        for damaged in ["", "{", "{\"a\":1}"] {
            std::fs::write(&visits.file, damaged).unwrap();
            visits.load().await;
            assert!(visits.recent().is_empty());
        }
        let mixed = r#"[null,{"did":"d","rkey":1,"at":1},{"did":"d","rkey":"b","at":2.5},{"did":"d","rkey":"a","at":1}]"#;
        std::fs::write(&visits.file, mixed).unwrap();
        visits.load().await;
        assert_eq!(rkeys(&visits), ["b", "a"]);
    }

    #[tokio::test]
    async fn a_failed_write_is_retried() {
        let directory = tempfile::tempdir().unwrap();
        let visits = at(&directory, 10);
        let blocker = visits.file.parent().unwrap().to_owned();
        std::fs::write(&blocker, "a file where the directory goes").unwrap();
        visits.record("did:plc:x", "a");
        visits.flush().await;
        std::fs::remove_file(&blocker).unwrap();
        visits.flush().await;
        assert!(visits.file.exists());
        // Nothing changed since, so nothing is written.
        std::fs::remove_file(&visits.file).unwrap();
        visits.flush().await;
        assert!(!visits.file.exists());
    }

    #[test]
    fn saves_beside_the_cache_directory() {
        let env = |pairs: &[(&str, &str)]| -> Env {
            pairs
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect()
        };
        assert_eq!(
            Visits::from_env(&env(&[("CACHE_DIR", "/cache/sites")])).file,
            Path::new("/cache/site-visits.json")
        );
        assert_eq!(
            Visits::from_env(&env(&[("WISP_SITE_VISITS_FILE", "/x/v.json")])).file,
            Path::new("/x/v.json")
        );
    }
}

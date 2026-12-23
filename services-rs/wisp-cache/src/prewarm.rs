//! Reads a visited site's HTML into the hot tier ahead of the visitor's next click.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use lru::LruCache;
use wispplace_core::html::is_rewritten_path;

use crate::manifest::Manifest;
use crate::tiers::Tiers;
use crate::updating::site_key;

// One visit is weak evidence for a whole site. Keep a small navigation set;
// the opt-in warm mirror handles broader coverage under its own disk budget.
const MAX_KEYS_PER_SITE: usize = 8;
const MAX_REMEMBERED_SITES: usize = 1_000;
const MAX_CONCURRENT_SITES: usize = 2;

struct State {
    /// Sites already warmed, oldest first.
    warmed: LruCache<String, ()>,
    /// The run each site is being warmed by. A reset forgets it, so that run cannot mark the site warm.
    in_flight: HashMap<String, u64>,
    next_run: u64,
    /// Every running warmup, forgotten ones included, so a reset cannot raise the concurrency.
    active: usize,
}

#[derive(Clone)]
pub(crate) struct Prewarm {
    tiers: Arc<dyn Tiers>,
    state: Arc<Mutex<State>>,
}

impl Prewarm {
    pub fn new(tiers: Arc<dyn Tiers>) -> Self {
        Self {
            tiers,
            state: Arc::new(Mutex::new(State {
                warmed: LruCache::unbounded(),
                in_flight: HashMap::new(),
                next_run: 0,
                active: 0,
            })),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Start warming the site in the background, unless it is warm, running, or two others are running.
    pub fn trigger(&self, did: &str, rkey: &str, manifest: &Arc<Manifest>) {
        let site = site_key(did, rkey);
        let run = {
            let mut state = self.state();
            if state.active >= MAX_CONCURRENT_SITES
                || state.warmed.contains(&site)
                || state.in_flight.contains_key(&site)
            {
                return;
            }
            state.next_run += 1;
            state.active += 1;
            let run = state.next_run;
            state.in_flight.insert(site.clone(), run);
            run
        };
        let (this, manifest) = (self.clone(), manifest.clone());
        tokio::spawn(async move {
            // Releases the slot even if a read panics.
            let _finish = Finish {
                prewarm: &this,
                site: &site,
                run,
            };
            let keys = html_keys(&manifest);
            let (mut warmed, mut failed) = (0, 0);
            for key in &keys {
                // One unreadable body, say one just invalidated, must not abandon the rest.
                match this.tiers.warm_up(key).await {
                    Ok(found) => warmed += usize::from(found),
                    Err(error) => {
                        failed += 1;
                        tracing::debug!(
                            target: "html-prewarm",
                            error = %error,
                            "HTML prewarm skipped {key}"
                        );
                    }
                }
            }
            tracing::debug!(
                target: "html-prewarm",
                scannedKeys = keys.len(),
                warmedHtmlKeys = warmed,
                failedKeys = failed,
                "HTML prewarm finished for {site}"
            );
        });
    }

    pub fn reset(&self, did: &str, rkey: &str) {
        let site = site_key(did, rkey);
        let mut state = self.state();
        state.warmed.pop(&site);
        state.in_flight.remove(&site);
    }

    pub fn reset_all(&self) {
        let mut state = self.state();
        state.warmed.clear();
        state.in_flight.clear();
    }
}

struct Finish<'a> {
    prewarm: &'a Prewarm,
    site: &'a str,
    run: u64,
}

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        let mut state = self.prewarm.state();
        state.active -= 1;
        if state.in_flight.get(self.site) != Some(&self.run) {
            return;
        }
        state.in_flight.remove(self.site);
        if std::thread::panicking() {
            return;
        }
        // Remembered even when no key matched or some failed: requests read those on demand, and scanning
        // the manifest again would not help.
        state.warmed.put(self.site.to_owned(), ());
        while state.warmed.len() > MAX_REMEMBERED_SITES {
            state.warmed.pop_lru();
        }
    }
}

fn html_keys(manifest: &Manifest) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for path in ["index.html", "index.htm"]
        .into_iter()
        .filter(|path| manifest.has(path))
        .chain(manifest.paths())
    {
        if keys.len() >= MAX_KEYS_PER_SITE {
            break;
        }
        let path = path.strip_prefix('/').unwrap_or(path);
        if !is_html_path(path) || is_rewritten_path(&path.to_ascii_lowercase()) {
            continue;
        }
        if let Some(key) = manifest.object(path)
            && seen.insert(key)
        {
            keys.push(key.to_owned());
        }
    }
    keys
}

fn is_html_path(path: &str) -> bool {
    let extension = path.rsplit_once('.').map_or("", |(_, extension)| extension);
    extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FakeTiers, html_site, key_for};
    use serde_json::json;

    async fn idle(prewarm: &Prewarm) {
        while prewarm.state().active > 0 {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn a_large_site_warms_a_bounded_set_starting_with_its_index() {
        let manifest = html_site(&["a", "b", "c", "d", "e", "f", "g", "h", "i", "index"]);
        let keys = html_keys(&manifest);
        assert_eq!(keys.len(), MAX_KEYS_PER_SITE);
        assert_eq!(keys[0], key_for("index"));
    }

    #[tokio::test]
    async fn warms_only_the_manifests_html_once() {
        let paths = [
            "index.html",
            "a/B.HTM",
            "/lead.html",
            "x.css",
            ".rewritten/index.html",
            "y.html.meta",
        ];
        let cids: serde_json::Map<_, _> = paths
            .iter()
            .map(|p| (p.to_string(), json!("bafy")))
            .collect();
        let objects = json!({
            "index.html": key_for("index"), "a/B.HTM": key_for("b"), "lead.html": key_for("lead"),
            "x.css": key_for("x"), ".rewritten/index.html": key_for("r"), "y.html.meta": key_for("m"),
        });
        let site = Arc::new(Manifest::from_json(&cids.into(), &objects));
        let tiers = Arc::new(FakeTiers::default());
        let prewarm = Prewarm::new(tiers.clone());
        prewarm.trigger("d", "s", &site);
        idle(&prewarm).await;
        prewarm.trigger("d", "s", &site);
        idle(&prewarm).await;
        let mut read = tiers.take_reads();
        read.sort();
        assert_eq!(read, [key_for("b"), key_for("index"), key_for("lead")]);

        prewarm.reset("d", "s");
        prewarm.trigger("d", "s", &site);
        idle(&prewarm).await;
        assert_eq!(tiers.take_reads().len(), 3);
    }

    #[tokio::test]
    async fn a_failing_body_neither_stops_nor_repeats_the_warmup() {
        let tiers = Arc::new(FakeTiers::default());
        tiers.fail(&key_for("a"));
        let prewarm = Prewarm::new(tiers.clone());
        let site = Arc::new(html_site(&["a", "b"]));
        prewarm.trigger("d", "s", &site);
        idle(&prewarm).await;
        assert_eq!(tiers.take_reads().len(), 2);
        prewarm.trigger("d", "s", &site);
        assert_eq!(prewarm.state().active, 0);
    }

    #[tokio::test]
    async fn a_reset_run_cannot_mark_the_site_warm_or_free_a_slot_early() {
        let tiers = Arc::new(FakeTiers::default());
        let gate = tiers.hold_reads();
        let prewarm = Prewarm::new(tiers.clone());
        let site = Arc::new(html_site(&["a"]));
        prewarm.trigger("d", "s", &site);
        prewarm.trigger("d", "t", &site);
        prewarm.reset_all();
        prewarm.trigger("d", "u", &site);
        assert_eq!(prewarm.state().active, 2);
        assert!(prewarm.state().in_flight.is_empty());
        drop(gate);
        idle(&prewarm).await;
        assert_eq!(prewarm.state().warmed.len(), 0);
    }

    #[tokio::test]
    async fn remembered_sites_are_bounded() {
        let prewarm = Prewarm::new(Arc::new(FakeTiers::default()));
        let site = Arc::new(html_site(&[]));
        for i in 0..MAX_REMEMBERED_SITES + 5 {
            prewarm.trigger("d", &i.to_string(), &site);
            idle(&prewarm).await;
        }
        let state = prewarm.state();
        assert_eq!(state.warmed.len(), MAX_REMEMBERED_SITES);
        assert!(!state.warmed.contains("d/4") && state.warmed.contains("d/5"));
    }
}

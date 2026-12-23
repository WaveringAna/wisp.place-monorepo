//! One in-memory lookup namespace: TTL, LRU, shared fetches and invalidation fences.

use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::anyhow;
use futures_util::FutureExt;
use lru::LruCache;
use tokio::sync::watch;
use tokio::time::Instant;

/// A failed fetch, shared by every caller that joined it. `downcast_ref` reaches the cause.
pub type SharedError = Arc<anyhow::Error>;

/// What to do with a freshly fetched value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    No,
    /// Keep it for the namespace TTL.
    Default,
    For(Duration),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub entries: usize,
    pub size_bytes: usize,
}

struct Entry<V> {
    value: V,
    stored: Instant,
    ttl: Duration,
    size: usize,
}

impl<V> Entry<V> {
    fn is_expired(&self, now: Instant) -> bool {
        now.duration_since(self.stored) > self.ttl
    }
}

/// A running fetch. It may fill the cache only while it is still the one registered for its key, so
/// removing the registration is the invalidation fence.
type Pending<V> = watch::Receiver<Option<Result<V, SharedError>>>;

struct State<V> {
    entries: LruCache<Box<str>, Entry<V>>,
    pending: HashMap<Box<str>, (u64, Pending<V>)>,
    next_fetch: u64,
    invalidations: u64,
    stats: Stats,
}

impl<V> State<V> {
    fn drop_entry(&mut self, key: &str) {
        if let Some(entry) = self.entries.pop(key) {
            self.stats.size_bytes -= entry.size;
        }
    }

    fn drop_entries(&mut self, mut unwanted: impl FnMut(&str, &Entry<V>) -> bool) {
        let keys: Vec<Box<str>> = self
            .entries
            .iter()
            .filter(|(key, entry)| unwanted(key, entry))
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            self.drop_entry(&key);
        }
    }
}

struct Inner<V> {
    ttl: Duration,
    max_entries: usize,
    max_bytes: usize,
    weigh: fn(&V) -> usize,
    state: Mutex<State<V>>,
}

/// Lookups for one namespace. Clones share the same entries.
///
/// Concurrent misses of a key share one fetch, which runs detached so a caller that goes away does not
/// take the others down with it. Removing a key while its fetch runs lets that fetch answer the callers
/// already waiting, but it can no longer fill the cache.
pub struct LookupCache<V>(Arc<Inner<V>>);

impl<V> Clone for LookupCache<V> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<V: Clone + Send + Sync + 'static> LookupCache<V> {
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        Self::weighted(ttl, max_entries, usize::MAX, |_| 0)
    }

    /// A cache also bounded by the total of `weigh` over its values.
    pub fn weighted(
        ttl: Duration,
        max_entries: usize,
        max_bytes: usize,
        weigh: fn(&V) -> usize,
    ) -> Self {
        Self(Arc::new(Inner {
            ttl,
            max_entries,
            max_bytes,
            weigh,
            state: Mutex::new(State {
                entries: LruCache::unbounded(),
                pending: HashMap::new(),
                next_fetch: 0,
                invalidations: 0,
                stats: Stats::default(),
            }),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State<V>> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn hit(state: &mut State<V>, key: &str) -> Option<V> {
        let now = Instant::now();
        let entry = state.entries.get(key).filter(|e| !e.is_expired(now))?;
        state.stats.hits += 1;
        Some(entry.value.clone())
    }

    fn lookup(state: &mut State<V>, key: &str) -> Option<V> {
        let value = Self::hit(state, key);
        if value.is_none() {
            state.stats.misses += 1;
        }
        value
    }

    /// A miss will go through `get_or_fetch`, which counts it under the fetch lock.
    pub(crate) fn cached(&self, key: &str) -> Option<V> {
        Self::hit(&mut self.state(), key)
    }

    pub fn get(&self, key: &str) -> Option<V> {
        Self::lookup(&mut self.state(), key)
    }

    /// The value for `key` even past its TTL, while no sweep has dropped it. For a fetch that can cheaply
    /// prove an expired value is still current; never serve it unchecked.
    pub fn stale(&self, key: &str) -> Option<V> {
        self.state()
            .entries
            .peek(key)
            .map(|entry| entry.value.clone())
    }

    /// The cached value for `key`, or the result of `fetch`, which is only called on a miss.
    pub async fn get_or_fetch<F, Fut>(&self, key: &str, fetch: F) -> Result<V, SharedError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<(V, Keep)>> + Send + 'static,
    {
        let mut pending = match self.get_or_start(key, fetch) {
            Ok(value) => return Ok(value),
            Err(pending) => pending,
        };
        match pending.wait_for(Option::is_some).await {
            Ok(result) => result.clone().expect("waited for a result"),
            // Only a runtime shutting down drops the fetch without a result.
            Err(_) => Err(Arc::new(anyhow!("lookup fetch was cancelled"))),
        }
    }

    fn get_or_start<F, Fut>(&self, key: &str, fetch: F) -> Result<V, Pending<V>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = anyhow::Result<(V, Keep)>> + Send + 'static,
    {
        let mut state = self.state();
        if let Some(value) = Self::lookup(&mut state, key) {
            return Ok(value);
        }
        if let Some((_, pending)) = state.pending.get(key)
            // An error means its fetch is gone, so it will never have a result.
            && pending.has_changed().is_ok()
        {
            return Err(pending.clone());
        }
        let (sender, pending) = watch::channel(None);
        state.next_fetch += 1;
        let id = state.next_fetch;
        state.pending.insert(key.into(), (id, pending.clone()));
        // `fetch` may use this cache.
        drop(state);

        let fetch = AssertUnwindSafe(fetch()).catch_unwind();
        let (cache, key) = (self.clone(), Box::<str>::from(key));
        tokio::spawn(async move {
            let result = match fetch.await {
                Ok(result) => result.map_err(Arc::new),
                Err(_) => Err(Arc::new(anyhow!("lookup fetch panicked"))),
            };
            cache.settle(&key, id, result.as_ref().ok());
            sender.send_replace(Some(result.map(|(value, _)| value)));
        });
        Err(pending)
    }

    /// Finish fetch `id`, keeping its value unless the key was invalidated meanwhile.
    fn settle(&self, key: &str, id: u64, fetched: Option<&(V, Keep)>) {
        let mut state = self.state();
        if state.pending.get(key).is_none_or(|(owner, _)| *owner != id) {
            return;
        }
        state.pending.remove(key);
        match fetched {
            Some((value, Keep::Default)) => self.store(&mut state, key, value.clone(), self.0.ttl),
            Some((value, Keep::For(ttl))) => self.store(&mut state, key, value.clone(), *ttl),
            Some((_, Keep::No)) | None => {}
        }
    }

    /// Seed a miss with a value read alongside another lookup. Never replace a real
    /// fetch or race an invalidation. Even an unrelated invalidation cancels this
    /// optimization, so there is no per-key history to retain after eviction.
    pub(crate) fn vacancy<'a>(&'a self, key: &'a str) -> Option<impl FnOnce(V) + 'a> {
        let vacant = move |state: &State<V>| {
            !state.pending.contains_key(key)
                && state
                    .entries
                    .peek(key)
                    .is_none_or(|e| e.is_expired(Instant::now()))
        };
        let state = self.state();
        if !vacant(&state) {
            return None;
        }
        let generation = state.invalidations;
        Some(move |value| {
            let mut state = self.state();
            if generation == state.invalidations && vacant(&state) {
                self.store(&mut state, key, value, self.0.ttl);
            }
        })
    }

    /// Set a value directly; a fetch in flight for the key can no longer overwrite it.
    pub fn set(&self, key: &str, value: V) {
        let mut state = self.state();
        state.pending.remove(key);
        self.store(&mut state, key, value, self.0.ttl);
    }

    fn store(&self, state: &mut State<V>, key: &str, value: V, ttl: Duration) {
        let size = (self.0.weigh)(&value);
        // The older value goes even when its replacement is too large to keep.
        state.drop_entry(key);
        if size > self.0.max_bytes || self.0.max_entries == 0 {
            return;
        }
        while state.entries.len() >= self.0.max_entries
            || state.stats.size_bytes + size > self.0.max_bytes
        {
            let Some((_, evicted)) = state.entries.pop_lru() else {
                break;
            };
            state.stats.size_bytes -= evicted.size;
            state.stats.evictions += 1;
        }
        state.stats.size_bytes += size;
        let stored = Instant::now();
        state.entries.put(
            key.into(),
            Entry {
                value,
                stored,
                ttl,
                size,
            },
        );
    }

    pub fn remove(&self, key: &str) {
        let mut state = self.state();
        state.invalidations += 1;
        state.pending.remove(key);
        state.drop_entry(key);
    }

    pub fn remove_prefix(&self, prefix: &str) {
        let mut state = self.state();
        state.invalidations += 1;
        state.pending.retain(|key, _| !key.starts_with(prefix));
        state.drop_entries(|key, _| key.starts_with(prefix));
    }

    pub fn clear(&self) {
        let mut state = self.state();
        state.invalidations += 1;
        state.pending.clear();
        // A fresh map: `LruCache::clear` would keep the table at its largest size.
        state.entries = LruCache::unbounded();
        state.stats.size_bytes = 0;
    }

    /// Release expired entries; reads already refuse them.
    pub fn sweep(&self) {
        let now = Instant::now();
        self.state().drop_entries(|_, entry| entry.is_expired(now));
    }

    pub fn stats(&self) -> Stats {
        let state = self.state();
        Stats {
            entries: state.entries.len(),
            ..state.stats
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::oneshot;

    const TTL: Duration = Duration::from_secs(10);

    fn cache(max_entries: usize) -> LookupCache<u32> {
        LookupCache::new(TTL, max_entries)
    }

    async fn fetch(cache: &LookupCache<u32>, key: &str, value: u32, keep: Keep) -> u32 {
        let fetch = || async move { Ok((value, keep)) };
        cache.get_or_fetch(key, fetch).await.unwrap()
    }

    /// Start a fetch that finishes when told to.
    async fn slow(
        cache: &LookupCache<u32>,
        key: &'static str,
    ) -> (
        oneshot::Sender<u32>,
        tokio::task::JoinHandle<Result<u32, SharedError>>,
    ) {
        let (answer, wait) = oneshot::channel();
        let cache = cache.clone();
        let caller = tokio::spawn(async move {
            let fetch = || async move { Ok((wait.await?, Keep::Default)) };
            cache.get_or_fetch(key, fetch).await
        });
        tokio::task::yield_now().await;
        (answer, caller)
    }

    #[tokio::test(start_paused = true)]
    async fn a_joined_value_cannot_undo_an_invalidation_or_replace_an_independent_fetch() {
        let cache = cache(4);
        let seed = cache.vacancy("site").unwrap();
        cache.remove("site");
        seed(1);
        assert_eq!(cache.get("site"), None);
        let seed = cache.vacancy("site").unwrap();
        cache.clear();
        seed(2);
        assert_eq!(cache.get("site"), None);

        let seed = cache.vacancy("site").unwrap();
        let (send, caller) = slow(&cache, "site").await;
        assert!(cache.vacancy("site").is_none());
        seed(3);
        assert_eq!(cache.get("site"), None);
        send.send(4).unwrap();
        assert_eq!(caller.await.unwrap().unwrap(), 4);
        assert!(cache.vacancy("site").is_none());
        tokio::time::advance(TTL + Duration::from_secs(1)).await;
        let seed = cache.vacancy("site").unwrap();
        cache.set("site", 5);
        seed(6);
        assert_eq!(cache.get("site"), Some(5));
    }

    #[tokio::test(start_paused = true)]
    async fn values_expire_by_their_own_or_the_namespace_ttl() {
        let cache = cache(10);
        fetch(&cache, "default", 1, Keep::Default).await;
        fetch(&cache, "short", 2, Keep::For(Duration::from_secs(1))).await;
        fetch(&cache, "never", 3, Keep::No).await;
        assert_eq!((cache.get("default"), cache.get("never")), (Some(1), None));
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!((cache.get("default"), cache.get("short")), (Some(1), None));
        assert_eq!(cache.stale("short"), Some(2));
        cache.sweep();
        assert_eq!((cache.stale("short"), cache.stats().entries), (None, 1));
        tokio::time::advance(TTL).await;
        assert_eq!(fetch(&cache, "default", 9, Keep::Default).await, 9);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cache_probe_keeps_lru_and_counts_a_refetch_only_once() {
        let cache = cache(2);
        cache.set("a", 1);
        cache.set("b", 2);
        assert_eq!(cache.cached("a"), Some(1));
        cache.set("c", 3);
        assert_eq!(cache.cached("b"), None);
        tokio::time::advance(TTL + Duration::from_secs(1)).await;
        assert_eq!(cache.cached("a"), None);
        assert_eq!(fetch(&cache, "a", 4, Keep::Default).await, 4);
        let stats = cache.stats();
        assert_eq!((stats.hits, stats.misses), (1, 1));
    }

    #[tokio::test]
    async fn the_least_recently_used_entry_goes_first() {
        let cache = cache(2);
        cache.set("a", 1);
        cache.set("b", 2);
        cache.get("a");
        cache.set("c", 3);
        assert_eq!(
            (cache.get("a"), cache.get("b"), cache.get("c")),
            (Some(1), None, Some(3))
        );
        let stats = cache.stats();
        assert_eq!(
            (stats.hits, stats.misses, stats.evictions, stats.entries),
            (3, 1, 1, 2)
        );
    }

    #[tokio::test]
    async fn weight_is_bounded_and_accounted_for() {
        let cache = LookupCache::weighted(TTL, 100, 10, |value: &u32| *value as usize);
        for (key, weight) in [("a", 4), ("b", 4), ("b", 5), ("c", 3)] {
            cache.set(key, weight);
        }
        assert_eq!((cache.get("a"), cache.stats().size_bytes), (None, 8));
        // Too large to keep, but the value it replaces is still gone.
        cache.set("b", 11);
        assert_eq!((cache.get("b"), cache.stats().size_bytes), (None, 3));
        cache.remove("c");
        assert_eq!(cache.stats().size_bytes, 0);
    }

    #[tokio::test]
    async fn concurrent_misses_share_one_fetch_even_if_its_caller_leaves() {
        let cache = cache(10);
        let (answer, first) = slow(&cache, "k").await;
        let joined = tokio::spawn({
            let cache = cache.clone();
            async move { fetch(&cache, "k", 99, Keep::Default).await }
        });
        tokio::task::yield_now().await;
        first.abort();
        answer.send(7).unwrap();
        assert_eq!(joined.await.unwrap(), 7);
        assert_eq!(cache.get("k"), Some(7));
    }

    #[tokio::test]
    async fn a_failed_or_panicked_fetch_is_shared_then_forgotten() {
        let cache = cache(10);
        let calls = AtomicUsize::new(0);
        let failing = || {
            calls.fetch_add(1, Ordering::SeqCst);
            async {
                tokio::task::yield_now().await;
                Err(std::io::Error::other("db down").into())
            }
        };
        let (a, b) = tokio::join!(
            cache.get_or_fetch("k", failing),
            cache.get_or_fetch("k", failing)
        );
        assert!(a.unwrap_err().downcast_ref::<std::io::Error>().is_some() && b.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let panicked = cache
            .get_or_fetch("k", || async { panic!("fetch bug") })
            .await;
        assert!(panicked.is_err());
        assert_eq!(fetch(&cache, "k", 1, Keep::Default).await, 1);
    }

    #[tokio::test]
    async fn an_invalidated_fetch_answers_its_callers_but_cannot_fill_the_cache() {
        type Invalidate = fn(&LookupCache<u32>);
        let ways: [Invalidate; 3] = [
            |c| c.remove("ns:k"),
            |c| c.remove_prefix("ns:"),
            |c| c.clear(),
        ];
        for invalidate in ways {
            let cache = cache(10);
            let (old_answer, old) = slow(&cache, "ns:k").await;
            invalidate(&cache);
            // A miss after the invalidation starts over instead of joining the stale fetch.
            let (new_answer, new) = slow(&cache, "ns:k").await;
            old_answer.send(1).unwrap();
            assert_eq!(old.await.unwrap().unwrap(), 1);
            assert_eq!(cache.get("ns:k"), None);
            new_answer.send(2).unwrap();
            assert_eq!(new.await.unwrap().unwrap(), 2);
            assert_eq!(cache.get("ns:k"), Some(2));
        }
    }

    #[tokio::test]
    async fn a_set_value_outlives_an_older_fetch() {
        let cache = cache(10);
        let (answer, caller) = slow(&cache, "k").await;
        cache.set("k", 5);
        answer.send(1).unwrap();
        caller.await.unwrap().unwrap();
        assert_eq!(cache.get("k"), Some(5));
    }

    #[tokio::test]
    async fn prefixes_match_only_their_own_keys() {
        let cache = cache(10);
        for key in ["a:1:x", "a:1:y", "a:10:x"] {
            cache.set(key, 1);
        }
        let (answer, caller) = slow(&cache, "a:10:slow").await;
        cache.remove_prefix("a:1:");
        answer.send(3).unwrap();
        caller.await.unwrap().unwrap();
        assert_eq!((cache.get("a:1:x"), cache.get("a:10:x")), (None, Some(1)));
        assert_eq!(cache.get("a:10:slow"), Some(3));
    }
}

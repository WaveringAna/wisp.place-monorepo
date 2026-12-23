//! The in-memory tier: a byte- and count-bounded segmented LRU whose entries also expire.
//!
//! The expiry is a safety net. Should an invalidation ever miss, a stale body leaves memory after
//! `HOT_CACHE_TTL` seconds.
use crate::{
    metadata::{Metadata, now_ms},
    stats::{AccessCounters, TierStats},
};
use bytes::Bytes;
use lru::LruCache;
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    hash::{BuildHasher, RandomState},
    num::NonZeroUsize,
    sync::Arc,
    time::{Duration, Instant},
};

struct Entry {
    data: Bytes,
    info: Arc<Metadata>,
    inserted: Instant,
    /// Reads since the last statistics flush.
    hits: u32,
}

struct State {
    entries: LruCache<Arc<str>, Entry>,
    /// A quarter of the cache at most. Scans cannot displace recently reused pages.
    reused: LruCache<Arc<str>, Entry>,
    reused_bytes: u64,
    evictions_since_hit: usize,
    /// Only hints for eviction order. No key or body survives in this history.
    displaced: LruCache<u64, ()>,
    hasher: RandomState,
    /// Insertion order, which with one TTL is expiry order. A replaced or evicted key leaves its
    /// old record behind; `inserted` tells the two apart.
    expiry: VecDeque<(Instant, Arc<str>)>,
    bytes: u64,
    stats: TierStats,
    /// Keys with `hits > 0`, in first-read order.
    touched: Vec<Arc<str>>,
}

pub(crate) struct Hot {
    state: Mutex<State>,
    max_bytes: u64,
    max_items: usize,
    ttl: Duration,
}

impl State {
    fn len(&self) -> usize {
        self.entries.len() + self.reused.len()
    }

    fn peek(&self, key: &str) -> Option<&Entry> {
        self.reused.peek(key).or_else(|| self.entries.peek(key))
    }

    fn peek_mut(&mut self, key: &str) -> Option<&mut Entry> {
        self.reused
            .peek_mut(key)
            .or_else(|| self.entries.peek_mut(key))
    }

    fn remove(&mut self, key: &str) -> bool {
        if let Some(entry) = self.reused.pop(key) {
            self.reused_bytes -= entry.data.len() as u64;
            self.bytes -= entry.data.len() as u64;
        } else if let Some(entry) = self.entries.pop(key) {
            self.bytes -= entry.data.len() as u64;
        } else {
            return false;
        }
        true
    }

    fn evict_oldest(&mut self, incoming: &str) {
        // Repeated misses on just-evicted files signal a working set too large for
        // probation. Reclaim space from old winners, even if the history is too small
        // to catch the cycle after four full turnovers.
        let shifted = self.evictions_since_hit >= 4 * self.len()
            || (self.evictions_since_hit >= self.entries.len()
                && self
                    .displaced
                    .pop(&self.hasher.hash_one(incoming))
                    .is_some());
        let victim = if self.entries.is_empty() || (shifted && !self.reused.is_empty()) {
            self.reused.pop_lru().map(|(_, entry)| {
                self.reused_bytes -= entry.data.len() as u64;
                entry
            })
        } else {
            self.entries.pop_lru().map(|(key, entry)| {
                self.displaced.put(self.hasher.hash_one(&*key), ());
                entry
            })
        };
        if let Some(entry) = victim {
            self.bytes -= entry.data.len() as u64;
            self.stats.evictions += 1;
            self.evictions_since_hit = self.evictions_since_hit.saturating_add(1);
        }
    }

    fn promote(&mut self, key: &str, cache: &Hot) {
        if cache.max_items < 4
            || self
                .entries
                .peek(key)
                .is_none_or(|entry| entry.data.len() as u64 > cache.max_bytes / 4)
        {
            return;
        }
        let (key, entry) = self.entries.pop_entry(key).expect("checked above");
        self.reused_bytes += entry.data.len() as u64;
        self.reused.put(key, entry);
        while self.reused.len() > cache.max_items / 4 || self.reused_bytes > cache.max_bytes / 4 {
            let (key, entry) = self.reused.pop_lru().expect("over budget");
            self.reused_bytes -= entry.data.len() as u64;
            self.entries.put(key, entry);
        }
    }

    /// Release what reads would refuse anyway, so an idle edge does not hold expired bodies.
    fn prune(&mut self, ttl: Duration, now: Instant) {
        while let Some((inserted, key)) = self.expiry.front() {
            let current = self.peek(key).is_some_and(|e| e.inserted == *inserted);
            if current && now.duration_since(*inserted) <= ttl {
                break;
            }
            let (_, key) = self.expiry.pop_front().expect("front exists");
            if current {
                self.remove(&key);
            }
        }
        if self.expiry.len() > 2 * self.len() + 64 {
            let (entries, reused) = (&self.entries, &self.reused);
            self.expiry.retain(|(at, key)| {
                reused
                    .peek(&**key)
                    .or_else(|| entries.peek(&**key))
                    .is_some_and(|e| e.inserted == *at)
            });
        }
    }
}

impl Hot {
    pub fn new(max_bytes: u64, max_items: usize, ttl: Duration) -> Self {
        Self {
            state: Mutex::new(State {
                entries: LruCache::unbounded(),
                reused: LruCache::unbounded(),
                reused_bytes: 0,
                evictions_since_hit: 0,
                displaced: LruCache::new(
                    NonZeroUsize::new((max_items / 4).clamp(1, 1024)).unwrap(),
                ),
                hasher: RandomState::new(),
                expiry: VecDeque::new(),
                bytes: 0,
                stats: TierStats::default(),
                touched: Vec::new(),
            }),
            max_bytes,
            max_items,
            ttl,
        }
    }

    pub fn get(&self, key: &str, access: &AccessCounters) -> Option<(Bytes, Arc<Metadata>)> {
        self.get_at(key, access, Instant::now())
    }

    fn get_at(
        &self,
        key: &str,
        access: &AccessCounters,
        now: Instant,
    ) -> Option<(Bytes, Arc<Metadata>)> {
        let mut state = self.state.lock();
        let state = &mut *state;
        let hit = state.reused.get_key_value_mut(key);
        let promote = hit.is_none();
        let Some((name, entry)) = hit.or_else(|| state.entries.get_key_value_mut(key)) else {
            state.stats.misses += 1;
            return None;
        };
        if now.duration_since(entry.inserted) > self.ttl {
            state.remove(key);
            state.stats.misses += 1;
            return None;
        }
        if entry.hits > 0 {
            entry.hits = entry.hits.saturating_add(1);
        } else if access.reserve() {
            state.touched.push(name.clone());
            entry.hits = 1;
        }
        let (data, info) = (entry.data.clone(), entry.info.clone());
        state.stats.hits += 1;
        state.evictions_since_hit = 0;
        if promote {
            state.promote(key, self);
        }
        Some((data, info))
    }

    fn has_space(&self, state: &State, size: u64) -> bool {
        state.len() < self.max_items && state.bytes + size <= self.max_bytes
    }

    pub fn can_prefetch(&self, key: &str) -> bool {
        let mut state = self.state.lock();
        state.prune(self.ttl, Instant::now());
        self.has_space(&state, 1) && state.peek(key).is_none()
    }

    pub fn contains(&self, key: &str) -> bool {
        self.state
            .lock()
            .peek(key)
            .is_some_and(|e| e.inserted.elapsed() <= self.ttl)
    }

    pub fn set(&self, key: &str, data: Bytes, info: Arc<Metadata>) {
        self.set_at(key, data, info, Instant::now(), false);
    }

    pub fn prefetch(&self, key: &str, data: Bytes, info: Arc<Metadata>) -> bool {
        self.set_at(key, data, info, Instant::now(), true)
    }

    fn set_at(
        &self,
        key: &str,
        data: Bytes,
        info: Arc<Metadata>,
        now: Instant,
        speculative: bool,
    ) -> bool {
        let size = data.len() as u64;
        let mut state = self.state.lock();
        state.prune(self.ttl, now);
        // Demand may have filled the space or won the race while the read was running.
        if speculative && (!self.has_space(&state, size) || state.peek(key).is_some()) {
            return false;
        }
        state.remove(key);
        // One oversized body must not empty the cache; its key simply stays out.
        if size > self.max_bytes || self.max_items == 0 {
            return false;
        }
        while !self.has_space(&state, size) {
            state.evict_oldest(key);
        }
        let key: Arc<str> = key.into();
        state.expiry.push_back((now, key.clone()));
        state.bytes += size;
        state.entries.put(
            key,
            Entry {
                data,
                info,
                inserted: now,
                hits: 0,
            },
        );
        true
    }

    pub fn remove(&self, key: &str) -> bool {
        self.state.lock().remove(key)
    }

    pub fn remove_prefix(&self, prefix: &str) -> u64 {
        let mut state = self.state.lock();
        let doomed: Vec<_> = state
            .entries
            .iter()
            .chain(state.reused.iter())
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, _)| key.clone())
            .collect();
        for key in &doomed {
            state.remove(key);
        }
        doomed.len() as u64
    }

    pub fn clear(&self) {
        let mut state = self.state.lock();
        state.entries.clear();
        state.reused.clear();
        state.displaced.clear();
        state.reused_bytes = 0;
        state.evictions_since_hit = 0;
        state.expiry.clear();
        state.bytes = 0;
    }

    /// Swap in new metadata when the held body is still the one it describes.
    pub fn set_info(&self, key: &str, expected_checksum: &str, info: &Arc<Metadata>) {
        if let Some(entry) = self.state.lock().peek_mut(key)
            && entry.info.checksum == expected_checksum
        {
            entry.info = info.clone();
        }
    }

    /// Drop expired bodies and fold up to `limit` keys' reads into their metadata.
    pub fn maintain(&self, access: &AccessCounters, limit: usize) {
        let mut state = self.state.lock();
        state.prune(self.ttl, Instant::now());
        let batch = limit.min(state.touched.len());
        let touched: Vec<_> = state.touched.drain(..batch).collect();
        let now = now_ms();
        for key in &touched {
            let Some(entry) = state.peek_mut(key).filter(|e| e.hits > 0) else {
                access.release(false);
                continue;
            };
            let mut info = (*entry.info).clone();
            info.access_count += u64::from(std::mem::take(&mut entry.hits));
            info.last_accessed = info.last_accessed.max(now);
            entry.info = Arc::new(info);
            access.release(true);
        }
    }

    pub fn max_items(&self) -> usize {
        self.max_items
    }

    pub fn stats(&self) -> TierStats {
        let mut state = self.state.lock();
        state.prune(self.ttl, Instant::now());
        TierStats {
            bytes: state.bytes,
            items: state.len() as u64,
            ..state.stats
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: Duration = Duration::from_secs(60);

    fn put(hot: &Hot, key: &str, size: usize, now: Instant) {
        hot.set_at(
            key,
            Bytes::from(vec![0; size]),
            Arc::new(Metadata::default()),
            now,
            false,
        );
    }

    #[test]
    fn evicts_the_least_recently_read_by_bytes_and_count() {
        let (hot, access, now) = (
            Hot::new(10, 3, TTL),
            AccessCounters::default(),
            Instant::now(),
        );
        for key in ["a", "b", "c"] {
            put(&hot, key, 3, now);
        }
        hot.get_at("a", &access, now).unwrap();
        put(&hot, "d", 1, now);
        assert!(!hot.contains("b") && hot.contains("a") && hot.contains("c"));
        put(&hot, "e", 9, now);
        assert!(hot.contains("e") && hot.contains("d") && !hot.contains("a"));
        let stats = hot.stats();
        assert_eq!((stats.bytes, stats.items, stats.evictions), (10, 2, 3));
    }

    #[test]
    fn reuse_survives_a_scan_without_renewing_the_ttl() {
        let hot = Hot::new(80, 8, TTL);
        let (access, start) = (AccessCounters::default(), Instant::now());
        for key in ["a", "b", "c"] {
            put(&hot, key, 10, start);
            hot.get_at(key, &access, start).unwrap();
        }
        let later = start + TTL / 2;
        for k in 0..16 {
            put(&hot, &format!("once/{k}"), 10, later);
        }
        assert!(!hot.contains("a"));
        for key in ["b", "c"] {
            assert!(hot.get_at(key, &access, later).is_some());
        }
        assert_eq!((hot.stats().items, hot.stats().bytes), (8, 80));
        hot.maintain(&access, 10);
        assert_eq!(access.stats().pending_keys, 0);
        assert!(
            hot.get_at("b", &access, start + TTL + Duration::from_secs(1))
                .is_none()
        );
        assert_eq!(hot.remove_prefix("c"), 1);
        assert_eq!(hot.stats().bytes, 60);
    }

    #[test]
    fn segment_budgets_and_accounting_survive_rewrites_and_shifts() {
        let hot = Hot::new(100, 12, TTL);
        let (access, now) = (AccessCounters::default(), Instant::now());
        for key in ["old/a", "old/b", "old/c"] {
            put(&hot, key, 12, now);
            hot.get_at(key, &access, now).unwrap();
        }
        assert_eq!(hot.state.lock().reused_bytes, 24);
        put(&hot, "old/b", 4, now);
        assert_eq!(hot.state.lock().reused_bytes, 12);
        assert_eq!(hot.stats().bytes, 28);
        // The new working set fits in the whole cache but not beside the old protected key.
        for i in 0..100 {
            let key = format!("new/{}", i % 10);
            if hot.get_at(&key, &access, now).is_none() {
                put(&hot, &key, 10, now);
            }
        }
        assert!((0..10).all(|k| hot.contains(&format!("new/{k}"))));
        assert_eq!((hot.stats().items, hot.stats().bytes), (10, 100));
        hot.clear();
        assert_eq!(hot.state.lock().reused_bytes, 0);
        assert_eq!(hot.stats().items, 0);
    }

    #[test]
    fn a_nearly_full_new_working_set_displaces_previous_winners() {
        let hot = Hot::new(32, 32, TTL);
        let (access, now) = (AccessCounters::default(), Instant::now());
        for phase in 0..3 {
            let mut misses = 0;
            for i in 0..30 * 5 {
                let key = format!("{phase}/{}", i % 30);
                if hot.get_at(&key, &access, now).is_none() {
                    misses += 1;
                    put(&hot, &key, 1, now);
                }
            }
            // One pass for the new keys and at most the protected quarter again.
            assert!(misses <= 38, "phase {phase}: {misses} misses");
            assert!(hot.state.lock().displaced.len() <= 8);
        }
    }

    #[test]
    fn an_oversized_body_replaces_nothing_but_its_own_key() {
        let (hot, now) = (Hot::new(10, 10, TTL), Instant::now());
        put(&hot, "a", 4, now);
        put(&hot, "b", 4, now);
        put(&hot, "a", 11, now);
        assert!(!hot.contains("a") && hot.contains("b"));
        assert_eq!(hot.stats().bytes, 4);
    }

    #[test]
    fn expired_entries_miss_and_are_released_by_the_next_write() {
        let (hot, access, start) = (
            Hot::new(1 << 20, 10, TTL),
            AccessCounters::default(),
            Instant::now(),
        );
        put(&hot, "old", 1024, start);
        put(&hot, "read", 1024, start);
        let later = start + TTL + Duration::from_millis(1);
        assert!(hot.get_at("read", &access, start + TTL).is_some());
        assert!(hot.get_at("read", &access, later).is_none());
        put(&hot, "fresh", 8, later);
        let state = hot.state.lock();
        assert_eq!(
            (state.entries.len(), state.bytes, state.expiry.len()),
            (1, 8, 1)
        );
    }

    #[test]
    fn rewriting_a_key_restarts_its_clock_and_stays_bounded() {
        let (hot, start) = (Hot::new(1 << 20, 10, TTL), Instant::now());
        for step in 0..1_000 {
            put(&hot, "same", 1, start + Duration::from_millis(step));
        }
        assert!(hot.state.lock().expiry.len() <= 67);
        put(&hot, "other", 1, start + TTL + Duration::from_millis(500));
        assert!(hot.state.lock().entries.contains("same"));
    }

    #[test]
    fn prefix_removal_and_clear_keep_the_byte_count() {
        let (hot, now) = (Hot::new(100, 10, TTL), Instant::now());
        for key in ["did/site/a", "did/site/b", "did/site2/a"] {
            put(&hot, key, 5, now);
        }
        assert_eq!(hot.remove_prefix("did/site/"), 2);
        assert_eq!(hot.stats().bytes, 5);
        hot.clear();
        assert_eq!((hot.stats().bytes, hot.stats().items), (0, 0));
    }

    #[test]
    fn reads_are_folded_into_metadata_once_per_flush() {
        let (hot, access, now) = (
            Hot::new(100, 10, TTL),
            AccessCounters::with_limit(1),
            Instant::now(),
        );
        put(&hot, "a", 1, now);
        put(&hot, "b", 1, now);
        for _ in 0..3 {
            hot.get_at("a", &access, now);
        }
        hot.get_at("b", &access, now);
        assert_eq!(
            (access.stats().pending_keys, access.stats().dropped_reads),
            (1, 1)
        );
        hot.maintain(&access, 1_000);
        assert_eq!(
            (access.stats().pending_keys, access.stats().flushed_keys),
            (0, 1)
        );
        assert_eq!(hot.get_at("a", &access, now).unwrap().1.access_count, 3);
    }
}

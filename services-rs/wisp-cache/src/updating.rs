//! Which sites the firehose service is downloading right now.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use lru::LruCache;
use tokio::time::Instant;

use crate::message::StreamId;

/// How long a marker lives without its update finishing: the firehose service must have died.
const TTL: Duration = Duration::from_secs(10 * 60);

struct Marker {
    since: Instant,
    token: Option<String>,
    stream_id: Option<StreamId>,
}

/// Both maps are only ever inserted into and peeked at, so their order is insertion order and expired
/// entries are always at the old end.
struct State {
    updating: LruCache<String, Marker>,
    /// The newest finished update or delete per site, so an older `updating` replayed after it is ignored.
    finished: LruCache<String, (Instant, StreamId)>,
}

pub(crate) struct UpdatingSites {
    max: usize,
    state: Mutex<State>,
    /// `state.updating.len()`, so requests skip the lock while nothing updates.
    count: AtomicUsize,
}

pub(crate) fn site_key(did: &str, rkey: &str) -> String {
    format!("{did}/{rkey}")
}

impl UpdatingSites {
    pub fn new(max: usize) -> Self {
        Self {
            max,
            state: Mutex::new(State {
                updating: LruCache::unbounded(),
                finished: LruCache::unbounded(),
            }),
            count: AtomicUsize::new(0),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn update_count(&self, state: &State) {
        self.count.store(state.updating.len(), Ordering::Release);
    }

    pub fn contains(&self, did: &str, rkey: &str) -> bool {
        if self.count.load(Ordering::Acquire) == 0 {
            return false;
        }
        self.state()
            .updating
            .peek(&site_key(did, rkey))
            .is_some_and(|marker| marker.since.elapsed() <= TTL)
    }

    /// Mark a site as updating, unless a later update of it already finished. Returns whether it was marked.
    pub fn begin(
        &self,
        did: &str,
        rkey: &str,
        token: Option<String>,
        stream_id: Option<StreamId>,
    ) -> bool {
        let key = site_key(did, rkey);
        let now = Instant::now();
        let mut state = self.state();
        prune(&mut state.finished, now, |(at, _)| *at);
        if let (Some(started), Some((_, finished))) = (stream_id, state.finished.peek(&key))
            && *finished >= started
        {
            return false;
        }
        prune(&mut state.updating, now, |marker| marker.since);
        state.updating.pop(&key);
        let marker = Marker {
            since: now,
            token,
            stream_id,
        };
        state.updating.put(key, marker);
        while state.updating.len() > self.max {
            state.updating.pop_lru();
        }
        self.update_count(&state);
        true
    }

    /// Record a finished update and clear the marker it belongs to.
    pub fn finish(&self, did: &str, rkey: &str, token: Option<&str>, stream_id: Option<StreamId>) {
        let key = site_key(did, rkey);
        let now = Instant::now();
        let mut state = self.state();
        // Checked again under this lock: a newer update may have begun during the purge.
        if state
            .updating
            .peek(&key)
            .is_some_and(|marker| marker.is_finished_by(token, stream_id))
        {
            state.updating.pop(&key);
            self.update_count(&state);
        }
        let Some(stream_id) = stream_id else { return };
        prune(&mut state.finished, now, |(at, _)| *at);
        if state
            .finished
            .peek(&key)
            .is_some_and(|(_, newest)| stream_id < *newest)
        {
            return;
        }
        state.finished.pop(&key);
        state.finished.put(key, (now, stream_id));
        while state.finished.len() > self.max {
            state.finished.pop_lru();
        }
    }

    pub fn clear(&self) {
        let mut state = self.state();
        state.updating.clear();
        state.finished.clear();
        self.update_count(&state);
    }
}

impl Marker {
    fn is_finished_by(&self, token: Option<&str>, stream_id: Option<StreamId>) -> bool {
        match (self.stream_id, stream_id) {
            // Stream IDs decide when both have one, whatever the tokens say.
            (Some(started), Some(finished)) => finished >= started,
            _ => match (token, self.token.as_deref()) {
                (Some(token), Some(own)) => token.is_empty() || own.is_empty() || token == own,
                _ => true,
            },
        }
    }
}

fn prune<V>(entries: &mut LruCache<String, V>, now: Instant, since: impl Fn(&V) -> Instant) {
    while entries
        .peek_lru()
        .is_some_and(|(_, value)| now.duration_since(since(value)) > TTL)
    {
        entries.pop_lru();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: &str = "did:plc:a";

    fn begin(sites: &UpdatingSites, rkey: &str, token: Option<&str>, id: Option<u64>) -> bool {
        sites.begin(D, rkey, token.map(Into::into), id.map(|n| StreamId(n, 0)))
    }

    fn finish(sites: &UpdatingSites, token: Option<&str>, id: Option<u64>) -> bool {
        sites.finish(D, "s", token, id.map(|n| StreamId(n, 0)));
        !sites.contains(D, "s")
    }

    #[tokio::test]
    async fn stream_ids_decide_before_tokens() {
        for (start, end, clears) in [
            ((None, None), (None, None), true),
            ((Some("new"), None), (Some("old"), None), false),
            ((Some("a"), None), (Some("a"), None), true),
            ((Some("a"), None), (None, None), true),
            ((Some("a"), Some(5)), (Some("b"), Some(6)), true),
            ((Some("a"), Some(5)), (Some("a"), Some(5)), true),
            ((Some("a"), Some(5)), (Some("a"), Some(4)), false),
            // Only the start has an ID: tokens decide.
            ((Some("a"), Some(5)), (Some("a"), None), true),
            ((Some("a"), Some(5)), (Some("b"), None), false),
        ] {
            let sites = UpdatingSites::new(10);
            assert!(begin(&sites, "s", start.0, start.1));
            assert!(sites.contains(D, "s"));
            assert_eq!(finish(&sites, end.0, end.1), clears, "{start:?} {end:?}");
        }
    }

    #[tokio::test]
    async fn a_replayed_start_older_than_the_finish_is_ignored() {
        let sites = UpdatingSites::new(10);
        finish(&sites, None, Some(8));
        // An older finish must not lower the mark.
        finish(&sites, None, Some(3));
        assert!(!begin(&sites, "s", None, Some(7)));
        assert!(!begin(&sites, "s", None, Some(8)));
        assert!(begin(&sites, "s", None, Some(9)));
    }

    #[tokio::test(start_paused = true)]
    async fn markers_expire_and_are_capped() {
        let sites = UpdatingSites::new(2);
        begin(&sites, "old", None, None);
        tokio::time::advance(TTL + Duration::from_secs(1)).await;
        assert!(!sites.contains(D, "old"));
        begin(&sites, "a", None, None);
        assert_eq!(sites.count.load(Ordering::Relaxed), 1);
        begin(&sites, "b", None, None);
        // Marking again makes it the newest, so `b` is the one evicted.
        begin(&sites, "a", None, None);
        begin(&sites, "c", None, None);
        assert!(sites.contains(D, "a") && sites.contains(D, "c") && !sites.contains(D, "b"));
        sites.clear();
        assert!(!sites.contains(D, "a"));
    }
}

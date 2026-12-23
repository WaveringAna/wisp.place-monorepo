//! Ordering between reads that fill the cache and writes or invalidations that empty it.
//!
//! A read notes a [`Stamp`] before it touches a lower tier. Its bytes may enter an upper tier only
//! while that stamp is current: no write to the key, and no invalidation covering it, began since.
use parking_lot::Mutex;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
};

/// Invalidations remembered. A read older than all of them is treated as covered.
const REMEMBERED: usize = 256;

#[derive(Clone, Copy)]
pub(crate) struct Stamp {
    generation: u64,
    sequence: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Scope {
    Key(String),
    /// The empty prefix covers everything.
    Prefix(String),
}

impl Scope {
    fn covers(&self, key: &str) -> bool {
        match self {
            Self::Key(exact) => exact == key,
            Self::Prefix(prefix) => key.starts_with(&**prefix),
        }
    }
}

#[derive(Default)]
struct Log {
    sequence: u64,
    recent: VecDeque<Scope>,
}

/// The write order of one key.
#[derive(Default)]
pub(crate) struct Fence {
    generation: AtomicU64,
    /// Held while the key changes in any tier.
    pub turn: tokio::sync::Mutex<()>,
}

#[derive(Default)]
pub(crate) struct Fences {
    keys: Mutex<HashMap<Arc<str>, Arc<Fence>>>,
    log: Mutex<Log>,
}

/// Keeps a key's fence alive; idle keys hold no state.
pub(crate) struct Hold {
    fences: Arc<Fences>,
    pub key: Arc<str>,
    pub fence: Arc<Fence>,
}

impl Fences {
    pub fn hold(self: &Arc<Self>, key: &str) -> Hold {
        let mut keys = self.keys.lock();
        let (key, fence) = match keys.get_key_value(key) {
            Some((key, fence)) => (key.clone(), fence.clone()),
            None => {
                let (key, fence) = (Arc::<str>::from(key), Arc::<Fence>::default());
                keys.insert(key.clone(), fence.clone());
                (key, fence)
            }
        };
        Hold {
            fences: self.clone(),
            key,
            fence,
        }
    }

    fn record(&self, scope: Scope) {
        let mut log = self.log.lock();
        log.sequence += 1;
        log.recent.push_back(scope);
        if log.recent.len() > REMEMBERED {
            log.recent.pop_front();
        }
    }

    /// Refuse reads already under way, and on drop those that began meanwhile.
    pub fn invalidate(self: &Arc<Self>, scope: Scope) -> impl Drop + use<> {
        self.record(scope.clone());
        Finally(Some({
            let fences = self.clone();
            move || fences.record(scope)
        }))
    }

    fn covered_since(&self, key: &str, sequence: u64) -> bool {
        let log = self.log.lock();
        let newer = (log.sequence - sequence) as usize;
        newer > log.recent.len()
            || log
                .recent
                .iter()
                .rev()
                .take(newer)
                .any(|scope| scope.covers(key))
    }
}

struct Finally<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for Finally<F> {
    fn drop(&mut self) {
        if let Some(run) = self.0.take() {
            run();
        }
    }
}

impl Hold {
    pub fn stamp(&self) -> Stamp {
        Stamp {
            generation: self.fence.generation.load(SeqCst),
            sequence: self.fences.log.lock().sequence,
        }
    }

    pub fn is_current(&self, stamp: Stamp) -> bool {
        self.fence.generation.load(SeqCst) == stamp.generation
            && !self.fences.covered_since(&self.key, stamp.sequence)
    }

    /// Mark a write to the key: reads already under way are refused, and on drop those that began
    /// while it ran.
    pub fn write(&self) -> impl Drop + use<> {
        self.fence.generation.fetch_add(1, SeqCst);
        let fence = self.fence.clone();
        Finally(Some(move || {
            fence.generation.fetch_add(1, SeqCst);
        }))
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut keys = self.fences.keys.lock();
        // The map's reference and this one: new holds are only taken under the lock.
        if Arc::strong_count(&self.fence) == 2 {
            keys.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stamp_survives_only_unrelated_changes() {
        let fences = Arc::new(Fences::default());
        let hold = fences.hold("did/site/a");
        let before = hold.stamp();
        drop(fences.invalidate(Scope::Key("did/site/b".into())));
        drop(fences.invalidate(Scope::Prefix("did/other/".into())));
        assert!(hold.is_current(before));

        let running = fences.invalidate(Scope::Prefix("did/site/".into()));
        assert!(!hold.is_current(before));
        let during = hold.stamp();
        assert!(hold.is_current(during));
        drop(running);
        assert!(!hold.is_current(during), "began while the invalidation ran");
        assert!(hold.is_current(hold.stamp()));
    }

    #[test]
    fn writes_refuse_reads_from_before_and_during() {
        let fences = Arc::new(Fences::default());
        let (hold, other) = (fences.hold("a"), fences.hold("b"));
        let (before, elsewhere) = (hold.stamp(), other.stamp());
        let writing = hold.write();
        let during = hold.stamp();
        drop(writing);
        assert!(!hold.is_current(before) && !hold.is_current(during));
        assert!(hold.is_current(hold.stamp()) && other.is_current(elsewhere));
    }

    #[test]
    fn a_read_older_than_the_log_is_refused_and_idle_keys_are_forgotten() {
        let fences = Arc::new(Fences::default());
        let (first, second) = (fences.hold("k"), fences.hold("k"));
        let old = first.stamp();
        for _ in 0..REMEMBERED {
            fences.record(Scope::Key("x".into()));
        }
        assert!(first.is_current(old));
        fences.record(Scope::Key("x".into()));
        assert!(!first.is_current(old));
        drop(first);
        assert_eq!(fences.keys.lock().len(), 1);
        drop(second);
        assert!(fences.keys.lock().is_empty());
        assert_eq!(fences.log.lock().recent.len(), REMEMBERED);
    }
}

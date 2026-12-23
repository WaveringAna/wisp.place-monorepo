//! Follows an AT Protocol relay for `place.wisp.*` changes.
//!
//! A sequence becomes the cursor only after all site work up to it completed or
//! was handed over durably, so reconnects and restarts deliver every change at
//! least once.

mod budget;
mod cursor;
mod engine;
#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod fixture;
mod frame;
mod ingest;
#[cfg(test)]
mod ingest_tests;
mod progress;
mod scheduler;
mod seek;
mod socket;
#[cfg(test)]
mod test_relay;
mod verify;

use std::{future::Future, sync::Arc, time::Duration};

use futures_util::future::BoxFuture;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

pub use engine::Lifecycle;
pub use ingest::KeyResolver;
pub use progress::{RelayLabel, ReplayStatus};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SourceMode {
    #[default]
    Relay,
    /// A local PDS, silent between deploys: liveness is checked with pings.
    DevPds,
}

/// Validated configuration.
#[derive(Clone, Debug)]
pub struct Options {
    pub source_mode: SourceMode,
    pub service: String,
    pub secondary: Option<String>,
    /// Sites worked on at once.
    pub max_concurrency: usize,
    /// Relay sequences accepted and not yet complete.
    pub max_pending_events: usize,
    pub drain_grace: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Create,
    Update,
    Delete,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }
}

/// One operation on a `place.wisp.fs` or `place.wisp.settings` record.
#[derive(Clone, Debug, PartialEq)]
pub struct Commit {
    pub did: String,
    pub collection: String,
    pub rkey: String,
    pub rev: String,
    /// `None` for deletions and unverified operations.
    pub cid: Option<String>,
    pub action: Action,
    /// The record as lexicon JSON, `None` whenever `cid` is.
    pub record: Option<Value>,
    pub seq: u64,
    pub time: Option<String>,
    /// A missing key, failed lookup or failed proof leaves only a hint. Read the
    /// authoritative record from the PDS instead of applying this operation.
    pub unverified: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// The work was durably queued for revalidation, which proves that
    /// recovery works again.
    DurableHandoff,
}

pub trait Handler: Send + Sync + 'static {
    /// Called when the commit is accepted; the future is polled when its site's
    /// turn comes. An error replays the commit from the relay. `stop` is
    /// cancelled when intake stops, but the future is always run to its end.
    fn handle(
        &self,
        commit: Commit,
        stop: CancellationToken,
    ) -> BoxFuture<'static, anyhow::Result<Outcome>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorRead {
    Found(u64),
    /// Confirmed absent, unlike `Unavailable`.
    Missing,
    Unavailable,
}

/// Durable checkpoints by relay.
pub trait CursorStore: Send + Sync + 'static {
    fn read(&self, service: String) -> BoxFuture<'static, CursorRead>;
    fn save(&self, service: String, cursor: u64) -> BoxFuture<'static, bool>;
}

/// Told that this worker can no longer make progress on its own.
pub type FailureCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrainResult {
    /// The grace period ended with work or the relay connection still going.
    pub forced: bool,
    pub remaining_work: usize,
    pub active_handlers: usize,
    pub pending_cursor_events: usize,
    pub replay_required: bool,
    /// The relay `cursor` belongs to.
    pub service: String,
    pub cursor: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Health {
    pub connected: bool,
    pub last_event_time: i64,
    pub time_since_last_event: i64,
    pub queue_size: usize,
    pub active_handlers: usize,
    pub pending_cursor_events: usize,
    pub lifecycle: Lifecycle,
    pub draining: bool,
    pub consecutive_failures: u32,
    pub healthy: bool,
    pub ready: bool,
    pub replay: Replay,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Replay {
    pub status: ReplayStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay_age_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_source_event_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_accepted_sequence: Option<u64>,
    pub relay: RelayLabel,
    pub invalid_timestamps: u64,
}

/// The ingest worker. Clones share it.
#[derive(Clone)]
pub struct Relay(Arc<engine::Engine>);

impl Relay {
    pub fn new(
        options: Options,
        keys: impl KeyResolver,
        handler: Arc<dyn Handler>,
        cursors: Arc<dyn CursorStore>,
    ) -> Self {
        let tuning = engine::Tuning::new(options.source_mode);
        Self(engine::Engine::new(
            options,
            tuning,
            Arc::new(keys),
            handler,
            cursors,
        ))
    }

    /// Start following the primary relay after `cursor`, or from its live head.
    /// While an earlier stop is still draining, the start waits for it, and is
    /// dropped if that drain was forced or another stop follows. Needs a Tokio
    /// runtime.
    pub fn start(&self, cursor: Option<u64>, on_failure: FailureCallback) {
        self.0.start(cursor, on_failure);
    }

    /// Stop intake before returning, then wait for all accepted work, by
    /// default for `Options::drain_grace`. Further calls share the result.
    pub fn stop_and_drain(
        &self,
        grace: Option<Duration>,
    ) -> impl Future<Output = DrainResult> + Send + 'static {
        self.0.stop_and_drain(grace)
    }

    /// The active relay and the cursor to save for it. Two separate reads could
    /// straddle a failover and file one relay's cursor under the other.
    pub fn checkpoint(&self) -> Option<(String, u64)> {
        self.0.checkpoint()
    }

    pub fn active_service(&self) -> String {
        self.0.active_service()
    }

    pub fn current_seq(&self) -> Option<u64> {
        self.checkpoint().map(|(_, cursor)| cursor)
    }

    pub fn health(&self) -> Health {
        self.0.health()
    }
}

/// A stable identifier of a relay for stored keys and labels, without anything
/// secret its URL may hold.
pub fn relay_fingerprint(service: &str) -> String {
    let normalized = url::Url::parse(service).map_or_else(
        |_| "invalid-relay".to_owned(),
        |url| {
            let port = url.port().map(|port| port.to_string());
            format!(
                "{}://{}:{}{}",
                url.scheme(),
                url.host_str().unwrap_or_default().to_lowercase(),
                port.as_deref().unwrap_or("default"),
                url.path()
            )
        },
    );
    Sha256::digest(normalized)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_match_the_typescript_service() {
        // createHash('sha256').update('wss://bsky.network:default/')
        for service in [
            "wss://bsky.network",
            "wss://bsky.network/",
            "wss://BSKY.network:443",
            "wss://user:secret@bsky.network/?x=1",
        ] {
            assert_eq!(relay_fingerprint(service), FINGERPRINT, "{service}");
        }
        let distinct = ["ws://bsky.network", "wss://bsky.network/a", "nonsense"];
        for service in distinct {
            assert_ne!(relay_fingerprint(service), FINGERPRINT, "{service}");
        }
        assert_eq!(
            relay_fingerprint("nonsense"),
            relay_fingerprint("also nonsense")
        );
    }

    const FINGERPRINT: &str = "529f934a5022ad5e15d35c2e5e06041abc6997279fc1938c97448ff2f11d6fbd";
}

//! Applies firehose commits to the site projection.
//!
//! Work that cannot be applied is handed to the durable revalidation stream. Only when that is
//! impossible does an event fail, which makes the relay replay it.

use std::{future::Future, time::Duration};

use anyhow::{Result, bail, ensure};
use futures_util::{FutureExt, future::BoxFuture};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use wisp_at::{Aborted, Resources};
use wisp_relay::{Action, Commit, Handler, Outcome};
use wisp_repair::{
    EnqueueResult, Queue, SETTINGS_DELETE_FAILURE_REASON, SETTINGS_UPDATE_FAILURE_REASON,
    SITE_CREATE_FAILURE_REASON, SITE_DELETE_TOMBSTONE_REASON, SITE_UPDATE_FAILURE_REASON,
    WorkerConfig,
};
use wisp_writer::{UpdateOptions, Writer};
use wispplace_core::constants::{FS_COLLECTION, SETTINGS_COLLECTION};

use crate::error_kind;

/// Settings records are small, so one event may not hold a site lock across two long requests.
const MAX_SETTINGS_DEADLINE: Duration = Duration::from_secs(30);
const MAX_SETTINGS_TRANSFER_BYTES: u64 = 1024 * 1024;

/// How long one event may work on a site before the revalidation stream takes over.
///
/// The relay's cursor waits for the oldest unfinished event. The whole network's events pile up
/// behind it, and once they fill the bounded queue nobody's sites are published.
const SITE_DEADLINE: Duration = Duration::from_secs(15);

const CAPACITY_RETRY_BASE: Duration = Duration::from_millis(250);
const CAPACITY_RETRY_MAX: Duration = Duration::from_secs(5);

/// What applying an event does to a site.
pub trait Sites: Clone + Send + Sync + 'static {
    fn update_site(
        &self,
        commit: &Commit,
        resources: &Resources,
    ) -> impl Future<Output = Result<()>> + Send;
    fn delete_site(
        &self,
        did: &str,
        rkey: &str,
        resources: &Resources,
    ) -> impl Future<Output = Result<()>> + Send;
    fn reconcile_settings(
        &self,
        did: &str,
        rkey: &str,
        resources: &Resources,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Records a reconciled repo revision, which clears an older quarantine fence.
    fn record_reconciliation(
        &self,
        did: &str,
        rkey: &str,
        rev: &str,
    ) -> impl Future<Output = bool> + Send;
    fn enqueue_revalidation(
        &self,
        did: &str,
        rkey: &str,
        reason: &str,
        source_version: &str,
    ) -> impl Future<Output = EnqueueResult> + Send;
}

#[derive(Clone)]
pub struct LiveSites {
    pub writer: Writer,
    pub queue: Queue,
}

impl Sites for LiveSites {
    async fn update_site(&self, commit: &Commit, resources: &Resources) -> Result<()> {
        let options = UpdateOptions {
            serve_previous: commit.action == Action::Update,
            resources: Some(resources.clone()),
            ..UpdateOptions::default()
        };
        self.writer
            .update_site(&commit.did, &commit.rkey, options)
            .await
    }

    async fn delete_site(&self, did: &str, rkey: &str, resources: &Resources) -> Result<()> {
        self.writer
            .delete_site(did, rkey, Some(resources.clone()))
            .await
    }

    async fn reconcile_settings(&self, did: &str, rkey: &str, resources: &Resources) -> Result<()> {
        self.writer
            .update_settings(did, rkey, Some(resources.clone()))
            .await
    }

    async fn record_reconciliation(&self, did: &str, rkey: &str, rev: &str) -> bool {
        self.queue.record_site_reconciliation(did, rkey, rev).await
    }

    async fn enqueue_revalidation(
        &self,
        did: &str,
        rkey: &str,
        reason: &str,
        source_version: &str,
    ) -> EnqueueResult {
        self.queue
            .enqueue_site_revalidation(did, rkey, reason, source_version)
            .await
    }
}

pub struct Events<S> {
    sites: S,
    settings_deadline: Duration,
    settings_transfer_bytes: u64,
}

impl<S: Sites> Events<S> {
    pub fn new(sites: S, worker: &WorkerConfig) -> Self {
        Self {
            sites,
            settings_deadline: worker.deadline.min(MAX_SETTINGS_DEADLINE),
            settings_transfer_bytes: worker
                .transfer_budget_bytes
                .min(MAX_SETTINGS_TRANSFER_BYTES),
        }
    }
}

/// The revalidation that recovers this operation, or `None` for collections that are not ours.
fn recovery_reason(commit: &Commit) -> Option<&'static str> {
    match (commit.collection.as_str(), commit.action) {
        (FS_COLLECTION, Action::Delete) => Some(SITE_DELETE_TOMBSTONE_REASON),
        (FS_COLLECTION, Action::Create) => Some(SITE_CREATE_FAILURE_REASON),
        (FS_COLLECTION, Action::Update) => Some(SITE_UPDATE_FAILURE_REASON),
        (SETTINGS_COLLECTION, Action::Delete) => Some(SETTINGS_DELETE_FAILURE_REASON),
        (SETTINGS_COLLECTION, _) => Some(SETTINGS_UPDATE_FAILURE_REASON),
        _ => None,
    }
}

impl<S: Sites> Handler for Events<S> {
    fn handle(
        &self,
        commit: Commit,
        lifecycle: CancellationToken,
    ) -> BoxFuture<'static, Result<Outcome>> {
        let Some(reason) = recovery_reason(&commit) else {
            return async { Ok(Outcome::Done) }.boxed();
        };
        let sites = self.sites.clone();
        if commit.unverified {
            // Its record is unknown: re-read the site from the PDS rather than apply the op.
            return async move {
                require_revalidation(&sites, &commit, reason, "", &lifecycle).await
            }
            .boxed();
        }
        if commit.collection == FS_COLLECTION {
            info!(
                did = commit.did,
                rkey = commit.rkey,
                event = commit.action.as_str(),
                "[place.wisp.fs] Received event"
            );
            return process_site(sites, commit, reason, lifecycle).boxed();
        }
        // Created here, at dispatch, so time spent queued counts against the deadline.
        let resources = Resources::new(
            Some(self.settings_deadline),
            Some(self.settings_transfer_bytes),
            Some(&lifecycle),
        );
        process_settings(sites, commit, reason, resources, lifecycle).boxed()
    }
}

/// The record in a commit is only a hint: the writer reads the current one under the site lock,
/// so a delayed event cannot overwrite a newer one.
async fn process_site<S: Sites>(
    sites: S,
    commit: Commit,
    recovery: &'static str,
    lifecycle: CancellationToken,
) -> Result<Outcome> {
    let Commit { did, rkey, rev, .. } = &commit;
    let event = commit.action.as_str();
    // Created when the work starts, so a burst of events is not handed over untried. A large valid
    // publication is not cut short for good: revalidation reuses what is stored and has no deadline.
    let resources = Resources::new(Some(SITE_DEADLINE), None, Some(&lifecycle));
    debug!(did, rkey, event, "[place.wisp.fs] Processing event");
    let applied = async {
        resources.check()?;
        match commit.action {
            Action::Delete => sites.delete_site(did, rkey, &resources).await?,
            _ => sites.update_site(&commit, &resources).await?,
        }
        resources.check()?;
        // The monotonic revision keeps a replay of this event from clearing a later fence.
        ensure!(
            sites.record_reconciliation(did, rkey, rev).await,
            "Successful site reconciliation could not be recorded"
        );
        Ok(())
    };
    let outcome = match applied.await {
        Ok(()) => Outcome::Done,
        Err(error) => {
            if resources.check() == Err(Aborted::Deadline) {
                info!(
                    did,
                    rkey, event, "[place.wisp.fs] Site is slow; revalidation takes over"
                );
            } else {
                error!(
                    did,
                    rkey,
                    event,
                    errorKind = %error_kind(&error),
                    "[place.wisp.fs] Error handling event"
                );
            }
            require_revalidation(&sites, &commit, recovery, rev, &lifecycle).await?
        }
    };
    debug!(did, rkey, event, "[place.wisp.fs] Completed event");
    Ok(outcome)
}

async fn process_settings<S: Sites>(
    sites: S,
    commit: Commit,
    recovery: &'static str,
    resources: Resources,
    lifecycle: CancellationToken,
) -> Result<Outcome> {
    let Commit { did, rkey, .. } = &commit;
    let is_valid = commit.action == Action::Delete
        || commit
            .record
            .as_ref()
            .is_some_and(|record| wisp_at::record::validate_settings(record).is_ok());
    if is_valid {
        match sites.reconcile_settings(did, rkey, &resources).await {
            Ok(()) => return Ok(Outcome::Done),
            Err(error) => error!(
                did,
                rkey,
                event = commit.action.as_str(),
                errorKind = %error_kind(&error),
                "[place.wisp.settings] Error handling event"
            ),
        }
    } else {
        warn!(
            did,
            rkey, "[place.wisp.settings] Invalid record requires reconciliation"
        );
    }
    require_revalidation(&sites, &commit, recovery, "", &lifecycle).await
}

/// Hands an event to the revalidation stream.
///
/// A full stream is backpressure, not a failed handoff: the event stays pending until the
/// independent consumer frees a slot, so its cursor cannot advance and intake slows down.
async fn require_revalidation(
    sites: &impl Sites,
    commit: &Commit,
    reason: &str,
    source_version: &str,
    lifecycle: &CancellationToken,
) -> Result<Outcome> {
    let mut delay = CAPACITY_RETRY_BASE;
    while !lifecycle.is_cancelled() {
        let result = sites
            .enqueue_revalidation(&commit.did, &commit.rkey, reason, source_version)
            .await;
        match result {
            EnqueueResult::Enqueued | EnqueueResult::Deduplicated => {
                return Ok(Outcome::DurableHandoff);
            }
            EnqueueResult::Capacity => {}
            EnqueueResult::Quarantined | EnqueueResult::Unavailable => break,
        }
        tokio::select! {
            () = sleep(delay) => {}
            () = lifecycle.cancelled() => {}
        }
        delay = (delay * 2).min(CAPACITY_RETRY_MAX);
    }
    bail!("Durable revalidation is unavailable")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::time::Instant;

    use super::*;

    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<State>>);

    #[derive(Default)]
    struct State {
        calls: Vec<String>,
        fail_updates: bool,
        /// How long an update downloads before its cutover, which takes as long again.
        update_takes: Duration,
        reconciliation_fails: bool,
        /// Answers for successive enqueues; then always `Enqueued`.
        enqueues: Vec<EnqueueResult>,
        settings_deadline: Option<Instant>,
    }

    impl Fake {
        fn with(state: State) -> Self {
            Self(Arc::new(Mutex::new(state)))
        }

        fn record(&self, call: String) {
            self.0.lock().unwrap().calls.push(call);
        }

        fn calls(&self) -> Vec<String> {
            self.0.lock().unwrap().calls.clone()
        }

        fn result(&self) -> Result<()> {
            ensure!(!self.0.lock().unwrap().fail_updates, "write failed");
            Ok(())
        }
    }

    impl Sites for Fake {
        async fn update_site(&self, commit: &Commit, resources: &Resources) -> Result<()> {
            self.record(format!("update {}", commit.rkey));
            let takes = self.0.lock().unwrap().update_takes;
            resources.run(sleep(takes)).await?;
            resources.lift_deadline()?;
            resources.run(sleep(takes)).await?;
            self.result()
        }

        async fn delete_site(&self, _: &str, rkey: &str, _: &Resources) -> Result<()> {
            self.record(format!("delete {rkey}"));
            self.result()
        }

        async fn reconcile_settings(
            &self,
            _: &str,
            rkey: &str,
            resources: &Resources,
        ) -> Result<()> {
            self.record(format!("settings {rkey}"));
            self.0.lock().unwrap().settings_deadline = resources.deadline();
            assert_eq!(resources.remaining(), Some(MAX_SETTINGS_TRANSFER_BYTES));
            resources.check()?;
            self.result()
        }

        async fn record_reconciliation(&self, _: &str, _: &str, rev: &str) -> bool {
            self.record(format!("reconciled {rev}"));
            !self.0.lock().unwrap().reconciliation_fails
        }

        async fn enqueue_revalidation(
            &self,
            _: &str,
            _: &str,
            reason: &str,
            version: &str,
        ) -> EnqueueResult {
            self.record(format!("enqueue {reason} [{version}]"));
            let mut state = self.0.lock().unwrap();
            if state.enqueues.is_empty() {
                EnqueueResult::Enqueued
            } else {
                state.enqueues.remove(0)
            }
        }
    }

    fn commit(collection: &str, action: Action) -> Commit {
        Commit {
            did: "did:plc:a".into(),
            collection: collection.into(),
            rkey: "site".into(),
            rev: "3mzzzzzzzzzzz".into(),
            cid: None,
            action,
            record: Some(serde_json::json!({
                "$type": "place.wisp.settings",
                "directoryListing": false,
                "cleanUrls": true
            })),
            seq: 7,
            time: None,
            unverified: false,
        }
    }

    async fn handle(fake: &Fake, commit: Commit, lifecycle: CancellationToken) -> Result<Outcome> {
        let worker = WorkerConfig::from_env(&wisp_runtime::Env::new());
        Events::new(fake.clone(), &worker)
            .handle(commit, lifecycle)
            .await
    }

    #[tokio::test]
    async fn applies_events_and_records_only_completed_site_reconciliations() {
        for (collection, action, expected) in [
            (
                FS_COLLECTION,
                Action::Create,
                &["update site", "reconciled 3mzzzzzzzzzzz"][..],
            ),
            (
                FS_COLLECTION,
                Action::Delete,
                &["delete site", "reconciled 3mzzzzzzzzzzz"],
            ),
            (SETTINGS_COLLECTION, Action::Update, &["settings site"]),
            (SETTINGS_COLLECTION, Action::Delete, &["settings site"]),
            ("app.bsky.feed.post", Action::Create, &[]),
        ] {
            let fake = Fake::default();
            let outcome = handle(&fake, commit(collection, action), CancellationToken::new());
            assert_eq!(outcome.await.unwrap(), Outcome::Done);
            assert_eq!(fake.calls(), expected);
        }
    }

    #[tokio::test]
    async fn failures_become_revalidations_with_their_own_reason() {
        for (collection, action, reason) in [
            (
                FS_COLLECTION,
                Action::Create,
                "firehose-processing-failed:create [3mzzzzzzzzzzz]",
            ),
            (
                FS_COLLECTION,
                Action::Delete,
                "firehose-delete-tombstone [3mzzzzzzzzzzz]",
            ),
            (
                SETTINGS_COLLECTION,
                Action::Update,
                "firehose-settings-failed:update []",
            ),
            (
                SETTINGS_COLLECTION,
                Action::Delete,
                "firehose-settings-failed:delete []",
            ),
        ] {
            let fake = Fake::with(State {
                fail_updates: true,
                ..State::default()
            });
            let outcome = handle(&fake, commit(collection, action), CancellationToken::new());
            assert_eq!(outcome.await.unwrap(), Outcome::DurableHandoff);
            assert_eq!(*fake.calls().last().unwrap(), format!("enqueue {reason}"));
        }

        let fake = Fake::with(State {
            reconciliation_fails: true,
            ..State::default()
        });
        let update = commit(FS_COLLECTION, Action::Update);
        let outcome = handle(&fake, update, CancellationToken::new());
        assert_eq!(outcome.await.unwrap(), Outcome::DurableHandoff);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_site_is_handed_over_unless_its_cutover_began() {
        let handed_over = [
            "update site",
            "enqueue firehose-processing-failed:update [3mzzzzzzzzzzz]",
        ];
        for (seconds, elapsed, expected) in [
            (14, 28, ["update site", "reconciled 3mzzzzzzzzzzz"]),
            (600, 15, handed_over),
        ] {
            let fake = Fake::with(State {
                update_takes: Duration::from_secs(seconds),
                ..State::default()
            });
            let worker = WorkerConfig::from_env(&wisp_runtime::Env::new());
            let update = commit(FS_COLLECTION, Action::Update);
            let handling =
                Events::new(fake.clone(), &worker).handle(update, CancellationToken::new());
            // Waiting for a free slot does not count.
            sleep(Duration::from_secs(60)).await;
            let begun = Instant::now();
            handling.await.unwrap();
            assert_eq!(begun.elapsed(), Duration::from_secs(elapsed));
            assert_eq!(fake.calls(), expected);
        }
    }

    #[tokio::test]
    async fn unverified_and_invalid_records_are_never_applied() {
        let fake = Fake::default();
        let mut unverified = commit(FS_COLLECTION, Action::Update);
        unverified.unverified = true;
        handle(&fake, unverified, CancellationToken::new())
            .await
            .unwrap();
        let mut invalid = commit(SETTINGS_COLLECTION, Action::Update);
        invalid.record = Some(serde_json::json!({ "directoryListing": "yes" }));
        handle(&fake, invalid, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            fake.calls(),
            [
                "enqueue firehose-processing-failed:update []",
                "enqueue firehose-settings-failed:update []"
            ]
        );
    }

    #[tokio::test]
    async fn an_unverified_delete_requires_a_durable_reread_without_a_revision() {
        for (answer, durable) in [
            (EnqueueResult::Unavailable, false),
            (EnqueueResult::Quarantined, false),
            (EnqueueResult::Deduplicated, true),
            (EnqueueResult::Enqueued, true),
        ] {
            let fake = Fake::with(State {
                enqueues: vec![answer],
                ..State::default()
            });
            let mut hint = commit(FS_COLLECTION, Action::Delete);
            hint.unverified = true;
            let result = handle(&fake, hint, CancellationToken::new()).await;
            if durable {
                assert_eq!(result.unwrap(), Outcome::DurableHandoff);
            } else {
                assert!(result.is_err());
            }
            assert_eq!(fake.calls(), ["enqueue firehose-delete-tombstone []"]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_stream_holds_the_event_until_capacity_returns() {
        let fake = Fake::with(State {
            fail_updates: true,
            enqueues: vec![EnqueueResult::Capacity; 7],
            ..State::default()
        });
        let begun = Instant::now();
        let update = commit(FS_COLLECTION, Action::Update);
        let outcome = handle(&fake, update, CancellationToken::new()).await;
        assert_eq!(outcome.unwrap(), Outcome::DurableHandoff);
        // 0.25 + 0.5 + 1 + 2 + 4 + 5 + 5 seconds.
        assert_eq!(begun.elapsed(), Duration::from_millis(17_750));
    }

    #[tokio::test(start_paused = true)]
    async fn an_impossible_handoff_fails_so_that_the_event_is_replayed() {
        for refusal in [EnqueueResult::Unavailable, EnqueueResult::Quarantined] {
            let fake = Fake::with(State {
                fail_updates: true,
                enqueues: vec![refusal],
                ..State::default()
            });
            let update = commit(FS_COLLECTION, Action::Update);
            assert!(
                handle(&fake, update, CancellationToken::new())
                    .await
                    .is_err()
            );
        }

        let fake = Fake::with(State {
            fail_updates: true,
            enqueues: vec![EnqueueResult::Capacity; 1_000],
            ..State::default()
        });
        let lifecycle = CancellationToken::new();
        let stopping = async {
            sleep(Duration::from_secs(1)).await;
            lifecycle.cancel();
        };
        let update = commit(FS_COLLECTION, Action::Update);
        let (outcome, ()) = tokio::join!(handle(&fake, update, lifecycle.clone()), stopping);
        assert!(outcome.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn queue_time_counts_against_the_settings_deadline() {
        let fake = Fake::default();
        let dispatched = Instant::now();
        let worker = WorkerConfig::from_env(&wisp_runtime::Env::new());
        let work = Events::new(fake.clone(), &worker).handle(
            commit(SETTINGS_COLLECTION, Action::Update),
            CancellationToken::new(),
        );
        sleep(Duration::from_secs(31)).await;
        assert_eq!(work.await.unwrap(), Outcome::DurableHandoff);
        assert_eq!(
            fake.0.lock().unwrap().settings_deadline,
            Some(dispatched + MAX_SETTINGS_DEADLINE)
        );
    }
}

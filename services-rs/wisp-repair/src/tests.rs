//! Fakes for everything outside Redis, and tests against a real Redis.
//!
//! The Redis tests need `WISP_REPAIR_TEST_REDIS_URL`, a disposable database that is flushed before each
//! test, and are skipped without it. The live test also needs `WISP_REPAIR_TEST_DATABASE_URL`, in
//! which it creates and drops a schema of its own.

mod absence;
mod live;
mod process;
mod quarantine;
mod queue;
mod repair;
mod reread;
mod worker;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use futures_util::future::BoxFuture;
use redis::{Client, FromRedisValue, cmd};
use tokio::sync::{MutexGuard, Notify};
use tokio_util::sync::CancellationToken;
use wisp_at::{Aborted, FsRecord, Lookup, LookupError, Pds, RepoProbe, Resources};
use wisp_cache::revalidate::quarantine_key;
use wisp_projection::{
    AbsentSiteMark, CasGcResult, CasReconcileResult, MissedSite, TakenDownSites,
};
use wisp_runtime::Env;
use wisp_writer::{UpdateOptions, VerifiedRepairProof, VerifiedSitePreflight, WriteError};

use crate::config::WorkerConfig;
use crate::conn::{Fields, Redis};
use crate::process::{Message, Processor};
use crate::protocol::{PROTOCOL, capability_key};
use crate::queue::QueueOptions;
use crate::work::{SharedWork, SiteLookup, Work};
use crate::worker::JobContext;

pub(crate) const DID: &str = "did:plc:test";

#[derive(Clone)]
pub(crate) enum FakeLookup {
    Present,
    Absent {
        confirmed: bool,
    },
    Fails(&'static str),
    TakenDown,
    /// Settles only when told to stop.
    UntilCancelled,
    /// Ignores a stop until released.
    Held(Arc<Notify>),
}

pub(crate) fn present() -> FakeLookup {
    FakeLookup::Present
}

pub(crate) fn absent(confirmed: bool) -> FakeLookup {
    FakeLookup::Absent { confirmed }
}

pub(crate) fn unreachable() -> FakeLookup {
    FakeLookup::Fails("FETCH_FAILED")
}

type Hook<A, R> = Arc<dyn Fn(A) -> BoxFuture<'static, R> + Send + Sync>;

/// Answers from maps keyed by record key, and records every call as `(kind, rkey)`.
pub(crate) struct FakeWork {
    pub lookups: Mutex<HashMap<String, FakeLookup>>,
    pub marks: Mutex<HashMap<String, AbsentSiteMark>>,
    pub delete_errors: Mutex<Vec<String>>,
    pub settings_error: Mutex<Option<LookupError>>,
    pub garbage: Mutex<VecDeque<Option<u64>>>,
    pub repairs: Mutex<VecDeque<Option<u64>>>,
    pub update: Mutex<Hook<UpdateOptions, Result<()>>>,
    pub preflight: Mutex<Hook<(), Result<VerifiedSitePreflight>>>,
    pub probe: Mutex<Hook<String, RepoProbe>>,
    pub last_update: Mutex<Option<UpdateOptions>>,
    pub may_purge: AtomicBool,
    /// Sites whose record may not be read, and which the takedown job finds.
    pub taken_down: Mutex<Vec<(String, String)>>,
    pub missed: Mutex<Vec<MissedSite>>,
    calls: Mutex<Vec<(&'static str, String)>>,
}

pub(crate) fn proof() -> VerifiedSitePreflight {
    VerifiedSitePreflight {
        record_cid: "bafyrecord".into(),
        manifest_fingerprint: "f".repeat(64),
        file_count: 1,
        total_bytes: 1,
    }
}

/// What the writer does for a site it stored: it proves a verified repair and nothing else.
pub(crate) async fn store_site(options: UpdateOptions) -> Result<()> {
    if let (Some(request), Some(complete)) =
        (options.verified_repair, options.on_verified_repair_complete)
    {
        let proof = VerifiedRepairProof {
            record_cid: request.record_cid,
            manifest_fingerprint: request.manifest_fingerprint,
            invalidation_stream_id: "123-0".into(),
        };
        complete(proof).await?;
    }
    Ok(())
}

impl Default for FakeWork {
    fn default() -> Self {
        Self {
            lookups: Mutex::default(),
            marks: Mutex::default(),
            delete_errors: Mutex::default(),
            settings_error: Mutex::default(),
            garbage: Mutex::default(),
            repairs: Mutex::default(),
            update: Mutex::new(Arc::new(|options| Box::pin(store_site(options)))),
            preflight: Mutex::new(Arc::new(|()| Box::pin(async { Ok(proof()) }))),
            probe: Mutex::new(Arc::new(|_| Box::pin(async { RepoProbe::Present }))),
            last_update: Mutex::default(),
            may_purge: AtomicBool::default(),
            taken_down: Mutex::default(),
            missed: Mutex::default(),
            calls: Mutex::default(),
        }
    }
}

impl FakeWork {
    fn call(&self, kind: &'static str, rkey: &str) {
        self.calls.lock().unwrap().push((kind, rkey.into()));
    }

    pub fn calls_to(&self, kind: &str) -> Vec<String> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .filter(|(name, _)| *name == kind)
            .map(|(_, rkey)| rkey.clone())
            .collect()
    }

    pub fn count(&self, kind: &str) -> usize {
        self.calls_to(kind).len()
    }

    pub fn total_calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    pub fn on_lookup(&self, rkey: &str, lookup: FakeLookup) {
        self.lookups.lock().unwrap().insert(rkey.into(), lookup);
    }

    pub fn on_update<F>(&self, update: F)
    where
        F: Fn(UpdateOptions) -> BoxFuture<'static, Result<()>> + Send + Sync + 'static,
    {
        *self.update.lock().unwrap() = Arc::new(update);
    }

    pub fn on_preflight<F>(&self, preflight: F)
    where
        F: Fn(()) -> BoxFuture<'static, Result<VerifiedSitePreflight>> + Send + Sync + 'static,
    {
        *self.preflight.lock().unwrap() = Arc::new(preflight);
    }

    pub fn on_probe<F>(&self, probe: F)
    where
        F: Fn(String) -> BoxFuture<'static, RepoProbe> + Send + Sync + 'static,
    {
        *self.probe.lock().unwrap() = Arc::new(probe);
    }
}

pub(crate) fn lookup_error(code: &str) -> LookupError {
    match code {
        "PDS_UNRESOLVED" => LookupError::PdsUnresolved,
        "INVALID_RECORD" => LookupError::InvalidRecord,
        "FETCH_FAILED" => LookupError::Fetch(Aborted::Deadline.into()),
        _ => unreachable!("{code}"),
    }
}

impl Work for FakeWork {
    fn site_record<'a>(
        &'a self,
        _did: &'a str,
        rkey: &'a str,
        resources: &'a Resources,
    ) -> BoxFuture<'a, SiteLookup> {
        self.call("lookup", rkey);
        let lookup = self.lookups.lock().unwrap().get(rkey).cloned();
        Box::pin(async move {
            match lookup.unwrap_or(FakeLookup::Present) {
                FakeLookup::Present => Ok(Lookup::Present {
                    record: FsRecord {
                        site: rkey.into(),
                        root: serde_json::json!({ "type": "directory", "entries": [] }),
                        file_count: None,
                        created_at: "2024-01-01T00:00:00.000Z".into(),
                    },
                    cid: "bafyrecord".into(),
                    pds: Pds {
                        endpoint: "https://pds.example".into(),
                        advertised: "https://pds.example".into(),
                    },
                }),
                FakeLookup::Absent { confirmed } => Ok(Lookup::Absent { confirmed }),
                FakeLookup::Fails(code) => Err(lookup_error(code).into()),
                FakeLookup::TakenDown => Err(WriteError::TakenDown.into()),
                FakeLookup::UntilCancelled => {
                    resources.token().cancelled().await;
                    Err(lookup_error("FETCH_FAILED").into())
                }
                FakeLookup::Held(release) => {
                    release.notified().await;
                    Ok(Lookup::Absent { confirmed: true })
                }
            }
        })
    }

    fn update_site<'a>(
        &'a self,
        _did: &'a str,
        rkey: &'a str,
        options: UpdateOptions,
    ) -> BoxFuture<'a, Result<()>> {
        self.call("update", rkey);
        *self.last_update.lock().unwrap() = Some(options.clone());
        let update = self.update.lock().unwrap().clone();
        update(options)
    }

    fn delete_site<'a>(
        &'a self,
        _did: &'a str,
        rkey: &'a str,
        _resources: Resources,
    ) -> BoxFuture<'a, Result<()>> {
        self.call("delete", rkey);
        let fails = self
            .delete_errors
            .lock()
            .unwrap()
            .iter()
            .any(|failing| failing == rkey);
        Box::pin(async move {
            if fails {
                bail!("storage unavailable")
            } else {
                Ok(())
            }
        })
    }

    fn reconcile_settings<'a>(
        &'a self,
        _did: &'a str,
        rkey: &'a str,
        resources: Resources,
    ) -> BoxFuture<'a, Result<()>> {
        self.call("settings", rkey);
        assert!(resources.deadline().is_some() && resources.remaining().is_some());
        let error = self.settings_error.lock().unwrap().take();
        Box::pin(async move { error.map_or(Ok(()), |error| Err(error.into())) })
    }

    fn preflight<'a>(
        &'a self,
        _did: &'a str,
        rkey: &'a str,
        _cancel: &'a CancellationToken,
        _deadline: Duration,
        _transfer_budget: u64,
    ) -> BoxFuture<'a, Result<VerifiedSitePreflight>> {
        self.call("preflight", rkey);
        let preflight = self.preflight.lock().unwrap().clone();
        preflight(())
    }

    fn probe_repo<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        _resources: &'a Resources,
    ) -> BoxFuture<'a, RepoProbe> {
        self.call("probe", rkey);
        let probe = self.probe.lock().unwrap().clone();
        probe(did.into())
    }

    fn mark_absent<'a>(
        &'a self,
        _did: &'a str,
        rkey: &'a str,
    ) -> BoxFuture<'a, Result<Option<AbsentSiteMark>>> {
        self.call("mark", rkey);
        let mark = self
            .marks
            .lock()
            .unwrap()
            .get(rkey)
            .map(|mark| AbsentSiteMark {
                did: mark.did.clone(),
                rkey: mark.rkey.clone(),
                absent_since: mark.absent_since,
                absent_checks: mark.absent_checks + 1,
            });
        Box::pin(async move { Ok(mark) })
    }

    fn clear_absent<'a>(&'a self, _did: &'a str, rkey: &'a str) -> BoxFuture<'a, Result<bool>> {
        self.call("clear", rkey);
        Box::pin(async { Ok(true) })
    }

    fn absent_sites(&self, _limit: i64) -> BoxFuture<'_, Result<Vec<AbsentSiteMark>>> {
        let marks = self.marks.lock().unwrap();
        let copy = |mark: &AbsentSiteMark| AbsentSiteMark {
            did: mark.did.clone(),
            rkey: mark.rkey.clone(),
            ..*mark
        };
        let marks = marks.values().map(copy).collect();
        Box::pin(async { Ok(marks) })
    }

    fn tombstone_missing<'a>(
        &'a self,
        _did: &'a str,
        rkey: &'a str,
    ) -> BoxFuture<'a, Result<bool>> {
        self.call("tombstone", rkey);
        Box::pin(async { Ok(true) })
    }

    fn publish_update<'a>(&'a self, _did: &'a str, rkey: &'a str) -> BoxFuture<'a, ()> {
        self.call("publish", rkey);
        Box::pin(async {})
    }

    fn collect_garbage(&self, _grace: i64, _limit: i64) -> BoxFuture<'_, Result<CasGcResult>> {
        self.call("collect", "");
        let deleted = self.garbage.lock().unwrap().pop_front().unwrap_or(Some(0));
        Box::pin(async move {
            let Some(deleted) = deleted else {
                bail!("database unavailable")
            };
            Ok(CasGcResult {
                deleted,
                ..CasGcResult::default()
            })
        })
    }

    fn reconcile_cas(&self, _limit: i64) -> BoxFuture<'_, Result<CasReconcileResult>> {
        self.call("reconcile", "");
        let repaired = self.repairs.lock().unwrap().pop_front().unwrap_or(Some(0));
        Box::pin(async move {
            let Some(repaired) = repaired else {
                bail!("database unavailable")
            };
            Ok(CasReconcileResult {
                repaired,
                ..CasReconcileResult::default()
            })
        })
    }

    fn enforce_takedown<'a>(
        &'a self,
        _did: &'a str,
        rkey: &'a str,
        _resources: Resources,
    ) -> BoxFuture<'a, Result<()>> {
        self.call("enforce", rkey);
        let errors = self.delete_errors.lock().unwrap();
        let fails = errors.iter().any(|failing| failing == rkey);
        Box::pin(async move {
            if fails {
                bail!("storage unavailable")
            }
            Ok(())
        })
    }

    fn may_purge(&self) -> bool {
        self.may_purge.load(Ordering::SeqCst)
    }

    fn taken_down_sites(&self, _limit: i64) -> BoxFuture<'_, Result<TakenDownSites>> {
        let sites = self.taken_down.lock().unwrap().clone();
        let waiting = sites.len() as i64;
        Box::pin(async move { Ok(TakenDownSites { sites, waiting }) })
    }

    fn lifted_sites(&self, _limit: i64) -> BoxFuture<'_, Result<Vec<MissedSite>>> {
        let missed = self.missed.lock().unwrap().clone();
        Box::pin(async { Ok(missed) })
    }

    fn forget_missed<'a>(&'a self, site: &'a MissedSite) -> BoxFuture<'a, Result<()>> {
        self.call("forget", &site.rkey);
        self.missed.lock().unwrap().retain(|missed| missed != site);
        Box::pin(async { Ok(()) })
    }

    fn claims_bodies(&self) -> BoxFuture<'_, Result<bool>> {
        Box::pin(async { Ok(true) })
    }

    fn collect_purged(&self, _claims: i64, _limit: i64) -> BoxFuture<'_, Result<CasGcResult>> {
        self.call("collect-purged", "");
        Box::pin(async { Ok(CasGcResult::default()) })
    }
}

pub(crate) const CONSUMER: &str = "repair-test";
const DATABASE_MARKER: &str = "wisp-repair:test-database";

/// One test's exclusive use of the disposable database.
pub(crate) struct Harness {
    pub client: Client,
    pub redis: Redis,
    pub work: Arc<FakeWork>,
    pub options: QueueOptions,
    pub config: Arc<WorkerConfig>,
    pub stop: CancellationToken,
    _database: MutexGuard<'static, ()>,
}

impl Harness {
    pub async fn new() -> Option<Self> {
        static DATABASE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let Ok(url) = std::env::var("WISP_REPAIR_TEST_REDIS_URL") else {
            eprintln!("skipped: WISP_REPAIR_TEST_REDIS_URL is not set");
            return None;
        };
        let database = DATABASE.lock().await;
        let client = Client::open(url).unwrap();
        let redis = Redis::new(
            client.clone(),
            Duration::from_secs(5),
            CancellationToken::new(),
        );
        let is_empty = redis.run::<u64>(&cmd("DBSIZE")).await.unwrap() == 0;
        let is_ours = redis.get(DATABASE_MARKER).await.unwrap().is_some();
        assert!(
            is_empty || is_ours,
            "WISP_REPAIR_TEST_REDIS_URL must name a disposable database"
        );
        redis.run::<()>(&cmd("FLUSHDB")).await.unwrap();
        redis.set(DATABASE_MARKER, "1", None).await.unwrap();
        let harness = Self {
            client,
            redis,
            work: Arc::default(),
            options: QueueOptions::default(),
            config: Arc::new(WorkerConfig::from_env(&env())),
            stop: CancellationToken::new(),
            _database: database,
        };
        harness.create_group().await;
        Some(harness)
    }

    /// The worker's group, one idle consumer and its repair capability.
    async fn create_group(&self) {
        let (stream, group) = (&self.options.revalidate_stream, &self.options.group);
        let create = ["XGROUP", "CREATE", stream, group, "0", "MKSTREAM"];
        self.command::<()>(&create).await;
        self.command::<()>(&["XGROUP", "CREATECONSUMER", stream, group, CONSUMER])
            .await;
        let capability = format!("{PROTOCOL}:{CONSUMER}");
        self.redis
            .set(&capability_key(stream, group), &capability, None)
            .await
            .unwrap();
    }

    pub async fn command<T: FromRedisValue>(&self, words: &[&str]) -> T {
        let mut command = cmd(words[0]);
        command.arg(&words[1..]);
        self.redis.run(&command).await.unwrap()
    }

    pub fn processor(&self) -> Processor {
        Processor {
            redis: self.redis.clone(),
            work: self.work.clone(),
            options: self.options.clone(),
            config: self.config.clone(),
            stop: self.stop.clone(),
        }
    }

    pub fn context(&self, env: Env) -> JobContext {
        let work: SharedWork = self.work.clone();
        JobContext {
            client: Some(self.client.clone()),
            work,
            options: self.options.clone(),
            config: self.config.clone(),
            env: Arc::new(env),
        }
    }

    pub async fn add(&self, fields: &[(&str, &str)]) -> Message {
        let mut add = cmd("XADD");
        add.arg(&self.options.revalidate_stream)
            .arg("*")
            .arg(fields);
        let id = self.redis.run(&add).await.unwrap();
        let fields = fields
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()));
        Message {
            id,
            fields: fields.collect(),
        }
    }

    /// Add an entry and hand it to the test's consumer, so that it is pending.
    pub async fn pending(&self, fields: &[(&str, &str)]) -> Message {
        let message = self.add(fields).await;
        self.read().await;
        message
    }

    pub async fn read(&self) {
        let (stream, group) = (&self.options.revalidate_stream, &self.options.group);
        let read = [
            "XREADGROUP",
            "GROUP",
            group,
            CONSUMER,
            "COUNT",
            "100",
            "STREAMS",
            stream,
            ">",
        ];
        self.command::<redis::Value>(&read).await;
    }

    pub async fn pending_count(&self) -> u64 {
        let (stream, group) = (&self.options.revalidate_stream, &self.options.group);
        let summary: Vec<redis::Value> = self.command(&["XPENDING", stream, group]).await;
        redis::from_redis_value(&summary[0]).unwrap()
    }

    pub async fn length(&self, stream: &str) -> u64 {
        self.command(&["XLEN", stream]).await
    }

    pub async fn stream_length(&self) -> u64 {
        self.length(&self.options.revalidate_stream).await
    }

    pub async fn entries(&self, stream: &str) -> Vec<(String, Fields)> {
        crate::conn::stream_entries(self.command(&["XRANGE", stream, "-", "+"]).await)
    }

    /// The only dead letter.
    pub async fn dead_letter(&self) -> Fields {
        let mut entries = self.entries(&self.options.dlq_stream).await;
        assert_eq!(entries.len(), 1);
        entries.remove(0).1
    }

    pub async fn fence(&self, did: &str, rkey: &str) -> Option<String> {
        self.redis.get(&quarantine_key(did, rkey)).await.unwrap()
    }

    pub async fn ttl(&self, key: &str) -> i64 {
        self.command(&["TTL", key]).await
    }
}

pub(crate) fn env() -> Env {
    [("WISP_REVALIDATE_CONSUMER", CONSUMER)]
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .into()
}

pub(crate) fn site_fields<'a>(rkey: &'a str, reason: &'a str) -> [(&'a str, &'a str); 3] {
    [("did", DID), ("rkey", rkey), ("reason", reason)]
}

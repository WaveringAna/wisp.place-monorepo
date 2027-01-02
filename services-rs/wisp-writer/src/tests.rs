//! The site pipeline against an in-memory backend. Blob verification, record
//! parsing and SQL have their own tests in their crates; `tests/live.rs` runs
//! this crate against the real ones.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Result, anyhow};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use wisp_at::{
    Aborted, BlobError, BlobIntegrityCode, BlobIntegrityError, BlobSource, FetchError, FsRecord,
    HttpError, Lookup, LookupError, Pds, Resources, Settings, verify_blob,
};
use wisp_projection::{Action, SiteCache, SiteSettings, Standing};
use wispplace_core::{
    blob::compute_cid,
    cas::{FileMap, cas_key},
    subfs::{ExpansionError, SubfsSubject},
};
use wispplace_gzip::gzip;

use crate::{
    UpdateOptions, VerifiedRepairProof, VerifiedRepairRequest, WriteError, backend::Backend,
    config::Config, site::Engine,
};

const DID: &str = "did:plc:root";
const RECORD_CID: &str = "current-record";

type Object = (Bytes, HashMap<String, String>);

#[derive(Default)]
struct State {
    /// The PDS: current records by site or subject, and blobs by CID.
    site: Option<Value>,
    /// The site record's CID once another version replaced it.
    replaced_by: Option<&'static str>,
    gateway_not_found: bool,
    subfs: HashMap<String, Value>,
    settings: Option<Result<Value, LookupError>>,
    blobs: HashMap<String, Bytes>,
    blob_status: Option<u16>,
    supporter: bool,

    objects: BTreeMap<String, Object>,
    ledger: HashMap<(String, String), SiteCache>,
    /// Keys whose object or row misbehaves.
    unreadable: HashSet<String>,
    collected: HashSet<String>,
    fail_put: Option<String>,
    fail_delete: usize,
    strict_fails: bool,

    /// Every effect, in order.
    events: Vec<String>,
    fetched: Vec<(String, String)>,
    tokens: Vec<Option<String>>,
    progress: Vec<(String, Value)>,
    saved_settings: Vec<(String, SiteSettings)>,

    /// What labels and holds say about a subject; `None` stands for a failed read.
    standings: HashMap<String, Option<Standing>>,
    /// A standing that changes while the PDS looks the record up.
    standing_after_lookup: Option<(String, Standing)>,
    /// Requests to any PDS.
    requests: usize,
}

#[derive(Default)]
struct Memory {
    state: Mutex<State>,
    lock: tokio::sync::Mutex<()>,
    /// When set, blob downloads wait here.
    hold: Mutex<Option<Arc<Notify>>>,
    /// When set, the supporter lookup never answers.
    quota_hangs: std::sync::atomic::AtomicBool,
    commit_takes: Mutex<Duration>,
    active: AtomicUsize,
    peak: AtomicUsize,
}

impl Memory {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn log(&self, event: impl Into<String>) {
        self.state().events.push(event.into());
    }
}

fn pds_of(did: &str) -> Pds {
    let url = format!("https://{}.example", did.rsplit(':').next().unwrap());
    Pds {
        endpoint: url.clone(),
        advertised: url,
    }
}

impl Backend for Memory {
    async fn pds(&self, did: &str, res: &Resources) -> Result<Option<Pds>> {
        res.check()?;
        self.state().requests += 1;
        Ok(Some(pds_of(did)))
    }

    async fn site_record(
        &self,
        did: &str,
        _rkey: &str,
        res: &Resources,
    ) -> Result<Lookup<FsRecord>> {
        res.check()?;
        let mut state = self.state();
        state.requests += 1;
        if let Some((subject, standing)) = state.standing_after_lookup.take() {
            state.standings.insert(subject, Some(standing));
        }
        Ok(match state.site.clone() {
            Some(record) => Lookup::Present {
                record: FsRecord::parse(record)?,
                cid: state.replaced_by.unwrap_or(RECORD_CID).into(),
                pds: pds_of(did),
            },
            None => Lookup::Absent {
                confirmed: !state.gateway_not_found,
            },
        })
    }

    async fn settings_record(
        &self,
        did: &str,
        _rkey: &str,
        _pds: Option<&Pds>,
        res: &Resources,
    ) -> Result<Lookup<Settings>> {
        res.check()?;
        self.state().requests += 1;
        let settings = self.state().settings.take();
        match settings {
            Some(Ok(record)) => {
                self.state().settings = Some(Ok(record.clone()));
                Ok(Lookup::Present {
                    record: Settings::parse(record)?,
                    cid: "settings-record".into(),
                    pds: pds_of(did),
                })
            }
            Some(Err(error)) => Err(error.into()),
            None => Ok(Lookup::Absent {
                confirmed: !self.state().gateway_not_found,
            }),
        }
    }

    async fn subfs_record(
        &self,
        _pds: &Pds,
        subject: &SubfsSubject,
        res: &Resources,
    ) -> Result<Option<Value>> {
        res.check()?;
        self.state().requests += 1;
        Ok(self.state().subfs.get(&subject.uri).cloned())
    }

    async fn blob(&self, source: &BlobSource, res: &Resources) -> Result<Bytes> {
        self.state().requests += 1;
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let hold = self.hold.lock().unwrap().clone();
        let waited = match hold {
            Some(hold) => res.run(hold.notified()).await,
            None => {
                tokio::task::yield_now().await;
                Ok(())
            }
        };
        self.active.fetch_sub(1, Ordering::SeqCst);
        waited?;

        let mut state = self.state();
        state
            .fetched
            .push((source.owner_did.clone(), source.blob_cid.clone()));
        if let Some(status) = state.blob_status {
            let http = HttpError {
                status,
                retry_after: None,
            };
            return Err(BlobError::Fetch(FetchError::Http(http)).into());
        }
        let blob = state.blobs.get(&source.blob_cid).cloned();
        let blob = blob.ok_or_else(|| {
            let code = BlobIntegrityCode::Missing;
            BlobError::Integrity(BlobIntegrityError::new(code, source, None, Some(404)))
        })?;
        verify_blob(source, &blob).map_err(BlobError::Integrity)?;
        Ok(blob)
    }

    async fn head(&self, key: &str) -> Result<Option<HashMap<String, String>>> {
        Ok(self
            .state()
            .objects
            .get(key)
            .map(|(_, metadata)| metadata.clone()))
    }

    async fn get(&self, key: &str) -> Result<Option<Object>> {
        let state = self.state();
        if state.unreadable.contains(key) {
            return Err(anyhow!("storage unavailable"));
        }
        Ok(state.objects.get(key).cloned())
    }

    async fn put(&self, key: &str, data: Bytes, metadata: HashMap<String, String>) -> Result<()> {
        let mut state = self.state();
        if state
            .fail_put
            .as_ref()
            .is_some_and(|part| key.contains(part.as_str()))
        {
            return Err(anyhow!("storage unavailable"));
        }
        state.events.push(format!("put {key}"));
        state.objects.insert(key.into(), (data, metadata));
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let mut state = self.state();
        state.events.push(format!("delete {key}"));
        if state.fail_delete > 0 {
            state.fail_delete -= 1;
            return Err(anyhow!("storage unavailable"));
        }
        state.objects.remove(key);
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let state = self.state();
        let keys = state.objects.keys().filter(|key| key.starts_with(prefix));
        Ok(keys.cloned().collect())
    }

    async fn locked<T, F, Fut>(
        &self,
        _did: &str,
        _rkey: &str,
        cancel: Option<&CancellationToken>,
        work: F,
    ) -> Result<T>
    where
        T: Send,
        F: FnOnce(CancellationToken) -> Fut + Send,
        Fut: Future<Output = Result<T>> + Send,
    {
        let _held = self.lock.lock().await;
        work(cancel.map_or_else(CancellationToken::new, CancellationToken::child_token)).await
    }

    async fn standing(&self, subjects: &[String]) -> Result<Standing> {
        let state = self.state();
        let known = subjects.iter().filter_map(|did| state.standings.get(did));
        let mut strictest = Standing::Clear;
        for standing in known {
            match standing.ok_or_else(|| anyhow!("database unavailable"))? {
                Standing::Keep => strictest = Standing::Keep,
                Standing::Purge if strictest == Standing::Clear => strictest = Standing::Purge,
                _ => {}
            }
        }
        Ok(strictest)
    }

    async fn save_missed(&self, _did: &str, rkey: &str) -> Result<()> {
        self.log(format!("missed {rkey}"));
        Ok(())
    }

    async fn has_copies(&self, did: &str, rkey: &str) -> Result<bool> {
        Ok(self.site_cache(did, rkey).await?.is_some())
    }

    async fn save_purged(&self, did: &str, rkey: &str) -> Result<()> {
        self.state().ledger.remove(&(did.into(), rkey.into()));
        self.log("purged");
        Ok(())
    }

    async fn claim_objects(&self, _did: &str, _rkey: &str, keys: &[String]) -> Result<()> {
        self.log(format!("claim {}", keys.join(" ")));
        Ok(())
    }

    async fn is_supporter(&self, _did: &str) -> Result<bool> {
        if self.quota_hangs.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(self.state().supporter)
    }

    async fn site_cache(&self, did: &str, rkey: &str) -> Result<Option<SiteCache>> {
        Ok(self.state().ledger.get(&(did.into(), rkey.into())).cloned())
    }

    async fn save_site(
        &self,
        did: &str,
        rkey: &str,
        record_cid: &str,
        cids: &FileMap,
        objects: &FileMap,
    ) -> Result<()> {
        let takes = *self.commit_takes.lock().unwrap();
        tokio::time::sleep(takes).await;
        let mut state = self.state();
        state.events.push("commit".into());
        state.ledger.insert(
            (did.into(), rkey.into()),
            SiteCache {
                record_cid: record_cid.into(),
                file_cids: cids.clone(),
                file_objects: Some(objects.clone()),
                cached_at: None,
                updated_at: None,
                cold_synced: true,
            },
        );
        Ok(())
    }

    async fn save_deleted(&self, did: &str, rkey: &str) -> Result<()> {
        self.state().ledger.remove(&(did.into(), rkey.into()));
        self.log("tombstone");
        Ok(())
    }

    async fn register_object(&self, key: &str, _size: usize) -> Result<()> {
        self.log(format!("register {key}"));
        Ok(())
    }

    async fn touch_objects(&self, keys: &[String]) -> Result<Vec<String>> {
        self.log(format!("touch {}", keys.join(" ")));
        let state = self.state();
        let alive = keys.iter().filter(|key| !state.collected.contains(*key));
        Ok(alive.cloned().collect())
    }

    async fn save_settings(
        &self,
        _did: &str,
        _rkey: &str,
        record_cid: &str,
        settings: &SiteSettings,
    ) -> Result<()> {
        let mut state = self.state();
        state.events.push("settings".into());
        let saved = (record_cid.to_owned(), settings.clone());
        state.saved_settings.push(saved);
        Ok(())
    }

    async fn delete_settings(&self, _did: &str, _rkey: &str) -> Result<()> {
        self.log("delete-settings");
        Ok(())
    }

    async fn progress(&self, _: &str, _: &str, cid: &str, state: wisp_projection::Deployment<'_>) {
        self.state().progress.push((cid.to_owned(), json!(state)));
    }

    async fn publish(&self, _did: &str, _rkey: &str, action: Action, token: Option<&str>) {
        let mut state = self.state();
        state.events.push(format!("publish {action:?}"));
        state.tokens.push(token.map(str::to_owned));
    }

    async fn publish_strict(
        &self,
        did: &str,
        rkey: &str,
        action: Action,
        token: Option<&str>,
    ) -> Result<String> {
        self.publish(did, rkey, action, token).await;
        if self.state().strict_fails {
            return Err(anyhow!("redis unavailable"));
        }
        Ok("123-0".into())
    }
}

/// One writer over one in-memory world.
struct World {
    engine: Engine<Memory>,
}

impl World {
    fn new() -> Self {
        Self::with_window(64 * 1024 * 1024)
    }

    /// Files over a 32nd of `memory_window` bytes are heavy.
    fn with_window(memory_window: u32) -> Self {
        let config = Config {
            blob_500_backoff: Duration::from_secs(600),
            download_concurrency: 3,
            memory_window,
        };
        Self {
            engine: Engine::new(Memory::default(), config),
        }
    }

    fn memory(&self) -> &Memory {
        self.engine.backend()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.memory().state()
    }

    /// Publish `files` as the site's current record, blobs included.
    fn publish(&self, files: &[File]) {
        let entries: Vec<_> = files.iter().map(|file| self.entry(file)).collect();
        self.state().site = Some(site_record(entries));
    }

    fn entry(&self, file: &File) -> Value {
        let blob = file.blob();
        let entry = file.entry();
        self.state().blobs.insert(compute_cid(&blob), blob);
        entry
    }

    async fn update(&self, rkey: &str) -> Result<()> {
        self.update_with(rkey, UpdateOptions::default()).await
    }

    async fn update_with(&self, rkey: &str, options: UpdateOptions) -> Result<()> {
        self.engine.update_site(DID, rkey, options).await
    }

    fn forget_events(&self) {
        let mut state = self.state();
        state.events.clear();
        state.fetched.clear();
        state.tokens.clear();
    }

    /// The keys written, deleted, … since the last [`Self::forget_events`], sorted.
    fn keys(&self, event: &str) -> Vec<String> {
        let state = self.state();
        let prefix = format!("{event} ");
        let mut keys: Vec<_> = state
            .events
            .iter()
            .filter_map(|event| event.strip_prefix(&prefix))
            .map(str::to_owned)
            .collect();
        keys.sort();
        keys
    }

    fn bodies_put(&self) -> Vec<String> {
        let mut keys = self.keys("put");
        keys.retain(|key| key.starts_with("cas/"));
        keys
    }

    fn position(&self, prefix: &str) -> usize {
        let state = self.state();
        let found = state
            .events
            .iter()
            .position(|event| event.starts_with(prefix));
        found.unwrap_or_else(|| panic!("no {prefix} in {:?}", state.events))
    }

    fn count(&self, event: &str) -> usize {
        let state = self.state();
        state.events.iter().filter(|seen| *seen == event).count()
    }

    fn object(&self, key: &str) -> Option<Object> {
        self.state().objects.get(key).cloned()
    }

    fn text(&self, key: &str) -> String {
        String::from_utf8(self.object(key).unwrap().0.to_vec()).unwrap()
    }

    fn mapping(&self, rkey: &str) -> FileMap {
        let state = self.state();
        state.ledger[&(DID.into(), rkey.into())]
            .file_objects
            .clone()
            .unwrap()
    }

    fn fetched(&self) -> Vec<String> {
        let state = self.state();
        state.fetched.iter().map(|(_, cid)| cid.clone()).collect()
    }
}

#[derive(Clone)]
struct File {
    name: &'static str,
    mime: &'static str,
    content: Vec<u8>,
    gzip: bool,
    base64: bool,
    declared: bool,
}

fn file(name: &'static str, mime: &'static str, content: impl Into<Vec<u8>>) -> File {
    File {
        name,
        mime,
        content: content.into(),
        gzip: false,
        base64: false,
        declared: true,
    }
}

fn html(name: &'static str, content: &str) -> File {
    file(name, "text/html", content)
}

impl File {
    fn gzipped(mut self) -> Self {
        self.gzip = true;
        self
    }

    fn base64(mut self) -> Self {
        self.base64 = true;
        self
    }

    /// Uploaded encoded, but the manifest does not say so.
    fn undeclared(mut self) -> Self {
        self.declared = false;
        self
    }

    fn blob(&self) -> Bytes {
        let mut bytes = self.content.clone();
        if self.gzip {
            bytes = gzip(&bytes).unwrap();
        }
        if self.base64 {
            bytes = encode_base64(&bytes).into_bytes();
        }
        bytes.into()
    }

    fn cid(&self) -> String {
        compute_cid(&self.blob())
    }

    fn key(&self) -> String {
        let encoding = (self.gzip && self.declared).then_some("gzip");
        let base64 = self.base64 && self.declared;
        cas_key(&self.cid(), self.name, Some(self.mime), encoding, base64).unwrap()
    }

    fn entry(&self) -> Value {
        let mut node = json!({
            "$type": "place.wisp.fs#file",
            "type": "file",
            "blob": {
                "$type": "blob",
                "ref": {"$link": self.cid()},
                "mimeType": self.mime,
                "size": self.blob().len(),
            },
            "mimeType": self.mime,
        });
        if self.gzip && self.declared {
            node["encoding"] = "gzip".into();
        }
        if self.base64 && self.declared {
            node["base64"] = true.into();
        }
        json!({"name": self.name, "node": node})
    }
}

fn encode_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let group = chunk
            .iter()
            .chain([&0, &0])
            .take(3)
            .fold(0usize, |group, byte| group << 8 | *byte as usize);
        for index in 0..4 {
            let digit = ALPHABET[group >> (18 - 6 * index) & 63] as char;
            text.push(if index > chunk.len() { '=' } else { digit });
        }
    }
    text
}

fn site_record(entries: Vec<Value>) -> Value {
    json!({
        "$type": "place.wisp.fs",
        "site": "site",
        "createdAt": "2024-01-01T00:00:00.000Z",
        "root": {"type": "directory", "entries": entries},
    })
}

fn directory(name: &str, entries: Vec<Value>) -> Value {
    json!({"name": name, "node": {
        "$type": "place.wisp.fs#directory", "type": "directory", "entries": entries,
    }})
}

fn rewritten(rkey: &str, path: &str) -> String {
    format!("{DID}/{rkey}/.rewritten/{path}")
}

fn forced() -> UpdateOptions {
    UpdateOptions {
        force_download: true,
        ..Default::default()
    }
}

fn with_resources(resources: &Resources) -> UpdateOptions {
    UpdateOptions {
        resources: Some(resources.clone()),
        ..Default::default()
    }
}

fn cause<E: std::error::Error + Send + Sync + 'static>(error: &anyhow::Error) -> &E {
    error
        .downcast_ref()
        .unwrap_or_else(|| panic!("unexpected error: {error:?}"))
}

mod republish {
    use super::*;

    fn live() -> UpdateOptions {
        UpdateOptions {
            serve_previous: true,
            ..Default::default()
        }
    }

    async fn published() -> World {
        let world = World::new();
        world.publish(&[html("index.html", "old"), html("gone.html", "gone")]);
        world.update_with("site", live()).await.unwrap();
        assert!(world.position("publish Updating") < world.position("put"));
        world.forget_events();
        world
    }

    #[tokio::test]
    async fn only_the_cutover_is_marked() {
        let world = published().await;
        world.publish(&[html("index.html", "new")]);
        world.update_with("site", live()).await.unwrap();
        let marker = world.position("publish Updating");
        assert!(world.position(&format!("put {}", rewritten("site", "index.html"))) < marker);
        assert!(marker < world.position("delete"));
        assert!(world.position("delete") < world.position("commit"));
        assert!(world.position("commit") < world.position("publish Update"));
        let state = world.state();
        assert_eq!(state.tokens.len(), 2);
        assert!(state.tokens[0].is_some());
        assert_eq!(state.tokens[0], state.tokens[1]);
        let (cid, status) = state.progress.last().unwrap();
        assert_eq!(cid, RECORD_CID);
        assert_eq!(status["status"], "propagating");
        assert_eq!(status["token"], state.tokens[0].as_deref().unwrap());
    }

    #[tokio::test]
    async fn incomplete_or_deleted_snapshots_are_marked_before_writes() {
        let spoil: [fn(&mut SiteCache); 5] = [
            |old| old.cold_synced = false,
            |old| old.record_cid = wisp_projection::DELETED_SITE_RECORD_CID.into(),
            |old| old.file_objects = None,
            |old| {
                old.file_objects.as_mut().unwrap().remove("gone.html");
            },
            |old| {
                old.file_cids.insert("index.html".into(), "wrong".into());
            },
        ];
        for spoil in spoil {
            let world = published().await;
            spoil(world.state().ledger.values_mut().next().unwrap());
            world.publish(&[html("index.html", "new")]);
            world.update_with("site", live()).await.unwrap();
            assert!(world.position("publish Updating") < world.position("put"));
        }
    }

    #[tokio::test]
    async fn the_same_html_blob_with_another_variant_needs_an_early_marker() {
        let world = published().await;
        world.publish(&[file("index.html", "text/plain", "old")]);
        world.update_with("site", live()).await.unwrap();
        assert!(world.position("publish Updating") < world.position("put"));
    }

    #[tokio::test]
    async fn a_failed_download_neither_marks_nor_purges_the_previous_site() {
        let world = published().await;
        let previous = world.mapping("site");
        world.publish(&[html("index.html", "new")]);
        world.state().blob_status = Some(503);
        assert!(world.update_with("site", live()).await.is_err());
        assert!(world.state().tokens.is_empty());
        assert_eq!(world.mapping("site"), previous);
        assert!(world.object(&rewritten("site", "gone.html")).is_some());
    }

    #[tokio::test]
    async fn cancellation_during_a_download_leaves_the_previous_site_unmarked() {
        let world = published().await;
        let previous = world.mapping("site");
        world.publish(&[html("index.html", "new")]);
        *world.memory().hold.lock().unwrap() = Some(Arc::new(Notify::new()));
        let cancel = CancellationToken::new();
        let options = UpdateOptions {
            resources: Some(Resources::new(None, None, Some(&cancel))),
            ..live()
        };
        let interrupt = async {
            while world.memory().active.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(world.update_with("site", options), interrupt);
        assert!(matches!(cause(&result.unwrap_err()), Aborted::Cancelled));
        assert!(world.state().tokens.is_empty());
        assert_eq!(world.mapping("site"), previous);
    }

    #[tokio::test]
    async fn a_rewrite_miss_can_deploy_a_changed_snapshot_behind_the_previous_one() {
        let world = published().await;
        world.publish(&[html("index.html", "new")]);
        let rewrite = UpdateOptions {
            skip_invalidation: true,
            force_rewrite_html: true,
            ..live()
        };
        world.update_with("site", rewrite).await.unwrap();
        let marker = world.position("publish Updating");
        assert!(world.position(&format!("put {}", rewritten("site", "index.html"))) < marker);
        assert!(marker < world.position("commit"));
        assert!(world.position("commit") < world.position("publish Update"));
    }

    #[tokio::test]
    async fn a_rewrite_miss_must_invalidate_if_the_snapshot_has_changed() {
        let world = published().await;
        let rewrite = UpdateOptions {
            skip_invalidation: true,
            force_rewrite_html: true,
            ..Default::default()
        };
        world.update_with("site", rewrite.clone()).await.unwrap();
        assert!(world.state().tokens.is_empty());
        world.forget_events();
        // A SubFS can change without changing the root record CID.
        world.publish(&[html("index.html", "new")]);
        world.update_with("site", rewrite).await.unwrap();
        assert!(world.position("publish Updating") < world.position("put"));
        assert!(world.position("commit") < world.position("publish Update"));
    }
}

mod bodies {
    use super::*;

    #[tokio::test]
    async fn stored_once_with_per_site_html_and_a_committed_mapping() {
        let world = World::new();
        let index = html("index.html", r#"<a href="/about">about</a>"#);
        let style = file("style.css", "text/css", "body{}");
        world.publish(&[index.clone(), style.clone()]);
        world.update("site").await.unwrap();

        let mut bodies = vec![index.key(), style.key()];
        bodies.sort();
        assert_eq!(world.bodies_put(), bodies);
        assert_eq!(world.keys("register"), bodies);
        assert!(world.position("register") < world.position("put cas/"));
        assert_eq!(
            world.mapping("site"),
            FileMap::from([
                ("index.html".into(), index.key()),
                ("style.css".into(), style.key()),
            ])
        );
        assert_eq!(
            world.text(&rewritten("site", "index.html")),
            format!(r#"<a href="/{DID}/site/about">about</a>"#)
        );
        let own = format!("{DID}/site/");
        let puts = world.keys("put");
        assert_eq!(puts.iter().filter(|key| key.starts_with(&own)).count(), 1);
    }

    #[tokio::test]
    async fn metadata_matches_what_hosting_and_the_migration_read() {
        let world = World::new();
        let page = html("index.html", "<h1>zipped</h1>").gzipped();
        world.publish(std::slice::from_ref(&page));
        world.update("site").await.unwrap();

        let (body, metadata) = world.object(&page.key()).unwrap();
        assert_eq!(body, page.blob());
        let expected = [
            ("base64", "false"),
            ("encoding", "gzip"),
            ("mimeType", "text/html"),
            ("sourceCid", &page.cid()),
            ("uncompressedSize", "15"),
        ];
        let actual: BTreeMap<_, _> = metadata
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        assert_eq!(actual, BTreeMap::from(expected));

        let (_, metadata) = world.object(&rewritten("site", "index.html")).unwrap();
        let actual: BTreeMap<_, _> = metadata
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        assert_eq!(
            actual,
            BTreeMap::from([
                ("mimeType", "text/html"),
                ("sourceCid", &page.cid()),
                ("sourceDid", DID),
            ])
        );
    }

    #[tokio::test]
    async fn another_site_reuses_them_and_rebuilds_only_its_html() {
        for gzip in [false, true] {
            let world = World::new();
            let mut index = html("index.html", r#"<a href="/x">home</a>"#);
            index.gzip = gzip;
            let style = file("style.css", "text/css", "body{}");
            world.publish(&[index.clone(), style.clone()]);
            world.update("site-a").await.unwrap();
            world.forget_events();

            world.update("site-b").await.unwrap();
            assert!(world.fetched().is_empty());
            assert!(world.keys("register").is_empty());
            assert_eq!(world.keys("put"), [rewritten("site-b", "index.html")]);
            assert_eq!(
                world.text(&rewritten("site-b", "index.html")),
                format!(r#"<a href="/{DID}/site-b/x">home</a>"#)
            );
            assert_eq!(world.mapping("site-a"), world.mapping("site-b"));
            // Unreferenced as far as this site knows, so claimed before the commit.
            let mut keys = [index.key(), style.key()];
            keys.sort();
            assert_eq!(world.keys("touch"), [keys.join(" ")]);
            assert!(world.position("touch") < world.position("commit"));
        }
    }

    #[tokio::test]
    async fn an_update_fetches_only_what_changed() {
        let world = World::new();
        let index = html("index.html", "<h1>v1</h1>");
        world.publish(&[
            index.clone(),
            file("app.js", "text/javascript", "console.log(1)"),
        ]);
        world.update("site").await.unwrap();
        world.forget_events();

        let script = file("app.js", "text/javascript", "console.log(2)");
        world.publish(&[index, script.clone()]);
        world.update("site").await.unwrap();
        assert_eq!(world.fetched(), [script.cid()]);
        assert_eq!(world.keys("put"), [script.key()]);
        assert!(world.keys("touch").is_empty());
    }

    #[tokio::test]
    async fn one_blob_read_two_ways_is_two_objects() {
        let world = World::new();
        let plain = file("data.txt", "text/plain", "hello");
        let as_json = file("data.txt", "application/json", "hello");
        assert_eq!(plain.cid(), as_json.cid());
        world.publish(std::slice::from_ref(&plain));
        world.update("site").await.unwrap();
        world.publish(std::slice::from_ref(&as_json));
        world.update("site").await.unwrap();
        for file in [plain, as_json] {
            let (_, metadata) = world.object(&file.key()).unwrap();
            assert_eq!(metadata["mimeType"], file.mime);
        }
    }

    #[tokio::test]
    async fn a_removed_path_loses_its_html_but_not_its_shared_body() {
        let world = World::new();
        let old = html("old.html", "<h1>old</h1>");
        world.publish(&[
            html("index.html", "<h1>home</h1>"),
            old.clone(),
            file("old.css", "text/css", "p{}"),
        ]);
        world.update("site").await.unwrap();
        world.forget_events();

        world.publish(&[html("index.html", "<h1>new</h1>")]);
        world.update("site").await.unwrap();
        assert_eq!(world.keys("delete"), [rewritten("site", "old.html")]);
        assert!(world.position("delete") > world.position("put"));
        assert!(world.object(&old.key()).is_some());
        assert_eq!(world.mapping("site").len(), 1);
    }

    #[tokio::test]
    async fn collected_unusable_or_unreadable_ones_are_fetched_again() {
        let page = html("index.html", "<h1>home</h1>");
        let spoil: [fn(&mut State, String); 3] = [
            |state, key| {
                state.collected.insert(key);
            },
            |state, key| {
                let metadata = &mut state.objects.get_mut(&key).unwrap().1;
                metadata.insert("uncompressedSize".into(), "not-a-number".into());
            },
            |state, key| {
                state.unreadable.insert(key);
            },
        ];
        for spoil in spoil {
            let world = World::new();
            world.publish(std::slice::from_ref(&page));
            world.update("site-a").await.unwrap();
            world.forget_events();
            spoil(&mut world.state(), page.key());

            world.update("site-b").await.unwrap();
            assert_eq!(world.fetched(), [page.cid()]);
            assert_eq!(world.bodies_put(), [page.key()]);
            assert!(world.object(&rewritten("site-b", "index.html")).is_some());
        }
    }

    #[tokio::test]
    async fn forced_and_unsynced_updates_trust_nothing_stored() {
        let world = World::new();
        let page = html("index.html", "<h1>home</h1>");
        world.publish(std::slice::from_ref(&page));
        world.update("site").await.unwrap();

        world.forget_events();
        world.update_with("site", forced()).await.unwrap();
        assert_eq!(world.fetched(), [page.cid()]);

        world.forget_events();
        let key = (DID.to_owned(), "site".to_owned());
        world.state().ledger.get_mut(&key).unwrap().cold_synced = false;
        world.update("site").await.unwrap();
        assert_eq!(world.fetched(), [page.cid()]);
        assert!(world.keys("touch").is_empty());
    }

    #[tokio::test]
    async fn forced_html_rewrites_come_from_storage() {
        let world = World::new();
        world.publish(&[
            html("index.html", "<h1>home</h1>"),
            file("a.css", "text/css", "a{}"),
        ]);
        world.update("site").await.unwrap();
        world.forget_events();
        let options = UpdateOptions {
            force_rewrite_html: true,
            ..Default::default()
        };
        world.update_with("site", options).await.unwrap();
        assert!(world.fetched().is_empty());
        assert_eq!(world.keys("put"), [rewritten("site", "index.html")]);
    }

    #[tokio::test]
    async fn legacy_encodings_are_undone() {
        let text = "<h1>decoded</h1>";
        let page = html("index.html", text);
        let gzipped = gzip(text.as_bytes()).unwrap();
        let cases = [
            (page.clone().base64(), text.as_bytes().to_vec(), None),
            (
                page.clone().gzipped().base64(),
                gzipped.clone(),
                Some("gzip"),
            ),
            // Text that is entirely base64 was uploaded without its flag.
            (page.clone().base64().undeclared(), text.into(), None),
            (page.clone().gzipped().undeclared(), gzipped, Some("gzip")),
            // Types that do not benefit from gzip are stored decoded.
            (
                file("logo.png", "image/png", "pixels").gzipped(),
                b"pixels".to_vec(),
                None,
            ),
            (
                file("_redirects", "text/plain", "/a /b 301").gzipped(),
                b"/a /b 301".to_vec(),
                None,
            ),
        ];
        for (file, stored, encoding) in cases {
            let world = World::new();
            world.publish(std::slice::from_ref(&file));
            world.update("site").await.unwrap();
            let (body, metadata) = world.object(&file.key()).unwrap();
            assert_eq!(body, stored);
            assert_eq!(metadata.get("encoding").map(String::as_str), encoding);
            assert_eq!(metadata["uncompressedSize"], file.content.len().to_string());
            // The next site finds the body reusable, except a sniffed encoding
            // the manifest contradicts, which only text types may have.
            world.forget_events();
            world.update("other").await.unwrap();
            assert!(world.fetched().is_empty(), "{}", file.name);
        }
    }
}

mod manifests {
    use super::*;

    #[tokio::test]
    async fn subfs_files_come_from_their_owner() {
        let world = World::new();
        let page = html("index.html", "<h1>elsewhere</h1>");
        let subject = "at://did:plc:other/place.wisp.subfs/files";
        let mut entry = world.entry(&page);
        entry["node"]["$type"] = "place.wisp.subfs#file".into();
        world.state().subfs.insert(
            subject.into(),
            json!({
                "$type": "place.wisp.subfs",
                "createdAt": "2024-01-01T00:00:00.000Z",
                "root": {"type": "directory", "entries": [entry]},
            }),
        );
        world.state().site = Some(site_record(vec![json!({"name": "docs", "node": {
            "$type": "place.wisp.fs#subfs", "type": "subfs", "subject": subject, "flat": false,
        }})]));
        world.update("site").await.unwrap();

        assert_eq!(
            world.state().fetched,
            [("did:plc:other".to_owned(), page.cid())]
        );
        assert_eq!(world.mapping("site")["docs/index.html"], page.key());
        let (_, metadata) = world.object(&rewritten("site", "docs/index.html")).unwrap();
        assert_eq!(metadata["sourceDid"], "did:plc:other");
    }

    #[tokio::test]
    async fn a_failing_subfs_leaves_the_site_as_it_was() {
        let world = World::new();
        world.state().site = Some(site_record(vec![json!({"name": "docs", "node": {
            "$type": "place.wisp.fs#subfs", "type": "subfs",
            "subject": "at://did:plc:other/place.wisp.subfs/gone",
        }})]));
        let error = world.update("site").await.unwrap_err();
        assert_eq!(
            *cause::<ExpansionError>(&error),
            ExpansionError::MissingRecord
        );
        assert!(world.state().events.is_empty());
    }

    #[tokio::test]
    async fn unsafe_names_never_reach_storage() {
        for name in ["..", ".", "a/b", "a\\b", "nul\0"] {
            let world = World::new();
            let mut entry = world.entry(&html("index.html", "<p>"));
            entry["name"] = name.into();
            world.state().site = Some(site_record(vec![directory("sub", vec![entry])]));
            let error = world.update("site").await.unwrap_err().to_string();
            assert!(error.starts_with("Unsafe filesystem entry name"), "{error}");
            assert!(world.state().events.is_empty());
        }
    }

    #[tokio::test]
    async fn sites_over_a_plan_limit_are_acknowledged_unchanged() {
        let world = World::new();
        let oversized = |size: u64| {
            let mut entry = html("a.html", "a").entry();
            entry["node"]["blob"]["size"] = (size / 2).into();
            let mut other = entry.clone();
            other["name"] = "b.html".into();
            other["node"]["blob"]["size"] = (size / 2 + 1).into();
            site_record(vec![entry, other])
        };
        world.state().site = Some(oversized(300 * 1024 * 1024));
        world.update("site").await.unwrap();
        assert!(world.state().events.is_empty());

        world.state().supporter = true;
        world.state().site = Some(oversized(700 * 1024 * 1024));
        world.update("site").await.unwrap();
        assert!(world.state().events.is_empty());
    }

    #[tokio::test]
    async fn an_absent_record_changes_nothing() {
        let world = World::new();
        world.update("site").await.unwrap();
        assert!(world.state().events.is_empty());
    }

    #[tokio::test]
    async fn expansion_past_the_file_limit_is_refused_before_writing() {
        let world = World::new();
        let big = "a".repeat(1_000_001);
        world.publish(&[file("_redirects", "text/plain", big.clone())]);
        let error = world.update("site").await.unwrap_err();
        assert!(matches!(cause(&error), WriteError::FileLogicalSize { .. }));
        assert_eq!(
            error.to_string(),
            "_redirects exceeds the 1000000-byte logical size limit"
        );
        world.publish(&[file("_redirects", "text/plain", big).gzipped()]);
        let error = world.update("site").await.unwrap_err();
        assert!(matches!(
            cause(&error),
            WriteError::DecompressionLimit { limit: 1_000_000 }
        ));
        assert!(world.keys("put").is_empty());
        // Hosting keeps failing closed: the marker stays until a repair.
        assert_eq!(world.count("publish Update"), 0);
    }
}

mod failures {
    use super::*;

    #[tokio::test]
    async fn broken_blobs_are_tried_twice_and_commit_nothing() {
        let page = html("index.html", "<html>good</html>");
        let break_blob: [fn(&mut State, String); 3] = [
            |state, cid| {
                state.blobs.remove(&cid);
            },
            |state, cid| {
                state.blobs.insert(cid, Bytes::new());
            },
            |state, cid| {
                state.blobs.insert(cid, Bytes::from_static(&[b'x'; 17]));
            },
        ];
        for break_blob in break_blob {
            let world = World::new();
            world.publish(&[
                html("index.html", "<html>old!</html>"),
                html("old.html", "o"),
            ]);
            world.update("site").await.unwrap();
            let before = world.mapping("site");
            world.publish(std::slice::from_ref(&page));
            break_blob(&mut world.state(), page.cid());
            world.forget_events();

            let error = world.update_with("site", forced()).await.unwrap_err();
            assert!(matches!(cause(&error), BlobError::Integrity(_)));
            assert_eq!(world.fetched().len(), 2);
            assert!(world.keys("put").is_empty() && world.keys("delete").is_empty());
            assert_eq!(world.mapping("site"), before);
            let (_, status) = world.state().progress.last().unwrap().clone();
            assert_eq!(
                status,
                json!({"status": "rejected", "reason": "invalidBlob"})
            );
            // The old version stays intact, so hosting may serve it again.
            assert_eq!(world.count("publish Updating"), 1);
            assert_eq!(world.count("publish Update"), 1);
            let tokens = world.state().tokens.clone();
            assert!(tokens[0].is_some() && tokens[0] == tokens[1]);
        }
    }

    #[tokio::test]
    async fn blobs_gone_with_their_record_are_not_a_rejection() {
        type Change = fn(&mut State);
        let change_record: [(Change, &str); 3] = [
            (|state| state.replaced_by = Some("newer"), "superseded"),
            (|state| state.site = None, "superseded"),
            // Not knowing whether the record stands is no reason to blame its blobs.
            (
                |state| {
                    state.site = None;
                    state.gateway_not_found = true;
                },
                "processing",
            ),
        ];
        for (change_record, expected) in change_record {
            let world = World::new();
            let page = html("index.html", "<p>");
            world.publish(std::slice::from_ref(&page));
            let hold = Arc::new(Notify::new());
            *world.memory().hold.lock().unwrap() = Some(hold.clone());
            let replace = async {
                while world.memory().active.load(Ordering::SeqCst) == 0 {
                    tokio::task::yield_now().await;
                }
                change_record(&mut world.state());
                world.state().blobs.remove(&page.cid());
                *world.memory().hold.lock().unwrap() = None;
                hold.notify_one();
            };
            let (result, ()) = tokio::join!(world.update("site"), replace);
            assert!(matches!(
                cause(&result.unwrap_err()),
                BlobError::Integrity(_)
            ));
            let (cid, status) = world.state().progress.last().unwrap().clone();
            assert_eq!((&*cid, &status["status"]), (RECORD_CID, &json!(expected)));
        }
    }

    #[tokio::test]
    async fn http_500_backs_the_blob_off() {
        let world = World::new();
        world.publish(&[html("index.html", "<p>")]);
        world.state().blob_status = Some(500);
        for _ in 0..2 {
            let error = world.update("site").await.unwrap_err();
            let WriteError::SiteBlobBackoff {
                did,
                rkey,
                failures,
                until_ms,
            } = cause(&error)
            else {
                panic!("{error:?}");
            };
            assert_eq!((did.as_str(), rkey.as_str(), *failures), (DID, "site", 1));
            assert!(*until_ms > chrono::Utc::now().timestamp_millis());
        }
        // The second update did not ask the PDS again.
        assert_eq!(world.fetched().len(), 1);
        assert_eq!(world.count("commit"), 0);
    }

    #[tokio::test]
    async fn other_statuses_are_ordinary_failures() {
        let world = World::new();
        world.publish(&[html("index.html", "<p>")]);
        world.state().blob_status = Some(503);
        let error = world.update("site").await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Failed to download files for {DID}/site")
        );
        assert_eq!(world.fetched().len(), 2);
        world.state().blob_status = None;
        world.update("site").await.unwrap();
    }

    #[tokio::test]
    async fn html_copies_are_optional_outside_a_repair() {
        let world = World::new();
        world.publish(&[html("index.html", "<p>")]);
        world.state().fail_put = Some("/.rewritten/".into());
        world.update("site").await.unwrap();
        assert_eq!(world.count("commit"), 1);
    }

    #[tokio::test]
    async fn deletes_are_retried_once() {
        for (failures, succeeds) in [(1, true), (2, false)] {
            let world = World::new();
            world.publish(&[html("index.html", "<p>"), html("old.html", "o")]);
            world.update("site").await.unwrap();
            world.forget_events();
            world.publish(&[html("index.html", "<p>")]);
            world.state().fail_delete = failures;
            assert_eq!(world.update("site").await.is_ok(), succeeds);
            assert_eq!(world.count("commit"), usize::from(succeeds));
            assert_eq!(world.count("publish Update"), 1);
        }
    }

    #[tokio::test]
    async fn at_most_three_blobs_are_in_memory_across_sites() {
        let world = Arc::new(World::new());
        let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
        let files: Vec<_> = names
            .iter()
            .map(|name| file(name, "image/png", *name))
            .collect();
        world.publish(&files);
        let (one, two) = tokio::join!(
            world.update_with("one", forced()),
            world.update_with("two", forced())
        );
        one.unwrap();
        two.unwrap();
        assert_eq!(world.memory().peak.load(Ordering::SeqCst), 3);
        assert_eq!(world.fetched().len(), 16);
    }

    #[tokio::test]
    async fn heavy_files_of_all_sites_share_one_window() {
        let world = World::with_window(3200);
        let heavy = |fill: u8| file("big.bin", "image/png", vec![fill; 2000]);
        let mut entries = Vec::new();
        for (name, fill) in [("a", 1), ("b", 2), ("c", 3), ("d", 4)] {
            let mut entry = world.entry(&heavy(fill));
            entry["name"] = name.into();
            entries.push(entry);
        }
        world.state().site = Some(site_record(entries));
        let (one, two) = tokio::join!(
            world.update_with("one", forced()),
            world.update_with("two", forced())
        );
        one.unwrap();
        two.unwrap();
        assert_eq!(world.memory().peak.load(Ordering::SeqCst), 1);
        assert_eq!(world.fetched().len(), 8);
    }

    #[tokio::test]
    async fn html_that_decodes_large_is_stored_and_reused() {
        let world = World::with_window(3200);
        let text = format!(r#"<a href="/x">{}</a>"#, " ".repeat(5000));
        let page = html("index.html", &text).gzipped();
        let rules = file("_redirects", "text/plain", "# ".repeat(4000)).gzipped();
        world.publish(&[page.clone(), rules.clone()]);
        world.update("one").await.unwrap();
        assert_eq!(world.object(&page.key()).unwrap().0, page.blob());
        assert_eq!(world.object(&rules.key()).unwrap().0, rules.content);
        world.forget_events();
        world.update("two").await.unwrap();
        assert!(world.fetched().is_empty());
        for site in ["one", "two"] {
            let expected = text.replace("/x", &format!("/{DID}/{site}/x"));
            assert_eq!(world.text(&rewritten(site, "index.html")), expected);
        }

        // A recorded size bounds the decoding, so a wrong one costs a download.
        {
            let mut state = world.state();
            let metadata = &mut state.objects.get_mut(&page.key()).unwrap().1;
            metadata.insert("uncompressedSize".into(), "10".into());
        }
        world.forget_events();
        world.update("three").await.unwrap();
        assert_eq!(world.fetched(), [page.cid()]);
        let (_, metadata) = world.object(&page.key()).unwrap();
        assert_eq!(metadata["uncompressedSize"], text.len().to_string());
    }

    #[tokio::test]
    async fn cancelling_leaves_the_queue_for_memory() {
        let world = Arc::new(World::with_window(3200));
        world.publish(&[file("big.bin", "image/png", vec![1; 2000])]);
        let hold = Arc::new(Notify::new());
        *world.memory().hold.lock().unwrap() = Some(hold.clone());
        let resources = Resources::new(None, None, None);
        let holder = {
            let (world, resources) = (world.clone(), resources.clone());
            tokio::spawn(async move { world.engine.preflight(DID, "one", &resources).await })
        };
        while world.memory().active.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        let cancelled = Resources::new(Some(Duration::from_millis(20)), None, None);
        let error = world.engine.preflight(DID, "two", &cancelled).await;
        assert!(matches!(cause(&error.unwrap_err()), Aborted::Deadline));
        assert!(!holder.is_finished());
        hold.notify_one();
        holder.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn cancelling_stops_downloads_and_commits_nothing() {
        let world = Arc::new(World::new());
        world.publish(&[html("a.html", "a"), html("b.html", "b")]);
        *world.memory().hold.lock().unwrap() = Some(Arc::new(Notify::new()));
        let cancel = CancellationToken::new();
        let resources = Resources::new(None, None, Some(&cancel));
        let update = tokio::spawn({
            let world = world.clone();
            async move { world.update_with("site", with_resources(&resources)).await }
        });
        while world.memory().active.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
        let error = update.await.unwrap().unwrap_err();
        assert!(matches!(cause(&error), Aborted::Cancelled), "{error:?}");
        assert!(world.keys("put").is_empty());
        assert_eq!(world.count("commit"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_attempt_after_the_deadline_fetches_only_what_is_missing() {
        let world = World::new();
        world.publish(&[
            html("a.html", "a"),
            html("b.html", "b"),
            html("c.html", "c"),
        ]);
        let slow = Arc::new(Notify::new());
        *world.memory().hold.lock().unwrap() = Some(slow.clone());
        let resources = Resources::new(Some(Duration::from_secs(15)), None, None);
        let one_arrives = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            slow.notify_one();
        };
        let update = world.update_with("site", with_resources(&resources));
        let (result, ()) = tokio::join!(update, one_arrives);
        assert!(matches!(cause(&result.unwrap_err()), Aborted::Deadline));
        assert_eq!(world.state().fetched.len(), 1);
        assert_eq!(world.count("commit"), 0);

        *world.memory().hold.lock().unwrap() = None;
        world.update("site").await.unwrap();
        assert_eq!(world.state().fetched.len(), 3);
        assert_eq!(world.count("commit"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_deadline_during_the_cutover_does_not_cut_it_short() {
        let world = World::new();
        world.publish(&[html("a.html", "a")]);
        *world.memory().commit_takes.lock().unwrap() = Duration::from_secs(60);
        let resources = Resources::new(Some(Duration::from_secs(30)), None, None);
        let update = world.update_with("site", with_resources(&resources));
        update.await.unwrap();
        assert!(world.position("commit") < world.position("publish Update"));
    }

    #[tokio::test]
    async fn an_expired_deadline_starts_nothing() {
        let world = World::new();
        world.publish(&[html("a.html", "a")]);
        let resources = Resources::new(Some(Duration::from_millis(1)), None, None);
        tokio::time::sleep(Duration::from_millis(20)).await;
        let error = world
            .update_with("site", with_resources(&resources))
            .await
            .unwrap_err();
        assert!(matches!(cause(&error), Aborted::Deadline), "{error:?}");
        assert!(world.state().events.is_empty());
    }
}

mod deletes {
    use super::*;

    async fn stored_site() -> World {
        let world = World::new();
        world.publish(&[html("a.html", "a"), html("b.html", "b")]);
        world.update("site").await.unwrap();
        world.forget_events();
        world.state().site = None;
        world
    }

    #[tokio::test]
    async fn a_gateway_404_cannot_confirm_a_delete_hint() {
        let world = stored_site().await;
        world.state().gateway_not_found = true;
        assert!(world.engine.delete_site(DID, "site", None).await.is_err());
        assert!(
            world
                .engine
                .reconcile_settings(DID, "site", None)
                .await
                .is_err()
        );
        assert!(world.state().events.is_empty());
        assert_eq!(world.mapping("site").len(), 2);
    }

    #[tokio::test]
    async fn mark_first_then_files_then_ledger_then_clear() {
        let world = stored_site().await;
        world.engine.delete_site(DID, "site", None).await.unwrap();
        let state = world.state();
        assert_eq!(state.events.len(), 5);
        assert_eq!(state.events[0], "publish Updating");
        assert_eq!(state.events[3..], ["tombstone", "publish Delete"]);
        assert!(state.tokens[0].is_some() && state.tokens[0] == state.tokens[1]);
        // Shared bodies are the collector's to remove.
        assert!(state.objects.keys().all(|key| key.starts_with("cas/")));
        assert_eq!(state.objects.len(), 2);
    }

    #[tokio::test]
    async fn a_failure_leaves_the_marker_for_the_retry() {
        let world = stored_site().await;
        world.state().fail_delete = 1;
        assert!(world.engine.delete_site(DID, "site", None).await.is_err());
        assert_eq!(world.count("tombstone"), 0);
        assert_eq!(world.count("publish Delete"), 0);
        world.engine.delete_site(DID, "site", None).await.unwrap();
        assert_eq!(world.count("tombstone"), 1);
    }

    #[tokio::test]
    async fn a_recreated_site_is_written_instead() {
        let world = stored_site().await;
        let page = html("new.html", "n");
        world.publish(std::slice::from_ref(&page));
        world.engine.delete_site(DID, "site", None).await.unwrap();
        assert_eq!(world.count("tombstone"), 0);
        assert_eq!(world.fetched(), [page.cid()]);
        assert_eq!(world.mapping("site").len(), 1);
    }
}

mod settings {
    use super::*;

    fn record(listing: bool) -> Value {
        json!({"$type": "place.wisp.settings", "directoryListing": listing, "indexFiles": ["a"]})
    }

    #[tokio::test]
    async fn follow_the_record_not_the_event() {
        let world = World::new();
        world.state().settings = Some(Ok(record(true)));
        world
            .engine
            .reconcile_settings(DID, "site", None)
            .await
            .unwrap();
        {
            let state = world.state();
            assert_eq!(state.events, ["settings", "publish Settings"]);
            let (cid, saved) = &state.saved_settings[0];
            assert_eq!(cid, "settings-record");
            assert_eq!(saved.directory_listing, Some(true));
            // Absent stays absent: the projection's default differs from the lexicon's.
            assert_eq!(saved.clean_urls, None);
        }
        world.forget_events();
        world.state().settings = None;
        world
            .engine
            .reconcile_settings(DID, "site", None)
            .await
            .unwrap();
        assert_eq!(
            world.state().events,
            ["delete-settings", "publish Settings"]
        );
    }

    #[tokio::test]
    async fn uncertain_lookups_change_nothing() {
        for error in [LookupError::PdsUnresolved, LookupError::InvalidRecord] {
            let world = World::new();
            let code = error.code();
            world.state().settings = Some(Err(error));
            let error = world
                .engine
                .reconcile_settings(DID, "site", None)
                .await
                .unwrap_err();
            assert_eq!(cause::<LookupError>(&error).code(), code);
            assert!(world.state().events.is_empty());
        }
    }

    #[tokio::test]
    async fn are_projected_with_the_site_but_never_block_it() {
        let world = World::new();
        world.publish(&[html("a.html", "a")]);
        world.state().settings = Some(Ok(record(false)));
        world.update("site").await.unwrap();
        assert!(world.position("commit") < world.position("settings"));
        assert_eq!(world.count("publish Settings"), 0);

        world.state().settings = Some(Err(LookupError::PdsUnresolved));
        world.update("site").await.unwrap();
        assert_eq!(world.count("commit"), 2);
        assert_eq!(world.count("settings"), 1);
        assert_eq!(world.count("delete-settings"), 0);
    }
}

mod repairs {
    use super::*;

    async fn preflight(world: &World) -> VerifiedRepairRequest {
        let resources = Resources::new(None, None, None);
        let verified = world
            .engine
            .preflight(DID, "site", &resources)
            .await
            .unwrap();
        world.forget_events();
        VerifiedRepairRequest {
            token: "token".into(),
            record_cid: verified.record_cid,
            manifest_fingerprint: verified.manifest_fingerprint,
        }
    }

    fn repair(request: &VerifiedRepairRequest, world: &Arc<World>) -> UpdateOptions {
        let world = world.clone();
        UpdateOptions {
            verified_repair: Some(request.clone()),
            // A repair publishes whatever its caller asked for.
            skip_invalidation: true,
            on_verified_repair_complete: Some(Arc::new(move |proof: VerifiedRepairProof| {
                let world = world.clone();
                Box::pin(async move {
                    assert!(world.memory().lock.try_lock().is_err(), "lock is held");
                    world
                        .memory()
                        .log(format!("proof {}", proof.invalidation_stream_id));
                    Ok(())
                })
            })),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn verify_without_writing() {
        let world = World::new();
        world.publish(&[html("a.html", "a"), html("b.html", "bc")]);
        let resources = Resources::new(None, None, None);
        let verified = world
            .engine
            .preflight(DID, "site", &resources)
            .await
            .unwrap();
        assert_eq!((verified.file_count, verified.total_bytes), (2, 3));
        assert_eq!(world.fetched().len(), 2);
        assert!(world.state().events.is_empty());

        world.state().blobs.clear();
        let error = world
            .engine
            .preflight(DID, "site", &resources)
            .await
            .unwrap_err();
        assert!(matches!(cause(&error), BlobError::Integrity(_)));
    }

    #[tokio::test]
    async fn prove_only_after_storing_and_publishing() {
        let world = Arc::new(World::new());
        world.publish(&[html("index.html", "<p>")]);
        world.update("site").await.unwrap();
        let request = preflight(&world).await;
        world
            .update_with("site", repair(&request, &world))
            .await
            .unwrap();
        assert_eq!(world.fetched().len(), 1);
        let state = world.state();
        let order: Vec<_> = state
            .events
            .iter()
            .map(|event| event.split(" cas/").next().unwrap())
            .collect();
        let html_copy = format!("put {}", rewritten("site", "index.html"));
        assert_eq!(
            order,
            [
                "publish Updating",
                "register",
                "put",
                &html_copy,
                "commit",
                "publish Update",
                "proof 123-0",
            ]
        );
    }

    #[tokio::test]
    async fn stop_on_a_changed_source() {
        let world = Arc::new(World::new());
        world.publish(&[html("index.html", "<p>")]);
        let request = preflight(&world).await;
        world.publish(&[html("index.html", "<b>")]);
        let error = world
            .update_with("site", repair(&request, &world))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Verified repair source changed");
        assert!(world.state().events.is_empty());

        world.state().site = None;
        let error = world
            .update_with("site", repair(&request, &world))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Verified repair site is absent");
    }

    #[tokio::test]
    async fn fail_with_their_publication_or_callback() {
        let world = Arc::new(World::new());
        world.publish(&[html("index.html", "<p>")]);
        let request = preflight(&world).await;
        world.state().strict_fails = true;
        let error = world
            .update_with("site", repair(&request, &world))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "redis unavailable");
        assert!(world.keys("proof").is_empty());

        world.state().strict_fails = false;
        let mut options = repair(&request, &world);
        options.on_verified_repair_complete = Some(Arc::new(|_| {
            Box::pin(async { Err(anyhow!("receipt refused")) })
        }));
        let error = world.update_with("site", options).await.unwrap_err();
        assert_eq!(error.to_string(), "receipt refused");
    }

    #[tokio::test]
    async fn never_leave_a_stale_html_copy() {
        let world = Arc::new(World::new());
        // HTML by MIME type only, so the writer makes no copy of its own.
        world.publish(&[html("page.shtml", "<p>")]);
        let stale = rewritten("site", "page.shtml");
        let object = (Bytes::from_static(b"stale"), HashMap::new());
        world.state().objects.insert(stale.clone(), object.clone());
        let request = preflight(&world).await;
        world
            .update_with("site", repair(&request, &world))
            .await
            .unwrap();
        assert!(world.object(&stale).is_none());

        let stale = rewritten("site", "index.html");
        world.publish(&[html("index.html", "<p>")]);
        world.state().objects.insert(stale, object);
        let request = preflight(&world).await;
        world.state().fail_put = Some("/.rewritten/".into());
        let error = world
            .update_with("site", repair(&request, &world))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Failed to download files for {DID}/site")
        );
        assert_eq!(world.count("commit"), 0);
        assert!(world.keys("proof").is_empty());
    }

    #[tokio::test]
    async fn refuse_originals_that_shadow_html_copies() {
        let world = Arc::new(World::new());
        let page = world.entry(&html("index.html", "<p>"));
        world.state().site = Some(site_record(vec![
            page.clone(),
            directory(".rewritten", vec![page]),
        ]));
        let resources = Resources::new(None, None, None);
        let error = world
            .engine
            .preflight(DID, "site", &resources)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("overlapping original and derived")
        );
        assert!(world.fetched().is_empty());
    }

    #[tokio::test]
    async fn give_up_waiting_for_quota_at_the_deadline() {
        let world = World::new();
        world.publish(&[html("index.html", "<p>")]);
        world.memory().quota_hangs.store(true, Ordering::SeqCst);
        let resources = Resources::new(Some(Duration::from_millis(10)), None, None);
        let error = world
            .engine
            .preflight(DID, "site", &resources)
            .await
            .unwrap_err();
        assert!(matches!(cause(&error), Aborted::Deadline));
        assert!(world.fetched().is_empty());
    }
}

mod taken_down {
    use super::*;

    const OTHER: &str = "did:plc:other";

    fn site_uri() -> String {
        format!("at://{DID}/place.wisp.fs/site")
    }

    /// A stored site whose owner has published again and was then forbidden.
    async fn forbidden(subject: String, standing: Option<Standing>) -> World {
        let world = World::new();
        world.publish(&[html("index.html", "old"), file("a.css", "text/css", "a{}")]);
        world.update("site").await.unwrap();
        world.publish(&[html("index.html", "new")]);
        world.state().settings = Some(Ok(json!({"cleanUrls": true})));
        world.state().standings.insert(subject, standing);
        world.forget_events();
        world.state().requests = 0;
        world
    }

    fn repair() -> UpdateOptions {
        UpdateOptions {
            verified_repair: Some(VerifiedRepairRequest {
                token: "t".into(),
                record_cid: RECORD_CID.into(),
                manifest_fingerprint: "f".into(),
            }),
            ..Default::default()
        }
    }

    fn is_taken_down(result: Result<impl std::fmt::Debug>) {
        let error = result.unwrap_err();
        assert!(crate::is_taken_down(&error), "{error:?}");
    }

    #[tokio::test]
    async fn a_site_or_account_is_never_fetched_and_its_copies_go() {
        for subject in [site_uri(), DID.into()] {
            for work in ["update", "create", "delete", "enforce"] {
                let world = forbidden(subject.clone(), Some(Standing::Purge)).await;
                if work == "create" {
                    world.state().ledger.clear();
                }
                match work {
                    "delete" => world.engine.delete_site(DID, "site", None).await,
                    "enforce" => world.engine.enforce_takedown(DID, "site", None).await,
                    _ => world.update("site").await,
                }
                .unwrap();
                assert_eq!(world.state().requests, 0, "{work}");
                assert_eq!(world.count("missed site"), 1);
                if work == "create" {
                    assert_eq!(world.count("purged"), 0);
                    continue;
                }
                let own = format!("{DID}/site/");
                let left = world.memory().list(&own).await.unwrap();
                assert!(left.is_empty(), "{left:?}");
                assert!(world.position("delete") < world.position("purged"));
                assert!(world.position("purged") < world.position("publish Delete"));
            }
        }
    }

    #[tokio::test]
    async fn what_must_be_kept_stays_exactly_as_it_is() {
        for subject in [site_uri(), DID.into()] {
            let world = forbidden(subject, Some(Standing::Keep)).await;
            let before = world.state().objects.clone();
            world.update("site").await.unwrap();
            world.engine.delete_site(DID, "site", None).await.unwrap();
            let settings = world.engine.reconcile_settings(DID, "site", None).await;
            settings.unwrap();
            world
                .engine
                .enforce_takedown(DID, "site", None)
                .await
                .unwrap();
            assert_eq!(world.state().requests, 0);
            assert_eq!(world.state().events, ["missed site"; 4]);
            assert_eq!(world.state().objects, before);
            assert_eq!(world.mapping("site").len(), 2);
        }
    }

    #[tokio::test]
    async fn settings_are_left_alone_and_repairs_refuse() {
        for standing in [Standing::Purge, Standing::Keep] {
            let world = forbidden(DID.into(), Some(standing)).await;
            is_taken_down(world.update_with("site", repair()).await);
            let resources = Resources::new(None, None, None);
            is_taken_down(world.engine.preflight(DID, "site", &resources).await);
            assert!(world.state().events.is_empty());
            let settings = world.engine.reconcile_settings(DID, "site", None).await;
            settings.unwrap();
            assert!(world.state().saved_settings.is_empty());
            assert_eq!(world.state().requests, 0);
        }
    }

    #[tokio::test]
    async fn an_unknown_standing_is_an_error_to_try_again() {
        let world = forbidden(DID.into(), None).await;
        let resources = Resources::new(None, None, None);
        let engine = &world.engine;
        for result in [
            world.update("site").await,
            engine.delete_site(DID, "site", None).await,
            engine.reconcile_settings(DID, "site", None).await,
            engine.preflight(DID, "site", &resources).await.map(drop),
            engine.require_readable(DID, "site").await,
            engine.require_readable_account(DID).await,
        ] {
            let error = result.unwrap_err();
            assert!(!crate::is_taken_down(&error), "{error:?}");
        }
        assert_eq!(world.state().requests, 0);
        assert!(world.state().events.is_empty());
    }

    #[tokio::test]
    async fn other_sites_of_the_account_go_on() {
        let world = forbidden(site_uri(), Some(Standing::Purge)).await;
        world.update("blog").await.unwrap();
        assert_eq!(world.mapping("blog").len(), 1);
        let gone = world.engine.enforce_takedown(DID, "blog", None).await;
        assert!(gone.is_err(), "whoever asked has to read the site instead");
    }

    /// A site that mounts a SubFS record of another account.
    fn mounting() -> World {
        let world = World::new();
        let shared = world.entry(&file("app.css", "text/css", "body{}"));
        let uri = format!("at://{OTHER}/place.wisp.subfs/chunk");
        let root = json!({"type": "directory", "entries": [shared]});
        let record = json!({
            "$type": "place.wisp.subfs", "createdAt": "2024-01-01T00:00:00.000Z", "root": root,
        });
        world.state().subfs.insert(uri.clone(), record);
        world.state().site = Some(site_record(vec![json!({"name": "assets", "node": {
            "$type": "place.wisp.fs#subfs", "type": "subfs", "flat": false, "subject": uri,
        }})]));
        world
    }

    #[tokio::test]
    async fn another_site_cannot_draw_files_from_the_account() {
        let world = mounting();
        world.update("site").await.unwrap();
        for standing in [Standing::Purge, Standing::Keep] {
            world.state().standings.insert(OTHER.into(), Some(standing));
            world.state().requests = 0;
            let error = world.update_with("site", forced()).await.unwrap_err();
            assert_eq!(cause::<ExpansionError>(&error).code(), "FETCH_FAILED");
            // Only the site's own record.
            assert_eq!(world.state().requests, 1);
            assert_eq!(world.mapping("site").len(), 1);
        }
    }

    async fn downloading(world: &World) {
        while world.memory().active.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_takedown_stops_the_download_under_way() {
        for (subject, refused) in [(DID, false), (OTHER, true)] {
            let world = mounting();
            *world.memory().hold.lock().unwrap() = Some(Arc::new(Notify::new()));
            let take_down = async {
                downloading(&world).await;
                let purge = Some(Standing::Purge);
                world.state().standings.insert(subject.into(), purge);
            };
            let (result, ()) = tokio::join!(world.update("site"), take_down);
            assert_eq!(world.count("commit"), 0);
            assert!(world.fetched().is_empty());
            match refused {
                true => is_taken_down(result),
                false => {
                    result.unwrap();
                    assert_eq!(world.count("missed site"), 1);
                }
            }
        }
    }

    /// The download ends before the next look at the standing.
    #[tokio::test(start_paused = true)]
    async fn a_hold_placed_during_the_last_download_keeps_the_stored_version() {
        let world = World::new();
        world.publish(&[file("a.css", "text/css", "old")]);
        world.update("site").await.unwrap();
        let before = world.mapping("site");
        world.publish(&[file("a.css", "text/css", "new")]);
        let release = Arc::new(Notify::new());
        *world.memory().hold.lock().unwrap() = Some(release.clone());
        let place_hold = async {
            downloading(&world).await;
            let keep = Some(Standing::Keep);
            world.state().standings.insert(DID.into(), keep);
            release.notify_waiters();
        };
        let (result, ()) = tokio::join!(world.update("site"), place_hold);
        result.unwrap();
        assert_eq!(world.mapping("site"), before);
        assert_eq!(world.count("missed site"), 1);
    }

    #[tokio::test]
    async fn a_hold_placed_during_the_lookup_outlives_the_owners_delete() {
        let world = World::new();
        world.publish(&[html("index.html", "old")]);
        world.update("site").await.unwrap();
        world.forget_events();
        world.state().site = None;
        world.state().standing_after_lookup = Some((DID.into(), Standing::Keep));
        world.engine.delete_site(DID, "site", None).await.unwrap();
        assert_eq!(world.state().events, ["missed site"]);
        assert_eq!(world.mapping("site").len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_takedown_stops_a_preflight_under_way() {
        let world = mounting();
        *world.memory().hold.lock().unwrap() = Some(Arc::new(Notify::new()));
        let resources = Resources::new(None, None, None);
        let take_down = async {
            downloading(&world).await;
            let keep = Some(Standing::Keep);
            world.state().standings.insert(DID.into(), keep);
        };
        let preflight = world.engine.preflight(DID, "site", &resources);
        let (result, ()) = tokio::join!(preflight, take_down);
        is_taken_down(result);
    }

    #[tokio::test]
    async fn bodies_are_claimed_before_any_is_looked_at() {
        let world = World::new();
        let style = file("a.css", "text/css", "a{}");
        world.publish(std::slice::from_ref(&style));
        world.update("one").await.unwrap();
        assert_eq!(world.keys("claim"), [style.key()]);
        assert!(world.position("claim") < world.position("register"));
        world.forget_events();
        world.update("two").await.unwrap();
        assert_eq!(world.keys("claim"), [style.key()]);
        assert!(world.position("claim") < world.position("touch"));
    }
}

//! The serving pipeline over fake storage and site rows.
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

use anyhow::anyhow;
use axum::{body::to_bytes, response::Response};
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;
use wisp_cache::{Invalidated, LoadedSite, Manifest, Settings, SharedError, Unknown};
use wisp_runtime::Env;
use wisp_store::{
    Body, Kind, Metadata, Object, Source, StorageUnavailable, Store, StreamObject, WarmFile,
};
use wispplace_core::blob::compute_cid;

use crate::{
    FileRequest, Origin, RedirectNotFound,
    backend::{Sites, Storage},
    engine::Engine,
    unavailable::Cause,
};

const DID: &str = "did:plc:test";
const RKEY: &str = "site";

#[derive(Clone)]
enum Answer {
    Object {
        data: Bytes,
        metadata: HashMap<String, String>,
        checksum: String,
    },
    Missing,
    /// Storage is down.
    Outage,
    /// Any other failure.
    Broken,
}

fn object(data: impl Into<Bytes>, metadata: &[(&str, &str)]) -> Answer {
    Answer::Object {
        data: data.into(),
        metadata: metadata
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        checksum: "sum".into(),
    }
}

fn outage() -> anyhow::Error {
    let kind = Kind::Timeout;
    StorageUnavailable {
        operation: "get",
        kind,
    }
    .into()
}

#[derive(Default)]
struct StorageState {
    objects: Mutex<HashMap<String, Answer>>,
    /// Answers given once each before the ones in `objects`.
    queued: Mutex<HashMap<String, VecDeque<(Source, Answer)>>>,
    tier: Mutex<Option<Source>>,
    opened: Mutex<Vec<String>>,
    evicted: Mutex<Vec<String>>,
    evict_fails: AtomicBool,
    /// Makes evictions wait for the test.
    evict_gate: Mutex<Option<Arc<Notify>>>,
    healed: Mutex<Vec<String>>,
    cannot_heal: AtomicBool,
    streams_dropped: Arc<AtomicUsize>,
    chunks_read: Arc<AtomicUsize>,
}

#[derive(Clone, Default)]
struct FakeStorage(Arc<StorageState>);

impl FakeStorage {
    fn next(&self, key: &str) -> (Source, Answer) {
        let queued = self
            .0
            .queued
            .lock()
            .unwrap()
            .get_mut(key)
            .and_then(VecDeque::pop_front);
        queued.unwrap_or_else(|| {
            let tier = self.0.tier.lock().unwrap().unwrap_or(Source::Cold);
            let objects = self.0.objects.lock().unwrap();
            (tier, objects.get(key).cloned().unwrap_or(Answer::Missing))
        })
    }

    fn read(&self, key: &str) -> anyhow::Result<Option<Object>> {
        let (source, answer) = self.next(key);
        match answer {
            Answer::Object {
                data,
                metadata,
                checksum,
            } => {
                let info = Metadata {
                    checksum,
                    ..Metadata::for_body(key, &data, metadata)
                };
                Ok(Some(Object {
                    data,
                    metadata: info.custom.clone(),
                    info: Arc::new(info),
                    source,
                }))
            }
            Answer::Missing => Ok(None),
            Answer::Outage => Err(outage()),
            Answer::Broken => Err(anyhow!("broken")),
        }
    }

    fn opened(&self, key: &str) -> usize {
        let opened = self.0.opened.lock().unwrap();
        opened.iter().filter(|other| *other == key).count()
    }
}

struct CountDrop(Arc<AtomicUsize>);
impl Drop for CountDrop {
    fn drop(&mut self) {
        self.0.fetch_add(1, SeqCst);
    }
}

impl Storage for FakeStorage {
    async fn get(&self, key: &str) -> anyhow::Result<Option<Object>> {
        self.read(key)
    }

    /// Each tier delivers the body the way the real one does for large objects.
    async fn open(&self, key: &str) -> anyhow::Result<Option<StreamObject>> {
        self.0.opened.lock().unwrap().push(key.to_owned());
        // A real read suspends, so concurrent requests overlap.
        tokio::task::yield_now().await;
        let Some(object) = self.read(key)? else {
            return Ok(None);
        };
        let body = match object.source {
            Source::Hot | Source::Coalesced => Body::Full(object.data),
            Source::Warm => {
                let mut file = tempfile::tempfile()?;
                file.write_all(&object.data)?;
                Body::File(WarmFile::new(file, object.data.len() as u64))
            }
            Source::Cold => {
                let dropped = CountDrop(self.0.streams_dropped.clone());
                let read = self.0.chunks_read.clone();
                let chunks: Vec<_> = object
                    .data
                    .chunks(100)
                    .map(Bytes::copy_from_slice)
                    .collect();
                let chunks = stream::iter(chunks).map(move |chunk| {
                    let _owned = &dropped;
                    read.fetch_add(1, SeqCst);
                    Ok(chunk)
                });
                Body::Stream(chunks.boxed())
            }
        };
        Ok(Some(StreamObject {
            body,
            metadata: object.metadata,
            info: object.info,
            source: object.source,
            ranges: None,
        }))
    }

    async fn evict(&self, key: &str) -> anyhow::Result<()> {
        self.0.evicted.lock().unwrap().push(key.to_owned());
        let gate = self.0.evict_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        if self.0.evict_fails.load(SeqCst) {
            return Err(anyhow!("warm disk delete failed"));
        }
        Ok(())
    }

    async fn add_source_cid(&self, key: &str, _: &str, _: &str) -> anyhow::Result<bool> {
        self.0.healed.lock().unwrap().push(key.to_owned());
        Ok(!self.0.cannot_heal.load(SeqCst))
    }
}

#[derive(Default)]
struct SitesState {
    site: Mutex<Option<LoadedSite>>,
    updating: AtomicBool,
    unknown: Mutex<Option<Unknown>>,
    enqueued: Mutex<Vec<String>>,
    clients: Mutex<Vec<String>>,
    warmed: AtomicUsize,
}

#[derive(Clone, Default)]
struct FakeSites(Arc<SitesState>);

impl Sites for FakeSites {
    async fn load(&self, _: &str, _: &str) -> Result<Option<LoadedSite>, SharedError> {
        Ok(self.0.site.lock().unwrap().clone())
    }
    fn is_updating(&self, _: &str, _: &str) -> bool {
        self.0.updating.load(SeqCst)
    }
    async fn enqueue(&self, _: &str, _: &str, reason: &str) -> &'static str {
        self.0.enqueued.lock().unwrap().push(reason.to_owned());
        "enqueued"
    }
    async fn unknown_site(&self, _: &str, _: &str, client: &str) -> Unknown {
        self.0.clients.lock().unwrap().push(client.to_owned());
        self.0.unknown.lock().unwrap().unwrap_or(Unknown::Absent)
    }
    fn warm_html(&self, _: &str, _: &str, _: &Arc<Manifest>) {
        self.0.warmed.fetch_add(1, SeqCst);
    }
}

struct Site {
    storage: FakeStorage,
    sites: FakeSites,
    engine: Arc<Engine<FakeStorage, FakeSites>>,
    // Holds the spool directory.
    _dir: tempfile::TempDir,
}

fn key(path: &str) -> String {
    let name: String = path.bytes().map(|b| format!("{b:02x}")).collect();
    let extension = path.rsplit_once('.').map(|(_, extension)| extension);
    let suffix = extension.map_or(String::new(), |extension| format!(".{extension}"));
    format!("cas/{name}.01234567{suffix}")
}

/// Headers of a request that is not a page load, so 503s are plain.
const PLAIN: &[(&str, &str)] = &[];

impl Site {
    /// A site whose manifest gives every path the CID `cid`, and which stores nothing yet.
    fn new(paths: &[&str], settings: Option<Settings>) -> Self {
        let cids: Vec<_> = paths.iter().map(|path| (*path, "cid")).collect();
        Self::with_cids(&cids, settings)
    }

    fn with_cids(cids: &[(&str, &str)], settings: Option<Settings>) -> Self {
        let column = |value: fn((&str, &str)) -> Value| -> Value {
            let entries = cids.iter().map(|entry| (entry.0.to_owned(), value(*entry)));
            Value::Object(entries.collect())
        };
        let manifest = Manifest::from_json(
            &column(|(_, cid)| json!(cid)),
            &column(|(path, _)| json!(key(path))),
        );
        Self::from_row(manifest, settings)
    }

    fn from_row(manifest: Manifest, settings: Option<Settings>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let env = Env::from([(
            "CACHE_DIR".into(),
            dir.path().join("sites").to_str().unwrap().to_owned(),
        )]);
        let (storage, sites) = (FakeStorage::default(), FakeSites::default());
        *sites.0.site.lock().unwrap() = Some((Arc::new(manifest), settings.map(Arc::new)));
        let engine = Arc::new(Engine::new(&env, storage.clone(), sites.clone()));
        Self {
            storage,
            sites,
            engine,
            _dir: dir,
        }
    }

    fn put(&self, path: &str, answer: Answer) {
        let mut objects = self.storage.0.objects.lock().unwrap();
        objects.insert(key(path), answer);
    }

    fn queue(&self, path: &str, answers: impl IntoIterator<Item = (Source, Answer)>) {
        let mut queued = self.storage.0.queued.lock().unwrap();
        queued.insert(key(path), answers.into_iter().collect());
    }

    async fn request(
        &self,
        path: &str,
        method: Method,
        headers: &[(&'static str, &str)],
    ) -> anyhow::Result<Response> {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(*name, value.parse()?);
        }
        let request = FileRequest {
            did: DID,
            rkey: RKEY,
            path,
            query: None,
            method: &method,
            headers: &map,
        };
        self.engine.serve(request, Origin::Domain).await
    }

    async fn get(&self, path: &str) -> (u16, String) {
        let response = self.request(path, Method::GET, PLAIN).await.unwrap();
        let status = response.status().as_u16();
        (status, text(response).await)
    }

    fn enqueued(&self) -> Vec<String> {
        std::mem::take(&mut self.sites.0.enqueued.lock().unwrap())
    }

    fn evictions(&self) -> usize {
        self.storage.0.evicted.lock().unwrap().len()
    }
}

async fn text(response: Response) -> String {
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&body).into_owned()
}

async fn settle() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

fn stale(source: Source) -> (Source, Answer) {
    (source, object("stale bytes", &[("sourceCid", "old")]))
}
fn fresh() -> Answer {
    object(
        "fresh bytes",
        &[("sourceCid", "cid"), ("mimeType", "text/plain")],
    )
}

#[derive(Deserialize)]
struct Golden {
    did: String,
    rkey: String,
    base: String,
    sites: Vec<GoldenSite>,
}

#[derive(Deserialize)]
struct GoldenSite {
    name: String,
    file_cids: Value,
    file_objects: Value,
    settings: Option<GoldenSettings>,
    objects: HashMap<String, GoldenObject>,
    requests: Vec<GoldenRequest>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoldenSettings {
    directory_listing: bool,
    clean_urls: bool,
    spa_mode: Option<String>,
    custom404: Option<String>,
    index_files: Option<Value>,
    headers: Option<Value>,
}

#[derive(Deserialize)]
struct GoldenObject {
    data: String,
    checksum: String,
    metadata: HashMap<String, String>,
}

#[derive(Deserialize)]
struct GoldenRequest {
    path: String,
    query: Option<String>,
    head: bool,
    origin: String,
    tier: String,
    headers: HashMap<String, String>,
    expected: Expected,
}

#[derive(Deserialize)]
struct Expected {
    status: u16,
    headers: BTreeMap<String, String>,
    /// The body was compressed for this response, so only what it decodes to is fixed.
    #[serde(default)]
    made: bool,
    text: Option<String>,
    sha256: Option<String>,
    #[serde(default)]
    redirect404: bool,
    #[serde(default)]
    enqueued: Vec<String>,
    cause: Option<(String, String)>,
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().copied().map(char::from).collect()
}

/// Requests and replies recorded from the TypeScript service at 59348eed.
#[tokio::test]
async fn answers_match_the_typescript_service() {
    let golden: Golden =
        serde_json::from_str(include_str!("../tests/fixtures/golden.json")).unwrap();
    let (mut total, mut cut_404s, mut failures) = (0, 0, Vec::new());
    for site in &golden.sites {
        for request in &site.requests {
            total += 1;
            let replayed = if is_cut_404(&request.expected) {
                cut_404s += 1;
                replay_cut_404(&golden, site, request).await
            } else {
                replay(&golden, site, request).await
            };
            if let Err(difference) = replayed {
                let GoldenRequest {
                    path,
                    query,
                    head,
                    origin,
                    tier,
                    headers,
                    ..
                } = request;
                failures.push(format!(
                    "{}: /{path} query={query:?} head={head} {origin} {tier} {headers:?}\n{difference}",
                    site.name
                ));
            }
        }
    }
    assert!(total > 2_000);
    assert_eq!(cut_404s, CUT_404S);
    assert!(
        failures.is_empty(),
        "{} of {total} differ:\n{}",
        failures.len(),
        failures[..failures.len().min(25)].join("\n")
    );
}

/// How many recordings [`is_cut_404`] sets apart.
const CUT_404S: usize = 50;

/// The TypeScript service applied ranges and conditions to the body of a 404 too: it sent part of
/// the page, or none of it, as a 304 would.
fn is_cut_404(expected: &Expected) -> bool {
    let has = |name| expected.headers.contains_key(name);
    expected.status == 404 && (has("content-range") || has("etag") && !has("accept-ranges"))
}

/// Here those headers change nothing about a 404. The rest of the recording still holds.
async fn replay_cut_404(
    golden: &Golden,
    site: &GoldenSite,
    request: &GoldenRequest,
) -> Result<(), String> {
    let mut plain = request.headers.clone();
    plain.retain(|name, _| !["range", "if-range", "if-none-match"].contains(&name.as_str()));
    let mut answers = Vec::new();
    for headers in [&request.headers, &plain] {
        let (fake, response) = ask(golden, site, request, headers).await?;
        let headers = header_text(&response);
        let summary = (
            response.status().as_u16(),
            response.extensions().get::<RedirectNotFound>().is_some(),
            fake.enqueued(),
        );
        let body = to_bytes(response.into_body(), usize::MAX).await;
        let body = body.map_err(|error| format!("  body {error:#}"))?;
        answers.push((summary, headers, body));
    }
    if answers[0] != answers[1] {
        return Err(format!(
            "  got {:?}\n  without {:?}",
            answers[0], answers[1]
        ));
    }

    let (summary, headers, body) = &answers[0];
    let expected = &request.expected;
    let want = (404, expected.redirect404, expected.enqueued.clone());
    if *summary != want {
        return Err(format!("  got {summary:?}\n  want {want:?}"));
    }
    for (name, value) in &expected.headers {
        let is_cut = ["content-range", "content-length"].contains(&name.as_str());
        if !is_cut && headers.get(name) != Some(value) {
            return Err(format!(
                "  {name}: got {:?}, want {value}",
                headers.get(name)
            ));
        }
    }
    let length = if request.head {
        headers.get("content-length").cloned()
    } else {
        Some(body.len().to_string())
    };
    // The size of gzip made for one response depends on the compressor.
    let range = expected.headers.get("content-range");
    let total = range.and_then(|range| Some(range.rsplit_once('/')?.1));
    if headers.contains_key("content-range")
        || request.head != body.is_empty()
        || !expected.made && total.is_some_and(|total| length.as_deref() != Some(total))
    {
        return Err(format!("  length {length:?} of {total:?}, {headers:?}"));
    }
    Ok(())
}

fn header_text(response: &Response) -> BTreeMap<String, String> {
    let headers = response.headers().iter();
    headers
        .map(|(name, value)| (name.to_string(), latin1(value.as_bytes())))
        .collect()
}

/// The answer to a recorded request, sent with `headers`.
async fn ask(
    golden: &Golden,
    site: &GoldenSite,
    request: &GoldenRequest,
    headers: &HashMap<String, String>,
) -> Result<(Site, Response), String> {
    use base64::{Engine as _, prelude::BASE64_STANDARD};
    let settings = site.settings.clone().map(|settings| Settings {
        directory_listing: settings.directory_listing,
        spa_mode: settings.spa_mode,
        custom_404: settings.custom404,
        index_files: settings.index_files,
        clean_urls: settings.clean_urls,
        headers: settings.headers,
    });
    let manifest = Manifest::from_json(&site.file_cids, &site.file_objects);
    let fake = Site::from_row(manifest, settings);
    let tiers = [Source::Hot, Source::Warm, Source::Cold];
    let tier = tiers.into_iter().find(|tier| tier.as_str() == request.tier);
    *fake.storage.0.tier.lock().unwrap() = tier;
    let objects = site.objects.iter().map(|(key, object)| {
        let answer = Answer::Object {
            data: BASE64_STANDARD.decode(&object.data).unwrap().into(),
            metadata: object.metadata.clone(),
            checksum: object.checksum.clone(),
        };
        (key.clone(), answer)
    });
    fake.storage.0.objects.lock().unwrap().extend(objects);

    let headers: HeaderMap = headers
        .iter()
        .map(|(name, value)| {
            let name: HeaderName = name.parse().unwrap();
            (name, HeaderValue::from_str(value).unwrap())
        })
        .collect();
    let method = if request.head {
        Method::HEAD
    } else {
        Method::GET
    };
    let origin = match request.origin.as_str() {
        "domain" => Origin::Domain,
        "address" => Origin::Address,
        _ => Origin::Shared {
            base_path: &golden.base,
        },
    };
    let file_request = FileRequest {
        did: &golden.did,
        rkey: &golden.rkey,
        path: &request.path,
        query: request.query.as_deref(),
        method: &method,
        headers: &headers,
    };
    let response = fake.engine.serve(file_request, origin).await;
    let response = response.map_err(|error| format!("  error {error:#}"))?;
    settle().await;
    Ok((fake, response))
}

async fn replay(golden: &Golden, site: &GoldenSite, request: &GoldenRequest) -> Result<(), String> {
    let (fake, response) = ask(golden, site, request, &request.headers).await?;
    let expected = &request.expected;
    let mut differences = Vec::new();
    let mut compare = |what: &str, got: String, want: String| {
        if got != want {
            differences.push(format!("  {what}: got {got}\n  {what}: want {want}"));
        }
    };
    compare(
        "status",
        response.status().as_str().into(),
        expected.status.to_string(),
    );
    let mut got = header_text(&response);
    let mut want = expected.headers.clone();
    if expected.made {
        for name in ["content-length", "content-range"] {
            compare(
                name,
                got.remove(name).is_some().to_string(),
                want.remove(name).is_some().to_string(),
            );
        }
    }
    // Bun sends most streams chunked, which its `Response` object does not show.
    let in_memory = request.tier == "hot"
        || !want.contains_key("etag")
        || (request.path == "invalid-url.html" && request.origin == "shared");
    let is_ready = in_memory || want.contains_key("content-range");
    let length = want.get("content-length").and_then(|n| n.parse().ok());
    if !request.head && length.is_some_and(|n: u64| n > 0 && (!is_ready || n >= 65_536)) {
        want.remove("content-length");
        compare(
            "length",
            format!("{:?}", got.get("content-length")),
            "None".into(),
        );
    }
    // The rest it adds to a response made from a string only as it writes it out.
    for (name, value) in [
        ("content-length", None),
        ("content-type", Some("text/plain;charset=utf-8")),
    ] {
        let implied = value.is_none_or(|value| got.get(name).is_some_and(|got| got == value));
        if implied && !want.contains_key(name) {
            got.remove(name);
        }
    }
    compare("headers", format!("{got:?}"), format!("{want:?}"));
    let redirected = response.extensions().get::<RedirectNotFound>().is_some();
    compare(
        "redirect 404",
        redirected.to_string(),
        expected.redirect404.to_string(),
    );
    let cause = response.extensions().get::<Cause>().map(|cause| {
        let reason = format!("{:?}", cause.reason);
        (reason, cause.revalidate.to_owned())
    });
    let want_cause = expected.cause.as_ref().map(|(reason, revalidate)| {
        let reason = match reason.as_str() {
            "cid-miss" => "CidMiss",
            "cid-mismatch" => "CidMismatch",
            other => other,
        };
        (reason.to_owned(), revalidate.clone())
    });
    compare("cause", format!("{cause:?}"), format!("{want_cause:?}"));
    let mut enqueued = fake.enqueued();
    enqueued.sort();
    // Configured pages may be spelled with a leading slash; the reason names the site path.
    let reasons = expected.enqueued.iter();
    let want_enqueued: Vec<_> = reasons.map(|reason| reason.replace(":/", ":")).collect();
    compare(
        "enqueued",
        format!("{enqueued:?}"),
        format!("{want_enqueued:?}"),
    );

    let body = to_bytes(response.into_body(), usize::MAX).await;
    let mut body = body.map_err(|error| format!("  body {error:#}"))?.to_vec();
    if request.head {
        compare("body", body.len().to_string(), "0".into());
    }
    if expected.made && expected.text.is_some() | expected.sha256.is_some() && !body.is_empty() {
        body = wispplace_gzip::gunzip(&body, usize::MAX >> 1).map_err(|e| format!("  {e}"))?;
    }
    if let Some(want) = &expected.text {
        compare("text", latin1(&body), want.clone());
    }
    if let Some(want) = &expected.sha256 {
        use sha2::Digest;
        let hash = sha2::Sha256::digest(&body);
        let hash: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        compare("sha256", hash, want.clone());
    }
    if differences.is_empty() {
        Ok(())
    } else {
        Err(differences.join("\n"))
    }
}

/// Clients of the TypeScript service see these through Bun; see `respond::frame`.
#[tokio::test]
async fn lengths_are_announced_where_bun_announces_them() {
    let site = Site::new(&["a.bin"], None);
    let range = |end: usize| format!("bytes=0-{}", end - 1);
    for (tier, size, part, announced) in [
        (Source::Hot, 65_535, None, true),
        (Source::Hot, 65_536, None, false),
        (Source::Warm, 5, None, false),
        (Source::Cold, 5, None, false),
        (Source::Coalesced, 5, None, false),
        (Source::Coalesced, 1_024, Some(10), true),
        (Source::Cold, 0, None, true),
        (Source::Warm, 70_000, Some(65_535), true),
        (Source::Cold, 70_000, Some(65_535), true),
        (Source::Cold, 70_000, Some(65_536), false),
        (Source::Hot, 70_000, Some(65_536), false),
    ] {
        *site.storage.0.tier.lock().unwrap() = Some(tier);
        site.put("a.bin", object(vec![7; size], &[("sourceCid", "cid")]));
        let range = part.map(range);
        let headers: Vec<_> = range
            .iter()
            .map(|range| ("range", range.as_str()))
            .collect();
        let length = part.unwrap_or(size);
        let head = site.request("a.bin", Method::HEAD, &headers).await.unwrap();
        assert_eq!(head.headers()["content-length"], length.to_string());

        let response = site.request("a.bin", Method::GET, &headers).await.unwrap();
        assert_eq!(response.headers()["x-cache-tier"], tier.as_str());
        let header = response.headers().get("content-length").cloned();
        let hint = http_body::Body::size_hint(response.body()).exact();
        let case = format!("{tier:?} {size} {part:?}");
        assert_eq!(header.is_some(), announced, "{case}");
        assert!(announced || hint.is_none(), "{case}");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.len(), length, "{case}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_burst_shares_one_refetch_and_remembers_the_mismatch() {
    let site = Site::new(&["a.txt"], None);
    site.put("a.txt", stale(Source::Cold).1);
    let answers = futures_util::future::join_all((0..5).map(|_| site.get("a.txt"))).await;
    assert!(
        answers.iter().all(|(status, _)| *status == 503),
        "{answers:?}"
    );
    assert_eq!(site.evictions(), 1);
    assert_eq!(site.enqueued(), vec!["storage-miss:a.txt"; 5]);
    let opened = site.storage.opened(&key("a.txt"));

    assert_eq!(site.get("a.txt").await.0, 503);
    assert_eq!(site.storage.opened(&key("a.txt")), opened);

    site.put("a.txt", fresh());
    tokio::time::advance(Duration::from_millis(10_001)).await;
    assert_eq!(site.get("a.txt").await, (200, "fresh bytes".into()));
}

#[tokio::test]
async fn a_stale_local_copy_is_replaced_from_cold_storage() {
    for source in [Source::Hot, Source::Warm] {
        for cold in [Source::Hot, Source::Cold] {
            let site = Site::new(&["a.txt"], None);
            *site.storage.0.tier.lock().unwrap() = Some(cold);
            site.queue("a.txt", [stale(source)]);
            site.put("a.txt", fresh());
            assert_eq!(site.get("a.txt").await, (200, "fresh bytes".into()));
            assert_eq!(site.evictions(), 1);
            assert!(site.enqueued().is_empty());
        }
    }
}

#[tokio::test]
async fn an_outage_is_neither_a_repair_nor_remembered() {
    let site = Site::new(&["a.txt"], None);
    for reads in [
        vec![(Source::Cold, Answer::Outage)],
        vec![stale(Source::Warm), (Source::Cold, Answer::Outage)],
    ] {
        site.queue("a.txt", reads);
        let response = site.request("a.txt", Method::GET, PLAIN).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["retry-after"], "5");
        assert_eq!(text(response).await, "Storage temporarily unavailable");
        assert!(site.enqueued().is_empty());
        site.put("a.txt", fresh());
        assert_eq!(site.get("a.txt").await.0, 200);
    }
}

#[tokio::test]
async fn a_late_reader_cannot_install_old_redirects_for_the_new_manifest() {
    let site = Site::new(&["_redirects"], None);
    site.put("old", object("/move /old 301", &[]));
    site.put("_redirects", object("/move /new 302", &[]));
    site.engine.site(DID, RKEY, false);
    let old = site.engine.rules(DID, RKEY, Some(&key("old"))).await;
    assert!(old.is_ok_and(|rules| rules[0].to == "/old"));
    assert_eq!(site.get("move").await.0, 302);
}

#[tokio::test]
async fn an_outage_while_reading_redirects_is_not_ignored() {
    let site = Site::new(&["_redirects"], None);
    site.put("_redirects", Answer::Outage);
    assert_eq!(site.get("old").await.0, 503);
    assert!(site.enqueued().is_empty());
    // Any other failure means no rules, and that answer is kept for a while.
    site.put("_redirects", Answer::Broken);
    assert_eq!(site.get("old").await.0, 404);
    let rules = object("/old /new 301", &[("sourceCid", "cid")]);
    site.put("_redirects", rules);
    assert_eq!(site.get("old").await.0, 404);
    site.engine.site(DID, RKEY, true);
    assert_eq!(site.get("old").await.0, 301);
}

#[tokio::test]
async fn failures_while_refetching_fail_closed() {
    for cold in [Answer::Missing, Answer::Broken, stale(Source::Cold).1] {
        let site = Site::new(&["a.txt"], None);
        site.queue("a.txt", [stale(Source::Warm)]);
        site.put("a.txt", cold);
        let (status, body) = site.get("a.txt").await;
        assert_eq!((status, body.contains("stale")), (503, false));
        assert_eq!(site.enqueued(), ["storage-miss:a.txt"]);
    }
    let site = Site::new(&["a.txt"], None);
    site.storage.0.evict_fails.store(true, SeqCst);
    site.queue("a.txt", [stale(Source::Warm)]);
    site.put("a.txt", fresh());
    assert_eq!(site.get("a.txt").await.0, 503);
    assert_eq!(site.storage.opened(&key("a.txt")), 1);
}

#[tokio::test]
async fn an_unexpected_read_error_is_an_error() {
    let site = Site::new(&["a.txt"], None);
    site.put("a.txt", Answer::Broken);
    let error = site.request("a.txt", Method::GET, PLAIN).await.unwrap_err();
    assert_eq!(error.to_string(), "broken");
}

#[tokio::test]
async fn invalidation_clears_and_fences_mismatches() {
    let site = Site::new(&["a.txt"], None);
    let gate = Arc::new(Notify::new());
    *site.storage.0.evict_gate.lock().unwrap() = Some(gate.clone());
    site.put("a.txt", stale(Source::Cold).1);
    let pending = async {
        while site.evictions() == 0 {
            tokio::task::yield_now().await;
        }
        site.engine.site(DID, RKEY, false);
        gate.notify_one();
    };
    let ((status, _), ()) = tokio::join!(site.get("a.txt"), pending);
    assert_eq!(status, 503);
    *site.storage.0.evict_gate.lock().unwrap() = None;
    site.put("a.txt", fresh());
    // The refetch that was running when the site changed must not have left a marker.
    assert_eq!(site.get("a.txt").await.0, 200);

    site.put("a.txt", stale(Source::Cold).1);
    assert_eq!(site.get("a.txt").await.0, 503);
    site.put("a.txt", fresh());
    assert_eq!(site.get("a.txt").await.0, 503);
    site.engine.site(DID, "other", false);
    assert_eq!(site.get("a.txt").await.0, 503);
    site.engine.all();
    assert_eq!(site.get("a.txt").await.0, 200);
}

#[tokio::test]
async fn files_from_before_source_cids_are_verified_and_repaired_once() {
    let body = "legacy bytes";
    let cid = compute_cid(body.as_bytes());
    for (cannot_heal, enqueued) in [
        (false, vec![]),
        (true, vec!["storage-miss:legacy-source-cid-backfill"]),
    ] {
        for source in [Source::Hot, Source::Warm, Source::Cold] {
            let site = Site::with_cids(&[("a.txt", &cid)], None);
            *site.storage.0.tier.lock().unwrap() = Some(source);
            site.storage.0.cannot_heal.store(cannot_heal, SeqCst);
            site.put("a.txt", object(body, &[]));
            let (one, two) = tokio::join!(site.get("a.txt"), site.get("a.txt"));
            assert_eq!((one, two), ((200, body.into()), (200, body.into())));
            settle().await;
            assert_eq!(site.storage.0.healed.lock().unwrap().len(), 1);
            assert_eq!(site.enqueued(), enqueued);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_lost_404_page_is_not_looked_up_for_every_missing_path() {
    let site = Site::new(&["404.html", "a.txt"], None);
    for path in ["one", "two", "three"] {
        assert_eq!(site.get(path).await.0, 503);
    }
    assert_eq!(site.storage.opened(&key("404.html")), 1);
    // A file asked for by name is always looked up.
    for _ in 0..2 {
        assert_eq!(site.get("a.txt").await.0, 503);
    }
    assert_eq!(site.storage.opened(&key("a.txt")), 2);
    let page = object(
        "<p>nope",
        &[("sourceCid", "cid"), ("mimeType", "text/html")],
    );
    site.put("404.html", page);
    tokio::time::advance(Duration::from_millis(10_001)).await;
    assert_eq!(site.get("four").await, (404, "<p>nope".into()));
}

#[tokio::test]
async fn updating_and_unknown_sites() {
    let site = Site::new(&["a.txt"], None);
    site.sites.0.updating.store(true, SeqCst);
    assert_eq!(site.get("a.txt").await, (503, "Site is updating".into()));
    let page = site
        .request("", Method::GET, &[("accept", "text/html")])
        .await
        .unwrap();
    assert_eq!(page.headers()["retry-after"], "3");
    assert!(text(page).await.contains("Site Updating"));
    site.sites.0.updating.store(false, SeqCst);

    *site.sites.0.site.lock().unwrap() = None;
    assert_eq!(site.get("a.txt").await.0, 404);
    let miss = Unknown::Miss {
        revalidate: "deduped",
    };
    *site.sites.0.unknown.lock().unwrap() = Some(miss);
    let forwarded = [("x-forwarded-for", "10.0.0.1, 203.0.113.9")];
    let response = site.request("a.txt", Method::HEAD, &forwarded).await;
    let response = response.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["content-length"], "31");
    assert_eq!(text(response).await, "");
    let clients = site.sites.0.clients.lock().unwrap().clone();
    assert_eq!(clients, ["unknown", "203.0.113.9"]);
    // Nothing about the site was loaded, so there is nothing to warm.
    assert_eq!(site.sites.0.warmed.load(SeqCst), 0);
    assert!(site.storage.0.opened.lock().unwrap().is_empty());

    let mut summary = site.engine.unavailable.take();
    summary.sort_by_key(|line| line["count"].as_u64());
    assert_eq!(summary[0]["reason"], "manifest-miss");
    assert_eq!(summary[0]["revalidate"], json!({"deduped": 1}));
    assert_eq!(summary[1]["reason"], "updating");
    assert_eq!(summary[1]["count"], 2);
}

#[tokio::test]
async fn only_answered_503s_are_counted() {
    let site = Site::new(&["a.txt", "lost.txt"], None);
    site.put("a.txt", fresh());
    assert_eq!(site.get("a.txt").await.0, 200);
    assert_eq!(site.get("nope.txt").await.0, 404);
    assert!(site.engine.unavailable.take().is_empty());
    assert_eq!(site.get("lost.txt").await.0, 503);
    let summary = site.engine.unavailable.take();
    assert_eq!(summary[0]["reason"], "cid-miss");
    assert_eq!(summary[0]["site"], "did:plc:test/site");
    assert_eq!(site.sites.0.warmed.load(SeqCst), 3);
}

#[tokio::test]
async fn a_body_nobody_reads_is_released() {
    let site = Site::new(&["a.bin"], None);
    let metadata = [
        ("sourceCid", "cid"),
        ("mimeType", "application/octet-stream"),
    ];
    site.put("a.bin", object(vec![7; 100_000], &metadata));
    let read = &site.storage.0.chunks_read;
    let dropped = &site.storage.0.streams_dropped;

    let head = site.request("a.bin", Method::HEAD, PLAIN).await.unwrap();
    assert_eq!(head.headers()["content-length"], "100000");
    assert_eq!((read.load(SeqCst), dropped.load(SeqCst)), (0, 1));

    let response = site.request("a.bin", Method::GET, PLAIN).await.unwrap();
    let mut body = response.into_body().into_data_stream();
    assert_eq!(body.next().await.unwrap().unwrap().len(), 100);
    assert_eq!((read.load(SeqCst), dropped.load(SeqCst)), (1, 1));
    drop(body);
    assert_eq!(dropped.load(SeqCst), 2);

    // A range near the start leaves the rest of the object unread.
    read.store(0, SeqCst);
    let range = [("range", "bytes=150-249")];
    let response = site.request("a.bin", Method::GET, &range).await.unwrap();
    assert_eq!(text(response).await.len(), 100);
    assert_eq!(read.load(SeqCst), 3);
}

#[tokio::test]
async fn ranges_and_conditions_apply_to_an_spa_page_but_not_to_a_404() {
    let page = "<p>every byte of this page";
    let settings = |spa_mode: Option<&str>, custom_404: Option<&str>| Settings {
        directory_listing: false,
        spa_mode: spa_mode.map(str::to_owned),
        custom_404: custom_404.map(str::to_owned),
        index_files: None,
        clean_urls: false,
        headers: None,
    };
    let paths = ["page.html", "404.html", "_redirects"];
    let custom = Site::new(&paths[..1], Some(settings(None, Some("page.html"))));
    let default = Site::new(&paths[..2], None);
    let redirect = Site::new(&paths, None);
    let spa = Site::new(&paths[..1], Some(settings(Some("page.html"), None)));
    let asked = [
        ("range", "bytes=3-7"),
        ("range", "bytes=999-"),
        ("if-none-match", "\"sum\""),
        ("if-none-match", "*"),
    ];
    for tier in [Source::Hot, Source::Warm, Source::Cold] {
        for site in [&custom, &default, &redirect, &spa] {
            *site.storage.0.tier.lock().unwrap() = Some(tier);
            let html = object(page, &[("sourceCid", "cid"), ("mimeType", "text/html")]);
            site.put("page.html", html.clone());
            site.put("404.html", html);
            let rules = object("/gone /page.html 404", &[("sourceCid", "cid")]);
            site.put("_redirects", rules);
        }
        for site in [&custom, &default, &redirect] {
            for header in asked {
                for method in [Method::GET, Method::HEAD] {
                    let case = format!("{tier:?} {header:?} {method}");
                    let is_head = method == Method::HEAD;
                    let response = site.request("gone", method, &[header]).await.unwrap();
                    assert_eq!(response.status(), StatusCode::NOT_FOUND, "{case}");
                    assert!(!response.headers().contains_key("content-range"), "{case}");
                    assert_eq!(response.headers()["etag"], "\"sum\"", "{case}");
                    if is_head {
                        let length = &response.headers()["content-length"];
                        assert_eq!(length, &page.len().to_string(), "{case}");
                    }
                    let want = if is_head { "" } else { page };
                    assert_eq!(text(response).await, want, "{case}");
                }
            }
        }
        for (header, (status, body)) in
            asked
                .into_iter()
                .zip([(206, &page[3..8]), (416, ""), (304, ""), (304, "")])
        {
            let response = spa.request("gone", Method::GET, &[header]).await.unwrap();
            assert_eq!(response.status(), status, "{tier:?} {header:?}");
            assert_eq!(text(response).await, body, "{tier:?} {header:?}");
        }
    }
}

/// One S3 object on loopback. Returns its endpoint, and the `Range` of every GET it receives.
async fn serve_object(
    data: Bytes,
    metadata: Value,
    honours_ranges: bool,
) -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    let answer = move |headers: HeaderMap| {
        let range = headers.get("range").map(|r| r.to_str().unwrap().to_owned());
        log.lock().unwrap().push(range.clone());
        let response = Response::builder()
            .header("etag", "\"v1\"")
            .header("x-amz-meta-checksum", "sum")
            .header("x-amz-meta-custom", metadata.to_string());
        let response: http::Result<Response> = match range {
            None => response.body(data.clone().into()),
            Some(_) if !honours_ranges => response.status(412).body(Default::default()),
            Some(range) => {
                assert_eq!(headers["if-match"], "\"v1\"");
                let (start, end) = range["bytes=".len()..].split_once('-').unwrap();
                let (start, end): (usize, usize) = (start.parse().unwrap(), end.parse().unwrap());
                let total = data.len();
                response
                    .status(206)
                    .header("content-range", format!("bytes {start}-{end}/{total}"))
                    .body(data.slice(start..=end).into())
            }
        };
        std::future::ready(response.unwrap())
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(answer);
    tokio::spawn(async move { axum::serve(listener, app).await });
    (endpoint, asked)
}

#[tokio::test]
async fn a_far_range_is_read_from_object_storage_without_what_precedes_it() {
    let mut state = 1_u32;
    // Noise, so that its gzip is as large.
    let plain: Vec<u8> = std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state as u8
    })
    .take(2_000_000)
    .collect();
    let gzipped = wispplace_gzip::gzip(&plain).unwrap();
    let cid = compute_cid(&plain);
    let known = json!({ "sourceCid": cid });
    let encoded = json!({ "sourceCid": cid, "encoding": "gzip" });

    let far = "bytes=1500000-1500099";
    let is_far = [None, Some(far.to_owned())];
    for (name, data, metadata, honours_ranges, method, asked) in [
        ("seeks", &plain, &known, true, Method::GET, &is_far[..]),
        ("refused", &plain, &known, false, Method::GET, &is_far),
        ("head", &plain, &known, true, Method::HEAD, &is_far[..1]),
        // These need the whole object: to hash it, and to decode it.
        (
            "legacy",
            &plain,
            &json!({}),
            true,
            Method::GET,
            &is_far[..1],
        ),
        ("gzip", &gzipped, &encoded, true, Method::GET, &is_far[..1]),
    ] {
        let data = Bytes::from(data.clone());
        let (endpoint, log) = serve_object(data, metadata.clone(), honours_ranges).await;
        let dir = tempfile::tempdir().unwrap();
        let env: Env = [
            ("NODE_ENV", "test"),
            ("S3_BUCKET", "bucket"),
            ("S3_ENDPOINT", &endpoint),
            ("AWS_ACCESS_KEY_ID", "id"),
            ("AWS_SECRET_ACCESS_KEY", "secret"),
            ("CACHE_DIR", dir.path().join("sites").to_str().unwrap()),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .into();
        let store = Store::from_env(&env, true).await.unwrap();
        let sites = FakeSites::default();
        let manifest =
            Manifest::from_json(&json!({ "a.bin": cid }), &json!({ "a.bin": key("a.bin") }));
        *sites.0.site.lock().unwrap() = Some((Arc::new(manifest), None));
        let engine = Arc::new(Engine::new(&env, store, sites));

        let headers = HeaderMap::from_iter([(http::header::RANGE, HeaderValue::from_static(far))]);
        let request = FileRequest {
            did: DID,
            rkey: RKEY,
            path: "a.bin",
            query: None,
            method: &method,
            headers: &headers,
        };
        let response = engine.serve(request, Origin::Domain).await.unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT, "{name}");
        let sent = response.headers();
        assert_eq!(sent["content-range"], "bytes 1500000-1500099/2000000");
        assert_eq!(sent["content-length"], "100", "{name}");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let is_head = method == Method::HEAD;
        let want = if is_head {
            &[][..]
        } else {
            &plain[1_500_000..1_500_100]
        };
        assert!(body == want, "{name}: {} bytes", body.len());
        assert_eq!(*log.lock().unwrap(), asked, "{name}");
    }
}

#[tokio::test]
async fn gzip_work_waits_for_a_slot_and_passthrough_does_not() {
    let site = Site::new(&["a.css"], None);
    let plain = "body {}".repeat(50);
    let gzipped = wispplace_gzip::gzip(plain.as_bytes()).unwrap();
    let size = plain.len().to_string();
    let metadata = [
        ("sourceCid", "cid"),
        ("mimeType", "text/css"),
        ("encoding", "gzip"),
        ("uncompressedSize", &size),
    ];
    site.put("a.css", object(gzipped.clone(), &metadata));
    let slots = site
        .engine
        .gzip
        .clone()
        .acquire_many_owned(2)
        .await
        .unwrap();

    let gzip = [("accept-encoding", "gzip")];
    let response = site.request("a.css", Method::GET, &gzip).await.unwrap();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body, gzipped);

    let mut identity = std::pin::pin!(site.get("a.css"));
    let waited = tokio::time::timeout(Duration::from_millis(50), &mut identity).await;
    assert!(waited.is_err());
    drop(slots);
    assert_eq!(identity.await, (200, plain));
    assert_eq!(site.engine.gzip.available_permits(), 2);
}

#[tokio::test]
async fn reading_a_file_for_the_server_itself() {
    let site = Site::new(&["_redirects", "head.json", "lost.json"], None);
    site.put(
        "_redirects",
        object("/head.json /x 301!", &[("sourceCid", "cid")]),
    );
    let gzipped = wispplace_gzip::gzip(b"{\"head\":1}").unwrap();
    let metadata = [
        ("sourceCid", "cid"),
        ("mimeType", "application/json"),
        ("encoding", "gzip"),
    ];
    site.put("head.json", object(gzipped, &metadata));
    let read = |path: &'static str, limit| site.engine.read_file(DID, RKEY, path, limit);
    assert_eq!(
        read("head.json", 10).await.unwrap().unwrap(),
        "{\"head\":1}"
    );
    assert!(read("head.json", 9).await.unwrap().is_none());
    assert!(read("nope.json", 10).await.unwrap().is_none());
    assert!(read("lost.json", 10).await.is_err());
    assert_eq!(read("_redirects", 100).await.unwrap().unwrap().len(), 18);
    *site.sites.0.site.lock().unwrap() = None;
    assert!(read("head.json", 10).await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn maintenance_ends_with_a_final_flush() {
    let site = Site::new(&["lost.txt"], None);
    site.get("lost.txt").await;
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    site.engine.maintain(cancel).await;
    assert!(site.engine.unavailable.take().is_empty());
}

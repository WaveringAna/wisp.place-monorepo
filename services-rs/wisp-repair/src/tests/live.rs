//! The worker with the real writer: Postgres, Redis, disk storage and a PDS on loopback.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use sqlx::{Connection, Executor, PgConnection};
use tokio_util::sync::CancellationToken;
use wisp_at::{At, RepoProbe, Resources};
use wisp_projection::{DELETED_SITE_RECORD_CID, Db, Publisher};
use wisp_runtime::{Env, Runtime};
use wisp_store::Store;
use wisp_writer::{Writer, is_taken_down};
use wispplace_core::blob::compute_cid;

use super::worker::eventually;
use super::{CONSUMER, Harness};
use crate::queue::{EnqueueResult, Queue, SITE_DELETE_TOMBSTONE_REASON};
use crate::repair::{RepairOptions, RepairResult, repair_site};
use crate::takedowns::{Sweep, Sweeper};
use crate::work::{SharedWork, Work};
use crate::worker::Worker;

const DID: &str = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa";
const LABELER: &str = "did:plc:llllllllllllllllllllllll";

const SCHEMA: &str = "
    CREATE TABLE site_cache (
        did TEXT NOT NULL, rkey TEXT NOT NULL, record_cid TEXT NOT NULL,
        file_cids JSONB NOT NULL DEFAULT '{}', cached_at BIGINT, updated_at BIGINT,
        cold_synced BOOLEAN NOT NULL DEFAULT true, file_objects JSONB,
        absent_since BIGINT, absent_checks INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (did, rkey)
    );
    CREATE TABLE site_settings_cache (
        did TEXT NOT NULL, rkey TEXT NOT NULL, record_cid TEXT NOT NULL,
        directory_listing BOOLEAN NOT NULL DEFAULT false, spa_mode TEXT, custom_404 TEXT,
        index_files JSONB, clean_urls BOOLEAN NOT NULL DEFAULT true, headers JSONB,
        cached_at BIGINT, updated_at BIGINT, PRIMARY KEY (did, rkey)
    );
    CREATE TABLE supporter (did TEXT PRIMARY KEY);
    CREATE TABLE cas_objects (
        key TEXT PRIMARY KEY, refs INTEGER NOT NULL DEFAULT 0 CHECK (refs >= 0), size BIGINT,
        created_at BIGINT NOT NULL DEFAULT EXTRACT(EPOCH FROM NOW()),
        unreferenced_at BIGINT DEFAULT EXTRACT(EPOCH FROM NOW()), purged_at BIGINT
    );
    CREATE TABLE takedown_purges (
        id BIGSERIAL PRIMARY KEY, did TEXT NOT NULL, rkey TEXT NOT NULL, record_cid TEXT,
        purged_at TIMESTAMPTZ NOT NULL DEFAULT now()
    );
    CREATE TABLE takedown_purged_files (purge_id BIGINT NOT NULL, path TEXT, cid TEXT, cas_key TEXT);
    CREATE TABLE takedown_missed (
        did TEXT NOT NULL, rkey TEXT NOT NULL, missed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
        PRIMARY KEY (did, rkey)
    );
    CREATE TABLE cas_claims (
        key TEXT NOT NULL, did TEXT NOT NULL, rkey TEXT NOT NULL,
        claimed_at BIGINT NOT NULL DEFAULT EXTRACT(EPOCH FROM NOW()), PRIMARY KEY (key, did, rkey)
    );
    CREATE TABLE cas_purged (
        id BIGSERIAL PRIMARY KEY, key TEXT NOT NULL, deleted_at TIMESTAMPTZ NOT NULL DEFAULT now()
    );
    CREATE TABLE labeler_labels (
        seq BIGSERIAL PRIMARY KEY, src TEXT NOT NULL, uri TEXT NOT NULL, val TEXT NOT NULL,
        neg BOOLEAN NOT NULL DEFAULT false, exp TEXT
    );
    CREATE TABLE moderation_holds (
        id BIGSERIAL PRIMARY KEY, subject TEXT NOT NULL, note TEXT NOT NULL DEFAULT '',
        created_at TIMESTAMPTZ NOT NULL DEFAULT now(), released_at TIMESTAMPTZ
    );";

/// Serves the account's DID document, site records and blobs.
struct Pds {
    url: String,
    records: Mutex<HashMap<String, Value>>,
    blobs: Mutex<HashMap<String, String>>,
    /// Everything asked so far, identity lookups included.
    requests: AtomicUsize,
}

type Params = Query<HashMap<String, String>>;

async fn did_document(State(pds): State<Arc<Pds>>, Path(did): Path<String>) -> Json<Value> {
    let service = json!({
        "id": "#atproto_pds",
        "type": "AtprotoPersonalDataServer",
        "serviceEndpoint": pds.url,
    });
    Json(json!({ "id": did, "service": [service] }))
}

async fn get_record(State(pds): State<Arc<Pds>>, Query(query): Params) -> Response {
    let site = pds.records.lock().unwrap().get(&query["rkey"]).cloned();
    match site.filter(|_| query["collection"] == "place.wisp.fs") {
        Some(value) => {
            let uri = format!("at://{DID}/place.wisp.fs/{}", query["rkey"]);
            Json(json!({ "uri": uri, "cid": "revision-1", "value": value })).into_response()
        }
        None => {
            let error = json!({ "error": "RecordNotFound", "message": "Could not locate record" });
            (StatusCode::BAD_REQUEST, Json(error)).into_response()
        }
    }
}

async fn list_records(State(pds): State<Arc<Pds>>) -> Json<Value> {
    let records = pds.records.lock().unwrap();
    let list = records.iter().map(|(rkey, value)| {
        let uri = format!("at://{DID}/place.wisp.fs/{rkey}");
        json!({ "uri": uri, "cid": "revision-1", "value": value })
    });
    Json(json!({ "records": list.collect::<Vec<_>>() }))
}

async fn get_blob(State(pds): State<Arc<Pds>>, Query(query): Params) -> Response {
    let blob = pds.blobs.lock().unwrap().get(&query["cid"]).cloned();
    blob.map_or(
        StatusCode::NOT_FOUND.into_response(),
        IntoResponse::into_response,
    )
}

impl Pds {
    async fn start() -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let pds = Arc::new(Self {
            url,
            records: Mutex::default(),
            blobs: Mutex::default(),
            requests: AtomicUsize::default(),
        });
        let counter = pds.clone();
        let count = axum::middleware::map_request(move |request: axum::extract::Request| {
            counter.requests.fetch_add(1, Ordering::SeqCst);
            std::future::ready(request)
        });
        let app = Router::new()
            .route("/xrpc/com.atproto.repo.getRecord", get(get_record))
            .route("/xrpc/com.atproto.sync.getBlob", get(get_blob))
            .route("/xrpc/com.atproto.repo.listRecords", get(list_records))
            .route("/{did}", get(did_document))
            .layer(count)
            .with_state(pds.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        pds
    }

    /// Publish a site with one page, whose blob is not uploaded yet.
    fn publish(&self, rkey: &str, page: &str) {
        let blob = json!({
            "$type": "blob",
            "ref": { "$link": compute_cid(page.as_bytes()) },
            "mimeType": "text/plain",
            "size": page.len(),
        });
        let node = json!({ "type": "file", "blob": blob, "mimeType": "text/plain" });
        let record = json!({
            "$type": "place.wisp.fs",
            "site": rkey,
            "root": { "type": "directory", "entries": [{ "name": "page.txt", "node": node }] },
            "createdAt": "2024-01-01T00:00:00.000Z",
        });
        self.records.lock().unwrap().insert(rkey.into(), record);
    }

    fn upload(&self, page: &str) {
        self.blobs
            .lock()
            .unwrap()
            .insert(compute_cid(page.as_bytes()), page.into());
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn withdraw(&self, rkey: &str) {
        self.records.lock().unwrap().remove(rkey);
    }
}

/// The worker's collaborators in a schema of their own.
struct World {
    h: Harness,
    pds: Arc<Pds>,
    writer: Writer,
    queue: Queue,
    worker: Worker,
    admin: PgConnection,
    schema: String,
    _directory: tempfile::TempDir,
}

impl World {
    async fn new() -> Option<Self> {
        let Ok(database) = std::env::var("WISP_REPAIR_TEST_DATABASE_URL") else {
            eprintln!("skipped: WISP_REPAIR_TEST_DATABASE_URL is not set");
            return None;
        };
        let h = Harness::new().await?;
        let schema = format!("repair_{}", uuid::Uuid::new_v4().simple());
        let mut admin = PgConnection::connect(&database).await.unwrap();
        let create = format!("CREATE SCHEMA {schema}; SET search_path TO {schema}; {SCHEMA}");
        admin.execute(create.as_str()).await.unwrap();
        let directory = tempfile::tempdir().unwrap();
        let pds = Pds::start().await;
        let env: Env = [
            ("NODE_ENV", "development"),
            ("LOCAL_DEV", "true"),
            ("WISP_ALLOW_LOCALHOST_FETCH", "1"),
            ("WISP_PLC_DIRECTORY_URL", pds.url.as_str()),
            (
                "DATABASE_URL",
                &format!("{database}?options[search_path]={schema}"),
            ),
            (
                "REDIS_URL",
                &std::env::var("WISP_REPAIR_TEST_REDIS_URL").unwrap(),
            ),
            ("FIREHOSE_ALLOW_DISK_STORAGE", "true"),
            ("CACHE_DIR", directory.path().to_str().unwrap()),
            ("WISP_REVALIDATE_CONSUMER", CONSUMER),
            ("WISP_LABELER_DID", LABELER),
            ("WISP_TAKEDOWN_PURGE", "on"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .into();
        let rt = Runtime::new(env, false).await.unwrap();
        let store = Store::new(&rt, false).await.unwrap();
        let (at, db) = (At::firehose(&rt).unwrap(), Db::new(&rt));
        let writer = Writer::new(&rt, store, at, db, Publisher::new(&rt).unwrap()).unwrap();
        Some(Self {
            queue: Queue::new(&rt, h.options.clone()),
            worker: Worker::new(&rt, writer.clone(), h.options.clone()),
            h,
            pds,
            writer,
            admin,
            schema,
            _directory: directory,
        })
    }

    async fn enqueue(&self, rkey: &str, reason: &str) {
        let result = self
            .queue
            .enqueue_site_revalidation(DID, rkey, reason, "")
            .await;
        assert_eq!(result, EnqueueResult::Enqueued);
        self.settled().await;
    }

    async fn settled(&self) {
        eventually("the entries are settled", async || {
            self.h.stream_length().await == 0
        })
        .await;
    }

    async fn record_cid(&self, rkey: &str) -> Option<String> {
        let site = self.writer.db().get_site_cache(DID, rkey).await.unwrap();
        site.map(|site| site.record_cid)
    }

    /// The key of the site's one page.
    async fn page(&self, rkey: &str) -> String {
        let site = self.writer.db().get_site_cache(DID, rkey).await.unwrap();
        site.unwrap().file_objects.unwrap()["page.txt"].clone()
    }

    async fn is_stored(&self, key: &str) -> bool {
        self.writer.store().get(key).await.unwrap().is_some()
    }

    async fn sql(&mut self, sql: &str) {
        self.admin.execute(sql).await.unwrap();
    }

    async fn label(&mut self, uri: &str, neg: bool) {
        let insert = format!(
            "INSERT INTO labeler_labels (src, uri, val, neg)
             VALUES ('{LABELER}', '{uri}', '!takedown', {neg})"
        );
        self.sql(&insert).await;
    }

    /// The leader's takedown job, as it starts.
    async fn sweeper(&self) -> Sweeper {
        let queue = Queue::with_redis(self.h.redis.clone(), self.h.options.clone());
        let work = Arc::new(self.writer.clone());
        let mut sweeper = Sweeper::new(work, Some(queue), 86_400, CancellationToken::new());
        sweeper.begin().await;
        sweeper
    }

    async fn finish(mut self) {
        assert!(self.worker.stop(Duration::from_secs(5)).await.stopped);
        self.writer.db().close().await;
        let drop = format!("DROP SCHEMA {} CASCADE", self.schema);
        self.sql(&drop).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_site_is_quarantined_repaired_and_cleaned_up() {
    let Some(world) = World::new().await else {
        return;
    };
    let World {
        h,
        pds,
        writer,
        worker,
        ..
    } = &world;

    worker.start();

    // An ordinary repair.
    pds.publish("healthy", "hello");
    pds.upload("hello");
    world.enqueue("healthy", "storage-miss").await;
    assert_eq!(
        world.record_cid("healthy").await.as_deref(),
        Some("revision-1")
    );

    // The PDS lost a blob, which no retry can fix.
    pds.publish("broken", "lost page");
    world.enqueue("broken", "storage-miss").await;
    let letter = h.dead_letter().await;
    assert_eq!(letter["errorCode"], "BLOB_MISSING");
    let details: Value = serde_json::from_str(&letter["blobDetails"]).unwrap();
    assert_eq!(
        (&details["path"], &details["status"]),
        (&"page.txt".into(), &404.into())
    );
    assert!(h.fence(DID, "broken").await.is_some());
    assert_eq!(world.record_cid("broken").await, None);

    // The operator's repair fails while the blob is missing, then proves the whole path.
    let options = RepairOptions {
        did: DID.into(),
        rkey: "broken".into(),
        apply: true,
        wait: Duration::from_secs(20),
        stream: h.options.revalidate_stream.clone(),
        group: h.options.group.clone(),
        max_stream_length: h.options.stream_max_len,
    };
    let stop = CancellationToken::new();
    let repair = async || repair_site(&options, &h.redis, writer, &stop, |_, _| ()).await;
    assert!(repair().await.is_err());
    assert!(h.fence(DID, "broken").await.is_some());
    pds.upload("lost page");
    let result = repair().await.unwrap();
    assert!(matches!(result, RepairResult::Materialized { .. }));
    assert_eq!(h.fence(DID, "broken").await, None);
    assert_eq!(
        world.record_cid("broken").await.as_deref(),
        Some("revision-1")
    );

    // A record that is gone marks the site; only a delete event removes it.
    pds.withdraw("healthy");
    world.enqueue("healthy", "storage-miss").await;
    let marks = writer.absent_sites(10).await.unwrap();
    assert_eq!(
        (marks.len(), marks[0].rkey.as_str(), marks[0].absent_checks),
        (1, "healthy", 1)
    );
    assert_eq!(
        world.record_cid("healthy").await.as_deref(),
        Some("revision-1")
    );
    let objects = writer
        .db()
        .get_site_cache(DID, "healthy")
        .await
        .unwrap()
        .unwrap()
        .file_objects;
    let object = objects.unwrap()["page.txt"].clone();
    world.enqueue("healthy", SITE_DELETE_TOMBSTONE_REASON).await;
    assert_ne!(
        world.record_cid("healthy").await.as_deref(),
        Some("revision-1")
    );

    // Its body is collected once unreferenced; the repaired site keeps its own.
    assert!(writer.store().get(&object).await.unwrap().is_some());
    let collected = writer.collect_garbage(-60, 10).await.unwrap();
    assert_eq!((collected.deleted, collected.failed), (1, 0));
    assert!(writer.store().get(&object).await.unwrap().is_none());
    assert_eq!(writer.reconcile_cas(10).await.unwrap().repaired, 0);
    assert_eq!(
        world.record_cid("broken").await.as_deref(),
        Some("revision-1")
    );

    // A gone repo's site without a row is served as deleted.
    assert!(writer.tombstone_missing(DID, "never-cached").await.unwrap());
    assert_eq!(
        world.record_cid("never-cached").await.as_deref(),
        Some(DELETED_SITE_RECORD_CID)
    );

    world.finish().await;
}

fn site_uri(rkey: &str) -> String {
    format!("at://{DID}/place.wisp.fs/{rkey}")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_taken_down_site_goes_unread_and_comes_back_when_it_is_lifted() {
    let Some(mut world) = World::new().await else {
        return;
    };
    world.worker.start();
    for (rkey, page) in [("spam", "buy"), ("fine", "hello"), ("twin", "buy")] {
        world.pds.publish(rkey, page);
        world.pds.upload(page);
        world.enqueue(rkey, "storage-miss").await;
    }
    let (spam, fine) = (world.page("spam").await, world.page("fine").await);
    assert_eq!(world.page("twin").await, spam);
    let mut sweeper = world.sweeper().await;
    assert_eq!(sweeper.sweep().await.unwrap(), Sweep::default());

    // One site: its copies go, a body another site uses stays.
    world.label(&site_uri("spam"), false).await;
    let asked = world.pds.requests();
    let sweep = sweeper.sweep().await.unwrap();
    assert_eq!((sweep.purged, sweep.bodies), (1, 0));
    assert_eq!(
        world.record_cid("spam").await.as_deref(),
        Some(DELETED_SITE_RECORD_CID)
    );
    assert!(world.is_stored(&spam).await);
    assert_eq!(sweeper.sweep().await.unwrap(), Sweep::default());

    // The whole account: every body goes, and nothing asks its PDS for anything.
    world.label(DID, false).await;
    let sweep = sweeper.sweep().await.unwrap();
    assert_eq!((sweep.purged, sweep.bodies), (2, 2));
    assert!(!world.is_stored(&spam).await && !world.is_stored(&fine).await);
    world.pds.publish("new", "more");
    for reason in [
        "storage-miss",
        "firehose-processing-failed:create",
        "firehose-processing-failed:update",
        "firehose-settings-failed:update",
        SITE_DELETE_TOMBSTONE_REASON,
    ] {
        world.enqueue("fine", reason).await;
        world.enqueue("new", reason).await;
    }
    let resources = Resources::new(None, None, None);
    let listed = world.writer.list_sites(DID, None).await;
    assert!(is_taken_down(&listed.unwrap_err()));
    let probe = world.writer.probe_repo(DID, "fine", None).await;
    assert!(matches!(probe, RepoProbe::Unavailable { .. }));
    let preflight = Work::preflight(
        &world.writer,
        DID,
        "fine",
        resources.token(),
        Duration::from_secs(5),
        1 << 20,
    );
    assert!(is_taken_down(&preflight.await.unwrap_err()));
    assert_eq!(world.pds.requests(), asked);
    assert_eq!(world.h.length(&world.h.options.dlq_stream).await, 0);

    // A label table that cannot be read is no permission.
    world.sql("ALTER TABLE labeler_labels RENAME TO away").await;
    let update = Work::update_site(&world.writer, DID, "fine", Default::default()).await;
    assert!(!is_taken_down(&update.unwrap_err()));
    assert!(sweeper.sweep().await.is_err());
    assert_eq!(world.pds.requests(), asked);
    world.sql("ALTER TABLE away RENAME TO labeler_labels").await;

    // Lifted, but for the one site with a label of its own.
    world.pds.upload("more");
    world.label(DID, true).await;
    assert_eq!(sweeper.sweep().await.unwrap().lifted, 3);
    world.settled().await;
    for rkey in ["fine", "twin", "new"] {
        let cid = world.record_cid(rkey).await;
        assert_eq!(cid.as_deref(), Some("revision-1"), "{rkey}");
        assert!(world.is_stored(&world.page(rkey).await).await);
    }
    assert_ne!(
        world.record_cid("spam").await.as_deref(),
        Some("revision-1")
    );
    assert_eq!(sweeper.sweep().await.unwrap(), Sweep::default());
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hold_outlives_everything_that_deletes() {
    let Some(mut world) = World::new().await else {
        return;
    };
    world.worker.start();
    world.pds.publish("held", "evidence");
    world.pds.upload("evidence");
    world.enqueue("held", "storage-miss").await;
    let page = world.page("held").await;
    let uri = site_uri("held");
    let hold = format!("INSERT INTO moderation_holds (subject) VALUES ('{uri}')");
    world.sql(&hold).await;
    world.label(&uri, false).await;
    let asked = world.pds.requests();

    // The owner deletes the record, and the site looks long gone to the absent-site sweeper.
    world.pds.withdraw("held");
    world.enqueue("held", SITE_DELETE_TOMBSTONE_REASON).await;
    world
        .sql("UPDATE site_cache SET absent_since = 1, absent_checks = 99")
        .await;
    let work: SharedWork = Arc::new(world.writer.clone());
    let (stop, now) = (CancellationToken::new(), crate::now_ms() / 1000);
    crate::sweeper::sweep(&work, &stop, now).await.unwrap();
    let mut sweeper = world.sweeper().await;
    assert_eq!(sweeper.sweep().await.unwrap(), Sweep::default());
    let collected = world.writer.collect_garbage(-60, 10).await.unwrap();
    assert_eq!(collected.deleted, 0);
    let purged = world.writer.collect_purged(86_400, 10).await.unwrap();
    assert_eq!(purged.deleted, 0);
    assert_eq!(world.writer.reconcile_cas(10).await.unwrap().repaired, 0);
    assert_eq!(
        world.record_cid("held").await.as_deref(),
        Some("revision-1")
    );
    assert_eq!(world.page("held").await, page);
    assert!(world.is_stored(&page).await);
    assert_eq!(world.pds.requests(), asked);

    // Released while still taken down, it goes like any other.
    world
        .sql("UPDATE moderation_holds SET released_at = now()")
        .await;
    let sweep = sweeper.sweep().await.unwrap();
    assert_eq!((sweep.purged, sweep.bodies), (1, 1));
    assert!(!world.is_stored(&page).await);
    assert_eq!(world.pds.requests(), asked);
    world.finish().await;
}

//! The worker with the real writer: Postgres, Redis, disk storage and a PDS on loopback.

use std::collections::HashMap;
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
use wisp_at::At;
use wisp_projection::{DELETED_SITE_RECORD_CID, Db, Publisher};
use wisp_runtime::{Env, Runtime};
use wisp_store::Store;
use wisp_writer::Writer;
use wispplace_core::blob::compute_cid;

use super::worker::eventually;
use super::{CONSUMER, Harness};
use crate::queue::{EnqueueResult, Queue, SITE_DELETE_TOMBSTONE_REASON};
use crate::repair::{RepairOptions, RepairResult, repair_site};
use crate::work::Work;
use crate::worker::Worker;

const DID: &str = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa";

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
        unreferenced_at BIGINT DEFAULT EXTRACT(EPOCH FROM NOW())
    );";

/// Serves the account's DID document, site records and blobs.
struct Pds {
    url: String,
    records: Mutex<HashMap<String, Value>>,
    blobs: Mutex<HashMap<String, String>>,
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
        });
        let app = Router::new()
            .route("/xrpc/com.atproto.repo.getRecord", get(get_record))
            .route("/xrpc/com.atproto.sync.getBlob", get(get_blob))
            .route("/{did}", get(did_document))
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

    fn withdraw(&self, rkey: &str) {
        self.records.lock().unwrap().remove(rkey);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_site_is_quarantined_repaired_and_cleaned_up() {
    let Ok(database) = std::env::var("WISP_REPAIR_TEST_DATABASE_URL") else {
        eprintln!("skipped: WISP_REPAIR_TEST_DATABASE_URL is not set");
        return;
    };
    let Some(h) = Harness::new().await else {
        return;
    };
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
    ]
    .map(|(name, value)| (name.to_string(), value.to_string()))
    .into();
    let rt = Runtime::new(env, false).await.unwrap();
    let store = Store::new(&rt, false).await.unwrap();
    let (at, db) = (At::firehose(&rt).unwrap(), Db::new(&rt));
    let writer = Writer::new(&rt, store, at, db, Publisher::new(&rt).unwrap()).unwrap();
    let queue = Queue::new(&rt, h.options.clone());
    let worker = Worker::new(&rt, writer.clone(), h.options.clone());
    let enqueue = async |rkey: &str, reason: &str| {
        let result = queue.enqueue_site_revalidation(DID, rkey, reason, "").await;
        assert_eq!(result, EnqueueResult::Enqueued);
        eventually("the entry is settled", async || {
            h.stream_length().await == 0
        })
        .await;
    };
    let record_cid = async |rkey: &str| {
        let site = writer.db().get_site_cache(DID, rkey).await.unwrap();
        site.map(|site| site.record_cid)
    };
    worker.start();

    // An ordinary repair.
    pds.publish("healthy", "hello");
    pds.upload("hello");
    enqueue("healthy", "storage-miss").await;
    assert_eq!(record_cid("healthy").await.as_deref(), Some("revision-1"));

    // The PDS lost a blob, which no retry can fix.
    pds.publish("broken", "lost page");
    enqueue("broken", "storage-miss").await;
    let letter = h.dead_letter().await;
    assert_eq!(letter["errorCode"], "BLOB_MISSING");
    let details: Value = serde_json::from_str(&letter["blobDetails"]).unwrap();
    assert_eq!(
        (&details["path"], &details["status"]),
        (&"page.txt".into(), &404.into())
    );
    assert!(h.fence(DID, "broken").await.is_some());
    assert_eq!(record_cid("broken").await, None);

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
    let repair = async || repair_site(&options, &h.redis, &writer, &stop, |_, _| ()).await;
    assert!(repair().await.is_err());
    assert!(h.fence(DID, "broken").await.is_some());
    pds.upload("lost page");
    let result = repair().await.unwrap();
    assert!(matches!(result, RepairResult::Materialized { .. }));
    assert_eq!(h.fence(DID, "broken").await, None);
    assert_eq!(record_cid("broken").await.as_deref(), Some("revision-1"));

    // A record that is gone marks the site; only a delete event removes it.
    pds.withdraw("healthy");
    enqueue("healthy", "storage-miss").await;
    let marks = writer.absent_sites(10).await.unwrap();
    assert_eq!(
        (marks.len(), marks[0].rkey.as_str(), marks[0].absent_checks),
        (1, "healthy", 1)
    );
    assert_eq!(record_cid("healthy").await.as_deref(), Some("revision-1"));
    let objects = writer
        .db()
        .get_site_cache(DID, "healthy")
        .await
        .unwrap()
        .unwrap()
        .file_objects;
    let object = objects.unwrap()["page.txt"].clone();
    enqueue("healthy", SITE_DELETE_TOMBSTONE_REASON).await;
    assert_ne!(record_cid("healthy").await.as_deref(), Some("revision-1"));

    // Its body is collected once unreferenced; the repaired site keeps its own.
    assert!(writer.store().get(&object).await.unwrap().is_some());
    let collected = writer.collect_garbage(-60, 10).await.unwrap();
    assert_eq!((collected.deleted, collected.failed), (1, 0));
    assert!(writer.store().get(&object).await.unwrap().is_none());
    assert_eq!(writer.reconcile_cas(10).await.unwrap().repaired, 0);
    assert_eq!(record_cid("broken").await.as_deref(), Some("revision-1"));

    // A gone repo's site without a row is served as deleted.
    assert!(writer.tombstone_missing(DID, "never-cached").await.unwrap());
    assert_eq!(
        record_cid("never-cached").await.as_deref(),
        Some(DELETED_SITE_RECORD_CID)
    );

    assert!(worker.stop(Duration::from_secs(5)).await.stopped);
    writer.db().close().await;
    admin
        .execute(format!("DROP SCHEMA {schema} CASCADE").as_str())
        .await
        .unwrap();
}

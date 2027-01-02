//! One worker process mirrors sites from a loopback PDS: a backfill first, then relay events
//! through the revalidation queue.
//!
//! Needs a disposable `FIREHOSE_TEST_DATABASE_URL` and `FIREHOSE_TEST_REDIS_URL`; skipped otherwise.

mod support;

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use sqlx::{Connection, PgPool, postgres::PgPoolOptions, raw_sql};
use support::{Backends, DID, FakeRelay, Service};
use tokio::time::sleep;
use uuid::Uuid;
use wispplace_core::{
    blob::compute_cid,
    constants::{DELETED_SITE_RECORD_CID, FS_COLLECTION, SETTINGS_COLLECTION},
};

/// The tables as main-app's migrations leave them.
const SCHEMA: &str = "
    CREATE TABLE site_cache (
        did TEXT NOT NULL, rkey TEXT NOT NULL, record_cid TEXT NOT NULL,
        file_cids JSONB NOT NULL DEFAULT '{}',
        cached_at BIGINT, updated_at BIGINT,
        cold_synced BOOLEAN NOT NULL DEFAULT true,
        absent_since BIGINT, absent_checks INTEGER NOT NULL DEFAULT 0,
        file_objects JSONB,
        PRIMARY KEY (did, rkey)
    );
    CREATE TABLE site_settings_cache (
        did TEXT NOT NULL, rkey TEXT NOT NULL, record_cid TEXT NOT NULL,
        directory_listing BOOLEAN NOT NULL DEFAULT false, spa_mode TEXT, custom_404 TEXT,
        index_files JSONB, clean_urls BOOLEAN NOT NULL DEFAULT true, headers JSONB,
        cached_at BIGINT, updated_at BIGINT,
        PRIMARY KEY (did, rkey)
    );
    CREATE TABLE supporter (did TEXT PRIMARY KEY);
    CREATE TABLE cas_objects (
        key TEXT PRIMARY KEY,
        refs INTEGER NOT NULL DEFAULT 0 CHECK (refs >= 0),
        size BIGINT,
        created_at BIGINT NOT NULL DEFAULT EXTRACT(EPOCH FROM NOW()),
        unreferenced_at BIGINT DEFAULT EXTRACT(EPOCH FROM NOW())
    );";

/// What a takedown needs: the labeler's tables and main-app's.
const TAKEDOWN_SCHEMA: &str = "
    CREATE TABLE labeler_labels (
        seq BIGSERIAL PRIMARY KEY, src TEXT NOT NULL, uri TEXT NOT NULL, val TEXT NOT NULL,
        neg BOOLEAN NOT NULL DEFAULT false, exp TEXT
    );
    CREATE TABLE moderation_holds (
        id BIGSERIAL PRIMARY KEY, subject TEXT NOT NULL, released_at TIMESTAMPTZ
    );
    ALTER TABLE cas_objects ADD COLUMN purged_at BIGINT;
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
    CREATE TABLE cas_purged (id BIGSERIAL PRIMARY KEY, key TEXT NOT NULL);";

/// The PDS and PLC directory of one account.
#[derive(Default)]
struct Pds {
    url: String,
    /// Value and CID by collection and record key.
    records: Mutex<BTreeMap<(String, String), (Value, String)>>,
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    /// XRPC requests, as opposed to lookups in the PLC directory.
    requests: AtomicUsize,
}

type Params = Query<HashMap<String, String>>;

impl Pds {
    async fn start() -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pds = Arc::new(Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            ..Self::default()
        });
        let counter = pds.clone();
        let count = axum::middleware::map_request(move |request: axum::extract::Request| {
            counter.requests.fetch_add(1, Ordering::SeqCst);
            std::future::ready(request)
        });
        let router = Router::new()
            .route("/xrpc/com.atproto.repo.getRecord", get(Self::get_record))
            .route(
                "/xrpc/com.atproto.repo.listRecords",
                get(Self::list_records),
            )
            .route("/xrpc/com.atproto.sync.getBlob", get(Self::get_blob))
            .layer(count)
            .route("/{did}", get(Self::did_document))
            .with_state(pds.clone());
        tokio::spawn(async move { axum::serve(listener, router).await });
        pds
    }

    async fn did_document(State(pds): State<Arc<Self>>, Path(did): Path<String>) -> Json<Value> {
        Json(json!({
            "id": did,
            "verificationMethod": [{
                "id": format!("{did}#atproto"),
                "type": "Multikey",
                "controller": did,
                "publicKeyMultibase": "zQ3shnQxWd3WH45whNUzJCAQkSTAf1wtGSZQ1SEYEMKgNu4d9",
            }],
            "service": [{
                "id": "#atproto_pds",
                "type": "AtprotoPersonalDataServer",
                "serviceEndpoint": pds.url,
            }],
        }))
    }

    async fn get_record(State(pds): State<Arc<Self>>, Query(query): Params) -> Response {
        let key = (query["collection"].clone(), query["rkey"].clone());
        match pds.records.lock().unwrap().get(&key) {
            Some((value, cid)) => Json(record_row(&key, value, cid)).into_response(),
            None => {
                let error = json!({ "error": "RecordNotFound", "message": "Not found" });
                (StatusCode::BAD_REQUEST, Json(error)).into_response()
            }
        }
    }

    async fn list_records(State(pds): State<Arc<Self>>, Query(query): Params) -> Json<Value> {
        let records = pds.records.lock().unwrap();
        let rows = records
            .iter()
            .filter(|((collection, _), _)| *collection == query["collection"])
            .map(|(key, (value, cid))| record_row(key, value, cid));
        Json(json!({ "records": rows.collect::<Vec<_>>() }))
    }

    async fn get_blob(State(pds): State<Arc<Self>>, Query(query): Params) -> Response {
        match pds.blobs.lock().unwrap().get(&query["cid"]) {
            Some(blob) => blob.clone().into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }

    fn publish(&self, collection: &str, rkey: &str, cid: &str, mut value: Value) {
        value["$type"] = collection.into();
        value["createdAt"] = "2024-01-01T00:00:00.000Z".into();
        let key = (collection.to_owned(), rkey.to_owned());
        let record = (value, cid.to_owned());
        self.records.lock().unwrap().insert(key, record);
    }

    /// Publishes a site of one stylesheet.
    fn publish_site(&self, rkey: &str, cid: &str, content: &str) {
        let blob = compute_cid(content.as_bytes());
        self.blobs
            .lock()
            .unwrap()
            .insert(blob.clone(), content.into());
        let entry = json!({ "name": "app.css", "node": {
            "$type": "place.wisp.fs#file",
            "type": "file",
            "mimeType": "text/css",
            "blob": {
                "$type": "blob",
                "ref": { "$link": blob },
                "mimeType": "text/css",
                "size": content.len(),
            },
        }});
        let root = json!({ "type": "directory", "entries": [entry] });
        self.publish(
            FS_COLLECTION,
            rkey,
            cid,
            json!({ "site": rkey, "root": root }),
        );
    }

    fn withdraw(&self, collection: &str, rkey: &str) {
        let key = (collection.to_owned(), rkey.to_owned());
        self.records.lock().unwrap().remove(&key);
    }
}

fn record_row((collection, rkey): &(String, String), value: &Value, cid: &str) -> Value {
    json!({ "uri": format!("at://{DID}/{collection}/{rkey}"), "cid": cid, "value": value })
}

/// Waits until `query`, given the record key, returns `expected`.
async fn reaches(pool: &PgPool, query: &str, rkey: &str, expected: Option<&str>) {
    let mut last = None;
    for _ in 0..400 {
        last = sqlx::query_scalar::<_, String>(query)
            .bind(rkey)
            .fetch_optional(pool)
            .await
            .unwrap();
        if last.as_deref() == expected {
            return;
        }
        sleep(Duration::from_millis(50)).await;
    }
    panic!("{rkey} is {last:?}, not {expected:?}");
}

const SITE: &str = "SELECT record_cid FROM site_cache WHERE rkey = $1 AND cold_synced";
const SETTINGS: &str = "SELECT spa_mode FROM site_settings_cache WHERE rkey = $1";

#[tokio::test]
async fn mirrors_existing_sites_then_follows_the_relay() {
    let Some(mut backends) = Backends::from_env() else {
        return;
    };
    wisp_runtime::init();
    let admin = backends.database_url.clone();
    let schema = format!("fire_{}", Uuid::new_v4().simple());
    let mut connection = sqlx::PgConnection::connect(&admin).await.unwrap();
    raw_sql(&format!(
        "CREATE SCHEMA {schema}; SET search_path TO {schema}; {SCHEMA}
         INSERT INTO site_cache (did, rkey, record_cid) VALUES ('{DID}', 'known', 'old')"
    ))
    .execute(&mut connection)
    .await
    .unwrap();
    backends.database_url = format!("{admin}?options[search_path]={schema}");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&backends.database_url)
        .await
        .unwrap();

    let pds = Pds::start().await;
    pds.publish_site("known", "k1", "a{}");
    pds.publish_site("unseen", "u1", "b{}");
    let relay = FakeRelay::default();
    let port = relay.clone().serve().await;
    let vars = [
        ("NODE_ENV", "development"),
        ("LOCAL_DEV", "true"),
        ("WISP_ALLOW_LOCALHOST_FETCH", "1"),
        ("FIREHOSE_ALLOW_DISK_STORAGE", "true"),
        ("WISP_PLC_DIRECTORY_URL", &pds.url),
        ("WISP_REVALIDATE_BLOCK_MS", "1000"),
    ];
    let mut service = Service::start(&backends, port, &["--backfill"], &vars);

    // The account is known from one row; its other site is found on the PDS.
    reaches(&pool, SITE, "known", Some("k1")).await;
    reaches(&pool, SITE, "unseen", Some("u1")).await;
    let (_, health) = service.health(|health| health["ready"] == true).await;
    assert_eq!(health["mode"], "backfill");

    pds.publish_site("live", "l1", "c{}");
    relay.commit(FS_COLLECTION, "live", "create");
    reaches(&pool, SITE, "live", Some("l1")).await;

    let settings = json!({ "spaMode": "index.html" });
    pds.publish(SETTINGS_COLLECTION, "live", "s1", settings);
    relay.commit(SETTINGS_COLLECTION, "live", "update");
    reaches(&pool, SETTINGS, "live", Some("index.html")).await;

    pds.withdraw(FS_COLLECTION, "live");
    pds.withdraw(SETTINGS_COLLECTION, "live");
    relay.commit(FS_COLLECTION, "live", "delete");
    relay.commit(SETTINGS_COLLECTION, "live", "delete");
    reaches(&pool, SITE, "live", Some(DELETED_SITE_RECORD_CID)).await;
    reaches(&pool, SETTINGS, "live", None).await;

    assert_eq!(service.terminate().await.code(), Some(0));
    pool.close().await;
    raw_sql(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&mut connection)
        .await
        .unwrap();
}

#[tokio::test]
async fn neither_the_backfill_nor_the_relay_reads_a_taken_down_account() {
    let Some(mut backends) = Backends::from_env() else {
        return;
    };
    wisp_runtime::init();
    let admin = backends.database_url.clone();
    let schema = format!("fire_{}", Uuid::new_v4().simple());
    let mut connection = sqlx::PgConnection::connect(&admin).await.unwrap();
    raw_sql(&format!(
        "CREATE SCHEMA {schema}; SET search_path TO {schema}; {SCHEMA} {TAKEDOWN_SCHEMA}
         INSERT INTO site_cache (did, rkey, record_cid)
             VALUES ('{DID}', 'known', 'old'), ('{DID}', 'quiet', 'old');
         INSERT INTO labeler_labels (src, uri, val)
             VALUES ('did:plc:labeler', '{DID}', '!takedown')"
    ))
    .execute(&mut connection)
    .await
    .unwrap();
    backends.database_url = format!("{admin}?options[search_path]={schema}");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&backends.database_url)
        .await
        .unwrap();

    let pds = Pds::start().await;
    pds.publish_site("known", "k1", "a{}");
    pds.publish_site("new", "n1", "b{}");
    let relay = FakeRelay::default();
    let port = relay.clone().serve().await;
    let vars = [
        ("NODE_ENV", "development"),
        ("LOCAL_DEV", "true"),
        ("WISP_ALLOW_LOCALHOST_FETCH", "1"),
        ("FIREHOSE_ALLOW_DISK_STORAGE", "true"),
        ("WISP_PLC_DIRECTORY_URL", &pds.url),
        ("WISP_REVALIDATE_BLOCK_MS", "1000"),
        ("WISP_LABELER_DID", "did:plc:labeler"),
        ("WISP_TAKEDOWN_PURGE", "on"),
    ];
    let mut service = Service::start(&backends, port, &["--backfill"], &vars);
    service.health(|health| health["ready"] == true).await;

    relay.commit(FS_COLLECTION, "known", "update");
    relay.commit(FS_COLLECTION, "new", "create");
    relay.commit(SETTINGS_COLLECTION, "other", "update");
    relay.commit(FS_COLLECTION, "gone", "delete");
    const MISSED: &str = "SELECT rkey FROM takedown_missed WHERE rkey = $1";
    for rkey in ["known", "new", "other", "gone"] {
        reaches(&pool, MISSED, rkey, Some(rkey)).await;
    }
    reaches(&pool, SITE, "known", Some(DELETED_SITE_RECORD_CID)).await;
    reaches(&pool, SITE, "new", None).await;
    // No event names this one; the leader's sweep finds it.
    for _ in 0..2 {
        sleep(Duration::from_secs(13)).await;
    }
    reaches(&pool, SITE, "quiet", Some(DELETED_SITE_RECORD_CID)).await;
    assert_eq!(pds.requests.load(Ordering::SeqCst), 0);

    assert_eq!(service.terminate().await.code(), Some(0));
    pool.close().await;
    raw_sql(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&mut connection)
        .await
        .unwrap();
}

//! The writer over its real collaborators: Postgres, Redis, disk storage and a
//! PDS on loopback. Needs WISP_TEST_DATABASE_URL and WISP_TEST_REDIS_URL, and
//! is skipped without them.
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use redis::AsyncCommands;
use serde_json::{Value, json};
use sqlx::{Connection, Executor, PgConnection, PgPool};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wisp_at::{Aborted, At, BlobError, LookupError};
use wisp_projection::{Db, Publisher};
use wisp_runtime::{Env, Runtime};
use wisp_store::Store;
use wisp_writer::{Resources, UpdateOptions, VerifiedRepairRequest, WriteError, Writer};
use wispplace_core::blob::compute_cid;

const DID: &str = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "did:plc:bbbbbbbbbbbbbbbbbbbbbbbb";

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

#[derive(Clone, Copy, PartialEq)]
enum BlobMode {
    Serve,
    Status(u16),
    Corrupt,
    /// Send headers, then never finish the body.
    Hang,
}

/// Serves DID documents, records and blobs for every account.
struct Pds {
    url: String,
    /// `did/collection/rkey` to value and CID.
    records: Mutex<BTreeMap<String, (Value, String)>>,
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    mode: Mutex<BlobMode>,
    blob_requests: Mutex<Vec<(String, String)>>,
    record_status: Mutex<Option<u16>>,
}

type Params = Query<HashMap<String, String>>;

async fn did_document(State(pds): State<Arc<Pds>>, Path(did): Path<String>) -> Json<Value> {
    Json(json!({
        "id": did,
        "service": [{
            "id": "#atproto_pds",
            "type": "AtprotoPersonalDataServer",
            "serviceEndpoint": pds.url,
        }],
    }))
}

async fn get_record(State(pds): State<Arc<Pds>>, Query(query): Params) -> Response {
    if let Some(status) = *pds.record_status.lock().unwrap() {
        return StatusCode::from_u16(status).unwrap().into_response();
    }
    let key = format!(
        "{}/{}/{}",
        query["repo"], query["collection"], query["rkey"]
    );
    match pds.records.lock().unwrap().get(&key) {
        Some((value, cid)) => {
            Json(json!({"uri": format!("at://{key}"), "cid": cid, "value": value})).into_response()
        }
        None => {
            let error = json!({"error": "RecordNotFound", "message": "Could not locate record"});
            (StatusCode::BAD_REQUEST, Json(error)).into_response()
        }
    }
}

async fn get_blob(State(pds): State<Arc<Pds>>, Query(query): Params) -> Response {
    let cid = query["cid"].clone();
    let request = (query["did"].clone(), cid.clone());
    pds.blob_requests.lock().unwrap().push(request);
    let blob = pds.blobs.lock().unwrap().get(&cid).cloned();
    let Some(mut blob) = blob else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match *pds.mode.lock().unwrap() {
        BlobMode::Serve => blob.into_response(),
        BlobMode::Status(status) => StatusCode::from_u16(status).unwrap().into_response(),
        BlobMode::Corrupt => {
            blob[0] ^= 1;
            blob.into_response()
        }
        BlobMode::Hang => {
            Body::from_stream(futures_util::stream::pending::<std::io::Result<Vec<u8>>>())
                .into_response()
        }
    }
}

impl Pds {
    async fn start() -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pds = Arc::new(Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            records: Mutex::default(),
            blobs: Mutex::default(),
            mode: Mutex::new(BlobMode::Serve),
            blob_requests: Mutex::default(),
            record_status: Mutex::default(),
        });
        let app = Router::new()
            .route("/xrpc/com.atproto.repo.getRecord", get(get_record))
            .route("/xrpc/com.atproto.sync.getBlob", get(get_blob))
            .route("/{did}", get(did_document))
            .with_state(pds.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        pds
    }

    fn set_mode(&self, mode: BlobMode) {
        *self.mode.lock().unwrap() = mode;
    }

    fn requested(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.blob_requests.lock().unwrap())
    }

    /// Store the blob and return the manifest entry for it.
    fn entry(&self, lexicon: &str, name: &str, mime: &str, content: &str) -> Value {
        let cid = compute_cid(content.as_bytes());
        let size = content.len();
        self.blobs
            .lock()
            .unwrap()
            .insert(cid.clone(), content.into());
        json!({"name": name, "node": {
            "$type": format!("{lexicon}#file"),
            "type": "file",
            "mimeType": mime,
            "blob": {"$type": "blob", "ref": {"$link": cid}, "mimeType": mime, "size": size},
        }})
    }

    /// Publish a record; its CID here is only a label for the revision.
    fn publish(&self, did: &str, collection: &str, rkey: &str, revision: &str, mut value: Value) {
        value["$type"] = collection.into();
        value["createdAt"] = "2024-01-01T00:00:00.000Z".into();
        let key = format!("{did}/{collection}/{rkey}");
        let record = (value, revision.to_owned());
        self.records.lock().unwrap().insert(key, record);
    }

    fn publish_site(&self, rkey: &str, revision: &str, files: &[(&str, &str, &str)]) {
        let entries: Vec<_> = files
            .iter()
            .map(|(name, mime, content)| self.entry("place.wisp.fs", name, mime, content))
            .collect();
        let value = json!({"site": rkey, "root": {"type": "directory", "entries": entries}});
        self.publish(DID, "place.wisp.fs", rkey, revision, value);
    }

    fn withdraw(&self, collection: &str, rkey: &str) {
        let key = format!("{DID}/{collection}/{rkey}");
        self.records.lock().unwrap().remove(&key);
    }
}

struct World {
    writer: Writer,
    pds: Arc<Pds>,
    pool: PgPool,
    admin: String,
    schema: String,
    redis: redis::aio::ConnectionManager,
    stream: String,
    _dir: tempfile::TempDir,
}

impl World {
    async fn new() -> Option<Self> {
        let admin = std::env::var("WISP_TEST_DATABASE_URL").ok()?;
        let redis_url = std::env::var("WISP_TEST_REDIS_URL").ok()?;
        let schema = format!("writer_{}", Uuid::new_v4().simple());
        let mut connection = PgConnection::connect(&admin).await.unwrap();
        let create = format!("CREATE SCHEMA {schema}; SET search_path TO {schema}; {SCHEMA}");
        connection.execute(create.as_str()).await.unwrap();

        let dir = tempfile::tempdir().unwrap();
        let pds = Pds::start().await;
        let stream = format!("test:{schema}");
        let env: Env = [
            ("NODE_ENV", "development"),
            ("LOCAL_DEV", "true"),
            ("WISP_ALLOW_LOCALHOST_FETCH", "1"),
            ("WISP_PLC_DIRECTORY_URL", &pds.url),
            (
                "DATABASE_URL",
                &format!("{admin}?options[search_path]={schema}"),
            ),
            ("REDIS_URL", &redis_url),
            ("WISP_CACHE_INVALIDATION_STREAM", &stream),
            ("FIREHOSE_ALLOW_DISK_STORAGE", "true"),
            ("CACHE_DIR", dir.path().to_str().unwrap()),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .into();
        let rt = Runtime::new(env, false).await.unwrap();
        let client = rt.redis_client.as_ref().unwrap();
        let redis = client.get_connection_manager().await.unwrap();
        let store = Store::new(&rt, false).await.unwrap();
        let publisher = Publisher::new(&rt).unwrap();
        let writer = Writer::new(
            &rt,
            store,
            At::firehose(&rt).unwrap(),
            Db::new(&rt),
            publisher,
        );
        Some(Self {
            writer: writer.unwrap(),
            pds,
            pool: rt.db.clone(),
            admin,
            schema,
            redis,
            stream,
            _dir: dir,
        })
    }

    async fn update(&self, rkey: &str) -> anyhow::Result<()> {
        self.writer
            .update_site(DID, rkey, UpdateOptions::default())
            .await
    }

    /// `(key, refs)` of every registered body, by key.
    async fn references(&self) -> BTreeMap<String, i32> {
        let rows: Vec<(String, i32)> = sqlx::query_as("SELECT key, refs FROM cas_objects")
            .fetch_all(&self.pool)
            .await
            .unwrap();
        rows.into_iter().collect()
    }

    async fn record_cid(&self, rkey: &str) -> Option<String> {
        sqlx::query_scalar("SELECT record_cid FROM site_cache WHERE did = $1 AND rkey = $2")
            .bind(DID)
            .bind(rkey)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }

    async fn body(&self, rkey: &str, path: &str) -> String {
        let site = self.writer.db().get_site_cache(DID, rkey).await.unwrap();
        let key = site.unwrap().file_objects.unwrap()[path].clone();
        self.object(&key).await.unwrap()
    }

    async fn object(&self, key: &str) -> Option<String> {
        let object = self.writer.store().get(key).await.unwrap()?;
        Some(String::from_utf8(object.data.to_vec()).unwrap())
    }

    /// Action and token of the invalidations published so far, oldest first.
    async fn invalidations(&self) -> Vec<(String, Option<String>)> {
        let mut redis = self.redis.clone();
        let reply: redis::streams::StreamRangeReply = redis.xrange_all(&self.stream).await.unwrap();
        let events = reply.ids.iter();
        events
            .map(|event| (event.get("action").unwrap(), event.get("token")))
            .collect()
    }

    async fn finish(self) {
        self.writer.db().close().await;
        let mut redis = self.redis.clone();
        let _: () = redis.del(&self.stream).await.unwrap();
        let mut connection = PgConnection::connect(&self.admin).await.unwrap();
        let drop = format!("DROP SCHEMA {} CASCADE", self.schema);
        connection.execute(drop.as_str()).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_site_through_its_whole_life() {
    let Some(world) = World::new().await else {
        return;
    };
    let pds = &world.pds;

    // Created with a SubFS mount in another account's repo, and settings.
    let shared = pds.entry("place.wisp.subfs", "app.css", "text/css", "body{}");
    let root = json!({"type": "directory", "entries": [shared]});
    pds.publish(
        OTHER,
        "place.wisp.subfs",
        "chunk",
        "c",
        json!({"root": root}),
    );
    let index = pds.entry(
        "place.wisp.fs",
        "index.html",
        "text/html",
        r#"<link href="/assets/app.css">"#,
    );
    let mount = json!({"name": "assets", "node": {
        "$type": "place.wisp.fs#subfs", "type": "subfs", "flat": false,
        "subject": format!("at://{OTHER}/place.wisp.subfs/chunk"),
    }});
    let root = json!({"type": "directory", "entries": [index, mount]});
    pds.publish(
        DID,
        "place.wisp.fs",
        "blog",
        "r1",
        json!({"site": "blog", "root": root}),
    );
    pds.publish(
        DID,
        "place.wisp.settings",
        "blog",
        "s1",
        json!({"spaMode": "index.html", "headers": [{"$type": "place.wisp.settings#customHeader", "name": "X-A", "value": "b", "note": 1}]}),
    );
    world.update("blog").await.unwrap();

    assert_eq!(world.record_cid("blog").await.unwrap(), "r1");
    assert_eq!(world.body("blog", "assets/app.css").await, "body{}");
    let copy = format!("{DID}/blog/.rewritten/index.html");
    let rewritten = format!(r#"<link href="/{DID}/blog/assets/app.css">"#);
    assert_eq!(world.object(&copy).await.unwrap(), rewritten);
    let owners: Vec<_> = pds.requested().into_iter().map(|(did, _)| did).collect();
    assert_eq!(owners.len(), 2);
    assert!(owners.contains(&OTHER.to_owned()));
    let settings: (String, Option<String>, bool, bool, Value) = sqlx::query_as(
        "SELECT record_cid, spa_mode, directory_listing, clean_urls, headers
         FROM site_settings_cache",
    )
    .fetch_one(&world.pool)
    .await
    .unwrap();
    // `cleanUrls` was not in the record; the projection has always stored true.
    // Fields the lexicon does not know are kept.
    let headers = json!([{
        "$type": "place.wisp.settings#customHeader", "name": "X-A", "value": "b", "note": 1,
    }]);
    let expected = ("s1".into(), Some("index.html".into()), false, true, headers);
    assert_eq!(settings, expected);
    let events = world.invalidations().await;
    assert_eq!(events.len(), 2);
    assert_eq!((&*events[0].0, &*events[1].0), ("updating", "update"));
    assert!(events[0].1.is_some() && events[0].1 == events[1].1);

    // A second site shares every body.
    pds.publish_site("copy", "r1", &[("app.css", "text/css", "body{}")]);
    world.update("copy").await.unwrap();
    assert!(pds.requested().is_empty());
    let mut references: Vec<_> = world.references().await.into_values().collect();
    references.sort();
    assert_eq!(references, [1, 2]);

    // Replaced: the old bodies lose this site's reference, not their storage.
    let old = world.references().await;
    pds.publish_site("blog", "r2", &[("about.html", "text/html", "<p>about")]);
    world.update("blog").await.unwrap();
    assert_eq!(world.record_cid("blog").await.unwrap(), "r2");
    assert!(world.object(&copy).await.is_none());
    for key in old.keys() {
        assert!(world.object(key).await.is_some());
    }

    // Deleted for good only once the PDS agrees that it is gone.
    world.writer.delete_site(DID, "blog", None).await.unwrap();
    assert_eq!(world.record_cid("blog").await.unwrap(), "r2");
    *pds.record_status.lock().unwrap() = Some(503);
    let error = world.writer.delete_site(DID, "blog", None).await;
    let error = error.unwrap_err();
    assert_eq!(
        error.downcast_ref::<LookupError>().unwrap().code(),
        "FETCH_FAILED"
    );
    *pds.record_status.lock().unwrap() = None;
    pds.withdraw("place.wisp.fs", "blog");
    world.writer.delete_site(DID, "blog", None).await.unwrap();
    assert_eq!(world.record_cid("blog").await.unwrap(), "wisp:deleted:v1");
    let left = world.writer.store().list(&format!("{DID}/blog/")).await;
    assert!(left.unwrap().is_empty());
    let referenced: i32 = world.references().await.values().sum();
    assert_eq!(referenced, 1);
    let (action, _) = world.invalidations().await.pop().unwrap();
    assert_eq!(action, "delete");

    // Settings follow their own record.
    pds.withdraw("place.wisp.settings", "blog");
    world
        .writer
        .delete_settings(DID, "blog", None)
        .await
        .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM site_settings_cache")
        .fetch_one(&world.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_pds_never_damages_the_stored_site() {
    let Some(world) = World::new().await else {
        return;
    };
    let pds = &world.pds;
    pds.publish_site("site", "r1", &[("a.txt", "text/plain", "one!")]);
    world.update("site").await.unwrap();
    pds.publish_site("site", "r2", &[("a.txt", "text/plain", "two!")]);

    pds.set_mode(BlobMode::Corrupt);
    let error = world.update("site").await.unwrap_err();
    let Some(BlobError::Integrity(broken)) = error.downcast_ref() else {
        panic!("{error:?}");
    };
    assert_eq!(
        format!("{broken}"),
        "Blob integrity failed: BLOB_CID_MISMATCH"
    );
    pds.set_mode(BlobMode::Status(503));
    assert!(world.update("site").await.is_err());
    assert_eq!(world.record_cid("site").await.unwrap(), "r1");
    assert_eq!(world.body("site", "a.txt").await, "one!");

    // The budget covers every byte of the update, records included.
    pds.set_mode(BlobMode::Serve);
    let small = Resources::new(None, Some(64), None);
    let options = UpdateOptions {
        resources: Some(small),
        ..Default::default()
    };
    assert!(
        world
            .writer
            .update_site(DID, "site", options)
            .await
            .is_err()
    );
    assert_eq!(world.record_cid("site").await.unwrap(), "r1");

    world.update("site").await.unwrap();
    assert_eq!(world.body("site", "a.txt").await, "two!");

    // A 500 is remembered, so the next update does not ask again.
    pds.publish_site("site", "r3", &[("a.txt", "text/plain", "three")]);
    pds.set_mode(BlobMode::Status(500));
    pds.requested();
    for expected_requests in [1, 0] {
        let error = world.update("site").await.unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(WriteError::SiteBlobBackoff { failures: 1, .. })
        ));
        assert_eq!(pds.requested().len(), expected_requests);
    }
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_releases_the_site_promptly() {
    let Some(world) = World::new().await else {
        return;
    };
    let pds = &world.pds;
    pds.publish_site("site", "r1", &[("a.txt", "text/plain", "hanging")]);
    pds.set_mode(BlobMode::Hang);
    let cancel = CancellationToken::new();
    let options = UpdateOptions {
        resources: Some(Resources::new(None, None, Some(&cancel))),
        ..Default::default()
    };
    let writer = world.writer.clone();
    let update = tokio::spawn(async move { writer.update_site(DID, "site", options).await });
    while pds.blob_requests.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(5), update).await;
    let error = error.unwrap().unwrap().unwrap_err();
    assert_eq!(error.downcast_ref(), Some(&Aborted::Cancelled));
    assert!(world.record_cid("site").await.is_none());

    pds.set_mode(BlobMode::Serve);
    tokio::time::timeout(Duration::from_secs(5), world.update("site"))
        .await
        .unwrap()
        .unwrap();
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn racing_updates_leave_the_newest_record() {
    let Some(world) = World::new().await else {
        return;
    };
    let pds = &world.pds;
    let mut updates = tokio::task::JoinSet::new();
    for revision in 0..8 {
        let content = format!("body {revision}");
        let files = [
            ("a.txt", "text/plain", &*content),
            ("s.txt", "text/plain", "same"),
        ];
        pds.publish_site("site", &format!("r{revision}"), &files);
        pds.publish_site(&format!("site-{revision}"), "r", &files);
        for rkey in ["site".to_owned(), format!("site-{revision}")] {
            let writer = world.writer.clone();
            updates.spawn(async move {
                writer
                    .update_site(DID, &rkey, UpdateOptions::default())
                    .await
            });
        }
    }
    while let Some(update) = updates.join_next().await {
        update.unwrap().unwrap();
    }
    assert_eq!(world.record_cid("site").await.unwrap(), "r7");
    assert_eq!(world.body("site", "a.txt").await, "body 7");
    // One reference per site and body, however the updates interleaved.
    let references = world.references().await;
    let mut counts: Vec<_> = references.values().copied().collect();
    counts.sort();
    assert_eq!(counts, [1, 1, 1, 1, 1, 1, 1, 2, 9]);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verified_repair_restores_lost_bodies() {
    let Some(world) = World::new().await else {
        return;
    };
    let pds = &world.pds;
    pds.publish_site("site", "r1", &[("index.html", "text/html", "<p>hi")]);
    world.update("site").await.unwrap();
    let store = world.writer.store();
    let key = world.references().await.into_keys().next().unwrap();
    store.delete(&key).await.unwrap();

    let cancel = CancellationToken::new();
    let deadline = Duration::from_secs(30);
    let preflight = world
        .writer
        .preflight_verified_repair(DID, "site", &cancel, deadline, 1 << 20)
        .await
        .unwrap();
    assert_eq!((preflight.file_count, preflight.total_bytes), (1, 5));
    let starved = world
        .writer
        .preflight_verified_repair(DID, "site", &cancel, deadline, 1)
        .await;
    assert!(starved.is_err());

    let proofs = Arc::new(Mutex::new(Vec::new()));
    let sink = proofs.clone();
    let options = UpdateOptions {
        verified_repair: Some(VerifiedRepairRequest {
            token: Uuid::new_v4().to_string(),
            record_cid: preflight.record_cid.clone(),
            manifest_fingerprint: preflight.manifest_fingerprint.clone(),
        }),
        on_verified_repair_complete: Some(Arc::new(move |proof| {
            sink.lock().unwrap().push(proof);
            Box::pin(async { Ok(()) })
        })),
        ..Default::default()
    };
    world
        .writer
        .update_site(DID, "site", options)
        .await
        .unwrap();
    assert_eq!(world.object(&key).await.unwrap(), "<p>hi");
    let proofs = std::mem::take(&mut *proofs.lock().unwrap());
    assert_eq!(proofs.len(), 1);
    assert_eq!(
        proofs[0].manifest_fingerprint,
        preflight.manifest_fingerprint
    );
    let mut redis = world.redis.clone();
    let id = &proofs[0].invalidation_stream_id;
    let events: redis::streams::StreamRangeReply =
        redis.xrange(&world.stream, id, id).await.unwrap();
    assert_eq!(events.ids.len(), 1);
    world.finish().await;
}

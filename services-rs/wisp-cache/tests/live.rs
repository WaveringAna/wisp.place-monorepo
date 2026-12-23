//! The whole crate against real Postgres, Redis and disk storage. Runs when WISP_CACHE_TEST_DATABASE_URL and
//! WISP_CACHE_TEST_REDIS_URL name throwaway servers.

/// The store's in-memory S3.
#[allow(dead_code)]
#[path = "../../wisp-store/tests/support/mod.rs"]
mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use redis::AsyncCommands;
use tokio_util::sync::CancellationToken;
use wisp_at::At;
use wisp_cache::{Cache, EdgeHooks, Unknown, health_json};
use wisp_runtime::Runtime;
use wisp_store::Store;

const CHANNEL: &str = "wisp:cache-invalidate";

#[derive(Default)]
struct Hooks {
    addresses: Mutex<Vec<String>>,
}

impl EdgeHooks for Hooks {
    fn domain_changed(&self, _: &str, _: Option<&str>, _: Option<&str>) {}
    fn addresses_changed(&self, did: &str) {
        self.addresses.lock().unwrap().push(did.into());
    }
    fn clear_all(&self) {}
    fn is_taken_down(&self, _: &str, rkey: &str) -> bool {
        rkey == "taken-down"
    }
    fn recent_visits(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

struct Edge {
    rt: Runtime,
    cache: Cache,
    store: Store,
    hooks: Arc<Hooks>,
    redis: redis::aio::MultiplexedConnection,
    stream: String,
    did: String,
    dir: tempfile::TempDir,
}

async fn edge(extra: &[(&str, &str)]) -> Option<Edge> {
    let named = |name: &str| std::env::var(name).ok().filter(|url| !url.is_empty());
    let (Some(database), Some(redis)) = (
        named("WISP_CACHE_TEST_DATABASE_URL"),
        named("WISP_CACHE_TEST_REDIS_URL"),
    ) else {
        eprintln!("skipped: no live servers named");
        return None;
    };
    let dir = tempfile::tempdir().unwrap();
    let id = format!("{:x}", std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos());
    let stream = format!("test:invalidate:{id}");
    let mut env: HashMap<String, String> = HashMap::from([
        ("NODE_ENV".into(), "test".into()),
        ("DATABASE_URL".into(), database),
        ("REDIS_URL".into(), redis),
        (
            "CACHE_DIR".into(),
            dir.path().join("sites").to_str().unwrap().into(),
        ),
        ("WISP_CACHE_INVALIDATION_STREAM".into(), stream.clone()),
        (
            "WISP_REVALIDATE_STREAM".into(),
            format!("test:revalidate:{id}"),
        ),
    ]);
    env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    let rt = Runtime::new(env, true).await.unwrap();
    let sql = include_str!("schema.sql");
    sqlx::raw_sql(sql).execute(&rt.db).await.unwrap();
    let store = Store::new(&rt, true).await.unwrap();
    let hooks = Arc::new(Hooks::default());
    let cache = Cache::new(&rt, store.clone(), At::new(&rt).unwrap(), hooks.clone()).unwrap();
    let client = rt.redis_client.clone().unwrap();
    let redis = client.get_multiplexed_async_connection().await.unwrap();
    Some(Edge {
        rt,
        cache,
        store,
        hooks,
        redis,
        stream,
        did: format!("did:plc:{id}"),
        dir,
    })
}

async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    for _ in 0..1000 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting until {what}");
}

impl Edge {
    async fn write_row(&self, cid: &str) {
        let sql =
            "INSERT INTO site_cache (did, rkey, record_cid, file_cids) VALUES ($1, 's', $2, $3)
            ON CONFLICT (did, rkey) DO UPDATE SET record_cid = $2, file_cids = $3";
        sqlx::query(sql)
            .bind(&self.did)
            .bind(cid)
            .bind(serde_json::json!({ "index.html": cid }))
            .execute(&self.rt.db)
            .await
            .unwrap();
    }

    async fn cid(&self) -> Option<String> {
        let site = self.cache.load(&self.did, "s").await.unwrap();
        site.map(|(manifest, _)| manifest.cid("index.html").unwrap().to_owned())
    }

    fn event(&self, action: &str) -> [(String, String); 4] {
        [
            ("did".into(), self.did.clone()),
            ("rkey".into(), "s".into()),
            ("action".into(), action.into()),
            ("ts".into(), "1".into()),
        ]
    }

    async fn is_healthy(&self) -> bool {
        health_json(&self.cache.health(), true, &self.store.read_health()).0
    }
}

#[tokio::test]
async fn an_update_reaches_requests_by_stream_and_by_pubsub() {
    let Some(mut edge) = edge(&[]).await else {
        return;
    };
    edge.write_row("one").await;
    let (did, stream) = (edge.did.clone(), edge.stream.clone());
    let updated = Arc::new(Mutex::new(0));
    let count = updated.clone();
    edge.cache
        .on_site_updated(Arc::new(move |_, _| *count.lock().unwrap() += 1));
    assert!(!edge.is_healthy().await);
    edge.cache.start(async {}, CancellationToken::new());
    until("healthy", async || edge.is_healthy().await).await;

    assert_eq!(edge.cid().await.as_deref(), Some("one"));
    edge.write_row("two").await;
    assert_eq!(
        edge.cid().await.as_deref(),
        Some("one"),
        "served from memory"
    );
    let _: String = edge
        .redis
        .xadd(&stream, "*", &edge.event("updating"))
        .await
        .unwrap();
    until("updating", async || edge.cache.is_updating(&did, "s")).await;
    let last: String = edge
        .redis
        .xadd(&stream, "*", &edge.event("update"))
        .await
        .unwrap();
    until("replayed", async || {
        edge.cid().await.as_deref() == Some("two")
    })
    .await;
    until("not updating", async || !edge.cache.is_updating(&did, "s")).await;
    assert_eq!(*updated.lock().unwrap(), 1);

    edge.write_row("three").await;
    let live = serde_json::json!({ "did": did, "rkey": "s", "action": "update" });
    let _: () = edge.redis.publish(CHANNEL, live.to_string()).await.unwrap();
    until("published", async || {
        edge.cid().await.as_deref() == Some("three")
    })
    .await;
    let live = serde_json::json!({ "did": did, "action": "addresses" });
    let _: () = edge.redis.publish(CHANNEL, live.to_string()).await.unwrap();
    until("addresses", async || {
        edge.hooks.addresses.lock().unwrap().contains(&did)
    })
    .await;

    let stopping = std::time::Instant::now();
    edge.cache.shutdown().await;
    assert!(
        stopping.elapsed() < Duration::from_secs(1),
        "a blocked read must not hold shutdown"
    );
    let cursor = std::fs::read_to_string(edge.dir.path().join("cache-invalidation.lastid"));
    assert_eq!(cursor.unwrap().trim(), last);
    assert!(!edge.is_healthy().await);
    let _: () = edge.redis.del(&stream).await.unwrap();
}

#[tokio::test]
async fn a_cursor_behind_a_trimmed_stream_recovers_with_real_redis() {
    let Some(mut edge) = edge(&[]).await else {
        return;
    };
    let stream = edge.stream.clone();
    std::fs::write(edge.dir.path().join("cache-invalidation.lastid"), "1-0\n").unwrap();
    let _: String = edge
        .redis
        .xadd(&stream, "5-0", &edge.event("delete"))
        .await
        .unwrap();
    edge.cache.start(async {}, CancellationToken::new());
    until("replayed", async || edge.cache.health().cursor == "5-0").await;
    assert_eq!(edge.cache.health().gap_count, 1);
    edge.cache.shutdown().await;
    let _: () = edge.redis.del(&stream).await.unwrap();
}

#[tokio::test]
async fn unknown_sites_get_a_limited_number_of_repairs() {
    let Some(edge) = edge(&[("WISP_BACKFILL_ON_ACCESS", "off")]).await else {
        return;
    };
    let ask = |did: &str, client: &str| {
        let (cache, did, client) = (edge.cache.clone(), did.to_owned(), client.to_owned());
        async move { cache.unknown_site(&did, "s", &client).await }
    };
    let miss = |revalidate| Unknown::Miss { revalidate };
    assert_eq!(ask("did:web:example.com", "a").await, Unknown::Absent);
    assert_eq!(ask(&edge.did, "a").await, miss("enqueued"));
    assert_eq!(ask(&edge.did, "a").await, miss("deduped"));
    assert_eq!(ask(&edge.did, "a").await, miss("deduped"));
    assert_eq!(ask(&edge.did, "a").await, miss("none"));
    assert_eq!(ask(&edge.did, "b").await, miss("deduped"));
}

#[tokio::test]
async fn a_taken_down_site_is_absent_without_asking_anyone() {
    let Some(edge) = edge(&[]).await else { return };
    let answer = edge.cache.unknown_site(&edge.did, "taken-down", "a").await;
    assert_eq!(answer, Unknown::Absent);
}

#[tokio::test]
async fn a_visited_site_has_its_html_read_into_memory() {
    let Some(edge) = edge(&[]).await else { return };
    let key = "cas/bafya.0123abcd.html";
    let body = Bytes::from_static(b"<p>hi");
    edge.store.put(key, body, HashMap::new()).await.unwrap();
    edge.store.clear_hot().await;
    let manifest = wisp_cache::Manifest::from_json(
        &serde_json::json!({ "index.html": "bafya" }),
        &serde_json::json!({ "index.html": key }),
    );
    edge.cache.warm_html(&edge.did, "s", &Arc::new(manifest));
    until("hot", async || edge.store.is_hot(key)).await;
}

#[tokio::test]
async fn the_warm_mirror_copies_a_published_site_to_disk_and_not_to_memory() {
    let s3 = support::FakeS3::start().await;
    let body = "<p>mirrored";
    // Its name is unique, since the walk also passes the sites of other tests.
    let id = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
    let key = format!("cas/bafy{id:x}.0123abcd.html");
    s3.seed(&format!("sites/{key}"), body, &[]);
    let extra = [
        ("S3_BUCKET", support::BUCKET),
        ("S3_ENDPOINT", &*s3.endpoint),
        ("AWS_ACCESS_KEY_ID", "id"),
        ("AWS_SECRET_ACCESS_KEY", "secret"),
        ("WARM_MIRROR", "true"),
    ];
    let Some(edge) = edge(&extra).await else {
        return;
    };
    edge.write_row("bafy").await;
    let map = "UPDATE site_cache SET file_objects = $2 WHERE did = $1";
    let objects = serde_json::json!({ "index.html": key });
    let map = sqlx::query(map).bind(&edge.did).bind(objects);
    map.execute(&edge.rt.db).await.unwrap();

    let (ready, wait) = tokio::sync::oneshot::channel::<()>();
    let cancel = CancellationToken::new();
    let wait = async {
        let _ = wait.await;
    };
    edge.cache.start(wait, cancel.clone());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        s3.count("GET"),
        0,
        "nothing is read before the edge is ready"
    );
    ready.send(()).unwrap();
    until("mirrored", async || {
        edge.store.warm_has(&key).await.unwrap()
    })
    .await;
    assert!(!edge.store.is_hot(&key));
    assert_eq!(s3.count(&format!("GET sites/{key}")), 1);
    let object = edge.store.get(&key).await.unwrap().unwrap();
    assert_eq!(
        (&*object.data, object.source.as_str()),
        (body.as_bytes(), "warm")
    );
    cancel.cancel();
    edge.cache.shutdown().await;
}

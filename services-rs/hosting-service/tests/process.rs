//! The binary from start to SIGTERM: with nothing it depends on running, and, when TEST_DATABASE_URL
//! and TEST_REDIS_URL name disposable services, with sites to serve.
#![cfg(unix)]
use std::cell::OnceCell;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

struct Hosting {
    process: Child,
    output: BufReader<ChildStdout>,
    port: u16,
}

impl Drop for Hosting {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn command(cache: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hosting"));
    command
        .env_clear()
        .env("NODE_ENV", "test")
        .env("CACHE_DIR", cache.join("sites"))
        .env("PORT", "0")
        // Nothing listens on port 1.
        .env("DATABASE_URL", "postgres://nobody:hunter2@127.0.0.1:1/none")
        .stdout(Stdio::piped());
    command
}

fn start(mut command: Command) -> Hosting {
    let mut process = command.spawn().unwrap();
    let mut output = BufReader::new(process.stdout.take().unwrap());
    let port = loop {
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0, "it exited early");
        if let Some((_, port)) = line.split_once("Hosting service listening {\"port\":") {
            break port.trim().trim_end_matches('}').parse().unwrap();
        }
    };
    Hosting {
        process,
        output,
        port,
    }
}

impl Hosting {
    fn get(&self, host: &str, path: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    }

    /// Stop as an orchestrator does; the exit code and everything logged since the start.
    fn terminate(mut self) -> (Option<i32>, String) {
        let pid = self.process.id().to_string();
        assert!(Command::new("kill").arg(pid).status().unwrap().success());
        let mut log = String::new();
        self.output.read_to_string(&mut log).unwrap();
        (self.process.wait().unwrap().code(), log)
    }
}

#[test]
fn starts_answers_and_drains_without_its_database() {
    let cache = tempfile::tempdir().unwrap();
    let hosting = start(command(cache.path()));
    assert!(
        hosting
            .get("wisp.place", "/live")
            .ends_with(r#"{"status":"ok"}"#)
    );
    let health = hosting.get("wisp.place", "/health");
    assert!(health.starts_with("HTTP/1.1 503"), "{health}");
    assert!(health.contains(r#""takedowns":"not-loaded""#), "{health}");
    // Any site may be a taken-down one while the list cannot be read.
    let site = hosting.get("sites.wisp.place", &format!("/{ALICE}/blog/"));
    assert!(site.starts_with("HTTP/1.1 503"), "{site}");
    assert!(site.ends_with("Site temporarily unavailable"), "{site}");
    // A lookup that failed is an error, never an unknown domain.
    let site = hosting.get("alice.wisp.place", "/");
    assert!(site.starts_with("HTTP/1.1 500"), "{site}");
    assert!(cache.path().join("sites").is_dir());

    let stopping = Instant::now();
    let (code, log) = hosting.terminate();
    assert_eq!(code, Some(0), "{log}");
    assert!(stopping.elapsed() < Duration::from_secs(8));
    assert!(log.contains("Shutting down..."), "{log}");
    assert!(!log.contains("hunter2"));
}

#[test]
fn stops_promptly_while_asking_a_silent_replica() {
    let cache = tempfile::tempdir().unwrap();
    let replica = TcpListener::bind("127.0.0.1:0").unwrap();
    replica.set_nonblocking(true).unwrap();
    let address = replica.local_addr().unwrap();
    let mut command = command(cache.path());
    command.env("DATABASE_READ_URL", format!("postgres://u@{address}/none"));
    let hosting = start(command);
    // Nothing else reads the database unasked. The primary is given up on first.
    let connection = OnceCell::new();
    wait_for("asking the replica", Duration::from_secs(20), || {
        replica
            .accept()
            .is_ok_and(|(stream, _)| connection.set(stream).is_ok())
    });
    let health = hosting.get("wisp.place", "/health");
    assert!(health.contains(r#""takedowns":"not-loaded""#), "{health}");

    let stopping = Instant::now();
    let (code, log) = hosting.terminate();
    assert_eq!(code, Some(0), "{log}");
    assert!(stopping.elapsed() < Duration::from_secs(8));
}

#[test]
fn without_takedowns_it_is_ready_without_its_database() {
    let cache = tempfile::tempdir().unwrap();
    let mut command = command(cache.path());
    command
        .env("WISP_LABELER_DID", "off")
        .env("DATABASE_READ_URL", "postgres://nobody@127.0.0.1:1/read");
    let hosting = start(command);
    let health = hosting.get("wisp.place", "/health");
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    assert!(
        health.contains(r#""cacheInvalidation":{"configured":false"#),
        "{health}"
    );
    assert!(!health.contains("takedowns"), "{health}");
    let site = hosting.get("sites.wisp.place", &format!("/{ALICE}/blog/"));
    assert!(!site.contains("Site temporarily unavailable"), "{site}");
    let (code, log) = hosting.terminate();
    assert_eq!(code, Some(0), "{log}");
}

#[test]
fn a_bad_configuration_exits_without_its_values() {
    let cache = tempfile::tempdir().unwrap();
    let mut command = command(cache.path());
    command.env("DATABASE_URL", "not a url hunter2");
    let output = command.stderr(Stdio::piped()).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("invalid database configuration"), "{said}");
    assert!(!said.contains("hunter2"), "{said}");
}

const ALICE: &str = "did:plc:abcdefghijklmnopqrstuvwx";
const LABELER: &str = "did:plc:llllllllllllllllllllllll";
const SUBSCRIBE: &str = "/xrpc/com.atproto.sync.subscribeRepos";

const SCHEMA: &str = "
CREATE TABLE domains (domain TEXT PRIMARY KEY, did TEXT NOT NULL, rkey TEXT, created_at BIGINT,
    sites_default BOOLEAN NOT NULL DEFAULT false);
CREATE TABLE site_addresses (did TEXT, rkey TEXT, domain TEXT);
CREATE TABLE custom_domains (id TEXT PRIMARY KEY, domain TEXT, did TEXT, rkey TEXT, verified BOOLEAN,
    last_verified_at BIGINT, created_at BIGINT);
CREATE TABLE site_cache (did TEXT, rkey TEXT, record_cid TEXT, file_cids JSONB, file_objects JSONB,
    cached_at BIGINT, updated_at BIGINT, absent_since BIGINT);
CREATE TABLE site_settings_cache (did TEXT, rkey TEXT, record_cid TEXT, directory_listing BOOLEAN,
    spa_mode TEXT, custom_404 TEXT, index_files JSONB, clean_urls BOOLEAN, headers JSONB,
    cached_at BIGINT, updated_at BIGINT);
CREATE TABLE supporter (did TEXT PRIMARY KEY);
CREATE TABLE labeler_labels (seq BIGSERIAL, src TEXT, uri TEXT, val TEXT, neg BOOLEAN, exp TEXT)";

struct Services {
    db: sqlx::PgPool,
    database_url: String,
    redis: redis::aio::MultiplexedConnection,
    redis_url: String,
    stream: String,
}

impl Services {
    async fn connect(schema: &str) -> Option<Self> {
        let set = |name| std::env::var(name).ok();
        let Some((database, redis_url)) = set("TEST_DATABASE_URL").zip(set("TEST_REDIS_URL"))
        else {
            eprintln!("skipped: TEST_DATABASE_URL and TEST_REDIS_URL are not both set");
            return None;
        };
        let admin = sqlx::PgPool::connect(&database).await.unwrap();
        let reset = format!("DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}");
        sqlx::raw_sql(&reset).execute(&admin).await.unwrap();
        let database_url = format!("{database}?options[search_path]={schema}");
        let db = sqlx::PgPool::connect(&database_url).await.unwrap();
        sqlx::raw_sql(SCHEMA).execute(&db).await.unwrap();
        let client = redis::Client::open(redis_url.as_str()).unwrap();
        Some(Self {
            db,
            database_url,
            redis: client.get_multiplexed_async_connection().await.unwrap(),
            redis_url,
            stream: format!("edge-process-{}", std::process::id()),
        })
    }

    async fn sql(&self, statements: &str) {
        sqlx::raw_sql(statements).execute(&self.db).await.unwrap();
    }

    /// Announce a change as main-app and the firehose do: on the stream, then to subscribers.
    async fn announce(&mut self, fields: &[(&str, &str)]) {
        let id: String = redis::cmd("XADD")
            .arg(&self.stream)
            .arg("*")
            .arg(fields)
            .query_async(&mut self.redis)
            .await
            .unwrap();
        let mut message: serde_json::Map<String, serde_json::Value> = fields
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).into()))
            .collect();
        message.insert("streamId".to_owned(), id.into());
        let _: i64 = redis::cmd("PUBLISH")
            .arg("wisp:cache-invalidate")
            .arg(serde_json::Value::from(message).to_string())
            .query_async(&mut self.redis)
            .await
            .unwrap();
    }

    /// Deploy a site into the disk store `cache` holds.
    async fn deploy(&self, cache: &Path, rkey: &str, files: &[(&str, &str)]) {
        let env = std::collections::HashMap::from([
            ("NODE_ENV".to_owned(), "test".to_owned()),
            (
                "CACHE_DIR".to_owned(),
                cache.join("sites").display().to_string(),
            ),
        ]);
        let store = wisp_store::Store::from_env(&env, true).await.unwrap();
        let (mut cids, mut objects) = (serde_json::Map::new(), serde_json::Map::new());
        for (path, body) in files {
            let cid = wispplace_core::blob::compute_cid(body.as_bytes());
            let key = format!("cas/{cid}.00000000");
            let metadata = [("mimeType", "text/html"), ("sourceCid", &cid)]
                .map(|(name, value)| (name.to_owned(), value.to_owned()));
            let body = bytes::Bytes::copy_from_slice(body.as_bytes());
            store.put(&key, body, metadata.into()).await.unwrap();
            cids.insert((*path).to_owned(), cid.into());
            objects.insert((*path).to_owned(), key.into());
        }
        store.shutdown().await;
        sqlx::query("INSERT INTO site_cache VALUES ($1, $2, 'record', $3, $4, 1, 1, NULL)")
            .bind(ALICE)
            .bind(rkey)
            .bind(serde_json::Value::from(cids))
            .bind(serde_json::Value::from(objects))
            .execute(&self.db)
            .await
            .unwrap();
    }
}

fn wait_for(what: &str, limit: Duration, check: impl Fn() -> bool) {
    let deadline = Instant::now() + limit;
    while !check() {
        assert!(Instant::now() < deadline, "{what} never happened");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn serves_no_site_until_the_takedowns_load() {
    let Some(services) = Services::connect("edge_first_takedowns").await else {
        return;
    };
    let cache = tempfile::tempdir().unwrap();
    for (rkey, page) in [("blog", "<h1>blog</h1>"), ("shop", "<h1>shop</h1>")] {
        services
            .deploy(cache.path(), rkey, &[("index.html", page)])
            .await;
    }
    // The public read endpoint has no label access; only the primary has takedowns.
    let primary = Services::connect("edge_moderation").await.unwrap();
    services
        .sql(&format!(
            "INSERT INTO domains VALUES ('blog.wisp.place', '{ALICE}', 'blog', 1, true),
                 ('shop.wisp.place', '{ALICE}', 'shop', 2, false);
             DROP TABLE labeler_labels"
        ))
        .await;
    primary
        .sql(&format!(
            "INSERT INTO labeler_labels (src, uri, val, neg)
                 VALUES ('{LABELER}', 'at://{ALICE}/place.wisp.fs/shop', '!takedown', false);
             ALTER TABLE labeler_labels RENAME TO gone"
        ))
        .await;
    let mut command = command(cache.path());
    command
        .env("DATABASE_URL", &primary.database_url)
        .env("DATABASE_READ_URL", &services.database_url)
        .env("WISP_LABELER_DID", LABELER)
        .stderr(Stdio::piped());
    let mut hosting = start(command);
    let health = hosting.get("x", "/health");
    assert!(health.starts_with("HTTP/1.1 503"), "{health}");
    for host in ["blog.wisp.place", "shop.wisp.place"] {
        let site = hosting.get(host, "/");
        assert!(site.starts_with("HTTP/1.1 503"), "{host}: {site}");
    }

    primary
        .sql("ALTER TABLE gone RENAME TO labeler_labels")
        .await;
    wait_for("readiness", Duration::from_secs(10), || {
        hosting.get("x", "/health").starts_with("HTTP/1.1 200")
    });
    let blog = hosting.get("blog.wisp.place", "/");
    assert!(blog.contains("<h1>blog</h1>"), "{blog}");
    let shop = hosting.get("shop.wisp.place", "/");
    assert!(shop.starts_with("HTTP/1.1 451"), "{shop}");

    // Failing again after a good load changes nothing for visitors.
    primary
        .sql("ALTER TABLE labeler_labels RENAME TO gone")
        .await;
    std::thread::sleep(Duration::from_secs(12));
    assert!(hosting.get("x", "/health").starts_with("HTTP/1.1 200"));
    assert!(
        hosting
            .get("blog.wisp.place", "/")
            .contains("<h1>blog</h1>")
    );
    let shop = hosting.get("shop.wisp.place", "/");
    assert!(shop.starts_with("HTTP/1.1 451"), "{shop}");
    let mut stderr = hosting.process.stderr.take().unwrap();
    let (code, log) = hosting.terminate();
    assert_eq!(code, Some(0), "{log}");
    let mut warnings = String::new();
    stderr.read_to_string(&mut warnings).unwrap();
    for warning in ["Takedown list failed to load", "keeping the last one"] {
        assert!(warnings.contains(warning), "{warning}: {warnings}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_endpoint_that_is_no_standby_never_supplies_takedowns() {
    let Some(services) = Services::connect("edge_not_a_standby").await else {
        return;
    };
    let cache = tempfile::tempdir().unwrap();
    services
        .deploy(cache.path(), "blog", &[("index.html", "<h1>blog</h1>")])
        .await;
    services
        .sql(&format!(
            "INSERT INTO domains VALUES ('blog.wisp.place', '{ALICE}', 'blog', 1, true)"
        ))
        .await;
    let mut command = command(cache.path());
    command
        .env("DATABASE_READ_URL", &services.database_url)
        .env("WISP_LABELER_DID", LABELER);
    let hosting = start(command);
    // Long enough to give up on the primary and ask the read endpoint, whose labels are readable.
    std::thread::sleep(Duration::from_secs(13));
    let health = hosting.get("x", "/health");
    assert!(health.contains(r#""takedowns":"not-loaded""#), "{health}");
    let site = hosting.get("blog.wisp.place", "/");
    assert!(site.starts_with("HTTP/1.1 503"), "{site}");
    let (code, log) = hosting.terminate();
    assert_eq!(code, Some(0), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn serves_sites_and_follows_their_changes() {
    let Some(mut services) = Services::connect("edge_process").await else {
        return;
    };
    let cache = tempfile::tempdir().unwrap();
    let opt_in = format!("{SUBSCRIBE} wisp:firehose 200\n");
    let log = r#"{"version":1,"head":5,"replayable_from":4,"checkpoint":"checkpoint.cbor","events":[{"seq":5,"file":"5.cbor"}]}"#;
    let blog = [
        ("index.html", "<h1>blog</h1>"),
        ("_redirects", &opt_in),
        ("xrpc/_sdp/events/head.json", log),
        ("xrpc/_sdp/events/5.cbor", "frame 5"),
    ];
    services.deploy(cache.path(), "blog", &blog).await;
    services
        .deploy(cache.path(), "shop", &[("index.html", "<h1>shop</h1>")])
        .await;
    services
        .sql(&format!(
            "INSERT INTO custom_domains VALUES ('aaaaaaaaaaaaaaaa', 'a.example', '{ALICE}', 'blog', true, 1, 1);
             INSERT INTO domains VALUES ('alice.wisp.place', '{ALICE}', 'shop', 1, true);
             INSERT INTO supporter VALUES ('{ALICE}')"
        ))
        .await;
    let mut command = command(cache.path());
    command
        .env("DATABASE_URL", &services.database_url)
        .env("REDIS_URL", &services.redis_url)
        .env("WISP_CACHE_INVALIDATION_STREAM", &services.stream)
        .env("WISP_EDGE_ID", "edge-1")
        .env("WISP_LABELER_DID", LABELER);
    let hosting = start(command);
    let healthy = || hosting.get("x", "/health").starts_with("HTTP/1.1 200");
    wait_for("following invalidations", Duration::from_secs(10), healthy);

    for (host, page) in [
        ("a.example", "<h1>blog</h1>"),
        ("alice.wisp.place", "<h1>shop</h1>"),
        ("blog--alice.sites.wisp.place", "<h1>blog</h1>"),
    ] {
        let answer = hosting.get(host, "/");
        if !answer.contains(page) {
            panic!("{host}: {answer}\n{}", hosting.terminate().1);
        }
    }
    let home = |host: &str| hosting.get(host, "/");
    let shared = hosting.get("sites.wisp.place", &format!("/{ALICE}/shop/"));
    assert!(
        shared.contains("location: http://shop--alice.sites.wisp.place/\r\n"),
        "{shared}"
    );
    assert!(home("b.example").starts_with("HTTP/1.1 404"));

    // Remapped domains move when the change is announced, well before the lookup expires.
    services.sql("UPDATE domains SET rkey = 'blog'").await;
    assert!(home("alice.wisp.place").contains("<h1>shop</h1>"));
    let change = [
        ("action", "domain"),
        ("domain", "alice.wisp.place"),
        ("domainKind", "wisp"),
    ];
    services.announce(&change).await;
    wait_for("the remap", Duration::from_secs(3), || {
        home("alice.wisp.place").contains("<h1>blog</h1>")
    });

    let token = "0b9f2c4e-6a1d-4c3b-8e5f-7a9d0c1b2e3f";
    let update = [
        ("action", "update"),
        ("did", ALICE),
        ("rkey", "shop"),
        ("token", token),
    ];
    services.announce(&update).await;
    let acks = format!("{}:deploy:v1:ack:{token}", services.stream);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let edges: Vec<String> = redis::cmd("SMEMBERS")
            .arg(&acks)
            .query_async(&mut services.redis)
            .await
            .unwrap();
        if edges == ["edge-1"] {
            break;
        }
        assert!(Instant::now() < deadline, "acknowledged by {edges:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let mut relay = TcpStream::connect(("127.0.0.1", hosting.port)).unwrap();
    let dial = format!(
        "GET {SUBSCRIBE}?cursor=4 HTTP/1.1\r\nHost: a.example\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    relay.write_all(dial.as_bytes()).unwrap();
    relay
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut relay = BufReader::new(relay);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        relay.read_line(&mut head).unwrap();
    }
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    let mut frame = [0; 9];
    relay.read_exact(&mut frame).unwrap();
    assert_eq!(&frame, b"\x82\x07frame 5");

    let label = format!(
        "INSERT INTO labeler_labels (src, uri, val, neg)
         VALUES ('{LABELER}', 'at://{ALICE}/place.wisp.fs/shop', '!takedown', false)"
    );
    services.sql(&label).await;
    wait_for("the takedown", Duration::from_secs(15), || {
        home("shop--alice.sites.wisp.place").starts_with("HTTP/1.1 451")
    });
    assert!(home("a.example").starts_with("HTTP/1.1 200"));

    let (code, log) = hosting.terminate();
    assert_eq!(code, Some(0), "{log}");
    let mut goodbye = Vec::new();
    relay.read_to_end(&mut goodbye).unwrap();
    assert_eq!(&goodbye[..1], [0x88]);
    assert_eq!(&goodbye[2..4], 1001_u16.to_be_bytes());
    let visits = std::fs::read_to_string(cache.path().join("site-visits.json")).unwrap();
    assert!(visits.contains(r#""rkey":"blog""#), "{visits}");
    let _: i64 = redis::cmd("DEL")
        .arg(&services.stream)
        .arg(&acks)
        .query_async(&mut services.redis)
        .await
        .unwrap();
}

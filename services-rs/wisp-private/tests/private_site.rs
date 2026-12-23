//! The whole crate over a real database and object store. Tests skip themselves
//! without `WISP_PRIVATE_TEST_DATABASE_URL`, an expendable database in which each
//! works in a schema of its own. The S3 test also needs
//! `WISP_PRIVATE_TEST_S3_ADDR` (host:port, plain http), an existing bucket in
//! `WISP_PRIVATE_TEST_S3_BUCKET`, and `WISP_PRIVATE_TEST_S3_ACCESS_KEY` and
//! `WISP_PRIVATE_TEST_S3_SECRET_KEY`.

use axum::body::Body;
use bytes::Bytes;
use futures_util::future::join_all;
use http::{HeaderMap, Response};
use http_body_util::BodyExt;
use sqlx::{Executor, PgPool, postgres::PgPoolOptions};
use std::{
    collections::HashMap,
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use url::Url;
use wisp_private::{Private, PrivateRequest};
use wisp_runtime::Runtime;
use wisp_store::Store;

const SITE: &str = "bright-brook-fox-1234";
const OWNER: &str = "did:plc:owner";

struct Site {
    db: PgPool,
    schema: String,
    /// Writes what the main app would have uploaded.
    writer: Store,
    private: Private,
    cache: tempfile::TempDir,
}

fn test_var(name: &str) -> Option<String> {
    let value = std::env::var(name).ok();
    if value.is_none() {
        eprintln!("skipped: {name} is not set");
    }
    value
}

fn hash(secret: &str) -> String {
    use sha2::{Digest, Sha256};
    data_encoding::HEXLOWER.encode(&Sha256::digest(secret.as_bytes()))
}

impl Site {
    /// A ready site with three files on disk, or `None` without a test database.
    async fn new(schema: &str) -> Option<Self> {
        Self::with_storage(schema, None).await
    }

    async fn with_storage(schema: &str, s3: Option<&S3>) -> Option<Self> {
        let url = test_var("WISP_PRIVATE_TEST_DATABASE_URL")?;
        let schema = format!("{schema}_{}", std::process::id());
        let mut url = Url::parse(&url).unwrap();
        url.query_pairs_mut()
            .append_pair("options[search_path]", &schema);
        let db = PgPoolOptions::new()
            .max_connections(2)
            .connect(url.as_str())
            .await
            .unwrap();
        db.execute(format!("CREATE SCHEMA {schema}").as_str())
            .await
            .unwrap();
        db.execute(include_str!("schema.sql")).await.unwrap();

        let cache = tempfile::tempdir().unwrap();
        let mut env = HashMap::from([
            ("NODE_ENV".into(), "test".into()),
            ("CACHE_DIR".into(), cache.path().to_str().unwrap().into()),
            ("DATABASE_URL".into(), url.into()),
            // Any use of the replica fails the test.
            (
                "DATABASE_READ_URL".into(),
                "postgres://nobody@127.0.0.1:1/none".into(),
            ),
        ]);
        if let Some(s3) = s3 {
            env.extend(s3.env(&[("PRIVATE_S3_PREFIX", &s3.prefix)]));
        }
        let rt = Runtime::new(env, true).await.unwrap();
        let store = Store::new(&rt, true).await.unwrap();
        let site = Self {
            private: Private::new(&rt, &store).unwrap(),
            writer: match s3 {
                Some(s3) => {
                    let env = s3.env(&[("S3_PREFIX", &s3.prefix), ("NODE_ENV", "test")]);
                    Store::from_env(&env, false).await.unwrap()
                }
                None => store,
            },
            db,
            schema,
            cache,
        };
        site.run(&format!(
            "INSERT INTO private_sites (site_id, owner_did, name) VALUES ('{SITE}', '{OWNER}', 'secret')"
        ))
        .await;
        site.add_file(
            "index.html",
            Some("text/html"),
            Bytes::from_static(b"hello"),
        )
        .await;
        site.add_file("a b/ü.txt", None, Bytes::from_static(b"text"))
            .await;
        site.add_file("gone.txt", None, Bytes::new()).await;
        site.writer
            .delete(&format!("private/{SITE}/gone.txt"))
            .await
            .unwrap();
        Some(site)
    }

    async fn add_file(&self, path: &str, mime_type: Option<&str>, data: Bytes) {
        sqlx::query(
            "INSERT INTO private_site_files (site_id, path, size, mime_type, sha256)
             VALUES ($1, $2, $3, $4, '')",
        )
        .bind(SITE)
        .bind(path)
        .bind(data.len() as i64)
        .bind(mime_type)
        .execute(&self.db)
        .await
        .unwrap();
        self.writer
            .put(&format!("private/{SITE}/{path}"), data, HashMap::new())
            .await
            .unwrap();
    }

    async fn run(&self, sql: &str) {
        self.db.execute(sql).await.unwrap();
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.db).await.unwrap()
    }

    async fn share(&self, id: &str, token: &str) {
        self.run(&format!(
            "INSERT INTO private_site_shares (share_id, site_id, token_hash, token_prefix)
             VALUES ('{id}', '{SITE}', '{}', 'wss_')",
            hash(token)
        ))
        .await;
    }

    /// `subject` names the column and value the handoff is for.
    async fn handoff(&self, secret: &str, subject: (&str, &str)) {
        self.run(&format!(
            "INSERT INTO private_site_handoffs (handoff_id, secret_hash, site_id, {}, expires_at)
             VALUES ('{secret}', '{}', '{SITE}', '{}', NOW() + INTERVAL '5 minutes')",
            subject.0,
            hash(secret),
            subject.1
        ))
        .await;
    }

    async fn get(&self, path: &str, query: &str, cookie: Option<&str>) -> Response<Body> {
        let mut url = Url::parse(&format!("https://{SITE}.priv.wisp.place/{query}")).unwrap();
        url.set_path(path);
        let mut headers = HeaderMap::new();
        if let Some(cookie) = cookie {
            headers.insert("cookie", cookie.parse().unwrap());
        }
        self.private
            .serve(PrivateRequest {
                site_id: SITE,
                path,
                url: &url,
                headers: &headers,
            })
            .await
    }

    /// Trades a credential for the cookie a browser would send back.
    async fn sign_in(&self, query: &str) -> String {
        let response = self.get("", query, None).await;
        assert_eq!(response.status(), 302, "{query}");
        let cookie = response.headers()["set-cookie"].to_str().unwrap();
        cookie.split(';').next().unwrap().to_owned()
    }

    async fn finish(self) {
        self.private.close().await;
        self.run(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .await;
    }
}

/// A bucket behind a loopback forwarder: plain http endpoints must be loopback,
/// and the forwarder can fail as an upstream does.
struct S3 {
    bucket: String,
    access_key: String,
    secret_key: String,
    prefix: String,
    endpoint: String,
    /// How many more bytes the bucket may send before connections break.
    remaining: Arc<AtomicU64>,
    _forwarder: JoinSet<()>,
}

async fn forward(mut client: TcpStream, upstream: &str, remaining: &AtomicU64) -> io::Result<()> {
    let mut server = TcpStream::connect(upstream).await?;
    let (mut from_client, mut to_client) = client.split();
    let (mut from_server, mut to_server) = server.split();
    let down = async {
        let mut chunk = vec![0; 16 * 1024];
        loop {
            let read = from_server.read(&mut chunk).await?;
            let left = remaining.load(Ordering::SeqCst);
            let sent = left.min(read as u64);
            to_client.write_all(&chunk[..sent as usize]).await?;
            remaining.store(left - sent, Ordering::SeqCst);
            if read == 0 || sent < read as u64 {
                return Ok(());
            }
        }
    };
    tokio::select! {
        result = down => result,
        result = tokio::io::copy(&mut from_client, &mut to_server) => result.map(drop),
    }
}

impl S3 {
    async fn new() -> Option<Self> {
        let upstream = test_var("WISP_PRIVATE_TEST_S3_ADDR")?;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let remaining = Arc::new(AtomicU64::new(u64::MAX));
        let allowance = remaining.clone();
        let mut forwarder = JoinSet::new();
        forwarder.spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((client, _)) = listener.accept().await {
                let (upstream, allowance) = (upstream.clone(), allowance.clone());
                connections.spawn(async move {
                    let _ = forward(client, &upstream, &allowance).await;
                });
            }
        });
        Some(Self {
            bucket: test_var("WISP_PRIVATE_TEST_S3_BUCKET")?,
            access_key: test_var("WISP_PRIVATE_TEST_S3_ACCESS_KEY")?,
            secret_key: test_var("WISP_PRIVATE_TEST_S3_SECRET_KEY")?,
            prefix: format!("private-{}/", std::process::id()),
            endpoint,
            remaining,
            _forwarder: forwarder,
        })
    }

    fn env(&self, more: &[(&str, &str)]) -> HashMap<String, String> {
        [
            ("S3_BUCKET", self.bucket.as_str()),
            ("S3_ENDPOINT", &self.endpoint),
            ("AWS_ACCESS_KEY_ID", &self.access_key),
            ("AWS_SECRET_ACCESS_KEY", &self.secret_key),
        ]
        .iter()
        .chain(more)
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
    }
}

fn files_below(directory: &Path) -> usize {
    let entries = std::fs::read_dir(directory).unwrap();
    entries
        .map(|entry| entry.unwrap().path())
        .map(|path| if path.is_dir() { files_below(&path) } else { 1 })
        .sum()
}

async fn text(response: Response<Body>) -> String {
    let body = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(body.into()).unwrap()
}

async fn is_signed_out(response: Response<Body>) -> bool {
    response.status() == 200
        && text(response)
            .await
            .contains("this address needs a share link")
}

#[tokio::test]
async fn a_share_link_opens_the_site_until_it_is_revoked() {
    let Some(site) = Site::new("share_link").await else {
        return;
    };
    site.share("s1", "wss_token").await;
    let cookie = site.sign_in("?k=wss_token").await;

    let response = site.get("", "", Some(&cookie)).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/html");
    assert_eq!(response.headers()["content-length"], "5");
    assert_eq!(text(response).await, "hello");
    let response = site.get("a b/ü.txt", "", Some(&cookie)).await;
    assert_eq!(response.headers()["content-type"], "text/plain");
    assert_eq!(text(response).await, "text");
    assert_eq!(site.get("gone.txt", "", Some(&cookie)).await.status(), 404);
    assert_eq!(site.get("nope.txt", "", Some(&cookie)).await.status(), 404);

    let secret = cookie.split_once('=').unwrap().1;
    assert_eq!(
        site.count(&format!(
            "SELECT count(*) FROM private_site_sessions
             WHERE secret_hash = '{}' AND kind = 'share' AND share_id = 's1' AND owner_did IS NULL
               AND length(session_id) = 16
               AND expires_at BETWEEN NOW() + INTERVAL '59 minutes' AND NOW() + INTERVAL '60 minutes'",
            hash(secret)
        ))
        .await,
        1
    );

    site.run("UPDATE private_site_shares SET revoked_at = NOW()")
        .await;
    assert!(is_signed_out(site.get("", "", Some(&cookie)).await).await);
    assert_eq!(site.get("", "?k=wss_token", None).await.status(), 404);

    site.private.close().await;
    assert_eq!(
        site.count("SELECT count(*) FROM private_site_shares WHERE last_used_at IS NOT NULL")
            .await,
        1
    );
    // A closed pool is an outage: no content, no sign-in page.
    assert_eq!(site.get("", "", Some(&cookie)).await.status(), 404);
    site.finish().await;
}

#[tokio::test]
async fn every_way_a_session_can_die_closes_the_site() {
    let Some(site) = Site::new("dead_sessions").await else {
        return;
    };
    site.share("s1", "wss_token").await;
    for (kill, revive) in [
        (
            "UPDATE private_site_sessions SET expires_at = NOW()",
            "UPDATE private_site_sessions SET expires_at = NOW() + INTERVAL '1 hour'",
        ),
        (
            "UPDATE private_site_shares SET expires_at = NOW()",
            "UPDATE private_site_shares SET expires_at = NOW() + INTERVAL '1 hour'",
        ),
        (
            "UPDATE private_sites SET expires_at = NOW()",
            "UPDATE private_sites SET expires_at = NULL",
        ),
        (
            "UPDATE private_sites SET state = 'deleting'",
            "UPDATE private_sites SET state = 'ready'",
        ),
        (
            "UPDATE private_sites SET state = 'staging', staging_lease_token_hash = 'x', staging_lease_expires_at = NOW()",
            "UPDATE private_sites SET state = 'ready', staging_lease_token_hash = NULL, staging_lease_expires_at = NULL",
        ),
        (
            "UPDATE private_site_sessions SET kind = 'owner'",
            "UPDATE private_site_sessions SET kind = 'share'",
        ),
    ] {
        let cookie = site.sign_in("?k=wss_token").await;
        assert_eq!(site.get("", "", Some(&cookie)).await.status(), 200);
        // The file list is cached by now; the database still decides.
        site.run(kill).await;
        assert!(
            is_signed_out(site.get("", "", Some(&cookie)).await).await,
            "{kill}"
        );
        site.run(revive).await;
        assert_eq!(
            text(site.get("", "", Some(&cookie)).await).await,
            "hello",
            "{revive}"
        );
    }
    let cookie = site.sign_in("?k=wss_token").await;
    site.run("DELETE FROM private_sites").await;
    assert!(is_signed_out(site.get("", "", Some(&cookie)).await).await);
    site.finish().await;
}

#[tokio::test]
async fn dead_credentials_create_no_session() {
    let Some(site) = Site::new("dead_credentials").await else {
        return;
    };
    site.share("s1", "wss_token").await;
    for (kill, revive) in [
        (
            "UPDATE private_site_shares SET expires_at = NOW()",
            "UPDATE private_site_shares SET expires_at = NULL",
        ),
        (
            "UPDATE private_site_shares SET revoked_at = NOW()",
            "UPDATE private_site_shares SET revoked_at = NULL",
        ),
        (
            "UPDATE private_sites SET expires_at = NOW()",
            "UPDATE private_sites SET expires_at = NULL",
        ),
        (
            "UPDATE private_sites SET state = 'deleting'",
            "UPDATE private_sites SET state = 'ready'",
        ),
        (
            "UPDATE private_site_shares SET audience_did = ''",
            "UPDATE private_site_shares SET audience_did = NULL",
        ),
    ] {
        site.handoff("for-share", ("share_id", "s1")).await;
        site.handoff("for-owner", ("owner_did", OWNER)).await;
        site.run(kill).await;
        let scoped = kill.contains("audience_did");
        let response = site.get("", "?k=wss_token", None).await;
        assert_eq!(response.status(), if scoped { 200 } else { 404 }, "{kill}");
        if !scoped {
            let response = site.get("", "?g=for-share", None).await;
            assert_eq!(response.status(), 404, "{kill}");
        }
        if kill.contains("private_sites") {
            let response = site.get("", "?g=for-owner", None).await;
            assert_eq!(response.status(), 404, "{kill}");
        }
        assert_eq!(
            site.count("SELECT count(*) FROM private_site_sessions")
                .await,
            0,
            "{kill}"
        );
        assert_eq!(
            site.count("SELECT count(*) FROM private_site_handoffs WHERE consumed_at IS NOT NULL")
                .await,
            0,
            "a refused handoff is not spent: {kill}"
        );
        site.run(revive).await;
        site.run("DELETE FROM private_site_handoffs").await;
    }
    assert_eq!(site.get("", "?k=wss_other", None).await.status(), 404);
    assert_eq!(site.get("", "?g=unknown", None).await.status(), 404);
    site.finish().await;
}

#[tokio::test]
async fn credentials_for_another_site_do_not_work_here() {
    let Some(site) = Site::new("other_site").await else {
        return;
    };
    site.run("INSERT INTO private_sites (site_id, owner_did, name) VALUES ('other-calm-owl-0001', 'did:plc:other', 'x')")
        .await;
    site.share("s1", "wss_token").await;
    site.handoff("once", ("owner_did", "did:plc:other")).await;
    assert_eq!(
        site.get("", "?g=once", None).await.status(),
        404,
        "only this site's owner"
    );
    let cookie = site.sign_in("?k=wss_token").await;
    site.run("UPDATE private_site_sessions SET site_id = 'other-calm-owl-0001'")
        .await;
    assert!(is_signed_out(site.get("", "", Some(&cookie)).await).await);
    site.run("UPDATE private_site_shares SET site_id = 'other-calm-owl-0001'")
        .await;
    site.run(&format!(
        "UPDATE private_site_sessions SET site_id = '{SITE}'"
    ))
    .await;
    assert!(is_signed_out(site.get("", "", Some(&cookie)).await).await);
    assert_eq!(site.get("", "?k=wss_token", None).await.status(), 404);
    site.finish().await;
}

#[tokio::test]
async fn a_handoff_is_spent_once_and_an_owner_session_ends_with_ownership() {
    let Some(site) = Site::new("handoffs").await else {
        return;
    };
    site.handoff("once", ("owner_did", OWNER)).await;
    let responses = join_all((0..12).map(|_| site.get("", "?g=once", None))).await;
    let opened: Vec<_> = responses
        .iter()
        .filter(|response| response.status() == 302)
        .collect();
    assert_eq!(opened.len(), 1);
    assert_eq!(
        site.count("SELECT count(*) FROM private_site_sessions")
            .await,
        1
    );
    let cookie = opened[0].headers()["set-cookie"].to_str().unwrap();
    let cookie = cookie.split(';').next().unwrap();
    assert_eq!(text(site.get("", "", Some(cookie)).await).await, "hello");

    site.run("UPDATE private_sites SET owner_did = 'did:plc:new', updated_at = clock_timestamp()")
        .await;
    assert!(is_signed_out(site.get("", "", Some(cookie)).await).await);

    site.share("s1", "wss_token").await;
    site.handoff("shared", ("share_id", "s1")).await;
    let cookie = site.sign_in("?g=shared").await;
    assert_eq!(text(site.get("", "", Some(&cookie)).await).await, "hello");
    site.run("UPDATE private_site_shares SET revoked_at = NOW()")
        .await;
    assert!(is_signed_out(site.get("", "", Some(&cookie)).await).await);
    site.finish().await;
}

#[tokio::test]
async fn a_scoped_link_names_its_account_and_creates_nothing() {
    let Some(site) = Site::new("scoped").await else {
        return;
    };
    site.share("s1", "wss_token").await;
    site.run("UPDATE private_site_shares SET audience_did = 'did:plc:friend'")
        .await;
    let response = site.get("", "?k=wss_token", None).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["referrer-policy"], "strict-origin");
    assert!(!response.headers().contains_key("set-cookie"));
    assert!(text(response).await.contains("<code>did:plc:friend</code>"));
    assert_eq!(
        site.count("SELECT count(*) FROM private_site_sessions")
            .await,
        0
    );
    site.finish().await;
}

#[tokio::test]
async fn large_files_arrive_whole_and_a_new_version_replaces_the_file_list() {
    let Some(site) = Site::new("large_files").await else {
        return;
    };
    site.share("s1", "wss_token").await;
    let cookie = site.sign_in("?k=wss_token").await;
    assert_eq!(site.get("big.bin", "", Some(&cookie)).await.status(), 404);

    let data: Bytes = (0..6 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    site.add_file(
        "big.bin",
        Some("text/plain\r\nX-Injected: yes"),
        data.clone(),
    )
    .await;
    site.run("UPDATE private_sites SET updated_at = clock_timestamp()")
        .await;
    let response = site.get("big.bin", "", Some(&cookie)).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "application/octet-stream"
    );
    assert!(!response.headers().contains_key("x-injected"));
    assert_eq!(
        response.headers()["content-length"],
        data.len().to_string().as_str()
    );
    assert!(response.into_body().collect().await.unwrap().to_bytes() == data);

    assert_eq!(text(site.get("", "", Some(&cookie)).await).await, "hello");
    for path in ["index.html", "big.bin"] {
        let key = format!("private/{SITE}/{path}");
        site.writer.delete(&key).await.unwrap();
        let response = site.get(path, "", Some(&cookie)).await;
        assert_eq!(response.status(), 404, "no copy of {path} in memory");
    }
    site.finish().await;
}

#[tokio::test]
async fn objects_come_from_the_private_bucket_prefix_and_are_never_kept() {
    let Some(s3) = S3::new().await else { return };
    let Some(site) = Site::with_storage("s3_objects", Some(&s3)).await else {
        return;
    };
    let big: Bytes = (0..6 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    site.add_file("big.bin", None, big.clone()).await;
    site.share("s1", "wss_token").await;
    let cookie = site.sign_in("?k=wss_token").await;

    assert_eq!(text(site.get("", "", Some(&cookie)).await).await, "hello");
    let response = site.get("a b/ü.txt", "", Some(&cookie)).await;
    assert_eq!(text(response).await, "text");
    assert_eq!(site.get("gone.txt", "", Some(&cookie)).await.status(), 404);
    let response = site.get("big.bin", "", Some(&cookie)).await;
    assert_eq!(
        response.headers()["content-length"],
        big.len().to_string().as_str()
    );
    assert!(response.into_body().collect().await.unwrap().to_bytes() == big);
    assert_eq!(files_below(site.cache.path()), 0, "no private copy on disk");

    // The bucket answers 200 and then dies halfway through the body.
    s3.remaining.store(3 * 1024 * 1024, Ordering::SeqCst);
    let response = site.get("big.bin", "", Some(&cookie)).await;
    assert_eq!(s3.remaining.load(Ordering::SeqCst), 0, "the body had begun");
    assert_eq!(response.status(), 404);
    assert_eq!(text(response).await, "Not found");
    assert_eq!(files_below(site.cache.path()), 0);
    s3.remaining.store(u64::MAX, Ordering::SeqCst);
    let response = site.get("big.bin", "", Some(&cookie)).await;
    assert_eq!(response.status(), 200, "and recovers");
    assert_eq!(
        files_below(site.cache.path()),
        0,
        "nor while it is being sent"
    );
    drop(response);

    for path in ["index.html", "a b/ü.txt", "big.bin"] {
        let key = format!("private/{SITE}/{path}");
        site.writer.delete(&key).await.unwrap();
    }
    assert_eq!(
        site.get("", "", Some(&cookie)).await.status(),
        404,
        "nor in memory"
    );
    drop(s3);
    let response = site.get("", "", Some(&cookie)).await;
    assert_eq!(response.status(), 404);
    assert_eq!(text(response).await, "Not found");
    site.finish().await;
}

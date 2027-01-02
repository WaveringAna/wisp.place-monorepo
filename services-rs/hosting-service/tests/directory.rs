//! The lookups against a real database. Runs when TEST_DATABASE_URL names a disposable one.
use hosting_service::directory::{Directory, Mapping};
use hosting_service::purges::Purges;
use hosting_service::takedowns::Takedowns;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use wisp_at::At;
use wisp_runtime::{Env, Runtime};

const SCHEMA: &str = "
CREATE TABLE domains (domain TEXT PRIMARY KEY, did TEXT NOT NULL, rkey TEXT,
    created_at BIGINT DEFAULT EXTRACT(EPOCH FROM NOW()), sites_default BOOLEAN NOT NULL DEFAULT false);
CREATE TABLE site_addresses (did TEXT NOT NULL, rkey TEXT NOT NULL, domain TEXT NOT NULL,
    PRIMARY KEY (did, rkey));
CREATE TABLE custom_domains (id TEXT PRIMARY KEY, domain TEXT NOT NULL, did TEXT NOT NULL, rkey TEXT,
    verified BOOLEAN DEFAULT false, last_verified_at BIGINT, created_at BIGINT);
CREATE TABLE site_cache (did TEXT NOT NULL, rkey TEXT NOT NULL, PRIMARY KEY (did, rkey));
CREATE TABLE supporter (did TEXT PRIMARY KEY);
INSERT INTO domains VALUES
    ('alice.wisp.place', 'did:plc:alice', 'blog', 2, true),
    ('old.wisp.place', 'did:plc:alice', NULL, 1, false);
INSERT INTO site_addresses VALUES ('did:plc:alice', 'notes', 'old.wisp.place');
INSERT INTO custom_domains VALUES
    ('aaaaaaaaaaaaaaaa', 'a.example', 'did:plc:alice', NULL, true, 9, 9),
    ('bbbbbbbbbbbbbbbb', 'a.example', 'did:plc:alice', 'uncached', true, 8, 8),
    ('cccccccccccccccc', 'a.example', 'did:plc:alice', 'cached', true, NULL, 1),
    ('dddddddddddddddd', 'b.example', 'did:plc:alice', 'blog', false, 1, 1);
INSERT INTO site_cache VALUES ('did:plc:alice', 'cached');
INSERT INTO supporter VALUES ('did:plc:alice');";

/// A pool whose connections see only a schema of their own.
async fn database(schema: &'static str) -> Option<PgPool> {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipped: TEST_DATABASE_URL is not set");
        return None;
    };
    let db = PgPoolOptions::new()
        .max_connections(2)
        .after_connect(move |connection, _| {
            Box::pin(async move {
                sqlx::query(&format!("SET search_path TO {schema}"))
                    .execute(connection)
                    .await
                    .map(drop)
            })
        })
        .connect(&url)
        .await
        .unwrap();
    let reset = format!("DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}");
    sqlx::raw_sql(&reset).execute(&db).await.unwrap();
    Some(db)
}

async fn directory(db: &PgPool) -> Directory {
    wisp_runtime::init();
    let rt = Runtime::new(Env::new(), true).await.unwrap();
    Directory::new(db.clone(), At::new(&rt).unwrap())
}

fn rkey(mapping: Option<std::sync::Arc<Mapping>>) -> Option<Option<String>> {
    mapping.map(|mapping| mapping.rkey.clone())
}

#[tokio::test]
async fn looks_up_domains_addresses_and_supporters() {
    let Some(db) = database("edge_directory").await else {
        return;
    };
    sqlx::raw_sql(SCHEMA).execute(&db).await.unwrap();
    let directory = directory(&db).await;

    let wisp = directory.wisp_domain("alice.wisp.place").await.unwrap();
    assert_eq!(rkey(wisp), Some(Some("blog".into())));
    let unmapped = directory.wisp_domain("old.wisp.place").await.unwrap();
    assert_eq!(rkey(unmapped), Some(None));
    assert_eq!(
        directory.wisp_domain("none.wisp.place").await.unwrap(),
        None
    );

    // Of several verified rows: mapped before unmapped, then cached before uncached.
    let custom = directory.custom_domain("a.example").await.unwrap();
    assert_eq!(rkey(custom), Some(Some("cached".into())));
    assert_eq!(directory.custom_domain("b.example").await.unwrap(), None);
    let hashed = directory
        .custom_domain_by_hash("bbbbbbbbbbbbbbbb")
        .await
        .unwrap();
    assert_eq!(rkey(hashed), Some(Some("uncached".into())));
    let unverified = directory.custom_domain_by_hash("dddddddddddddddd").await;
    assert_eq!(unverified.unwrap(), None);

    let addresses = directory.addresses("did:plc:alice").await.unwrap();
    assert_eq!(addresses.canonical_claim("notes"), Some("old.wisp.place"));
    assert_eq!(addresses.canonical_claim("blog"), Some("alice.wisp.place"));
    assert!(directory.is_supporter("did:plc:alice").await.unwrap());
    assert!(!directory.is_supporter("did:plc:bob").await.unwrap());

    // Invalidation, and nothing else, brings a change before the TTL.
    let change = "UPDATE domains SET rkey = 'new' WHERE domain = 'alice.wisp.place';
        UPDATE custom_domains SET rkey = 'new';
        DELETE FROM site_addresses";
    sqlx::raw_sql(change).execute(&db).await.unwrap();
    let wisp = async || rkey(directory.wisp_domain("alice.wisp.place").await.unwrap());
    let hashed = async || {
        rkey(
            directory
                .custom_domain_by_hash("bbbbbbbbbbbbbbbb")
                .await
                .unwrap(),
        )
    };
    directory.domain_changed("alice.wisp.place", Some("custom"), None);
    directory.domain_changed("a.example", Some("wisp"), Some("bbbbbbbbbbbbbbbb"));
    assert_eq!(wisp().await, Some(Some("blog".into())));
    assert_eq!(hashed().await, Some(Some("uncached".into())));
    directory.domain_changed("alice.wisp.place", Some("wisp"), None);
    directory.domain_changed("a.example", None, Some("bbbbbbbbbbbbbbbb"));
    directory.addresses_changed("did:plc:alice");
    assert_eq!(wisp().await, Some(Some("new".into())));
    assert_eq!(hashed().await, Some(Some("new".into())));
    let addresses = directory.addresses("did:plc:alice").await.unwrap();
    assert_eq!(addresses.canonical_claim("notes"), Some("alice.wisp.place"));

    // A failed lookup is an error with its code, never an empty answer, and is not kept.
    sqlx::raw_sql("ALTER TABLE site_addresses RENAME TO gone")
        .execute(&db)
        .await
        .unwrap();
    directory.clear();
    let error = directory.addresses("did:plc:alice").await.unwrap_err();
    let code = hosting_service::directory::error_code(error.downcast_ref().unwrap());
    assert_eq!(code.as_deref(), Some("42P01"));
    sqlx::raw_sql("ALTER TABLE gone RENAME TO site_addresses")
        .execute(&db)
        .await
        .unwrap();
    assert!(directory.addresses("did:plc:alice").await.is_ok());
}

#[tokio::test]
async fn obeys_only_the_newest_label_of_the_labeler() {
    let Some(db) = database("edge_takedowns").await else {
        return;
    };
    let takedowns = Takedowns::default();
    // Without the labeler's table nothing is known, which is not the same as nothing taken down.
    takedowns.refresh(&db, "did:plc:labeler").await;
    assert_eq!(takedowns.contains("did:plc:active", "x"), None);

    let labels = "CREATE TABLE labeler_labels (seq BIGSERIAL PRIMARY KEY, src TEXT NOT NULL,
            uri TEXT NOT NULL, val TEXT NOT NULL, neg BOOLEAN NOT NULL DEFAULT false, exp TEXT);
        INSERT INTO labeler_labels (src, uri, val, neg, exp) VALUES
            ('did:plc:labeler', 'did:plc:active', '!takedown', false, NULL),
            ('did:plc:labeler', 'at://did:plc:site/place.wisp.fs/shop', '!takedown', false, '2999-01-01T00:00:00Z'),
            ('did:plc:labeler', 'did:plc:expired', '!takedown', false, '2001-01-01T00:00:00Z'),
            ('did:plc:labeler', 'did:plc:lifted', '!takedown', false, NULL),
            ('did:plc:labeler', 'did:plc:lifted', '!takedown', true, NULL),
            ('did:plc:labeler', 'did:plc:other', 'spam', false, NULL),
            ('did:plc:stranger', 'did:plc:victim', '!takedown', false, NULL)";
    sqlx::raw_sql(labels).execute(&db).await.unwrap();
    takedowns.refresh(&db, "did:plc:labeler").await;
    assert_eq!(takedowns.contains("did:plc:active", "anything"), Some(true));
    assert_eq!(takedowns.contains("did:plc:site", "shop"), Some(true));
    assert_eq!(takedowns.contains("did:plc:site", "blog"), Some(false));
    for did in ["expired", "lifted", "other", "victim"] {
        let taken_down = takedowns.contains(&format!("did:plc:{did}"), "x");
        assert_eq!(taken_down, Some(false), "{did}");
    }

    sqlx::raw_sql("DROP TABLE labeler_labels")
        .execute(&db)
        .await
        .unwrap();
    takedowns.refresh(&db, "did:plc:labeler").await;
    assert_eq!(
        takedowns.contains("did:plc:active", "anything"),
        Some(true),
        "a dropped table restores nobody"
    );
    db.close().await;
    takedowns.refresh(&db, "did:plc:labeler").await;
    assert_eq!(
        takedowns.contains("did:plc:active", "anything"),
        Some(true),
        "a dead database restores nobody"
    );
}

#[tokio::test]
async fn an_edge_drops_each_purged_body_once_and_catches_up_after_a_restart() {
    let Some(db) = database("edge_purges").await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("takedown-purges.lastid");
    let evicted = std::sync::Mutex::new(Vec::new());
    let drop_page = async |purges: &Purges| {
        let evict = async |key: String| {
            anyhow::ensure!(key != "cas/stuck", "disk error");
            evicted.lock().unwrap().push(key);
            Ok(())
        };
        purges.drop_page(&db, evict).await
    };
    let taken = || std::mem::take(&mut *evicted.lock().unwrap());
    let purges = Purges::at(&path);
    assert!(drop_page(&purges).await.is_err(), "no list yet");

    let list = async |keys: &str| {
        let insert = format!("INSERT INTO cas_purged (key) SELECT UNNEST('{{{keys}}}'::text[])");
        sqlx::raw_sql(&insert).execute(&db).await.unwrap();
    };
    sqlx::raw_sql("CREATE TABLE cas_purged (id BIGSERIAL PRIMARY KEY, key TEXT NOT NULL)")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(drop_page(&purges).await.unwrap(), 0);
    list("cas/a,cas/b").await;
    assert_eq!(drop_page(&purges).await.unwrap(), 2);
    assert_eq!(taken(), ["cas/a", "cas/b"]);
    assert_eq!(drop_page(&purges).await.unwrap(), 0);

    // Listed while the edge was away.
    list("cas/c").await;
    let restarted = Purges::at(&path);
    assert_eq!(drop_page(&restarted).await.unwrap(), 1);
    assert_eq!(taken(), ["cas/c"]);

    // A failure is tried again from the same place.
    list("cas/d,cas/stuck,cas/e").await;
    assert!(drop_page(&restarted).await.is_err());
    sqlx::raw_sql("UPDATE cas_purged SET key = 'cas/freed' WHERE key = 'cas/stuck'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(drop_page(&restarted).await.unwrap(), 3);
    assert_eq!(taken(), ["cas/d", "cas/d", "cas/freed", "cas/e"]);

    // A new disk starts over, and a new edge drops what it never had.
    std::fs::remove_file(&path).unwrap();
    assert_eq!(drop_page(&Purges::at(&path)).await.unwrap(), 6);
}

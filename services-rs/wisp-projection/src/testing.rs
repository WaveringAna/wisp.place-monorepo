//! Throwaway PostgreSQL schemas. The guarantees under test are row locks, atomicity and session
//! lifetimes, so these tests run only where `WISP_TEST_DATABASE_URL` names a real server.

use std::{env, str::FromStr};

use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
    raw_sql,
};
use wispplace_core::cas::{FileMap, cas_key};

use crate::{Db, takedowns::Takedowns};

pub const DID: &str = "did:plc:test";
pub const LABELER: &str = "did:plc:labeler";

/// The tables as main-app's migrations leave them.
const TABLES: &str = "
    CREATE TABLE site_cache (
        did TEXT NOT NULL, rkey TEXT NOT NULL, record_cid TEXT NOT NULL,
        file_cids JSONB NOT NULL DEFAULT '{}',
        cached_at BIGINT DEFAULT EXTRACT(EPOCH FROM NOW()),
        updated_at BIGINT DEFAULT EXTRACT(EPOCH FROM NOW()),
        cold_synced BOOLEAN NOT NULL DEFAULT true,
        absent_since BIGINT, absent_checks INTEGER NOT NULL DEFAULT 0,
        file_objects JSONB,
        PRIMARY KEY (did, rkey)
    );
    CREATE TABLE site_settings_cache (
        did TEXT NOT NULL, rkey TEXT NOT NULL, record_cid TEXT NOT NULL,
        directory_listing BOOLEAN NOT NULL DEFAULT false, spa_mode TEXT, custom_404 TEXT,
        index_files JSONB, clean_urls BOOLEAN NOT NULL DEFAULT true, headers JSONB,
        cached_at BIGINT DEFAULT EXTRACT(EPOCH FROM NOW()),
        updated_at BIGINT DEFAULT EXTRACT(EPOCH FROM NOW()),
        PRIMARY KEY (did, rkey)
    );
    CREATE TABLE supporter (did TEXT PRIMARY KEY);
    CREATE TABLE domains (domain TEXT PRIMARY KEY, did TEXT, rkey TEXT);
    CREATE TABLE cas_objects (
        key TEXT PRIMARY KEY,
        refs INTEGER NOT NULL DEFAULT 0 CHECK (refs >= 0),
        size BIGINT,
        created_at BIGINT NOT NULL DEFAULT EXTRACT(EPOCH FROM NOW()),
        unreferenced_at BIGINT DEFAULT EXTRACT(EPOCH FROM NOW())
    );
    CREATE INDEX idx_cas_objects_unreferenced ON cas_objects(unreferenced_at) WHERE refs = 0;";

/// What main-app's next migration adds.
pub const PURGE_TABLES: &str = "
    CREATE TABLE takedown_purges (
        id BIGSERIAL PRIMARY KEY, did TEXT NOT NULL, rkey TEXT NOT NULL, record_cid TEXT,
        purged_at TIMESTAMPTZ NOT NULL DEFAULT now()
    );
    CREATE TABLE takedown_purged_files (
        purge_id BIGINT NOT NULL REFERENCES takedown_purges(id), path TEXT, cid TEXT, cas_key TEXT
    );
    CREATE TABLE takedown_missed (
        did TEXT NOT NULL, rkey TEXT NOT NULL, missed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
        PRIMARY KEY (did, rkey)
    );
    CREATE TABLE cas_claims (
        key TEXT NOT NULL, did TEXT NOT NULL, rkey TEXT NOT NULL,
        claimed_at BIGINT NOT NULL DEFAULT EXTRACT(EPOCH FROM NOW()),
        PRIMARY KEY (key, did, rkey)
    );
    ALTER TABLE cas_objects ADD COLUMN purged_at BIGINT;
    CREATE TABLE cas_purged (
        id BIGSERIAL PRIMARY KEY, key TEXT NOT NULL, deleted_at TIMESTAMPTZ NOT NULL DEFAULT now()
    );";

/// What the labeler creates.
pub const LABEL_TABLE: &str = "
    CREATE TABLE labeler_labels (
        seq BIGSERIAL PRIMARY KEY, src TEXT NOT NULL, uri TEXT NOT NULL, val TEXT NOT NULL,
        neg BOOLEAN NOT NULL DEFAULT false, exp TEXT
    );";
pub const HOLD_TABLE: &str = "
    CREATE TABLE moderation_holds (
        id BIGSERIAL PRIMARY KEY, subject TEXT NOT NULL, note TEXT NOT NULL DEFAULT '',
        created_at TIMESTAMPTZ NOT NULL DEFAULT now(), released_at TIMESTAMPTZ
    );";

pub struct TestDb {
    pub db: Db,
    pub pool: PgPool,
    pub options: PgConnectOptions,
    schema: String,
}

impl TestDb {
    /// `None`, skipping the test, without a configured server.
    pub async fn new() -> Option<Self> {
        let url = env::var("WISP_TEST_DATABASE_URL").ok()?;
        let schema = format!("projection_{}", uuid::Uuid::new_v4().simple());
        let options = PgConnectOptions::from_str(&url)
            .unwrap()
            .options([("search_path", &schema)]);
        let pool = PgPoolOptions::new()
            .max_connections(16)
            .connect_with(options.clone())
            .await
            .unwrap();
        raw_sql(&format!("CREATE SCHEMA {schema}; {TABLES}"))
            .execute(&pool)
            .await
            .unwrap();
        Some(Self {
            db: Db::from_pool(pool.clone(), Takedowns::for_tests(Some(LABELER), true)),
            pool,
            options,
            schema,
        })
    }

    /// The same database through a service configured otherwise.
    pub fn with_takedowns(&self, labeler: Option<&str>, may_purge: bool) -> Db {
        Db::from_pool(self.pool.clone(), Takedowns::for_tests(labeler, may_purge))
    }

    pub async fn sql(&self, sql: &str) {
        raw_sql(sql).execute(&self.pool).await.unwrap();
    }

    pub async fn finish(self) {
        self.sql(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .await;
        self.db.close().await;
    }
}

pub fn key(letter: char) -> String {
    let cid = format!("bafkrei{}", letter.to_string().repeat(52));
    cas_key(&cid, "x.css", Some("text/css"), None, false).unwrap()
}

/// A mapping of one path per letter.
pub fn objects(letters: &str) -> FileMap {
    letters
        .chars()
        .map(|letter| (format!("{letter}.css"), key(letter)))
        .collect()
}

pub fn map(entries: &[(&str, &str)]) -> FileMap {
    entries
        .iter()
        .map(|(path, value)| (path.to_string(), value.to_string()))
        .collect()
}

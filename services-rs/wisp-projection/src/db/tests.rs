use serde_json::{Value, json};
use sqlx::types::Json;

use crate::{
    DELETED_SITE_RECORD_CID, SiteSettings,
    testing::{DID, TestDb, key, map, objects},
};

#[tokio::test]
async fn site_rows_round_trip_and_an_update_clears_the_absent_mark() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let db = &test.db;
    assert_eq!(db.get_site_cache(DID, "site").await.unwrap(), None);

    let cids = map(&[("index.html", "bafkreiaaa"), ("__proto__", "bafkreibbb")]);
    db.upsert_site_cache(DID, "site", "one", &cids, false, None)
        .await
        .unwrap();
    let row = db.get_site_cache(DID, "site").await.unwrap().unwrap();
    assert_eq!((row.record_cid.as_str(), row.cold_synced), ("one", false));
    assert_eq!((row.file_cids, row.file_objects), (cids.clone(), None));
    assert!(row.cached_at.unwrap() > 1_600_000_000);

    assert_eq!(
        db.mark_site_absent(DID, "site")
            .await
            .unwrap()
            .unwrap()
            .absent_checks,
        1
    );
    test.sql("UPDATE site_cache SET cached_at = 7, updated_at = 7")
        .await;
    let mapping = objects("a");
    db.upsert_site_cache(DID, "site", "two", &cids, true, Some(&mapping))
        .await
        .unwrap();
    let row = db.get_site_cache(DID, "site").await.unwrap().unwrap();
    assert_eq!((row.record_cid.as_str(), row.cold_synced), ("two", true));
    assert_eq!((row.cached_at, row.file_objects), (Some(7), Some(mapping)));
    assert!(row.updated_at.unwrap() > 7);
    assert!(db.list_absent_sites(10).await.unwrap().is_empty());
    test.finish().await;
}

#[tokio::test]
async fn reads_every_stored_map_shape_and_trusts_no_foreign_key() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let shapes = [
        ("pairs", json!([["a.css", "1"]]), json!(null), None),
        (
            "text",
            json!(r#"{"a.css":"1"}"#),
            json!(json!(objects("a")).to_string()),
            Some(objects("a")),
        ),
        (
            "hostile",
            json!({"a.css": "1"}),
            json!({"a.css": "did:plc:x/site/index.html"}),
            None,
        ),
    ];
    for (rkey, cids, stored, expected) in shapes {
        sqlx::query("INSERT INTO site_cache (did, rkey, record_cid, file_cids, file_objects) VALUES ($1, $2, 'c', $3, $4)")
            .bind(DID)
            .bind(rkey)
            .bind(Json(cids))
            .bind(Json(stored))
            .execute(&test.pool)
            .await
            .unwrap();
        let row = test.db.get_site_cache(DID, rkey).await.unwrap().unwrap();
        assert_eq!(
            (row.file_cids, row.file_objects),
            (map(&[("a.css", "1")]), expected),
            "{rkey}"
        );
    }
    test.finish().await;
}

#[tokio::test]
async fn absence_marks_live_rows_and_tombstones_only_missing_ones() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let db = &test.db;
    let cids = map(&[("index.html", "bafkreiaaa")]);
    db.upsert_site_cache(DID, "gone", "record", &cids, true, None)
        .await
        .unwrap();
    test.sql("INSERT INTO domains VALUES ('gone.wisp.place', 'did:plc:test', 'gone')")
        .await;

    let first = db.mark_site_absent(DID, "gone").await.unwrap().unwrap();
    test.sql("UPDATE site_cache SET absent_since = absent_since - 100")
        .await;
    let second = db.mark_site_absent(DID, "gone").await.unwrap().unwrap();
    assert_eq!(
        (second.absent_since, second.absent_checks),
        (first.absent_since - 100, 2)
    );
    assert_eq!(db.list_absent_sites(10).await.unwrap(), [second]);
    assert_eq!(
        db.get_site_cache(DID, "gone")
            .await
            .unwrap()
            .unwrap()
            .file_cids,
        cids
    );
    assert!(!db.insert_missing_site_tombstone(DID, "gone").await.unwrap());
    assert!(db.clear_site_absent(DID, "gone").await.unwrap());
    assert!(!db.clear_site_absent(DID, "gone").await.unwrap());

    assert_eq!(db.mark_site_absent(DID, "norow").await.unwrap(), None);
    assert!(
        db.insert_missing_site_tombstone(DID, "norow")
            .await
            .unwrap()
    );
    assert!(
        !db.insert_missing_site_tombstone(DID, "norow")
            .await
            .unwrap()
    );
    let row = db.get_site_cache(DID, "norow").await.unwrap().unwrap();
    assert_eq!(
        (row.record_cid.as_str(), row.file_cids.len()),
        (DELETED_SITE_RECORD_CID, 0)
    );
    assert_eq!(
        db.mark_site_absent(DID, "norow").await.unwrap(),
        None,
        "tombstones stay unmarked"
    );

    db.upsert_site_cache(DID, "norow", "back", &cids, true, None)
        .await
        .unwrap();
    assert_eq!(
        db.get_site_cache(DID, "norow")
            .await
            .unwrap()
            .unwrap()
            .record_cid,
        "back"
    );
    let claims: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM domains WHERE rkey = 'gone'")
        .fetch_one(&test.pool)
        .await
        .unwrap();
    assert_eq!(claims, 1);
    test.finish().await;
}

#[tokio::test]
async fn absent_sites_are_listed_oldest_first_without_tombstones() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    test.sql(
        "INSERT INTO site_cache (did, rkey, record_cid, absent_since) VALUES
             ('did:plc:test', 'new', 'c', 30), ('did:plc:test', 'old', 'c', 10),
             ('did:plc:test', 'mid', 'c', 20), ('did:plc:test', 'live', 'c', NULL),
             ('did:plc:test', 'dead', 'wisp:deleted:v1', 1)",
    )
    .await;
    let listed = test.db.list_absent_sites(2).await.unwrap();
    let rkeys: Vec<_> = listed.iter().map(|mark| mark.rkey.as_str()).collect();
    assert_eq!(rkeys, ["old", "mid"]);
    test.finish().await;
}

#[tokio::test]
async fn deleting_a_site_leaves_a_tombstone_and_releases_its_objects() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let db = &test.db;
    db.upsert_site_cache(
        DID,
        "site",
        "c",
        &map(&[("a.css", "1")]),
        true,
        Some(&objects("a")),
    )
    .await
    .unwrap();
    db.mark_site_cache_deleted(DID, "site").await.unwrap();
    let row = db.get_site_cache(DID, "site").await.unwrap().unwrap();
    assert_eq!(
        (row.record_cid.as_str(), row.cold_synced),
        (DELETED_SITE_RECORD_CID, true)
    );
    assert_eq!((row.file_cids.len(), row.file_objects), (0, None));
    let refs: i32 = sqlx::query_scalar("SELECT refs FROM cas_objects WHERE key = $1")
        .bind(key('a'))
        .fetch_one(&test.pool)
        .await
        .unwrap();
    assert_eq!(refs, 0);
    test.finish().await;
}

type SettingsRow = (
    String,
    bool,
    Option<String>,
    Option<String>,
    Value,
    bool,
    Value,
);

#[tokio::test]
async fn settings_take_lexicon_defaults_and_keep_headers_as_written() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let read = async || -> Option<SettingsRow> {
        sqlx::query_as(
            "SELECT record_cid, directory_listing, spa_mode, custom_404, index_files, clean_urls,
                    headers FROM site_settings_cache",
        )
        .fetch_optional(&test.pool)
        .await
        .unwrap()
    };
    let full = SiteSettings {
        directory_listing: Some(true),
        spa_mode: Some("index.html".into()),
        custom_404: Some("404.html".into()),
        index_files: Some(vec!["home.html".into()]),
        clean_urls: Some(false),
        headers: Some(
            json!([{"$type": "place.wisp.settings#customHeader", "name": "a", "value": "b"}]),
        ),
    };
    test.db
        .upsert_site_settings_cache(DID, "site", "one", &full)
        .await
        .unwrap();
    let expected = (
        "one".to_string(),
        true,
        full.spa_mode.clone(),
        full.custom_404.clone(),
        json!(["home.html"]),
        false,
        full.headers.clone().unwrap(),
    );
    assert_eq!(read().await, Some(expected));

    let bare = SiteSettings {
        headers: Some(Value::Null),
        ..SiteSettings::default()
    };
    test.db
        .upsert_site_settings_cache(DID, "site", "two", &bare)
        .await
        .unwrap();
    let defaults = (
        "two".to_string(),
        false,
        None,
        None,
        json!([]),
        true,
        json!([]),
    );
    assert_eq!(read().await, Some(defaults));

    test.db
        .delete_site_settings_cache(DID, "site")
        .await
        .unwrap();
    test.db
        .delete_site_settings_cache(DID, "site")
        .await
        .unwrap();
    assert_eq!(read().await, None);
    test.finish().await;
}

/// Callers run these inside spawned tasks, which a borrowed `Executor` can silently rule out.
#[tokio::test]
async fn every_operation_can_be_spawned() {
    fn spawnable<T>(_: impl Future<Output = T> + Send) {}
    let pool = sqlx::PgPool::connect_lazy("postgres://localhost/unused").unwrap();
    let (db, cids) = (
        crate::Db::from_pool(pool, crate::takedowns::Takedowns::for_tests(None, false)),
        map(&[]),
    );
    spawnable(db.with_site_lock(DID, "site", None, |_| async { Ok(()) }));
    spawnable(db.get_site_cache(DID, "site"));
    spawnable(db.upsert_site_cache(DID, "site", "c", &cids, true, Some(&cids)));
    spawnable(db.upsert_site_settings_cache(DID, "site", "c", &SiteSettings::default()));
    spawnable(db.mark_site_absent(DID, "site"));
    spawnable(db.list_all_known_dids());
    spawnable(db.touch_cas_objects(&[]));
    spawnable(db.collect_garbage(|_| async { Ok(()) }, 1, 1));
    spawnable(db.reconcile_cas_references(1));
    spawnable(db.close());
}

#[tokio::test]
async fn known_accounts_survive_a_missing_table() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    // custom_domains is missing from this schema.
    test.sql(
        "INSERT INTO supporter VALUES ('did:plc:c');
         INSERT INTO domains VALUES ('a.wisp.place', 'did:plc:a'), ('b.wisp.place', ''), ('c.wisp.place', NULL);
         INSERT INTO site_cache (did, rkey, record_cid) VALUES ('did:plc:b', 'x', 'c'), ('did:plc:a', 'x', 'c');
         INSERT INTO site_settings_cache (did, rkey, record_cid) VALUES ('did:plc:d', 'x', 'c')",
    )
    .await;
    let dids = test.db.list_all_known_dids().await.unwrap();
    assert_eq!(dids, ["did:plc:a", "did:plc:b", "did:plc:c", "did:plc:d"]);
    assert!(test.db.is_supporter("did:plc:c").await.unwrap());
    assert!(!test.db.is_supporter("did:plc:a").await.unwrap());
    test.finish().await;
}

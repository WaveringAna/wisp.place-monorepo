use std::{collections::HashSet, sync::Mutex};

use anyhow::bail;
use serde_json::{Value, json};
use sqlx::types::Json;

use super::*;
use crate::testing::{DID, HOLD_TABLE, LABEL_TABLE, PURGE_TABLES, TestDb, key, map, objects};

const GRACE: i64 = 86_400;

impl TestDb {
    async fn object(&self, key: &str) -> Option<(i32, Option<i64>, Option<i64>)> {
        sqlx::query_as("SELECT refs, unreferenced_at, size FROM cas_objects WHERE key = $1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }

    async fn refs(&self, letter: char) -> Option<i32> {
        self.object(&key(letter)).await.map(|(refs, ..)| refs)
    }

    async fn put(&self, letter: char, refs: i32, unreferenced_at: Option<i64>) {
        sqlx::query("INSERT INTO cas_objects (key, refs, unreferenced_at) VALUES ($1, $2, $3)")
            .bind(key(letter))
            .bind(refs)
            .bind(unreferenced_at)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn write(&self, rkey: &str, mapping: Option<&FileMap>) {
        let cids = map(&[]);
        self.db
            .upsert_site_cache(DID, rkey, "cid", &cids, true, mapping)
            .await
            .unwrap();
    }

    async fn map_directly(&self, rkey: &str, mapping: Value) {
        sqlx::query("INSERT INTO site_cache (did, rkey, record_cid, file_objects) VALUES ($1, $2, 'cid', $3)")
            .bind(DID)
            .bind(rkey)
            .bind((!mapping.is_null()).then_some(Json(mapping)))
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn stored(&self, rkey: &str) -> Option<FileMap> {
        self.db
            .get_site_cache(DID, rkey)
            .await
            .unwrap()
            .unwrap()
            .file_objects
    }
}

fn old() -> Option<i64> {
    Some(epoch_seconds() - GRACE - 1_000)
}

#[test]
fn reference_changes_follow_one_key_order_and_refuse_foreign_keys() {
    let (before, after) = (objects("ace"), objects("bcd"));
    let changes = reference_changes(Some(&before), Some(&after));
    let expected = [
        (key('a'), Reference::Release),
        (key('b'), Reference::Take),
        (key('d'), Reference::Take),
        (key('e'), Reference::Release),
    ];
    assert!(
        changes
            .iter()
            .map(|(key, kind)| (key.to_string(), *kind))
            .eq(expected)
    );
    let sql = reference_sql(&changes).unwrap();
    assert_eq!(
        (
            sql.matches("INSERT").count(),
            sql.matches("refs - 1,").count()
        ),
        (1, 2)
    );

    for kind in [Reference::Take, Reference::Release] {
        assert!(reference_sql(&[("x'); DROP TABLE site_cache; --", kind)]).is_err());
    }
}

#[tokio::test]
async fn sites_hold_one_reference_per_distinct_key() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let mut shared = objects("ab");
    shared.insert("copy/a.css".into(), key('a'));
    test.write("one", Some(&shared)).await;
    assert_eq!(
        (test.refs('a').await, test.refs('b').await),
        (Some(1), Some(1))
    );
    assert_eq!(test.stored("one").await, Some(shared));

    test.write("two", Some(&map(&[("z.css", &key('a'))]))).await;
    assert_eq!(test.refs('a').await, Some(2));
    test.write(
        "one",
        Some(&map(&[("moved.css", &key('a')), ("c.css", &key('c'))])),
    )
    .await;
    assert_eq!(
        (test.refs('a').await, test.refs('c').await),
        (Some(2), Some(1))
    );
    let (refs, clock, _) = test.object(&key('b')).await.unwrap();
    assert!(refs == 0 && clock.is_some());

    test.write("one", Some(&FileMap::new())).await;
    assert_eq!(test.object(&key('a')).await.unwrap(), (1, None, None));
    assert_eq!(test.stored("one").await, Some(FileMap::new()));
    test.write("two", None).await;
    let (refs, clock, _) = test.object(&key('a')).await.unwrap();
    assert!(refs == 0 && clock.is_some());
    assert_eq!(test.stored("two").await, None);
    test.finish().await;
}

#[tokio::test]
async fn rewriting_a_mapping_and_staying_unmapped_change_nothing() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    for _ in 0..2 {
        test.write("one", Some(&objects("a"))).await;
        test.write("legacy", None).await;
    }
    assert_eq!(
        (test.refs('a').await, test.stored("legacy").await),
        (Some(1), None)
    );

    // A row that was never written is neither created nor driven negative by a release.
    test.map_directly("ghost", json!(objects("z"))).await;
    test.write("ghost", None).await;
    assert_eq!(test.refs('z').await, None);

    // References of a mapping that no longer parses are left to the reconcile pass.
    test.map_directly("bad", json!({"a.css": key('a'), "b.css": 4}))
        .await;
    test.write("bad", Some(&objects("b"))).await;
    assert_eq!(
        (test.refs('a').await, test.refs('b').await),
        (Some(1), Some(1))
    );
    test.finish().await;
}

#[tokio::test]
async fn a_failed_update_moves_neither_the_row_nor_its_references() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    test.write("one", Some(&objects("a"))).await;
    // More than one batch, so the failure in the last one must undo those already sent.
    let mut mapping: FileMap = (0..REFERENCE_BATCH)
        .map(|index| (format!("{index}.css"), cas_key_for(index)))
        .collect();
    mapping.insert("evil".into(), "did:plc:x/site/index.html".into());
    let cids = map(&[("new", "cid")]);
    let written = test
        .db
        .upsert_site_cache(DID, "one", "new", &cids, true, Some(&mapping))
        .await;
    assert!(written.unwrap_err().to_string().contains("CAS key"));

    let row = test.db.get_site_cache(DID, "one").await.unwrap().unwrap();
    assert_eq!(
        (row.record_cid.as_str(), row.file_objects),
        ("cid", Some(objects("a")))
    );
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cas_objects WHERE refs = 1")
        .fetch_one(&test.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);

    mapping.remove("evil");
    test.write("one", Some(&mapping)).await;
    assert_eq!(test.refs('a').await, Some(0));
    test.finish().await;
}

fn cas_key_for(index: usize) -> String {
    wispplace_core::cas::cas_key(&format!("cid{index}"), "x.css", None, None, false).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_churn_keeps_counts_exact_without_deadlock() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let letters = ['a', 'b', 'c', 'd', 'e', 'f'];
    let pick = move |seed: usize| -> FileMap {
        let chosen = letters
            .iter()
            .enumerate()
            .filter(|(bit, _)| seed >> bit & 1 == 1);
        chosen
            .map(|(_, letter)| (format!("{letter}.css"), key(*letter)))
            .collect()
    };
    let mut sites = tokio::task::JoinSet::new();
    for site in 0..12 {
        let db = test.db.clone();
        sites.spawn(async move {
            for round in 0..25 {
                let mapping = pick((site * 7 + round * 13 + 5) % 64);
                // Two tasks share each site, so row and ledger locks interleave.
                let rkey = format!("churn-{}", site / 2);
                db.upsert_site_cache(DID, &rkey, "cid", &map(&[]), true, Some(&mapping))
                    .await?;
            }
            anyhow::Ok(())
        });
    }
    while let Some(site) = sites.join_next().await {
        site.unwrap().unwrap();
    }
    let result = test.db.reconcile_cas_references(100).await.unwrap();
    assert_eq!(result, CasReconcileResult::default());
    test.finish().await;
}

#[tokio::test]
async fn registering_restarts_only_an_unreferenced_clock() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    test.db.register_cas_object(&key('a'), 123).await.unwrap();
    let (refs, clock, size) = test.object(&key('a')).await.unwrap();
    assert!(refs == 0 && clock.is_some() && size == Some(123));

    test.put('b', 0, Some(1_000)).await;
    test.db.register_cas_object(&key('b'), 77).await.unwrap();
    let (_, clock, size) = test.object(&key('b')).await.unwrap();
    assert!(clock.unwrap() > 1_000_000 && size == Some(77));

    test.put('c', 3, None).await;
    test.db.register_cas_object(&key('c'), 5).await.unwrap();
    test.db.register_cas_object(&key('c'), 6).await.unwrap();
    assert_eq!(test.object(&key('c')).await, Some((3, None, Some(5))));

    let foreign = test
        .db
        .register_cas_object("did:plc:x/site/index.html", 1)
        .await;
    assert!(foreign.unwrap_err().to_string().contains("CAS key"));
    test.finish().await;
}

#[tokio::test]
async fn touching_reports_only_surviving_objects() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    test.put('a', 0, Some(1_000)).await;
    test.put('b', 2, None).await;
    let mut alive = test
        .db
        .touch_cas_objects(&[key('a'), key('b'), key('c')])
        .await
        .unwrap();
    alive.sort();
    assert_eq!(alive, [key('a'), key('b')]);
    assert!(test.object(&key('a')).await.unwrap().1.unwrap() > 1_000_000);
    assert_eq!(test.object(&key('b')).await, Some((2, None, None)));
    assert_eq!(test.object(&key('c')).await, None);
    assert!(test.db.touch_cas_objects(&[]).await.unwrap().is_empty());
    assert!(
        test.db
            .touch_cas_objects(&["did:plc:x/site/index.html".into()])
            .await
            .is_err()
    );
    test.finish().await;
}

/// Storage that records deletions and refuses some keys.
#[derive(Default)]
struct Storage {
    deleted: Mutex<Vec<String>>,
    refuse: Mutex<HashSet<String>>,
}

impl Storage {
    async fn delete(&self, key: String) -> Result<()> {
        if self.refuse.lock().unwrap().contains(&key) {
            bail!("storage unavailable");
        }
        self.deleted.lock().unwrap().push(key);
        Ok(())
    }
}

fn swept(deleted: u64, skipped: u64, failed: u64) -> CasGcResult {
    CasGcResult {
        deleted,
        skipped,
        failed,
    }
}

#[tokio::test]
async fn collection_takes_the_oldest_expired_unreferenced_objects() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let storage = Storage::default();
    let sweep = async |limit| {
        test.db
            .collect_garbage(|key| storage.delete(key), GRACE, limit)
            .await
            .unwrap()
    };
    test.put('a', 0, old()).await;
    test.put('b', 0, old().map(|at| at - 500)).await;
    test.put('c', 0, old().map(|at| at - 900)).await;
    test.put('d', 1, old()).await;
    test.put('e', 0, Some(epoch_seconds() - 60)).await;
    test.write("released", Some(&objects("f"))).await;
    test.write("released", None).await;

    assert_eq!(sweep(2).await, swept(2, 0, 0));
    assert_eq!(*storage.deleted.lock().unwrap(), [key('c'), key('b')]);
    storage.refuse.lock().unwrap().insert(key('a'));
    assert_eq!(sweep(10).await, swept(0, 0, 1));
    assert_eq!(test.refs('a').await, Some(0));
    storage.refuse.lock().unwrap().clear();
    assert_eq!(sweep(10).await, swept(1, 0, 0));
    assert_eq!(sweep(10).await, swept(0, 0, 0));
    for (letter, refs) in [('a', None), ('d', Some(1)), ('e', Some(0)), ('f', Some(0))] {
        assert_eq!(test.refs(letter).await, refs, "{letter}");
    }
    test.finish().await;
}

#[tokio::test]
async fn an_object_reused_after_selection_is_kept() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let (db, storage) = (&test.db, Storage::default());
    for letter in ['a', 'b', 'c', 'd'] {
        test.put(letter, 0, old()).await;
    }
    let due = Due::Before(epoch_seconds() - GRACE);
    let selected = db.collectable(due, 10).await.unwrap();
    assert_eq!(selected.len(), 4);

    test.write("one", Some(&objects("a"))).await;
    db.touch_cas_objects(&[key('b')]).await.unwrap();
    db.register_cas_object(&key('c'), 10).await.unwrap();
    // Held by another transaction: skipped, not waited for.
    let mut holder = test.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM cas_objects WHERE key = $1 FOR UPDATE")
        .bind(key('d'))
        .execute(&mut *holder)
        .await
        .unwrap();
    let result = db.collect(selected, due, |key| storage.delete(key)).await;
    holder.rollback().await.unwrap();

    assert_eq!(result, swept(0, 4, 0));
    assert!(storage.deleted.lock().unwrap().is_empty());
    assert_eq!(test.refs('a').await, Some(1));
    test.finish().await;
}

#[tokio::test]
async fn a_purged_body_claimed_or_held_after_selection_is_kept() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let (db, storage) = (&test.db, Storage::default());
    for tables in [PURGE_TABLES, LABEL_TABLE, HOLD_TABLE] {
        test.sql(tables).await;
    }
    test.write("one", Some(&objects("a"))).await;
    test.write("two", Some(&objects("b"))).await;
    test.write("three", Some(&objects("c"))).await;
    for site in ["one", "two", "three"] {
        db.purge_site_cache(DID, site).await.unwrap();
    }
    let due = Due::PurgedUnlessClaimedSince(epoch_seconds() - GRACE);
    let selected = db.collectable(due, 10).await.unwrap();
    assert_eq!(selected.len(), 3);
    db.claim_cas_objects("did:plc:other", "site", &[key('a')])
        .await
        .unwrap();
    let hold =
        format!("INSERT INTO moderation_holds (subject) VALUES ('at://{DID}/place.wisp.fs/two')");
    test.sql(&hold).await;
    let result = db.collect(selected, due, |key| storage.delete(key)).await;
    assert_eq!(result, swept(1, 2, 0));
    assert_eq!(*storage.deleted.lock().unwrap(), [key('c')]);
    test.finish().await;
}

#[tokio::test]
async fn a_writer_waiting_on_a_collected_object_learns_it_is_gone() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    test.put('a', 0, old()).await;
    let (keys, touch) = ([key('a')], Mutex::new(None));
    let result = test.db.collect_garbage(
        |_| async {
            // Starts while the row is locked and must not answer before the delete commits.
            let (db, keys) = (test.db.clone(), keys.clone());
            let mut task = tokio::spawn(async move { db.touch_cas_objects(&keys).await });
            let early = tokio::time::timeout(std::time::Duration::from_millis(200), &mut task);
            assert!(early.await.is_err());
            *touch.lock().unwrap() = Some(task);
            Ok(())
        },
        GRACE,
        10,
    );
    assert_eq!(result.await.unwrap(), swept(1, 0, 0));
    let touch = touch.into_inner().unwrap().unwrap();
    assert!(touch.await.unwrap().unwrap().is_empty());
    test.finish().await;
}

fn reconciled(repaired: u64, raced: u64) -> CasReconcileResult {
    CasReconcileResult { repaired, raced }
}

#[tokio::test]
async fn reconciliation_repairs_drift_within_its_limit() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let reconcile = async |limit| test.db.reconcile_cas_references(limit).await.unwrap();
    let mut twice = objects("ab");
    twice.insert("copy/a.css".into(), key('a'));
    test.map_directly("one", json!(twice)).await;
    test.map_directly("two", json!(objects("ac"))).await;
    test.map_directly("legacy", json!(null)).await;
    test.map_directly("empty", json!({})).await;
    test.map_directly("malformed", json!(["not", "an", "object"]))
        .await;
    test.put('a', 5, None).await;
    test.put('b', 0, old()).await;
    test.put('d', 2, None).await;

    assert_eq!(reconcile(3).await, reconciled(3, 0));
    assert_eq!(reconcile(3).await, reconciled(1, 0));
    assert_eq!(reconcile(3).await, reconciled(0, 0));
    assert_eq!(test.object(&key('a')).await.unwrap().0, 2);
    assert_eq!(test.object(&key('b')).await, Some((1, None, None)));
    assert_eq!(test.object(&key('c')).await, Some((1, None, None)));
    let (refs, clock, _) = test.object(&key('d')).await.unwrap();
    assert!(refs == 0 && clock.unwrap() >= epoch_seconds() - 60);
    test.finish().await;
}

#[tokio::test]
async fn reconciliation_never_overwrites_a_count_that_moved_after_its_snapshot() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    test.map_directly("one", json!(objects("ab"))).await;
    test.put('a', 0, old()).await;
    let mismatches = test.db.reference_mismatches(10).await.unwrap();
    test.sql("UPDATE cas_objects SET refs = 7, unreferenced_at = NULL")
        .await;
    test.put('b', 9, None).await;
    assert_eq!(
        test.db.repair_references(mismatches).await.unwrap(),
        reconciled(0, 2)
    );
    assert_eq!(
        (test.refs('a').await, test.refs('b').await),
        (Some(7), Some(9))
    );
    test.finish().await;
}

#[tokio::test]
async fn migration_pages_live_sites_in_order() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    test.write("b", None).await;
    test.write("a", Some(&objects("a"))).await;
    test.write("absent", None).await;
    test.db.mark_site_absent(DID, "absent").await.unwrap();
    test.db.mark_site_cache_deleted(DID, "gone").await.unwrap();
    test.db
        .upsert_site_cache("did:plc:zed", "a", "c", &map(&[]), true, None)
        .await
        .unwrap();

    let first = test.db.list_sites_for_migration(None, 2).await.unwrap();
    let names: Vec<_> = first.iter().map(|site| site.rkey.as_str()).collect();
    assert_eq!(names, ["a", "b"]);
    assert_eq!(first[0].expected.file_objects, Some(objects("a")));
    assert_eq!(first[1].expected.file_objects, None);
    let rest = test
        .db
        .list_sites_for_migration(Some((DID, "b")), 2)
        .await
        .unwrap();
    assert!(rest.len() == 1 && rest[0].did == "did:plc:zed");
    test.finish().await;
}

#[tokio::test]
async fn migration_commits_only_onto_the_scanned_site() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let cids = map(&[("a.css", "x")]);
    test.db
        .upsert_site_cache(DID, "one", "cid", &cids, true, Some(&objects("a")))
        .await
        .unwrap();
    let scan = async || {
        test.db
            .list_sites_for_migration(None, 1)
            .await
            .unwrap()
            .remove(0)
            .expected
    };
    let commit = async |expected: &ExpectedSite, letters| {
        let mapping = objects(letters);
        test.db
            .commit_migrated_mapping(DID, "one", expected, &mapping)
            .await
            .unwrap()
    };

    // Each kind of concurrent change alone is enough to refuse.
    for change in [
        "file_cids = '{\"a.css\":\"newer\"}'",
        "file_objects = NULL",
        "record_cid = 'other'",
        "updated_at = updated_at + 1",
    ] {
        let snapshot = scan().await;
        test.sql(&format!("UPDATE site_cache SET {change}")).await;
        assert_eq!(
            commit(&snapshot, "b").await,
            MigrationCommit::Stale,
            "{change}"
        );
        assert_eq!(test.refs('b').await, None);
    }

    // Clearing the column behind the ledger's back left a reference too many.
    test.write("one", Some(&objects("a"))).await;
    test.db.reconcile_cas_references(10).await.unwrap();
    for (letters, a, b) in [("a", 1, None), ("ab", 1, Some(1)), ("b", 0, Some(1))] {
        assert_eq!(
            commit(&scan().await, letters).await,
            MigrationCommit::Committed
        );
        assert_eq!(
            (test.refs('a').await, test.refs('b').await),
            (Some(a), b),
            "{letters}"
        );
    }
    let snapshot = scan().await;
    let missing = test
        .db
        .commit_migrated_mapping(DID, "nope", &snapshot, &objects("a"))
        .await;
    assert_eq!(missing.unwrap(), MigrationCommit::Stale);
    test.finish().await;
}

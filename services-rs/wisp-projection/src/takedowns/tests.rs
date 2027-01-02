use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use wisp_runtime::takedowns::site_subject;

use super::*;
use crate::{
    CasGcResult,
    testing::{DID, HOLD_TABLE, LABEL_TABLE, LABELER, PURGE_TABLES, TestDb, key, map, objects},
};

const DAY: i64 = 86_400;

impl TestDb {
    /// A database with every table takedowns need.
    async fn complete() -> Option<Self> {
        let test = Self::new().await?;
        for tables in [PURGE_TABLES, LABEL_TABLE, HOLD_TABLE] {
            test.sql(tables).await;
        }
        Some(test)
    }

    async fn label(&self, uri: &str, neg: bool, exp: Option<&str>) {
        sqlx::query(
            "INSERT INTO labeler_labels (src, uri, val, neg, exp)
             VALUES ($1, $2, '!takedown', $3, $4)",
        )
        .bind(LABELER)
        .bind(uri)
        .bind(neg)
        .bind(exp)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn hold(&self, subject: &str) {
        sqlx::query("INSERT INTO moderation_holds (subject) VALUES ($1)")
            .bind(subject)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn release_holds(&self) {
        self.sql("UPDATE moderation_holds SET released_at = now()")
            .await;
    }

    async fn store(&self, did: &str, rkey: &str, letters: &str) {
        let objects = objects(letters);
        let cids = objects
            .keys()
            .map(|path| (path.clone(), format!("cid-{path}")));
        self.db
            .upsert_site_cache(did, rkey, "record", &cids.collect(), true, Some(&objects))
            .await
            .unwrap();
    }

    /// Letters whose bodies one pass deletes.
    async fn collect(&self) -> String {
        let deleted = Mutex::new(Vec::new());
        let delete = async |key| {
            deleted.lock().unwrap().push(key);
            Ok(())
        };
        self.db.collect_purged(delete, DAY, 100).await.unwrap();
        let deleted = deleted.into_inner().unwrap();
        ('a'..='z')
            .filter(|letter| deleted.contains(&key(*letter)))
            .collect()
    }

    async fn site_standing(&self, did: &str, rkey: &str) -> Result<Standing> {
        let subjects = [did.to_owned(), site_subject(did, rkey)];
        self.db.standing(&subjects).await
    }

    async fn rows(&self, sql: &str) -> Vec<(Option<String>, Option<String>, Option<String>)> {
        sqlx::query_as(sql).fetch_all(&self.pool).await.unwrap()
    }
}

#[tokio::test]
async fn only_the_newest_label_of_the_labeler_forbids_a_site() {
    let Some(test) = TestDb::complete().await else {
        return;
    };
    let shop = site_subject("did:plc:site", "shop");
    test.label("did:plc:active", false, None).await;
    test.label(&shop, false, Some("2999-01-01T00:00:00Z")).await;
    test.label("did:plc:expired", false, Some("2001-01-01T00:00:00Z"))
        .await;
    test.label("did:plc:lifted", false, None).await;
    test.label("did:plc:lifted", true, None).await;
    test.sql(
        "INSERT INTO labeler_labels (src, uri, val) VALUES
             ('did:plc:stranger', 'did:plc:victim', '!takedown'),
             ('did:plc:labeler', 'did:plc:spam', 'spam')",
    )
    .await;
    let standing = async |did: &str, rkey: &str| test.site_standing(did, rkey).await.unwrap();
    assert_eq!(standing("did:plc:active", "any").await, Standing::Purge);
    assert_eq!(standing("did:plc:site", "shop").await, Standing::Purge);
    assert_eq!(standing("did:plc:site", "blog").await, Standing::Clear);
    for did in ["expired", "lifted", "victim", "spam"] {
        let did = format!("did:plc:{did}");
        assert_eq!(standing(&did, "x").await, Standing::Clear, "{did}");
    }
    let account = async |did: &str| test.db.standing(&[did.to_owned()]).await.unwrap();
    assert_eq!(account("did:plc:active").await, Standing::Purge);
    assert_eq!(account("did:plc:site").await, Standing::Clear);

    // Off means off, and without the operator's word nothing goes.
    let off = test.with_takedowns(None, true);
    let cautious = test.with_takedowns(Some(LABELER), false);
    for (db, expected) in [(off, Standing::Clear), (cautious, Standing::Keep)] {
        let standing = db.standing(&["did:plc:active".into()]).await.unwrap();
        assert_eq!(standing, expected);
    }
    test.finish().await;
}

#[tokio::test]
async fn a_hold_forbids_without_a_label_and_outranks_one() {
    let Some(test) = TestDb::complete().await else {
        return;
    };
    let standing = async || test.site_standing(DID, "site").await.unwrap();
    for subject in [DID.to_owned(), site_subject(DID, "site")] {
        test.hold(&subject).await;
        assert_eq!(standing().await, Standing::Keep);
        test.label(DID, false, None).await;
        assert_eq!(standing().await, Standing::Keep);
        test.release_holds().await;
        assert_eq!(standing().await, Standing::Purge);
        test.label(DID, true, None).await;
        assert_eq!(standing().await, Standing::Clear);
    }
    test.finish().await;
}

#[tokio::test]
async fn a_failed_read_is_an_error_and_missing_tables_never_purge() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let standing = async || test.site_standing(DID, "site").await;
    // No labeler at all: there is nothing to obey.
    assert_eq!(standing().await.unwrap(), Standing::Clear);
    test.db.record_missed_site(DID, "site").await.unwrap();
    test.db
        .claim_cas_objects(DID, "site", &[key('a')])
        .await
        .unwrap();
    test.store(DID, "site", "a").await;

    // Halfway through a release: blocked, and kept until holds can be known.
    test.sql(LABEL_TABLE).await;
    test.label(DID, false, None).await;
    assert_eq!(standing().await.unwrap(), Standing::Keep);
    test.sql(PURGE_TABLES).await;
    assert_eq!(standing().await.unwrap(), Standing::Keep);
    let waiting = test.db.list_taken_down_sites(9).await.unwrap();
    assert_eq!(waiting, TakenDownSites::default());
    test.sql(HOLD_TABLE).await;
    assert_eq!(standing().await.unwrap(), Standing::Purge);

    test.sql("ALTER TABLE labeler_labels RENAME TO away").await;
    assert!(standing().await.is_err());
    test.sql(
        "ALTER TABLE away RENAME TO labeler_labels; ALTER TABLE moderation_holds RENAME TO away",
    )
    .await;
    assert!(standing().await.is_err());
    test.finish().await;
}

#[tokio::test]
async fn a_purge_leaves_a_tombstone_and_the_list_of_what_it_was() {
    let Some(test) = TestDb::complete().await else {
        return;
    };
    test.store(DID, "site", "ab").await;
    test.store("did:plc:other", "site", "b").await;
    test.db
        .upsert_site_settings_cache(DID, "site", "s", &Default::default())
        .await
        .unwrap();
    test.db
        .claim_cas_objects(DID, "site", &[key('c')])
        .await
        .unwrap();
    for _ in 0..2 {
        test.db.purge_site_cache(DID, "site").await.unwrap();
    }
    let site = test.db.get_site_cache(DID, "site").await.unwrap().unwrap();
    assert_eq!(site.record_cid, DELETED_SITE_RECORD_CID);
    assert_eq!((site.file_cids, site.file_objects), (map(&[]), None));
    let purges = test
        .rows("SELECT did, rkey, record_cid FROM takedown_purges WHERE purged_at IS NOT NULL")
        .await;
    let some = |text: &str| Some(text.to_owned());
    assert_eq!(purges, [(some(DID), some("site"), some("record"))]);
    let files = test
        .rows("SELECT path, cid, cas_key FROM takedown_purged_files ORDER BY path")
        .await;
    let c = parse_cas_key(&key('c')).unwrap().cid.to_owned();
    assert_eq!(
        files,
        [
            (some("a.css"), some("cid-a.css"), Some(key('a'))),
            (some("b.css"), some("cid-b.css"), Some(key('b'))),
            (None, Some(c), Some(key('c'))),
        ]
    );
    let settings = test
        .rows("SELECT did, rkey, '' FROM site_settings_cache")
        .await;
    assert!(settings.is_empty());

    // A first update that never finished left bodies and no row.
    test.db.register_cas_object(&key('d'), 1).await.unwrap();
    test.db
        .claim_cas_objects(DID, "new", &[key('d')])
        .await
        .unwrap();
    assert!(test.db.has_copies(DID, "new").await.unwrap());
    test.db.purge_site_cache(DID, "new").await.unwrap();
    assert!(!test.db.has_copies(DID, "new").await.unwrap());
    assert_eq!(test.collect().await, "ad");
    test.finish().await;
}

#[tokio::test]
async fn files_from_before_content_addressing_are_listed_by_cid() {
    let Some(test) = TestDb::complete().await else {
        return;
    };
    let cids = map(&[("index.html", "bafy")]);
    test.db
        .upsert_site_cache(DID, "old", "record", &cids, true, None)
        .await
        .unwrap();
    test.db.purge_site_cache(DID, "old").await.unwrap();
    let files = test
        .rows("SELECT path, cid, cas_key FROM takedown_purged_files")
        .await;
    assert_eq!(
        files,
        [(Some("index.html".into()), Some("bafy".into()), None)]
    );
    test.finish().await;
}

#[tokio::test]
async fn purged_bodies_go_at_once_unless_another_site_has_them() {
    let Some(test) = TestDb::complete().await else {
        return;
    };
    test.store(DID, "site", "ab").await;
    test.store("did:plc:other", "site", "b").await;
    test.store("did:plc:other", "gone", "c").await;
    test.db.purge_site_cache(DID, "site").await.unwrap();
    test.db
        .mark_site_cache_deleted("did:plc:other", "gone")
        .await
        .unwrap();
    assert_eq!(test.collect().await, "a");
    // The owner's own deletion keeps its grace period, and the edges are told only of purges.
    let told = "SELECT key, '', '' FROM cas_purged ORDER BY id";
    assert_eq!(test.rows(told).await.len(), 1);
    assert_eq!(test.rows(told).await[0].0, Some(key('a')));

    // Once the last site that shares a purged body drops it, it goes as well.
    test.db
        .mark_site_cache_deleted("did:plc:other", "site")
        .await
        .unwrap();
    let ordinary = test.db.collect_garbage(async |_| Ok(()), -5, 100).await;
    assert_eq!(ordinary.unwrap().deleted, 1, "c, and not b");
    assert_eq!(test.collect().await, "b");
    test.finish().await;
}

#[tokio::test]
async fn a_body_claimed_by_an_unfinished_update_stays_until_it_commits_or_gives_up() {
    let Some(test) = TestDb::complete().await else {
        return;
    };
    test.store(DID, "site", "ab").await;
    // Seen while the site still held its references, so touching cannot restart any clock.
    let keys = [key('a'), key('b')];
    let other = "did:plc:other";
    test.db
        .claim_cas_objects(other, "site", &keys)
        .await
        .unwrap();
    assert_eq!(test.db.touch_cas_objects(&keys).await.unwrap().len(), 2);
    test.db.purge_site_cache(DID, "site").await.unwrap();
    assert_eq!(test.collect().await, "");

    test.store(other, "site", "a").await;
    assert_eq!(test.collect().await, "b");
    let (refs,): (i32,) = sqlx::query_as("SELECT refs FROM cas_objects")
        .fetch_one(&test.pool)
        .await
        .unwrap();
    assert_eq!(refs, 1);

    test.db.purge_site_cache(other, "site").await.unwrap();
    test.db
        .claim_cas_objects(other, "broken", &[key('a')])
        .await
        .unwrap();
    assert_eq!(test.collect().await, "");
    test.sql("UPDATE cas_claims SET claimed_at = claimed_at - 86410")
        .await;
    assert_eq!(test.collect().await, "a");
    test.finish().await;
}

/// The collector holds the row and has found no claim when a writer arrives.
#[tokio::test]
async fn a_writer_that_claims_too_late_stores_the_body_again() {
    let Some(test) = TestDb::complete().await else {
        return;
    };
    test.store(DID, "site", "a").await;
    test.db.purge_site_cache(DID, "site").await.unwrap();
    let writer = Mutex::new(None);
    let deleted_at = Mutex::new(None);
    let delete = async |_| {
        let db = test.db.clone();
        let mut task = tokio::spawn(async move {
            let keys = [key('a')];
            db.claim_cas_objects("did:plc:other", "site", &keys).await?;
            let alive = db.touch_cas_objects(&keys).await?;
            db.register_cas_object(&keys[0], 1).await?;
            anyhow::Ok((alive, Instant::now()))
        });
        let early = tokio::time::timeout(Duration::from_millis(200), &mut task).await;
        assert!(early.is_err(), "the writer waits for the row");
        *writer.lock().unwrap() = Some(task);
        *deleted_at.lock().unwrap() = Some(Instant::now());
        Ok(())
    };
    let result = test.db.collect_purged(delete, DAY, 10).await.unwrap();
    assert_eq!(result.deleted, 1);
    let writer = writer.into_inner().unwrap().unwrap();
    let (alive, registered_at) = writer.await.unwrap().unwrap();
    assert!(alive.is_empty(), "it has to store the body again");
    assert!(registered_at > deleted_at.into_inner().unwrap().unwrap());
    assert_eq!(test.collect().await, "");
    test.finish().await;
}

/// Writers and the collector meeting at the same bodies over and over: whatever a committed site
/// maps is in storage.
#[tokio::test(flavor = "multi_thread")]
async fn no_interleaving_loses_a_body_a_site_references() {
    let Some(test) = TestDb::complete().await else {
        return;
    };
    let storage = Mutex::new(std::collections::HashSet::<String>::new());
    let storage = std::sync::Arc::new(storage);
    let mut writers = tokio::task::JoinSet::new();
    for writer in 0..3u64 {
        let (db, storage) = (test.db.clone(), storage.clone());
        writers.spawn(async move {
            let did = format!("did:plc:writer{writer}");
            for round in 0..80 {
                let mapping = objects(["ab", "bc", "ca"][(writer + round) as usize % 3]);
                let keys: Vec<_> = mapping.values().cloned().collect();
                db.claim_cas_objects(&did, "site", &keys).await?;
                let stored: Vec<_> = {
                    let storage = storage.lock().unwrap();
                    keys.iter()
                        .filter(|key| storage.contains(*key))
                        .cloned()
                        .collect()
                };
                let alive = db.touch_cas_objects(&stored).await?;
                for key in keys.iter().filter(|key| !alive.contains(key)) {
                    db.register_cas_object(key, 1).await?;
                    tokio::task::yield_now().await;
                    storage.lock().unwrap().insert(key.clone());
                }
                db.upsert_site_cache(&did, "site", "r", &map(&[]), true, Some(&mapping))
                    .await?;
                for key in &keys {
                    assert!(storage.lock().unwrap().contains(key), "{did} lost a body");
                }
                db.purge_site_cache(&did, "site").await?;
                // Leave gaps in which nothing holds a body.
                tokio::time::sleep(Duration::from_millis((writer * 7 + round * 5) % 4)).await;
            }
            anyhow::Ok(())
        });
    }
    let mut total = CasGcResult::default();
    let mut idle = false;
    while !idle {
        idle = writers.is_empty();
        let delete = async |key: String| {
            storage.lock().unwrap().remove(&key);
            Ok(())
        };
        let pass = test.db.collect_purged(delete, DAY, 10).await.unwrap();
        total.deleted += pass.deleted;
        while let Some(writer) = writers.try_join_next() {
            writer.unwrap().unwrap();
        }
    }
    assert!(total.deleted > 10, "{total:?}");
    assert!(storage.lock().unwrap().is_empty());
    test.finish().await;
}

#[tokio::test]
async fn a_hold_keeps_what_is_left_from_every_collector() {
    let Some(test) = TestDb::complete().await else {
        return;
    };
    test.label(DID, false, None).await;
    test.store(DID, "held", "a").await;
    test.store(DID, "late", "b").await;
    test.hold(&site_subject(DID, "held")).await;
    let waiting = test.db.list_taken_down_sites(10).await.unwrap();
    assert_eq!(waiting.sites, [(DID.into(), "late".into())]);
    assert_eq!(waiting.waiting, 1);

    // Held only after its purge: the bodies that are still there stay.
    test.db.purge_site_cache(DID, "late").await.unwrap();
    test.hold(&site_subject(DID, "late")).await;
    assert_eq!(test.collect().await, "");
    let ordinary = test.db.collect_garbage(async |_| Ok(()), -5, 100).await;
    assert_eq!(ordinary.unwrap(), CasGcResult::default());
    test.release_holds().await;
    assert_eq!(test.collect().await, "b");
    test.finish().await;
}

#[tokio::test]
async fn a_missed_site_is_listed_once_nothing_forbids_it() {
    let Some(test) = TestDb::complete().await else {
        return;
    };
    let lifted = async || test.db.list_lifted_sites(10).await.unwrap();
    test.label(DID, false, None).await;
    test.hold(&site_subject(DID, "site")).await;
    test.db.record_missed_site(DID, "site").await.unwrap();
    assert!(lifted().await.is_empty());
    test.label(DID, true, None).await;
    assert!(lifted().await.is_empty());
    test.release_holds().await;
    let sites = lifted().await;
    assert_eq!((sites.len(), &*sites[0].rkey), (1, "site"));

    // Missed again while the first reading was being queued.
    test.db.record_missed_site(DID, "site").await.unwrap();
    test.db.forget_missed_site(&sites[0]).await.unwrap();
    let again = lifted().await;
    assert_eq!(again.len(), 1);
    test.db.forget_missed_site(&again[0]).await.unwrap();
    assert!(lifted().await.is_empty());

    test.label(DID, false, Some("2001-01-01T00:00:00Z")).await;
    test.db.record_missed_site(DID, "expired").await.unwrap();
    assert_eq!(lifted().await.len(), 1);
    test.finish().await;
}

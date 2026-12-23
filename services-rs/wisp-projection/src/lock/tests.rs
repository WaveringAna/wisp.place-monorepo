use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::bail;
use sqlx::postgres::PgPoolOptions;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Notify, oneshot},
};

use super::*;
use crate::testing::{DID, TestDb, map};

const SOON: Duration = Duration::from_secs(5);

fn quick() -> LockTiming {
    LockTiming {
        sessions: 1,
        heartbeat: Duration::from_millis(20),
        answer: Duration::from_millis(500),
        ..LockTiming::default()
    }
}

/// Lock ids are server-wide, so every test locks a site of its own.
fn site() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn kind(error: &anyhow::Error) -> &str {
    match error.downcast_ref::<LockError>() {
        Some(LockError::Acquire { kind } | LockError::Lost { kind }) => kind,
        None => panic!("not a lock error: {error:#}"),
    }
}

impl LockPool {
    fn idle_backends(&self) -> Vec<i32> {
        self.0
            .idle()
            .iter()
            .map(|session| session.backend)
            .collect()
    }

    /// Take and give back a site's lock, proving that nobody holds it.
    async fn check_free(&self, rkey: &str) {
        let taken = self.with(DID, rkey, None, |_| async { Ok(()) });
        timeout(SOON, taken).await.expect("lock is free").unwrap();
    }
}

/// Backends holding (or waiting for) a site's lock.
async fn backends(test: &TestDb, rkey: &str, granted: bool) -> Vec<i32> {
    sqlx::query_scalar(
        "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted = $2
           AND classid::bigint = $1 >> 32 AND objid::bigint = $1 & 4294967295",
    )
    .bind(site_lock_id(DID, rkey))
    .bind(granted)
    .fetch_all(&test.pool)
    .await
    .unwrap()
}

async fn until<F: Future<Output = bool>>(condition: impl Fn() -> F) {
    timeout(SOON, async {
        while !condition().await {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("condition within the time limit");
}

async fn terminate(pool: &PgPool, backend: i32) {
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(backend)
        .execute(pool)
        .await
        .unwrap();
}

#[test]
fn lock_ids_match_the_typescript_writers() {
    assert_eq!(
        site_lock_id("did:plc:test", "site"),
        4_515_102_725_203_664_269
    );
    assert_ne!(site_lock_id(DID, "site"), site_lock_id(DID, "other-site"));
}

#[test]
fn production_timing_stays_inside_the_proxy_idle_limit() {
    let timing = LockTiming::default();
    let proxy = Duration::from_secs(60);
    assert!(timing.acquire < proxy && timing.heartbeat + timing.answer < proxy);
}

#[tokio::test(flavor = "multi_thread")]
async fn writers_of_one_site_exclude_each_other_and_other_sites_do_not_wait() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let (rkey, inside, runs) = (site(), AtomicUsize::new(0), AtomicUsize::new(0));
    // Separate pools stand in for separate processes.
    let pools = [(); 2].map(|()| LockPool::new(test.pool.clone(), LockTiming::default()));
    let (pools, inside, runs) = (&pools, &inside, &runs);
    let work = |pool: usize| {
        pools[pool].with(DID, &rkey, None, move |_| async move {
            assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
            pools[1 - pool].check_free(&site()).await;
            inside.fetch_sub(1, Ordering::SeqCst);
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    };
    let results = tokio::join!(work(0), work(1), work(0), work(1), work(0), work(1));
    assert!(results.0.is_ok() && results.5.is_ok());
    assert_eq!(runs.load(Ordering::SeqCst), 6);
    test.finish().await;
}

#[tokio::test]
async fn sessions_are_reused_after_success_and_failure() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let (rkey, pool) = (site(), LockPool::new(test.pool.clone(), quick()));
    pool.check_free(&rkey).await;
    let first = pool.idle_backends();
    let failed: Result<()> = pool
        .with(DID, &rkey, None, |_| async { bail!("write failed") })
        .await;
    assert_eq!(failed.unwrap_err().to_string(), "write failed");
    pool.check_free(&rkey).await;
    assert!(first.len() == 1 && pool.idle_backends() == first);
    test.finish().await;
}

#[tokio::test]
async fn a_lock_timeout_fails_closed_and_keeps_the_session() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let rkey = site();
    let timing = LockTiming {
        acquire: Duration::from_millis(100),
        ..quick()
    };
    let pool = LockPool::new(test.pool.clone(), timing);
    let denied = test.db.locks.with(DID, &rkey, None, |_| async {
        let never = pool.with(DID, &rkey, None, |_| async {
            panic!("ran without the lock")
        });
        let never: Result<()> = never.await;
        Ok(never.unwrap_err())
    });
    let denied = denied.await.unwrap();
    assert_eq!(denied.to_string(), "Failed to acquire site-write lock");
    assert_eq!(kind(&denied), "Database(55P03)");
    assert_eq!(pool.idle_backends().len(), 1);
    pool.check_free(&rkey).await;
    test.finish().await;
}

#[tokio::test]
async fn cancelling_or_dropping_a_blocked_acquire_leaves_no_waiter_on_the_server() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let (rkey, pool) = (site(), LockPool::new(test.pool.clone(), quick()));
    let held = test.db.locks.with(DID, &rkey, None, |_| async {
        for dropped in [false, true] {
            let cancel = CancellationToken::new();
            let blocked = pool.with(DID, &rkey, Some(&cancel), |_| async { Ok(()) });
            let mut blocked = Box::pin(blocked);
            tokio::select! {
                _ = &mut blocked => panic!("lock was not exclusive"),
                () = until(async || !backends(&test, &rkey, false).await.is_empty()) => {}
            }
            if dropped {
                drop(blocked);
            } else {
                cancel.cancel();
                let error = timeout(SOON, blocked).await.unwrap().unwrap_err();
                assert_eq!(kind(&error), "Cancelled");
            }
            until(async || backends(&test, &rkey, false).await.is_empty()).await;
        }
        Ok(())
    });
    held.await.unwrap();
    // The only slot came back too.
    pool.check_free(&rkey).await;
    test.finish().await;
}

#[tokio::test]
async fn a_cancelled_caller_still_finishes_its_work_under_the_lock() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let (rkey, pool) = (site(), LockPool::new(test.pool.clone(), quick()));
    let cancel = CancellationToken::new();
    let settled = pool.with(DID, &rkey, Some(&cancel), |fence| {
        let (cancel, test, rkey) = (&cancel, &test, &rkey);
        async move {
            cancel.cancel();
            fence.cancelled().await;
            sleep(Duration::from_millis(100)).await;
            Ok(backends(test, rkey, true).await.len())
        }
    });
    assert_eq!(settled.await.unwrap(), 1);
    assert_eq!(pool.idle_backends().len(), 1);
    pool.check_free(&rkey).await;
    test.finish().await;
}

#[tokio::test]
async fn a_lost_session_cancels_the_fence_and_stops_the_work() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let (rkey, pool) = (site(), LockPool::new(test.pool.clone(), quick()));
    let (escaped, finished) = (Notify::new(), AtomicBool::new(false));
    let (tell, told) = oneshot::channel();
    let work = pool.with(DID, &rkey, None, |fence| {
        let (test, rkey, finished, escaped) = (&test, &rkey, &finished, &escaped);
        async move {
            tokio::spawn(async move {
                fence.cancelled().await;
                let _ = tell.send(());
            });
            terminate(&test.pool, backends(test, rkey, true).await[0]).await;
            // Ignores the fence, as a download that never looks at it would.
            escaped.notified().await;
            finished.store(true, Ordering::SeqCst);
            Ok(())
        }
    });
    let error = timeout(SOON, work).await.unwrap().unwrap_err();
    assert!(
        matches!(error.downcast_ref(), Some(LockError::Lost { .. })),
        "{error:#}"
    );
    escaped.notify_waiters();
    timeout(SOON, told).await.unwrap().unwrap();
    assert!(!finished.load(Ordering::SeqCst));
    assert!(pool.idle_backends().is_empty());
    pool.check_free(&rkey).await;
    test.finish().await;
}

#[tokio::test]
async fn a_transaction_in_flight_when_the_lock_is_lost_never_commits() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let (rkey, db, cids) = (site(), &test.db, map(&[]));
    db.upsert_site_cache(DID, &rkey, "before", &cids, true, None)
        .await
        .unwrap();
    let pool = LockPool::new(test.pool.clone(), quick());
    // Holding the row keeps the update's statement running on the server past the loss.
    let mut holder = test.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM site_cache FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let work = pool.with(DID, &rkey, None, |_| async {
        let kill = async {
            sleep(Duration::from_millis(100)).await;
            terminate(&test.pool, backends(&test, &rkey, true).await[0]).await;
            std::future::pending::<()>().await
        };
        tokio::select! {
            written = db.upsert_site_cache(DID, &rkey, "after", &cids, true, None) => written,
            () = kill => Ok(()),
        }
    });
    let error = timeout(SOON, work).await.unwrap().unwrap_err();
    assert!(
        matches!(error.downcast_ref(), Some(LockError::Lost { .. })),
        "{error:#}"
    );
    holder.rollback().await.unwrap();
    // Takes the row lock itself, so it runs after the abandoned statement and its rollback.
    sleep(Duration::from_millis(100)).await;
    db.mark_site_absent(DID, &rkey).await.unwrap().unwrap();
    let row = db.get_site_cache(DID, &rkey).await.unwrap().unwrap();
    assert_eq!(row.record_cid, "before");
    test.finish().await;
}

/// Forwards connections to the test server until told to go silent, as a dead proxy would.
async fn silent_proxy(test: &TestDb) -> (PgPool, CancellationToken) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = (test.options.get_host().to_string(), test.options.get_port());
    let silent = CancellationToken::new();
    let stop = silent.clone();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let (server, stop) = (server.clone(), stop.clone());
            tokio::spawn(async move {
                let mut upstream = TcpStream::connect(server).await.unwrap();
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {}
                    () = stop.cancelled() => std::future::pending().await,
                }
            });
        }
    });
    let options = test.options.clone().host("127.0.0.1").port(port);
    (PgPoolOptions::new().connect_lazy_with(options), silent)
}

#[tokio::test]
async fn a_silent_session_is_presumed_lost() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let (proxied, silent) = silent_proxy(&test).await;
    let timing = LockTiming {
        answer: Duration::from_millis(150),
        ..quick()
    };
    let pool = LockPool::new(proxied, timing);
    let work = pool.with(DID, "silent", None, |_| async {
        silent.cancel();
        std::future::pending::<Result<()>>().await
    });
    let error = timeout(SOON, work).await.unwrap().unwrap_err();
    assert_eq!(kind(&error), "AnswerTimedOut");
    test.finish().await;
}

#[tokio::test]
async fn a_failed_unlock_quarantines_the_session_but_keeps_the_result() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let rkey = site();
    let timing = LockTiming {
        heartbeat: SOON,
        ..quick()
    };
    let pool = LockPool::new(test.pool.clone(), timing);
    let work = pool.with(DID, &rkey, None, |_| async {
        terminate(&test.pool, backends(&test, &rkey, true).await[0]).await;
        until(async || backends(&test, &rkey, true).await.is_empty()).await;
        Ok("written")
    });
    assert_eq!(work.await.unwrap(), "written");
    assert!(pool.idle_backends().is_empty());
    pool.check_free(&rkey).await;
    test.finish().await;
}

#[tokio::test]
async fn abandoning_or_panicking_inside_the_lock_frees_it() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let (rkey, pool) = (site(), LockPool::new(test.pool.clone(), quick()));
    let stuck = pool.with(DID, &rkey, None, |_| std::future::pending::<Result<()>>());
    assert!(timeout(Duration::from_millis(200), stuck).await.is_err());
    pool.check_free(&rkey).await;

    let (panicking, site) = (pool.clone(), rkey.clone());
    let task = tokio::spawn(async move {
        let work = panicking.with(DID, &site, None, |_| async { panic!("bug in a writer") });
        let _: Result<()> = work.await;
    });
    assert!(task.await.unwrap_err().is_panic());
    pool.check_free(&rkey).await;
    test.finish().await;
}

#[tokio::test]
async fn a_dead_idle_session_is_replaced_without_failing_the_caller() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let (rkey, pool) = (site(), LockPool::new(test.pool.clone(), quick()));
    pool.check_free(&rkey).await;
    let dead = pool.idle_backends();
    terminate(&test.pool, dead[0]).await;
    pool.check_free(&rkey).await;
    let replaced = pool.idle_backends();
    assert!(replaced.len() == 1 && replaced != dead);

    // One idle long enough for a proxy to have cut it is not even tried.
    let aged = Instant::now().checked_sub(quick().acquire).unwrap();
    pool.0.idle()[0].used = aged;
    pool.check_free(&rkey).await;
    assert_ne!(pool.idle_backends(), replaced);
    test.finish().await;
}

#[tokio::test]
async fn waiting_for_a_slot_is_bounded_and_ends_when_the_pool_closes() {
    let Some(test) = TestDb::new().await else {
        return;
    };
    let timing = LockTiming {
        reserve: Duration::from_millis(100),
        ..quick()
    };
    let pool = LockPool::new(test.pool.clone(), timing);
    let (busy, other) = (site(), site());
    let unreachable = || pool.with(DID, &other, None, |_| async { Ok(()) });
    let work = pool.with(DID, &busy, None, |_| async {
        assert_eq!(kind(&unreachable().await.unwrap_err()), "ReserveTimedOut");
        // Closing refuses new work and waits for nothing that still runs under a lock.
        let (refused, ()) = tokio::join!(unreachable(), pool.close());
        assert_eq!(kind(&refused.unwrap_err()), "LockPoolClosed");
        Ok(())
    });
    timeout(SOON, work).await.unwrap().unwrap();
    assert!(
        pool.idle_backends().is_empty(),
        "a closed pool keeps no session"
    );
    assert_eq!(kind(&unreachable().await.unwrap_err()), "LockPoolClosed");
    test.finish().await;
}

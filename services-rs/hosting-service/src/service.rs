//! Starting, running and stopping the hosting process.
use crate::directory::Directory;
use crate::edge::{Edge, EventLogs, Known};
use crate::env::{bounded_integer, value};
use crate::hosts::HostConfig;
use crate::purges::Purges;
use crate::router::Router;
use crate::server;
use crate::subscribe::{Limits, SubscribeRepos};
use crate::takedowns::Takedowns;
use crate::visibility::NotFoundLog;
use crate::visits::Visits;
use anyhow::Context;
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{interval, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use wisp_at::At;
use wisp_cache::Cache;
use wisp_files::FileServer;
use wisp_private::Private;
use wisp_runtime::{Env, Runtime, takedowns::labeler_did};
use wisp_store::Store;

const SERVICE: &str = "hosting-service";
const HTTP_GRACE: Duration = Duration::from_secs(10);
const DATABASE_GRACE: Duration = Duration::from_secs(5);
/// Most lookups live 10 s; a sweep each minute keeps expired ones from staying resident.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// How long to hold requests back for the takedown list, which normally loads at once. Past it they
/// are answered, public sites with a 503 until the list has loaded.
const FIRST_TAKEDOWNS: Duration = Duration::from_secs(3);

/// Run the service until SIGINT or SIGTERM, then drain it.
pub async fn run(env: Env) -> anyhow::Result<()> {
    wisp_runtime::init();
    let observability = wisp_observe::init(&env, SERVICE);
    let result = serve(env).await;
    observability.shutdown().await;
    result
}

async fn serve(env: Env) -> anyhow::Result<()> {
    let rt = Runtime::new(env, true).await?;
    let store = Store::new(&rt, true).await?;
    let at = At::new(&rt)?;
    let known = Known {
        directory: Arc::new(Directory::new(rt.db.clone(), at.clone())),
        takedowns: Arc::new(Takedowns::from_env(&rt.env)),
        visits: Arc::new(Visits::from_env(&rt.env)),
    };
    let cache = Cache::new(&rt, store.clone(), at, Arc::new(known.clone()))?;
    let files = FileServer::new(&rt, store.clone(), cache.clone());
    let private = Private::new(&rt, &store)?;
    let logs = EventLogs {
        files: files.clone(),
        directory: known.directory.clone(),
    };
    let subscribers = SubscribeRepos::new(logs, Limits::from_env(&rt.env));
    // Relays following a site's firehose get its new frames once its update settles.
    let followers = subscribers.clone();
    cache.on_site_updated(Arc::new(move |did, rkey| followers.site_updated(did, rkey)));

    let port = bounded_integer(&rt.env, "PORT", 3001, (0, 65_535)) as u16;
    let listener = server::listen(port).with_context(|| format!("cannot listen on port {port}"))?;
    let port = listener.local_addr()?.port();

    let router = Arc::new(Router::new(
        HostConfig::from_env(&rt.env),
        Edge {
            known: known.clone(),
            cache: cache.clone(),
            store: store.clone(),
            files,
            private,
            subscribers,
            not_found: NotFoundLog::default(),
        },
    ));

    let background = TaskTracker::new();
    let stop_background = CancellationToken::new();
    let stop_mirror = CancellationToken::new();
    start_background(&background, &stop_background, &rt, &router)?;
    background.spawn(router.backend().files.start(stop_background.clone()));
    let (loaded, visits_loaded) = oneshot::channel::<()>();
    let takedowns = known.takedowns.clone();
    // The warm mirror waits for the takedown list, so its first pass skips taken-down sites, and for
    // the saved visits, so it starts with the sites people here read.
    cache.start(
        async move {
            let _ = visits_loaded.await;
            takedowns.loaded().await;
        },
        stop_mirror.clone(),
    );
    known.visits.load().await;
    drop(loaded);
    let _ = timeout(FIRST_TAKEDOWNS, known.takedowns.loaded()).await;
    bootstrap_hot(&rt.env, &store);

    let stop_listening = CancellationToken::new();
    let serving = tokio::spawn(server::serve(
        listener,
        router.clone(),
        stop_listening.clone(),
    ));
    store.log_config();
    tracing::info!(port, "Hosting service listening");

    wisp_runtime::shutdown_signal().await;
    tracing::info!("Shutting down...");
    // Background fills have no client waiting: abort them first.
    stop_mirror.cancel();
    stop_listening.cancel();
    let connections = serving.await.context("the listener failed")?;
    // Relay sockets never finish on their own.
    let edge = router.backend();
    edge.subscribers.close_all();
    let sockets = timeout(HTTP_GRACE, edge.subscribers.closed());
    let (forced, sockets) = tokio::join!(connections.drain(HTTP_GRACE), sockets);
    if forced || sockets.is_err() {
        tracing::warn!("HTTP server did not stop gracefully; forced active connections closed");
    }

    // The last partial log windows go out while the exporters still run.
    stop_background.cancel();
    background.close();
    background.wait().await;
    tokio::join!(known.visits.flush(), cache.shutdown(), edge.private.close());
    // After the cache, whose warm mirror still writes to it.
    store.shutdown().await;
    if timeout(DATABASE_GRACE, rt.db.close()).await.is_err() {
        tracing::error!("database shutdown failed");
    }
    Ok(())
}

/// Start what runs beside requests.
fn start_background(
    tasks: &TaskTracker,
    stop: &CancellationToken,
    rt: &Runtime,
    router: &Arc<Router<Edge>>,
) -> anyhow::Result<()> {
    let known = router.backend().known.clone();
    if let Some(labeler) = labeler_did(&rt.env).map(str::to_owned) {
        // A replica can lag a takedown, so it only stands in for a primary that was never reached.
        let primary = value(&rt.env, "DATABASE_URL");
        let replica = value(&rt.env, "DATABASE_READ_URL");
        let separate = match (primary, replica) {
            (Some(url), Some(read)) if url != read => Some(
                PgPoolOptions::new()
                    .max_connections(1)
                    .acquire_timeout(Duration::from_secs(10))
                    .connect_lazy(url)
                    .map_err(|_| anyhow::anyhow!("invalid moderation database configuration"))?,
            ),
            _ => None,
        };
        let db = separate.as_ref().unwrap_or(&rt.db).clone();
        let replica = separate.is_some().then(|| rt.db.clone());
        let (purges, store) = (Purges::from_env(&rt.env), router.backend().store.clone());
        let (purges_db, stopped) = (db.clone(), stop.clone());
        tasks.spawn(async move { purges.keep_dropping(&purges_db, &store, &stopped).await });

        let (takedowns, stop) = (known.takedowns.clone(), stop.clone());
        tasks.spawn(async move {
            takedowns
                .keep_fresh(&db, replica.as_ref(), &labeler, &stop)
                .await;
            if let Some(pool) = separate {
                let _ = timeout(DATABASE_GRACE, pool.close()).await;
            }
        });
    }

    let (visits, stopped) = (known.visits.clone(), stop.clone());
    tasks.spawn(async move { visits.keep_flushed(&stopped).await });

    let (router, stopped) = (router.clone(), stop.clone());
    tasks.spawn(async move { router.backend().not_found.keep_flushed(&stopped).await });

    let (directory, stopped) = (known.directory, stop.clone());
    tasks.spawn(async move {
        let mut ticks = interval(SWEEP_INTERVAL);
        while stopped.run_until_cancelled(ticks.tick()).await.is_some() {
            directory.sweep();
        }
    });
    Ok(())
}

fn bootstrap_hot(env: &Env, store: &Store) {
    if value(env, "BOOTSTRAP_HOT_ON_STARTUP") != Some("true") {
        return;
    }
    let limit = bounded_integer(env, "BOOTSTRAP_HOT_LIMIT", 100, (1, 10_000)) as usize;
    let store = store.clone();
    tokio::spawn(async move {
        tracing::info!("Bootstrapping hot cache (top {limit} items)...");
        match store.bootstrap_hot(limit).await {
            Ok(loaded) => tracing::info!("Bootstrapped {loaded} items into hot cache"),
            Err(_) => tracing::error!("Hot cache bootstrap failed"),
        }
    });
}

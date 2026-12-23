//! Ingests AT Protocol firehose events and mirrors wisp.place sites into storage.
//!
//! The service is three processes. The worker consumes the firehose. In production its leadership
//! supervisor holds the authority to do so, and a watchdog guards against losing the supervisor.

mod backfill;
mod bounded_redis;
mod checkpoint;
mod config;
mod cursor;
mod events;
mod health;
mod ipc;
mod leader;
mod service;
pub mod supervisor;
pub mod watchdog;

use std::sync::Arc;

use anyhow::Result;
use futures_util::FutureExt;
use tokio::signal::unix::{SignalKind, signal};
use tracing::{error, info};
use wisp_at::At;
use wisp_projection::{Db, Publisher};
use wisp_relay::Relay;
use wisp_repair::{Queue, Worker, WorkerConfig, classify, repair_site_main};
use wisp_runtime::{Env, Runtime};
use wisp_store::Store;
use wisp_writer::Writer;

use crate::{
    backfill::{BackfillOptions, Cancelled, LiveRepos, run_backfill},
    bounded_redis::BoundedRedis,
    config::Config,
    cursor::DurableCursors,
    events::{Events, LiveSites},
    leader::{RedisLease, redis_operation_timeout},
    service::{Authority, Backfill, Parts, run_service},
};

/// The process environment, without variables that are not valid text.
pub fn process_env() -> Env {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

/// Runs the worker process and returns its exit code.
pub async fn firehose_main(env: Env, args: Vec<String>) -> i32 {
    wisp_runtime::init();
    let telemetry = wisp_observe::init(&env, "firehose-service");
    let code = match run(env, &args).await {
        Ok(code) => code,
        Err(error) => {
            error!(errorKind = %error, "Fatal startup error");
            1
        }
    };
    telemetry.shutdown().await;
    code
}

/// Runs the operator's `repair-site` command and returns its exit code.
pub async fn repair_main(env: Env, args: Vec<String>) -> i32 {
    wisp_runtime::init();
    match repair_site_main(args, env).await {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

async fn run(mut env: Env, args: &[String]) -> Result<i32> {
    let config = Config::resolve(&env, args)?;
    info!("Starting firehose-service");
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let stopped = async {
        tokio::select! {
            _ = terminate.recv() => "SIGTERM",
            _ = interrupt.recv() => "SIGINT",
        }
    };

    env.insert("DATABASE_URL".into(), config.database_url.clone());
    let parts = connect(env, config).await?;
    Ok(run_service(parts, stopped).await)
}

/// Builds the live service. Nothing here consumes, writes or takes authority yet.
async fn connect(env: Env, config: Config) -> Result<Parts> {
    let runtime = Runtime::new(env, false).await?;
    let store = Store::new(&runtime, false).await?;
    let at = At::firehose(&runtime)?;
    let db = Db::new(&runtime);
    let publisher = Publisher::new(&runtime)?;
    let writer = Writer::new(
        &runtime,
        store.clone(),
        at.clone(),
        db.clone(),
        publisher.clone(),
    )?;

    let redis = config
        .redis_url
        .as_deref()
        .map(|url| BoundedRedis::new(url, redis_operation_timeout(config.leader.ttl)))
        .transpose()?;
    let cursors = DurableCursors::new(&config, redis.clone());
    let sites = LiveSites {
        writer: writer.clone(),
        queue: Queue::new(&runtime, config.queue.clone()),
    };
    let events = Events::new(sites, &WorkerConfig::from_env(&runtime.env));
    let relay = Relay::new(
        relay_options(&config),
        at.clone(),
        Arc::new(events),
        Arc::new(cursors.clone()),
    );
    let authority = match redis.clone() {
        _ if config.leader.supervised => Authority::Supervisor,
        Some(redis) if config.leader.election => Authority::Election(Box::new(RedisLease::new(
            redis,
            cursors.clone(),
            config.firehose_service.clone(),
            config.leader.ttl,
        ))),
        _ => Authority::Standalone,
    };

    let backfill = config.is_backfill.then(|| {
        let options = BackfillOptions::new(&config, &runtime.env);
        let repos = LiveRepos {
            at,
            db: db.clone(),
            writer: writer.clone(),
        };
        let backfill: Backfill = Box::new(move |cancel| {
            async move {
                match run_backfill(repos, options, cancel).await {
                    Err(error) if error.is::<Cancelled>() => Ok(()),
                    result => result,
                }
            }
            .boxed()
        });
        backfill
    });
    let close = Box::new(move || {
        async move {
            publisher.close().await;
            if let Some(redis) = redis {
                redis.close().await;
            }
            store.shutdown().await;
            db.close().await;
        }
        .boxed()
    });

    Ok(Parts {
        revalidator: Arc::new(Worker::new(&runtime, writer, config.queue.clone())),
        intake: Arc::new(relay),
        config,
        cursors,
        authority,
        backfill,
        close,
    })
}

fn relay_options(config: &Config) -> wisp_relay::Options {
    wisp_relay::Options {
        source_mode: config.source_mode,
        service: config.firehose_service.clone(),
        secondary: config.firehose_service_secondary.clone(),
        max_concurrency: config.max_concurrency,
        max_pending_events: config.max_pending_events,
        drain_grace: config.drain_grace,
    }
}

/// Names a failure for logs without its text, which can quote URLs or response bodies.
fn error_kind(error: &anyhow::Error) -> String {
    classify(error).code
}

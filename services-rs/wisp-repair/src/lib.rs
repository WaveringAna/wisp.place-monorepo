//! Revalidation of cached sites: the durable Redis queue, the leader's worker, and the jobs that
//! look after what it could not repair (quarantine retries, repo absence, absent-site purges, CAS
//! garbage collection, takedowns, and the operator's verified repair).

mod absence;
mod cas_gc;
mod config;
mod conn;
mod policy;
mod process;
mod protocol;
mod quarantine;
mod queue;
mod repair;
mod reread;
mod sweeper;
mod takedowns;
mod work;
mod worker;

#[cfg(test)]
mod tests;

use std::time::Duration;

use tokio_util::sync::CancellationToken;

pub use config::WorkerConfig;
pub use policy::{Class, Failure, ProcessingError, classify};
pub use protocol::{
    capability_key, parse_receipt, parse_request, quarantine_generation_key, receipt_key,
};
pub use queue::{
    EnqueueResult, Queue, QueueOptions, SETTINGS_DELETE_FAILURE_REASON,
    SETTINGS_UPDATE_FAILURE_REASON, SITE_CREATE_FAILURE_REASON, SITE_DELETE_TOMBSTONE_REASON,
    SITE_UPDATE_FAILURE_REASON,
};
pub use repair::{RepairOptions, parse_repair_args, repair_site_main};
pub use worker::{StopResult, Worker, WorkerState};

/// Wait before the next run of a periodic job. False once the job was told to stop.
pub(crate) async fn pause(stop: &CancellationToken, delay: Duration) -> bool {
    tokio::select! {
        biased;
        () = stop.cancelled() => false,
        () = tokio::time::sleep(delay) => true,
    }
}

pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

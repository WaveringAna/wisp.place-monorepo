//! Exports the metric registry over OTLP on a timer, with a last export at shutdown.

use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use metrics::Label;
use tokio::time::{MissedTickBehavior, interval, sleep};
use tokio_util::sync::CancellationToken;

use crate::Console;
use crate::memory;
use crate::otlp::{Encoding, Resource, encode};
use crate::registry::{MetricSnapshot, Registry, unix_nanos};
use crate::transport::{Endpoint, REQUEST_TIMEOUT, SendError};

const MAX_RETRIES: u32 = 5;
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
/// Walking the heap holds malloc's locks for about 3 ms per 50,000 free chunks.
const HEAP_SAMPLE_INTERVAL: Duration = Duration::from_secs(60);

type HeapSample = (Instant, Vec<(&'static str, u64)>);

pub struct MetricsExporter {
    pub endpoint: Endpoint,
    pub encoding: Encoding,
    pub resource: Resource,
    pub registry: Arc<Registry>,
    pub started: Instant,
    pub console: Console,
    pub heap: Mutex<Option<HeapSample>>,
}

impl MetricsExporter {
    pub async fn run(self, period: Duration, stop: CancellationToken) {
        let this = Arc::new(self);
        let mut ticks = interval(period);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ticks.tick().await;
        let mut failing = false;
        loop {
            let stopping = tokio::select! {
                biased;
                () = stop.cancelled() => true,
                _ = ticks.tick() => false,
            };
            let result = this.clone().export(&stop).await;
            // An outage is reported once, not at every export.
            if let Err(error) = &result
                && !failing
            {
                (this.console)(
                    "error",
                    &format!("[MetricsExporter] Failed to export metrics: {error}"),
                );
            }
            failing = result.is_err();
            if stopping {
                return;
            }
        }
    }

    async fn export(self: Arc<Self>, stop: &CancellationToken) -> Result<(), SendError> {
        let this = self.clone();
        // Compressing thousands of series and walking the heap would stall requests on this worker.
        let body = tokio::task::spawn_blocking(move || this.collect())
            .await
            .map_err(io::Error::other)
            .flatten()
            .map_err(|error| SendError {
                message: error.to_string(),
                retryable: false,
                retry_after: None,
            })?;
        self.send(body, stop).await
    }

    fn collect(&self) -> io::Result<Vec<u8>> {
        let mut metrics = self.registry.snapshot();
        metrics.extend(self.observe());
        encode(self.encoding, &self.resource, &metrics, unix_nanos())
    }

    fn observe(&self) -> impl Iterator<Item = MetricSnapshot> {
        let by_kind = |name, values: Vec<(&'static str, u64)>| {
            MetricSnapshot::observed(
                name,
                values
                    .into_iter()
                    .map(|(kind, bytes)| ([Label::from_static_parts("kind", kind)], bytes as f64)),
            )
        };
        let mut process = self.heap_memory();
        process.extend(memory::resident_bytes().map(|bytes| ("rss", bytes)));
        let identity = [
            Label::new("service", self.resource.service),
            Label::new("instance", self.resource.instance.clone()),
        ];
        [
            by_kind("process_memory_bytes", process),
            by_kind(
                "cgroup_memory_bytes",
                memory::cgroup_memory(Path::new(memory::CGROUP_ROOT)),
            ),
            MetricSnapshot::observed(
                "process_uptime_seconds",
                [([], self.started.elapsed().as_secs_f64())],
            ),
            MetricSnapshot::observed("service_instance_info", [(identity, 1.0)]),
        ]
        .into_iter()
        .filter(|metric| !metric.series.is_empty())
    }

    /// The last heap sample, taken again once it is old.
    fn heap_memory(&self) -> Vec<(&'static str, u64)> {
        let mut heap = self.heap.lock().unwrap_or_else(PoisonError::into_inner);
        let fresh = heap
            .take()
            .filter(|(taken, _)| taken.elapsed() < HEAP_SAMPLE_INTERVAL);
        heap.insert(fresh.unwrap_or_else(|| (Instant::now(), memory::heap_memory())))
            .1
            .clone()
    }

    /// Retries an overloaded or unreachable backend with backoff, within one request timeout overall.
    /// Shutdown stops the waiting, so the final export is tried once.
    async fn send(&self, body: Vec<u8>, stop: &CancellationToken) -> Result<(), SendError> {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let mut backoff = FIRST_BACKOFF;
        let mut retries = 0;
        loop {
            let error = match self
                .endpoint
                .send(self.encoding.content_type(), body.clone())
                .await
            {
                Ok(()) => return Ok(()),
                Err(error) => error,
            };
            let wait = error.retry_after.unwrap_or(backoff);
            if !error.retryable || retries == MAX_RETRIES || Instant::now() + wait > deadline {
                return Err(error);
            }
            tokio::select! {
                () = sleep(wait) => {}
                () = stop.cancelled() => return Err(error),
            }
            retries += 1;
            backoff = backoff.mul_f64(1.5);
        }
    }
}

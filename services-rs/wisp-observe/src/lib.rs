//! Logs and metrics for the native services, with the names, labels and formats of
//! `@wispplace/observability`.
//!
//! Code logs with `tracing` and records with the `metrics` facade; only the binaries call [`init`].
//! Loki export needs `GRAFANA_LOKI_URL` and OTLP metrics export needs `GRAFANA_PROMETHEUS_URL`.
//! Without the latter no recorder is installed, so recording a metric does nothing.

mod export;
mod instruments;
mod log;
mod loki;
mod memory;
mod otlp;
mod redact;
mod registry;
mod transport;

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::Client;
use reqwest::redirect::Policy;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::export::MetricsExporter;
use crate::log::LogSubscriber;
use crate::loki::Loki;
use crate::otlp::{Encoding, Resource};
use crate::registry::{MetricsRecorder, Registry};
use crate::transport::{Endpoint, setting};

const SERVICE_VERSION: &str = "1.0.0";
const FLUSH_INTERVAL: Duration = Duration::from_secs(5);
/// A final export is best effort. Do not spend the service's drain window retrying it.
const EXPORTER_STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// Writes one log line of the given level.
type Console = Arc<dyn Fn(&'static str, &str) + Send + Sync>;

/// Keeps the exporters running. Dropping it stops them without waiting for the last export.
pub struct Guard {
    loki: Option<Exporter>,
    metrics: Option<Exporter>,
}

struct Exporter {
    stop: DropGuard,
    task: JoinHandle<()>,
}

impl Exporter {
    fn spawn<F: Future<Output = ()> + Send + 'static>(
        run: impl FnOnce(CancellationToken) -> F,
    ) -> Self {
        let stop = CancellationToken::new();
        Self {
            task: tokio::spawn(run(stop.clone())),
            stop: stop.drop_guard(),
        }
    }

    async fn stop(mut self) {
        drop(self.stop);
        if timeout(EXPORTER_STOP_TIMEOUT, &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
            let _ = self.task.await;
        }
    }
}

impl Guard {
    /// Flush queued logs and final metrics concurrently. Later logs reach only the console.
    pub async fn shutdown(self) {
        let flush = |exporter: Option<Exporter>| async move {
            if let Some(exporter) = exporter {
                exporter.stop().await;
            }
        };
        tokio::join!(flush(self.loki), flush(self.metrics));
    }
}

struct Telemetry {
    subscriber: LogSubscriber,
    recorder: Option<MetricsRecorder>,
    guard: Guard,
}

/// Installs the process-wide log subscriber and metrics recorder, and starts the configured exporters.
/// Call it once, inside the Tokio runtime. `service` names the process in logs, metrics and labels.
pub fn init(env: &HashMap<String, String>, service: &'static str) -> Guard {
    let telemetry = start(env, service, FLUSH_INTERVAL, Arc::new(write_console));
    if tracing::subscriber::set_global_default(telemetry.subscriber).is_err() {
        write_console(
            "error",
            "[Observability] A log subscriber is already installed; keeping it",
        );
    }
    if let Some(recorder) = telemetry.recorder
        && metrics::set_global_recorder(recorder).is_err()
    {
        write_console(
            "error",
            "[Observability] A metrics recorder is already installed; keeping it",
        );
    }
    telemetry.guard
}

fn start(
    env: &HashMap<String, String>,
    service: &'static str,
    flush_interval: Duration,
    console: Console,
) -> Telemetry {
    let started = Instant::now();
    let debug = env.get("NODE_ENV").is_none_or(|mode| mode != "production");
    let mut guard = Guard {
        loki: None,
        metrics: None,
    };
    let configured =
        ["GRAFANA_LOKI_URL", "GRAFANA_PROMETHEUS_URL"].map(|name| setting(env, name).is_some());
    if configured == [false, false] {
        return Telemetry {
            subscriber: LogSubscriber::new(service, debug, console, None),
            recorder: None,
            guard,
        };
    }

    let [loki_enabled, prometheus_enabled] = configured;
    console(
        "info",
        &format!(
            "[Observability] Initializing Grafana exporters {}",
            serde_json::json!({
                "lokiEnabled": loki_enabled,
                "prometheusEnabled": prometheus_enabled,
                "serviceName": service,
            })
        ),
    );
    let client = http_client();
    let host = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    let instance = format!("{service}-{host}");

    let loki =
        Endpoint::from_env(env, "GRAFANA_LOKI", "/loki/api/v1/push", &client).map(|endpoint| {
            Arc::new(Loki::new(
                endpoint,
                service,
                instance.clone(),
                console.clone(),
            ))
        });
    if let Some(loki) = loki.clone() {
        guard.loki = Some(Exporter::spawn(|stop| loki.run(flush_interval, stop)));
    }

    let endpoint = Endpoint::from_env(env, "GRAFANA_PROMETHEUS", "/v1/metrics", &client);
    let recorder = endpoint.map(|endpoint| {
        let registry = Arc::new(Registry::new());
        let exporter = MetricsExporter {
            endpoint,
            encoding: match setting(env, "GRAFANA_PROMETHEUS_ENCODING") {
                None | Some("protobuf") => Encoding::Protobuf,
                Some(_) => Encoding::Json,
            },
            resource: Resource {
                service,
                version: SERVICE_VERSION,
                instance,
            },
            registry: registry.clone(),
            started,
            console: console.clone(),
            heap: Mutex::default(),
        };
        guard.metrics = Some(Exporter::spawn(|stop| exporter.run(flush_interval, stop)));
        MetricsRecorder(registry)
    });

    Telemetry {
        subscriber: LogSubscriber::new(service, debug, console, loki),
        recorder,
        guard,
    }
}

/// One idle connection per backend, and no redirects, which could carry credentials elsewhere.
fn http_client() -> Client {
    // Fails when the process already chose a provider, which is just as good.
    let _ = rustls::crypto::ring::default_provider().install_default();
    Client::builder()
        .redirect(Policy::none())
        .pool_max_idle_per_host(1)
        .build()
        .expect("telemetry HTTP client builds with a TLS provider installed")
}

/// Info and debug go to stdout, warnings and errors to stderr. A closed pipe is not worth a panic.
fn write_console(level: &'static str, line: &str) {
    let line = format!("{line}\n");
    let _ = match level {
        "warn" | "error" => std::io::stderr().lock().write_all(line.as_bytes()),
        _ => std::io::stdout().lock().write_all(line.as_bytes()),
    };
}

#[cfg(test)]
mod tests;

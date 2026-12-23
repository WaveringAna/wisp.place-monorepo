//! The health endpoint and its liveness and readiness rules.

use std::{
    io,
    net::{Ipv4Addr, Ipv6Addr},
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{MatchedPath, Request},
    http::StatusCode,
    middleware::{Next, from_fn},
    response::Response,
    routing::get,
};
use serde::Serialize;
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use wisp_repair::WorkerState;

/// Health requests are immediate, so closing only waits for a client that stopped reading.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Revalidation {
    pub live: bool,
    pub ready: bool,
    pub reconnecting: bool,
}

impl Revalidation {
    /// A supervised reconnect stays live but does not claim readiness.
    pub fn resolve(worker_expected: bool, configured: bool, state: &WorkerState) -> Self {
        if !worker_expected || !configured {
            return Self {
                live: true,
                ready: true,
                reconnecting: false,
            };
        }
        let live = state.running && state.has_loop;
        Self {
            live,
            ready: live && state.has_redis_client,
            reconnecting: live && !state.has_redis_client,
        }
    }
}

pub struct Ingest {
    pub draining: bool,
    pub is_healthy_standby: bool,
    pub worker_expected: bool,
    pub firehose_healthy: bool,
    pub firehose_ready: bool,
    pub revalidation: Revalidation,
}

impl Ingest {
    /// Liveness ignores replay lag, so a catching-up worker is never restarted mid-replay.
    pub fn is_healthy(&self) -> bool {
        !self.draining && (self.is_healthy_standby || self.is_active())
    }

    pub fn is_ready(&self) -> bool {
        !self.draining && self.is_active() && self.revalidation.ready && self.firehose_ready
    }

    fn is_active(&self) -> bool {
        self.worker_expected && self.firehose_healthy && self.revalidation.live
    }
}

pub struct HealthServer {
    stop: CancellationToken,
    task: JoinHandle<io::Result<()>>,
}

impl HealthServer {
    /// Serves `report`, which returns whether the service is healthy and what to say about it.
    pub async fn bind<T: Serialize + 'static>(
        port: u16,
        report: impl Fn() -> (bool, T) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let listener = match TcpListener::bind((Ipv6Addr::UNSPECIFIED, port)).await {
            Ok(listener) => listener,
            // Hosts without IPv6.
            Err(error) if error.kind() != io::ErrorKind::AddrInUse => {
                TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await?
            }
            Err(error) => return Err(error),
        };
        let stop = CancellationToken::new();
        let task = tokio::spawn(
            axum::serve(listener, router(report))
                .with_graceful_shutdown(stop.clone().cancelled_owned())
                .into_future(),
        );
        Ok(Self { stop, task })
    }

    /// Refuses new connections at once; requests in flight may finish.
    pub fn stop(&self) {
        self.stop.cancel();
    }

    pub async fn closed(mut self) {
        self.stop();
        if timeout(CLOSE_TIMEOUT, &mut self.task).await.is_err() {
            warn!("[Shutdown] Health server close failed");
            self.task.abort();
        }
    }
}

fn router<T: Serialize + 'static>(
    report: impl Fn() -> (bool, T) + Send + Sync + 'static,
) -> Router {
    let report = Arc::new(report);
    let health = move || async move {
        let (healthy, payload) = report();
        let status = if healthy {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        (status, Json(payload))
    };
    Router::new()
        .route("/health", get(health))
        .method_not_allowed_fallback(not_found)
        .fallback(not_found)
        .layer(from_fn(record_request))
}

async fn not_found() -> (StatusCode, &'static str) {
    (StatusCode::NOT_FOUND, "404 Not Found")
}

async fn record_request(path: Option<MatchedPath>, request: Request, next: Next) -> Response {
    let begun = Instant::now();
    let method = request.method().to_string();
    let response = next.run(request).await;
    let labels = [
        ("method", method),
        (
            "path",
            path.map_or_else(|| "/*".to_owned(), |path| path.as_str().to_owned()),
        ),
        ("status", response.status().as_u16().to_string()),
        ("service", "firehose-service".to_owned()),
    ];
    metrics::counter!("http_requests_total", &labels).increment(1);
    metrics::histogram!("http_request_duration_ms", &labels)
        .record(begun.elapsed().as_secs_f64() * 1000.0);
    if response.status().as_u16() >= 400 {
        metrics::counter!("errors_total", &labels).increment(1);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(running: bool, has_loop: bool, has_redis_client: bool) -> WorkerState {
        WorkerState {
            running,
            has_redis_client,
            has_loop,
        }
    }

    #[test]
    fn a_reconnecting_worker_is_live_but_not_ready() {
        let resolve = |state| {
            let health = Revalidation::resolve(true, true, &state);
            (health.live, health.ready, health.reconnecting)
        };
        assert_eq!(resolve(state(true, true, true)), (true, true, false));
        assert_eq!(resolve(state(true, true, false)), (true, false, true));
        assert_eq!(resolve(state(true, false, true)), (false, false, false));
        assert_eq!(resolve(state(false, true, true)), (false, false, false));
        for (expected, configured) in [(false, true), (true, false)] {
            let health = Revalidation::resolve(expected, configured, &state(false, false, false));
            assert!(health.live && health.ready && !health.reconnecting);
        }
    }

    #[test]
    fn replay_lag_withholds_only_readiness() {
        let ingest = |change: fn(&mut Ingest)| {
            let mut ingest = Ingest {
                draining: false,
                is_healthy_standby: false,
                worker_expected: true,
                firehose_healthy: true,
                firehose_ready: true,
                revalidation: Revalidation {
                    live: true,
                    ready: true,
                    reconnecting: false,
                },
            };
            change(&mut ingest);
            (ingest.is_healthy(), ingest.is_ready())
        };
        assert_eq!(ingest(|_| {}), (true, true));
        assert_eq!(ingest(|i| i.firehose_ready = false), (true, false));
        assert_eq!(ingest(|i| i.revalidation.ready = false), (true, false));
        assert_eq!(ingest(|i| i.firehose_healthy = false), (false, false));
        assert_eq!(ingest(|i| i.revalidation.live = false), (false, false));
        assert_eq!(ingest(|i| i.draining = true), (false, false));
        assert_eq!(
            ingest(|i| {
                i.worker_expected = false;
                i.is_healthy_standby = true;
            }),
            (true, false)
        );
    }
}

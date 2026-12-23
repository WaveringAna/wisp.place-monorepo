use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, Uri};
use metrics::{counter, with_local_recorder};
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::metrics::v1::{metric::Data, number_data_point};
use prost::Message;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::sleep;
use tracing::subscriber::with_default;
use tracing::{debug, error, info, warn};

use super::*;

const NEVER: Duration = Duration::from_secs(3600);

type Lines = Arc<Mutex<Vec<(&'static str, String)>>>;

struct Received {
    path: String,
    headers: HeaderMap,
    body: Vec<u8>,
}

/// An HTTP server that records requests and answers them with `respond(request number)`.
struct Sink {
    url: String,
    received: Arc<Mutex<Vec<Received>>>,
}

impl Sink {
    async fn start(
        respond: impl Fn(usize) -> (StatusCode, String) + Clone + Send + Sync + 'static,
    ) -> Self {
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = received.clone();
        let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap, gzip: Bytes| {
            let mut body = Vec::new();
            flate2::read::GzDecoder::new(&*gzip)
                .read_to_end(&mut body)
                .unwrap();
            let mut log = log.lock().unwrap();
            log.push(Received {
                path: uri.path().to_owned(),
                headers,
                body,
            });
            let response = respond(log.len());
            async move { response }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self { url, received }
    }

    async fn ok() -> Self {
        Self::start(|_| (StatusCode::NO_CONTENT, String::new())).await
    }

    fn take(&self) -> Vec<Received> {
        std::mem::take(&mut self.received.lock().unwrap())
    }

    async fn wait_for(&self, count: usize) {
        for _ in 0..500 {
            if self.received.lock().unwrap().len() >= count {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("the sink never received {count} requests");
    }
}

fn environment(values: &[(&str, &str)]) -> HashMap<String, String> {
    values
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn telemetry(
    service: &'static str,
    values: &[(&str, &str)],
    interval: Duration,
) -> (Telemetry, Lines) {
    let lines = Lines::default();
    let sink = lines.clone();
    let console: Console =
        Arc::new(move |level, line: &str| sink.lock().unwrap().push((level, line.to_owned())));
    (
        start(&environment(values), service, interval, console),
        lines,
    )
}

fn logged(
    service: &'static str,
    values: &[(&str, &str)],
    log: impl FnOnce(),
) -> Vec<(&'static str, String)> {
    let (telemetry, lines) = telemetry(service, values, NEVER);
    with_default(telemetry.subscriber, log);
    std::mem::take(&mut lines.lock().unwrap())
}

#[derive(Debug)]
struct Failure(Option<Box<Failure>>, &'static str);

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.1)
    }
}

impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.as_deref().map(|source| source as _)
    }
}

#[test]
fn console_lines_match_the_typescript_logger() {
    let lines = logged("hosting-service", &[], || {
        info!("Shutting down...");
        info!(
            signal = "SIGTERM",
            count = 3u64,
            ratio = 2.0,
            exact = 0.5,
            ok = true,
            missing = None::<u64>,
            "Stopping"
        );
        warn!(target: "warm-mirror", usedBytes = 5, "Budget reached");
        error!("Hot cache bootstrap failed");
        debug!(context = %json!({ "b": { "nested": [1] }, "a": null }), extra = 1, "Merged");
        info!(
            ratio = f64::NAN,
            context = "plain",
            r#type = "x",
            "Odd values"
        );
    });
    assert_eq!(
        lines,
        [
            ("info", "[hosting-service] Shutting down..."),
            ("info", r#"[hosting-service] Stopping {"signal":"SIGTERM","count":3,"ratio":2,"exact":0.5,"ok":true}"#),
            ("warn", r#"[warm-mirror] Budget reached {"usedBytes":5}"#),
            ("error", "[hosting-service] Hot cache bootstrap failed {}"),
            ("debug", r#"[hosting-service] Merged {"b":{"nested":[1]},"a":null,"extra":1}"#),
            ("info", r#"[hosting-service] Odd values {"ratio":null,"context":"plain","type":"x"}"#),
        ]
        .map(|(level, line)| (level, line.to_owned()))
    );
}

#[test]
fn errors_carry_their_message_name_and_causes() {
    let nested = Failure(
        Some(Box::new(Failure(None, "password=MARKER refused"))),
        "connect failed",
    );
    let plain = Failure(None, "timed out");
    let lines = logged("firehose-service", &[], || {
        error!(
            relay = "bsky",
            error = &nested as &dyn std::error::Error,
            "Relay failed"
        );
        error!(error = &plain as &dyn std::error::Error, "Read failed");
        error!(error = %plain, "Text only");
    });
    assert_eq!(
        lines[0].1,
        concat!(
            r#"[firehose-service] Relay failed {"relay":"bsky","error":"connect failed","errorName":"Error","#,
            r#""stack":"Error: connect failed\n    caused by: password=<redacted> refused"}"#
        )
    );
    assert_eq!(
        lines[1].1,
        r#"[firehose-service] Read failed {"error":"timed out","errorName":"Error"}"#
    );
    assert_eq!(
        lines[2].1,
        r#"[firehose-service] Text only {"error":"timed out"}"#
    );
}

#[test]
fn production_hides_debug_and_credentials_never_reach_the_console() {
    let lines = logged("hosting-service", &[("NODE_ENV", "production")], || {
        debug!("hidden");
        info!(
            url = "https://u:MARKER@api.test/?token=MARKER",
            Authorization = "Bearer MARKER",
            "GET /p/MARKER"
        );
    });
    assert_eq!(
        lines,
        [(
            "info",
            r#"[hosting-service] GET /p/<redacted> {"url":"https://<redacted>@api.test/?token=<redacted>","Authorization":"<redacted>"}"#
                .to_owned()
        )]
    );
}

#[tokio::test]
async fn nothing_is_exported_without_urls() {
    let empty = [("GRAFANA_LOKI_URL", ""), ("GRAFANA_PROMETHEUS_TOKEN", "t")];
    let (telemetry, lines) = telemetry("hosting-service", &empty, NEVER);
    assert!(telemetry.recorder.is_none());
    assert!(telemetry.guard.loki.is_none() && telemetry.guard.metrics.is_none());
    telemetry.guard.shutdown().await;
    assert!(lines.lock().unwrap().is_empty());
}

#[tokio::test]
async fn loki_receives_sanitized_streams_and_each_error_once_more() {
    let sink = Sink::ok().await;
    let values = [
        ("GRAFANA_LOKI_URL", sink.url.as_str()),
        ("GRAFANA_LOKI_PATH", "/insert/loki/api/v1/push"),
        ("GRAFANA_LOKI_TOKEN", "secret-token"),
        ("GRAFANA_LOKI_USERNAME", "ignored"),
        ("GRAFANA_LOKI_PASSWORD", "ignored"),
    ];
    let (telemetry, lines) = telemetry("hosting-service", &values, NEVER);
    assert!(telemetry.recorder.is_none());
    let failure = Failure(None, "token=MARKER");
    with_default(telemetry.subscriber, || {
        info!(did = "did:plc:a", "[NotFound] 404 summary");
        error!(
            id = 1,
            error = &failure as &dyn std::error::Error,
            "Read failed"
        );
        error!(
            id = 2,
            error = &failure as &dyn std::error::Error,
            "Read failed"
        );
        info!(target: "moderation", "Loaded");
    });
    assert!(
        sink.take().is_empty(),
        "nothing is pushed before the interval or a full batch"
    );
    telemetry.guard.shutdown().await;

    let requests = sink.take();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/insert/loki/api/v1/push");
    assert_eq!(requests[0].headers["authorization"], "Bearer secret-token");
    assert_eq!(requests[0].headers["content-type"], "application/json");
    assert_eq!(requests[0].headers["content-encoding"], "gzip");
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(!body.to_string().contains("MARKER"));

    let streams = body["streams"].as_array().unwrap();
    let parsed = |stream: &Value| -> Vec<Value> {
        let values = stream["values"].as_array().unwrap();
        values
            .iter()
            .map(|value| {
                assert_eq!(value[0].as_str().unwrap().len(), 19, "nanoseconds");
                serde_json::from_str(value[1].as_str().unwrap()).unwrap()
            })
            .collect()
    };
    let instance = streams[0]["stream"]["instance"].as_str().unwrap();
    assert!(instance.starts_with("hosting-service-") && instance.len() > "hosting-service-".len());

    assert_eq!(streams.len(), 4);
    assert_eq!(
        streams[0]["stream"],
        json!({ "service": "hosting-service", "level": "info", "job": "hosting-service", "instance": instance })
    );
    let logs = parsed(&streams[0]);
    assert_eq!(logs.len(), 1);
    assert_eq!(
        logs[0],
        json!({
            "_msg": "[NotFound] 404 summary",
            "message": "[NotFound] 404 summary",
            "context": { "did": "did:plc:a" },
            "eventType": "NotFound",
        })
    );
    let errors = streams.iter().find(|s| s["stream"] == json!({
        "service": "hosting-service", "level": "error", "job": "hosting-service", "instance": instance
    })).unwrap();
    let errors = parsed(errors);
    assert_eq!(errors.len(), 2);
    assert_eq!(
        errors[1]["context"],
        json!({ "id": 2, "error": "token=<redacted>", "errorName": "Error" })
    );

    let aggregated = streams
        .iter()
        .find(|s| s["stream"]["type"] == "aggregated_error")
        .unwrap();
    assert_eq!(aggregated["stream"]["service"], "hosting-service");
    assert_eq!(aggregated["stream"]["level"], "error");
    assert_eq!(
        parsed(aggregated),
        [json!({
            "_msg": "Read failed",
            "message": "Read failed",
            "context": { "id": 1, "error": { "name": "Error", "message": "token=<redacted>" } },
            "count": 1,
        })]
    );
    let moderation = streams
        .iter()
        .find(|s| s["stream"]["service"] == "moderation")
        .unwrap();
    assert_eq!(moderation["stream"]["level"], "info");
    assert_eq!(
        parsed(moderation),
        [json!({ "_msg": "Loaded", "message": "Loaded" })]
    );
    assert_eq!(
        lines.lock().unwrap().len(),
        5,
        "the start line and four events"
    );
}

#[tokio::test]
async fn a_full_batch_is_pushed_before_the_interval() {
    let sink = Sink::ok().await;
    let (telemetry, _) = telemetry(
        "firehose-service",
        &[("GRAFANA_LOKI_URL", &sink.url)],
        NEVER,
    );
    with_default(telemetry.subscriber, || {
        for _ in 0..100 {
            info!("event");
        }
    });
    sink.wait_for(1).await;
    assert_eq!(sink.take()[0].path, "/loki/api/v1/push");
    telemetry.guard.shutdown().await;
    assert!(sink.take().is_empty());
}

#[tokio::test]
async fn a_rejected_push_is_reported_redacted_and_the_next_one_still_sent() {
    let sink = Sink::start(|request| match request {
        1 => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "bad password=MARKER".into(),
        ),
        _ => (StatusCode::NO_CONTENT, String::new()),
    })
    .await;
    let interval = Duration::from_millis(20);
    let (telemetry, lines) = telemetry(
        "firehose-service",
        &[("GRAFANA_LOKI_URL", &sink.url)],
        interval,
    );
    let guard = telemetry.guard;
    let log = tracing::Dispatch::new(telemetry.subscriber);
    tracing::dispatcher::with_default(&log, || info!("one"));
    sink.wait_for(1).await;
    tracing::dispatcher::with_default(&log, || info!("two"));
    guard.shutdown().await;

    let requests = sink.take();
    assert_eq!(requests.len(), 2);
    assert!(String::from_utf8_lossy(&requests[1].body).contains("two"));
    let lines = lines.lock().unwrap();
    let failures: Vec<_> = lines
        .iter()
        .filter(|(_, line)| line.contains("LokiExporter"))
        .collect();
    assert_eq!(
        failures,
        [&(
            "error",
            "[LokiExporter] Failed to send logs to Loki: Loki push failed: 500 - bad password=<redacted>".to_owned()
        )]
    );
}

#[tokio::test]
async fn lines_past_the_queue_bound_are_counted_and_large_queues_are_split() {
    let sink = Sink::ok().await;
    let (telemetry, lines) = telemetry(
        "firehose-service",
        &[("GRAFANA_LOKI_URL", &sink.url)],
        NEVER,
    );
    let text = "a".repeat(4000);
    // One thread and no await: the exporter cannot run until all are queued.
    with_default(telemetry.subscriber, || {
        for _ in 0..3_000 {
            info!(text, "event");
        }
    });
    // This checks every queued line, not the process exit deadline. Encoding 8 MiB in a
    // debug build can outlast the budget that deliberately drops remaining exports.
    let Exporter { task, stop } = telemetry.guard.loki.unwrap();
    drop(stop);
    timeout(Duration::from_secs(30), task)
        .await
        .unwrap()
        .unwrap();

    let requests = sink.take();
    let sent: usize = requests
        .iter()
        .map(|request| {
            assert!(request.body.len() < 1_200_000);
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            body["streams"][0]["values"].as_array().unwrap().len()
        })
        .sum();
    assert!(requests.len() > 1);
    let lines = lines.lock().unwrap();
    let (_, report) = lines
        .iter()
        .find(|(_, line)| line.contains("Queue full"))
        .unwrap();
    let dropped: usize = report
        .split_whitespace()
        .find_map(|word| word.parse().ok())
        .unwrap();
    assert!(dropped > 0);
    assert_eq!(sent + dropped, 3_000);
}

fn exported(request: &Received) -> HashMap<String, Data> {
    let request = ExportMetricsServiceRequest::decode(&*request.body).unwrap();
    let scopes = request
        .resource_metrics
        .into_iter()
        .flat_map(|resource| resource.scope_metrics);
    scopes
        .flat_map(|scope| scope.metrics)
        .map(|metric| (metric.name, metric.data.unwrap()))
        .collect()
}

fn single_value(data: &Data) -> f64 {
    let points = match data {
        Data::Sum(sum) => &sum.data_points,
        Data::Gauge(gauge) => &gauge.data_points,
        _ => panic!("not a number"),
    };
    assert_eq!(points.len(), 1);
    match points[0].value {
        Some(number_data_point::Value::AsDouble(value)) => value,
        _ => panic!("not a double"),
    }
}

#[tokio::test]
async fn metrics_are_exported_on_the_interval_and_once_more_at_shutdown() {
    let sink = Sink::ok().await;
    let values = [
        ("GRAFANA_PROMETHEUS_URL", sink.url.as_str()),
        ("GRAFANA_PROMETHEUS_USERNAME", "user"),
        ("GRAFANA_PROMETHEUS_PASSWORD", "pass"),
    ];
    let (telemetry, _) = telemetry("hosting-service", &values, Duration::from_millis(50));
    let recorder = telemetry.recorder.unwrap();
    let count = || {
        with_local_recorder(&recorder, || {
            counter!("hosting_not_found_total", "reason" => "other").increment(1)
        })
    };
    count();
    sink.wait_for(1).await;
    count();
    telemetry.guard.shutdown().await;

    let requests = sink.take();
    let first = &requests[0];
    assert_eq!(first.path, "/v1/metrics");
    assert_eq!(first.headers["content-type"], "application/x-protobuf");
    assert_eq!(first.headers["authorization"], "Basic dXNlcjpwYXNz");
    assert_eq!(
        single_value(&exported(first)["hosting_not_found_total"]),
        1.0
    );

    let last = exported(requests.last().unwrap());
    assert_eq!(single_value(&last["hosting_not_found_total"]), 2.0);
    assert_eq!(single_value(&last["service_instance_info"]), 1.0);
    assert!(single_value(&last["process_uptime_seconds"]) > 0.0);
    #[cfg(target_os = "linux")]
    assert!(last.contains_key("process_memory_bytes"));
}

#[tokio::test]
async fn an_overloaded_metrics_backend_is_retried() {
    let sink = Sink::start(|request| match request {
        1 => (StatusCode::SERVICE_UNAVAILABLE, "busy".into()),
        _ => (StatusCode::OK, String::new()),
    })
    .await;
    let values = [
        ("GRAFANA_PROMETHEUS_URL", sink.url.as_str()),
        ("GRAFANA_PROMETHEUS_ENCODING", "json"),
    ];
    let (telemetry, lines) = telemetry("hosting-service", &values, Duration::from_millis(20));
    sink.wait_for(2).await;
    telemetry.guard.shutdown().await;
    let requests = sink.take();
    assert_eq!(requests[0].headers["content-type"], "application/json");
    assert_eq!(requests[0].body, requests[1].body, "the same request again");
    assert_eq!(
        lines.lock().unwrap().len(),
        1,
        "a retry that succeeds is not reported"
    );
}

#[tokio::test]
async fn a_metrics_outage_is_reported_once_until_it_ends() {
    static REQUESTS: AtomicUsize = AtomicUsize::new(0);
    let sink = Sink::start(|request| {
        REQUESTS.store(request, Ordering::SeqCst);
        (StatusCode::UNAUTHORIZED, "no".into())
    })
    .await;
    let url = sink.url.clone();
    let (telemetry, lines) = telemetry(
        "hosting-service",
        &[("GRAFANA_PROMETHEUS_URL", &url)],
        Duration::from_millis(5),
    );
    sink.wait_for(4).await;
    telemetry.guard.shutdown().await;
    let lines = lines.lock().unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(
        lines[1].1,
        "[MetricsExporter] Failed to export metrics: 401 - no"
    );
}

/// Paused time jumps to the next timer whenever nothing else can run, so timeouts pass at once.
#[tokio::test(start_paused = true)]
async fn shutdown_is_bounded_when_backends_hang_or_are_gone() {
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hanging = format!("http://user:MARKER@{}", silent.local_addr().unwrap());
    let values = [
        ("GRAFANA_LOKI_URL", hanging.as_str()),
        ("GRAFANA_PROMETHEUS_URL", hanging.as_str()),
    ];
    let (telemetry, lines) = telemetry("hosting-service", &values, NEVER);
    with_default(telemetry.subscriber, || info!("last words"));
    let guard = telemetry.guard;
    let logs = guard.loki.as_ref().unwrap().task.abort_handle();
    let metrics = guard.metrics.as_ref().unwrap().task.abort_handle();
    let started = tokio::time::Instant::now();
    guard.shutdown().await;
    assert!(
        started.elapsed() <= EXPORTER_STOP_TIMEOUT,
        "{:?}",
        started.elapsed()
    );
    assert!(logs.is_finished() && metrics.is_finished());
    let lines = lines.lock().unwrap();
    assert!(!format!("{lines:?}").contains("MARKER"));
}

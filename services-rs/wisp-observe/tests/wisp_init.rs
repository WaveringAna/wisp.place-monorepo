//! `init` installs process-wide state, so it gets a process of its own. The crate name starts with
//! `wisp`, which marks its events as the services' own.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::Uri;
use tokio::net::TcpListener;

#[tokio::test]
async fn init_connects_the_global_macros_to_both_exporters() {
    let paths = Arc::new(Mutex::new(Vec::new()));
    let log = paths.clone();
    let app = Router::new().fallback(move |uri: Uri| {
        log.lock().unwrap().push(uri.path().to_owned());
        async {}
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });

    let env = HashMap::from([
        ("GRAFANA_LOKI_URL".to_owned(), url.clone()),
        ("GRAFANA_PROMETHEUS_URL".to_owned(), url),
    ]);
    let guard = wisp_observe::init(&env, "hosting-service");
    let started = tracing::Level::INFO <= tracing::level_filters::LevelFilter::current();
    assert!(started, "the subscriber is global");
    tracing::info!("started");
    tokio::spawn(async {
        metrics::counter!("hosting_not_found_total", "reason" => "other").increment(1)
    })
    .await
    .unwrap();

    let second = wisp_observe::init(&HashMap::new(), "hosting-service");
    second.shutdown().await;
    guard.shutdown().await;
    assert_eq!(*paths.lock().unwrap(), ["/loki/api/v1/push", "/v1/metrics"]);
}

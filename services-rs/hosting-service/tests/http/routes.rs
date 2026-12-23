//! Routing, checked against responses recorded from the TypeScript service.
//!
//! `../fixtures/record-routes.ts` sends the requests to the Bun service's own router over raw sockets, with
//! the stand-in sites `support::Sites` mirrors.
use crate::support::{ALICE, BOB, Sites, request, start};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Recorded {
    request: (String, String, String, Vec<String>),
    status: u16,
    headers: BTreeMap<String, String>,
    body: String,
    seen: Vec<Value>,
}

#[tokio::test]
async fn answers_as_the_typescript_service_did() {
    let recorded: Vec<Recorded> =
        serde_json::from_str(include_str!("../fixtures/routes.json")).unwrap();
    let running = start(Sites::default());
    let mut failures = Vec::new();
    for expected in recorded {
        let (method, target, host, extra) = &expected.request;
        let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
        let answer = request(running.address, method, target, Some(host), &extra).await;
        let seen = std::mem::take(&mut *running.router.backend().seen.lock().unwrap());

        let mut headers: BTreeMap<_, _> = answer.headers.iter().cloned().collect();
        headers.remove("date");
        headers.remove("connection");
        let got = (answer.status, &headers, answer.text(), &seen);
        let want = (
            expected.status,
            &expected.headers,
            &expected.body[..],
            &expected.seen,
        );
        if got != want {
            failures.push(format!(
                "{method} {host}{target}\n  got  {got:?}\n  want {want:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn a_host_that_is_not_one_is_refused() {
    let running = start(Sites::default());
    let hosts = [
        "user@alice.wisp.place",
        "alice.wisp.place/x",
        "bad host",
        "",
        "b\u{fc}cher.example",
    ];
    for host in hosts.map(Some).into_iter().chain([None]) {
        let answer = request(running.address, "GET", "/", host, &[]).await;
        assert_eq!(
            (answer.status, answer.text()),
            (400, "Invalid host"),
            "{host:?}"
        );
    }
}

#[tokio::test]
async fn health_fails_closed() {
    for (healthy, status) in [(true, 200), (false, 503)] {
        let running = start(Sites {
            healthy,
            ..Sites::default()
        });
        for path in ["/health", "/%68ealth"] {
            let answer = request(running.address, "GET", path, Some("wisp.place"), &[]).await;
            assert_eq!(answer.status, status);
            assert_eq!(answer.text(), r#"{"status":"probed"}"#);
        }
        // Probes would dilute the site latency.
        assert!(running.router.backend().seen.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn private_sites_get_the_url_and_the_path_apart() {
    let running = start(Sites::default());
    let host = Some("bright-brook-fox-1234.priv.wisp.place");
    let answer = request(running.address, "GET", "/docs/?k=secret", host, &[]).await;
    assert_eq!(
        answer.text(),
        "bright-brook-fox-1234 docs http://bright-brook-fox-1234.priv.wisp.place/docs/?k=secret"
    );
    let escape = request(running.address, "GET", "//evil.example/", host, &[]).await;
    assert_eq!((escape.status, escape.text()), (400, "Invalid path"));
}

#[tokio::test]
async fn only_a_custom_domain_subscribes() {
    let running = start(Sites::default());
    let path = "/xrpc/com.atproto.sync.subscribeRepos";
    let shared = format!("/{ALICE}/blog{path}");
    for (host, target, asked) in [
        ("blog.example.com", path, true),
        ("alice.wisp.place", path, false),
        ("0123456789abcdef.dns.wisp.place", path, false),
        ("pr-ab12cd3-alice.preview.wisp.place", path, false),
        ("blog--bunny.sites.wisp.place", path, false),
        ("sites.wisp.place", &shared, false),
    ] {
        let answer = request(running.address, "GET", target, Some(host), &[]).await;
        assert_eq!(answer.status, 200, "{host} serves the path as any other");
        let seen = std::mem::take(&mut *running.router.backend().seen.lock().unwrap());
        assert_eq!(seen[0][0] == "subscribe", asked, "{host}");
    }
}

#[tokio::test]
async fn a_taken_down_account_is_not_read() {
    let running = start(Sites::default());
    let path = format!("/{BOB}/boom/boom");
    let answer = request(running.address, "GET", &path, Some("sites.wisp.place"), &[]).await;
    assert_eq!(answer.status, 451);
    assert!(answer.text().contains("acceptable use policy"));
}

#[tokio::test]
async fn no_public_site_is_read_before_the_takedowns_are_known() {
    let running = start(Sites {
        takedowns_unknown: true,
        ..Sites::default()
    });
    let subscribe = "/xrpc/com.atproto.sync.subscribeRepos";
    let shared = format!("/{ALICE}/blog/");
    let taken_down = format!("/{BOB}/home/");
    for (host, target) in [
        ("blog.example.com", "/"),
        ("blog.example.com", subscribe),
        ("alice.wisp.place", "/"),
        ("0123456789abcdef.dns.wisp.place", "/"),
        ("pr-ab12cd3-alice.preview.wisp.place", "/"),
        ("blog--bunny.sites.wisp.place", "/"),
        ("sites.wisp.place", &shared),
        ("sites.wisp.place", &taken_down),
    ] {
        let answer = request(running.address, "GET", target, Some(host), &[]).await;
        assert_eq!(
            (answer.status, answer.text()),
            (503, "Site temporarily unavailable"),
            "{host}{target}"
        );
        assert_eq!(answer.header("cache-control"), Some("no-store"));
        assert_eq!(answer.header("retry-after"), Some("5"));
        let seen = std::mem::take(&mut *running.router.backend().seen.lock().unwrap());
        let read = |event: &Value| event[0] == "subscribe" || event[0] == "visit";
        assert!(!seen.iter().any(read), "{host}{target}: {seen:?}");
    }
    // Takedowns do not cover private sites, and liveness is not readiness.
    for (host, target) in [
        ("bright-brook-fox-1234.priv.wisp.place", "/"),
        ("wisp.place", "/live"),
    ] {
        let answer = request(running.address, "GET", target, Some(host), &[]).await;
        assert_eq!(answer.status, 200, "{host}{target}");
    }
}

#[tokio::test]
async fn a_panic_is_one_failed_request() {
    let running = start(Sites::default());
    let host = Some("alice.wisp.place");
    let answer = request(running.address, "GET", "/panic", host, &[]).await;
    assert_eq!(
        (answer.status, answer.text()),
        (500, "Internal Server Error")
    );
    assert_eq!(answer.header("access-control-allow-origin"), Some("*"));
    let after = request(running.address, "GET", "/ok", host, &[]).await;
    assert_eq!(after.status, 200);
}

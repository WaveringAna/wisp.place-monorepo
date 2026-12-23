use super::*;
use crate::test_server::{Body, Reply, Server};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio_util::sync::CancellationToken;

fn ips(answers: &[&str]) -> Vec<IpAddr> {
    answers.iter().map(|ip| ip.parse().unwrap()).collect()
}

/// A client whose DNS always gives `answers`, and how often it was asked.
fn client(answers: &[&str], allow_loopback: bool) -> (Client, Arc<AtomicUsize>) {
    wisp_runtime::init();
    let answers = ips(answers);
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let lookup: Lookup = Arc::new(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        let answers = answers.clone();
        Box::pin(async move { Ok(answers) })
    });
    (Client::with_lookup(lookup, allow_loopback).unwrap(), asked)
}

fn local() -> Opts {
    Opts {
        allow_localhost: true,
        ..Opts::default()
    }
}

async fn error(client: &Client, url: &str, opts: &Opts) -> FetchError {
    client.get(url, opts, None).await.unwrap_err()
}

#[tokio::test]
async fn refuses_destinations_without_asking_dns() {
    let (client, asked) = client(&["127.0.0.1"], true);
    for url in [
        "http://localhost/",
        "http://pds.localhost./",
        "http://127.0.0.1/",
        "http://2130706433/",
        "http://0x7f.1/",
        "http://[::1]/",
        "http://[::ffff:127.0.0.1]/",
        "http://[::ffff:1.1.1.1]/",
        "http://10.0.0.1/",
        "http://100.64.0.1/",
        "http://169.254.169.254/latest/meta-data",
        "http://192.168.1.1/",
        "http://[fd00::1]/",
        "http://[2002:7f00:1::]/",
        "https://metadata.google.internal/",
        "https://metadata.google.internal./",
    ] {
        let error = error(&client, url, &Opts::default()).await;
        assert!(matches!(error, FetchError::Blocked), "{url}: {error:?}");
    }
    for url in [
        "",
        "not a url",
        "file:///etc/passwd",
        "ftp://example.com/",
        "https://user@example.com/",
        "https://:secret@example.com/",
    ] {
        let error = error(&client, url, &Opts::default()).await;
        assert!(matches!(error, FetchError::InvalidUrl), "{url}: {error:?}");
        assert!(!format!("{error} {error:?}").contains("secret"));
    }
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn one_bad_dns_answer_refuses_the_name() {
    let server = Server::start(|_| Reply::new(200, "reached")).await;
    let url = format!("http://rebind.example:{}/", server.port);
    for answers in [
        &["127.0.0.1"][..],
        &["1.1.1.1", "127.0.0.1"],
        &["2606:4700::1111", "fd00::1"],
        &["::ffff:1.1.1.1"],
    ] {
        // Not even development mode opens loopback to an ordinary name.
        let (client, asked) = client(answers, true);
        let error = error(&client, &url, &local()).await;
        assert!(
            matches!(error, FetchError::Blocked),
            "{answers:?}: {error:?}"
        );
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }
    assert_eq!(server.connections(), 0);
}

#[tokio::test]
async fn failed_and_empty_lookups_are_dns_errors() {
    let (empty, _) = client(&[], false);
    let failing: Lookup =
        Arc::new(|_| Box::pin(async { Err(io::Error::other("resolver is down")) }));
    let failing = Client::with_lookup(failing, false).unwrap();
    for client in [empty, failing] {
        let error = error(&client, "https://pds.example/", &Opts::default()).await;
        assert!(matches!(error, FetchError::Dns(_)), "{error:?}");
        assert_eq!(error.code(), "dns");
    }
}

#[tokio::test]
async fn development_loopback_needs_the_gate_and_the_request() {
    let server = Server::start(|_| Reply::new(200, "hello")).await;
    let url = format!("http://pds.localhost:{}/path?q=1", server.port);
    let (open, asked) = client(&["127.0.0.1"], true);
    let (closed, _) = client(&["127.0.0.1"], false);
    assert!(matches!(
        error(&open, &url, &Opts::default()).await,
        FetchError::Blocked
    ));
    assert!(matches!(
        error(&closed, &url, &local()).await,
        FetchError::Blocked
    ));
    assert_eq!(server.connections(), 0);

    for _ in 0..3 {
        let response = open.get(&url, &local(), None).await.unwrap();
        assert_eq!((response.status, &response.body[..]), (200, &b"hello"[..]));
    }
    // One checked lookup, one socket, reused.
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(server.connections(), 1);
    let head = server.requests.lock().unwrap()[0].to_lowercase();
    assert!(head.starts_with("get /path?q=1 "));
    assert!(head.contains(&format!("host: pds.localhost:{}", server.port)));
    assert!(head.contains("user-agent: wisp-place hosting-service"));
    assert!(!head.contains("accept-encoding"));
}

#[tokio::test]
async fn follows_five_redirects_without_credentials() {
    let server = Server::start(|target| {
        let hop: usize = target[1..].parse().unwrap();
        if hop == 0 {
            Reply::new(200, "end")
        } else {
            Reply::redirect(&format!("/{}", hop - 1))
        }
    })
    .await;
    let (client, _) = client(&[], true);
    let mut opts = local();
    for name in [
        header::AUTHORIZATION,
        header::COOKIE,
        header::PROXY_AUTHORIZATION,
        header::HOST,
        header::ACCEPT,
    ] {
        opts.headers.insert(name, HeaderValue::from_static("mine"));
    }
    let url = |hops: usize| format!("{}/{hops}", server.origin);
    let response = client.get(&url(5), &opts, None).await.unwrap();
    assert_eq!(&response.body[..], b"end");
    let heads = server.requests.lock().unwrap().clone();
    assert_eq!(heads.len(), 6);
    for (hop, head) in heads.iter().enumerate() {
        let head = head.to_lowercase();
        assert_eq!(head.contains("authorization: mine"), hop == 0);
        assert_eq!(head.contains("cookie: mine"), hop == 0);
        assert!(head.contains("accept: mine"));
        assert!(!head.contains("host: mine"));
    }

    assert!(matches!(
        error(&client, &url(6), &opts).await,
        FetchError::Redirect
    ));
    opts.follow_redirects = false;
    assert!(matches!(
        error(&client, &url(1), &opts).await,
        FetchError::Redirect
    ));
}

#[tokio::test]
async fn checks_where_a_redirect_leads() {
    let server = Server::start(|target| match target {
        "/none" => Reply::new(302, "stay"),
        target => Reply::redirect(&target[1..]),
    })
    .await;
    let (client, _) = client(&["10.0.0.1"], true);
    for (to, code) in [
        ("http://10.0.0.1/", "blocked_destination"),
        ("http://private.example/", "blocked_destination"),
        ("https://user:password@example.com/", "invalid_url"),
        ("ftp://example.com/", "invalid_url"),
        ("http://[broken/", "redirect"),
    ] {
        let error = error(&client, &format!("{}/{to}", server.origin), &local()).await;
        assert_eq!(error.code(), code, "{to}");
    }
    let url = format!("{}/none", server.origin);
    assert_eq!(client.get(&url, &local(), None).await.unwrap().status, 302);
}

#[tokio::test]
async fn bounds_declared_and_streamed_bodies() {
    const LIMIT: usize = 64 * 1024;
    let server = Server::start(|target| {
        let (kind, size) = target[1..].split_once('/').unwrap();
        let body = vec![b'x'; size.parse().unwrap()];
        Reply::with_body(
            200,
            match kind {
                "sized" => Body::Sized(body),
                _ => Body::Chunked(body),
            },
        )
    })
    .await;
    let (client, _) = client(&[], true);
    let opts = Opts {
        max_size: Some(LIMIT),
        ..local()
    };
    for kind in ["sized", "chunked"] {
        for (size, fits) in [(0, true), (1, true), (LIMIT, true), (LIMIT + 1, false)] {
            let url = format!("{}/{kind}/{size}", server.origin);
            match client.get(&url, &opts, None).await {
                Ok(response) => assert!(fits && response.body.len() == size, "{url}"),
                Err(FetchError::TooLarge { limit: LIMIT }) => assert!(!fits, "{url}"),
                Err(error) => panic!("{url}: {error:?}"),
            }
        }
    }
}

#[tokio::test]
async fn charges_the_shared_budget_once() {
    let server = Server::start(|_| Reply::with_body(200, Body::Chunked(vec![b'1'; 600]))).await;
    let (client, _) = client(&[], true);
    let res = Resources::new(None, Some(1_000), None);
    client
        .get(&server.origin, &local(), Some(&res))
        .await
        .unwrap();
    assert_eq!(res.consumed(), 600);
    let error = client.get(&server.origin, &local(), Some(&res)).await;
    assert!(matches!(
        error,
        Err(FetchError::Aborted(Aborted::TransferBudget {
            max: 1_000,
            consumed: 600,
            ..
        }))
    ));
    // Everything that shares the budget is over, before it connects.
    let requests = server.targets().len();
    let error = client.get(&server.origin, &local(), Some(&res)).await;
    assert!(matches!(error, Err(FetchError::Aborted(_))));
    assert_eq!(server.targets().len(), requests);
}

#[tokio::test]
async fn the_timeout_covers_the_body() {
    let server = Server::start(|_| Reply::with_body(200, Body::Stalled(b"part".to_vec()))).await;
    let (client, _) = client(&[], true);
    let opts = Opts {
        timeout: Duration::from_millis(100),
        ..local()
    };
    let started = Instant::now();
    let error = error(&client, &server.origin, &opts).await;
    assert!(matches!(error, FetchError::Timeout), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn cancellation_ends_a_stalled_body() {
    let server = Server::start(|_| Reply::with_body(200, Body::Stalled(b"part".to_vec()))).await;
    let (client, _) = client(&[], true);
    let cancel = CancellationToken::new();
    let res = Resources::new(None, None, Some(&cancel));
    let mut response = client
        .open(&server.origin, &local(), Some(&res))
        .await
        .unwrap();
    assert_eq!(response.chunk().await.unwrap().unwrap(), "part");
    let (rest, ()) = tokio::join!(response.chunk(), async {
        tokio::task::yield_now().await;
        cancel.cancel();
    });
    assert!(matches!(rest, Err(FetchError::Aborted(Aborted::Cancelled))));
}

#[tokio::test]
async fn broken_connections_are_transport_errors() {
    let server = Server::start(|_| Reply::with_body(200, Body::Truncated(b"part".to_vec()))).await;
    let (client, _) = client(&[], true);
    let truncated = error(&client, &server.origin, &local()).await;
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let refused = error(&client, &format!("http://{closed}/secret"), &local()).await;
    for error in [truncated, refused] {
        assert!(matches!(error, FetchError::Transport(_)), "{error:?}");
        assert!(!format!("{error} {error:?}").contains("secret"));
    }
}

#[tokio::test]
async fn json_wants_success_and_get_does_not() {
    let server = Server::start(|target| match target {
        "/seconds" => Reply::json(429, json!({"error": "slow"})).header("Retry-After", "7"),
        "/date" => Reply::new(503, "").header("Retry-After", "Wed, 21 Oct 2015 07:28:00 GMT"),
        "/large" => Reply::new(200, format!("\"{}\"", "x".repeat(MAX_JSON_SIZE))),
        "/html" => Reply::new(200, "<html>"),
        _ => Reply::json(200, json!({"ok": true})),
    })
    .await;
    let (client, _) = client(&[], true);
    let json = async |path: &str| {
        let url = format!("{}{path}", server.origin);
        client.json::<Value>(&url, &local(), None).await
    };
    assert_eq!(json("/").await.unwrap(), json!({"ok": true}));
    let limited = json("/seconds").await.unwrap_err();
    assert_eq!(limited.status(), Some(429));
    assert_eq!(limited.to_string(), "HTTP 429: Too Many Requests");
    let after = |error| match error {
        Err(FetchError::Http(error)) => error.retry_after,
        _ => None,
    };
    assert_eq!(after(Err(limited)), Some(Duration::from_secs(7)));
    assert_eq!(after(json("/date").await), Some(Duration::ZERO));
    assert_eq!(
        json("/large").await.unwrap_err().code(),
        "response_too_large"
    );
    assert_eq!(json("/html").await.unwrap_err().code(), "json");

    let url = format!("{}/seconds", server.origin);
    let response = client.get(&url, &local(), None).await.unwrap();
    assert_eq!(response.status, 429);
    assert_eq!(&response.body[..], br#"{"error":"slow"}"#);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn parses_what_javascript_would() {
    let parse = |bytes: &[u8]| parse_json::<Value>(bytes).ok();
    assert_eq!(parse(b"\xef\xbb\xbf {\"a\": 1}\n"), Some(json!({"a": 1})));
    assert_eq!(parse(b"\"\xff\""), Some(json!("\u{fffd}")));
    assert_eq!(parse(b"{} x"), None);
    assert_eq!(parse(b""), None);
    assert_eq!(json_depth(r#"{"a[\"[": [[]], "b": "\\"}"#), 3);

    // On a worker thread, whose stack is smaller than the main one.
    let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
    let parsed = tokio::spawn(async move {
        [MAX_JSON_DEPTH, MAX_JSON_DEPTH + 1]
            .map(|depth| parse_json::<Value>(nested(depth).as_bytes()).is_ok())
    });
    assert_eq!(parsed.await.unwrap(), [true, false]);
}

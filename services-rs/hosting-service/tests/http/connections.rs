//! Keep-alive, draining and clients that go away.
use crate::support::{Sites, request, start};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout};

const SECOND: Duration = Duration::from_secs(1);

async fn send(stream: &mut TcpStream, path: &str) {
    let head = format!("GET {path} HTTP/1.1\r\nHost: alice.wisp.place\r\n\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
}

async fn read_some(stream: &mut TcpStream) -> String {
    let mut buffer = vec![0; 4096];
    let read = timeout(SECOND, stream.read(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    String::from_utf8_lossy(&buffer[..read]).into_owned()
}

#[tokio::test]
async fn one_connection_serves_many_requests() {
    let running = start(Sites::default());
    let mut stream = TcpStream::connect(running.address).await.unwrap();
    for _ in 0..3 {
        send(&mut stream, "/a").await;
        assert!(read_some(&mut stream).await.starts_with("HTTP/1.1 200"));
    }
}

#[tokio::test]
async fn stopping_finishes_what_is_in_flight() {
    let running = start(Sites::default());
    let mut idle = TcpStream::connect(running.address).await.unwrap();
    send(&mut idle, "/a").await;
    read_some(&mut idle).await;
    let slow = tokio::spawn(async move {
        request(
            running.address,
            "GET",
            "/slow",
            Some("alice.wisp.place"),
            &[],
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    running.stop.cancel();
    let connections = running.serving.await.unwrap();
    assert!(TcpStream::connect(running.address).await.is_err());
    assert!(!connections.drain(5 * SECOND).await);
    assert_eq!(slow.await.unwrap().status, 200);
    assert_eq!(
        idle.read(&mut [0; 16]).await.unwrap(),
        0,
        "an idle connection is closed"
    );
}

#[tokio::test]
async fn a_request_past_the_grace_period_is_cut_off() {
    let running = start(Sites::default());
    let mut stuck = TcpStream::connect(running.address).await.unwrap();
    send(&mut stuck, "/never").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    running.stop.cancel();
    let started = Instant::now();
    assert!(running.serving.await.unwrap().drain(SECOND / 5).await);
    assert!(started.elapsed() < SECOND);
    let end = timeout(SECOND, stuck.read(&mut [0; 16])).await.unwrap();
    assert!(matches!(end, Ok(0) | Err(_)));
}

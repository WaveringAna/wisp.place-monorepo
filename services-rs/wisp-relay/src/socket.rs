//! The websocket under a subscription.

use std::{collections::VecDeque, sync::Mutex, time::Duration};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::TcpStream,
    sync::Notify,
    time::{Instant, timeout, timeout_at},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use crate::{
    frame, progress,
    seek::{self, Position},
};

/// The protocol allows 5 MB; the rest is room for relays that do not care.
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
/// Queued bytes past which the reader lets the consumer run before reading on.
const YIELD_BYTES: usize = 1024 * 1024;
/// Frames a probe reads to find enough usable times.
const MAX_PROBE_FRAMES: usize = 64;

#[derive(Clone, Copy, Debug)]
pub struct SocketLimits {
    /// Reconnect after this long without a message. `None` means silence is
    /// normal, as from a quiet local PDS: liveness is then ping and pong, and
    /// a pong never counts as a message.
    pub max_silence: Option<Duration>,
    pub ping_interval: Duration,
    pub pong_timeout: Duration,
    pub open_timeout: Duration,
    pub max_queued_bytes: usize,
}

impl Default for SocketLimits {
    fn default() -> Self {
        Self {
            max_silence: Some(Duration::from_secs(15)),
            ping_interval: Duration::from_secs(5),
            pong_timeout: Duration::from_secs(5),
            open_timeout: Duration::from_secs(60),
            max_queued_bytes: 16 * 1024 * 1024,
        }
    }
}

pub struct Socket(WebSocketStream<MaybeTlsStream<TcpStream>>);

#[derive(Debug, PartialEq, Eq)]
pub enum End {
    /// The consumer fell too far behind. What is queued is still in order.
    Overflow,
    Closed(String),
}

impl Socket {
    pub async fn open(service: &str, cursor: Option<u64>) -> Result<Self> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_MESSAGE_BYTES));
        let url = subscribe_url(service, cursor);
        let (stream, _) = connect_async_with_config(url, Some(config), false)
            .await
            .context("WebSocket error")?;
        Ok(Self(stream))
    }

    /// Queue binary messages until the connection ends.
    pub async fn receive(mut self, queue: &FrameQueue, limits: &SocketLimits) -> End {
        let patience = limits.max_silence.unwrap_or(limits.ping_interval);
        let mut deadline = Instant::now() + patience;
        let mut pinged: Option<Bytes> = None;
        loop {
            let message = match timeout_at(deadline, self.0.next()).await {
                Ok(Some(Ok(message))) => message,
                Ok(Some(Err(error))) => return End::Closed(format!("Connection lost: {error}")),
                Ok(None) => return End::Closed("Connection closed".into()),
                Err(_) if limits.max_silence.is_some() => {
                    return End::Closed(format!("No messages for {}s", patience.as_secs_f64()));
                }
                Err(_) if pinged.is_some() => return End::Closed("No pong".into()),
                Err(_) => {
                    let nonce = Bytes::from(rand::random::<[u8; 16]>().to_vec());
                    let ping = self.0.send(Message::Ping(nonce.clone()));
                    if !matches!(timeout(limits.pong_timeout, ping).await, Ok(Ok(()))) {
                        return End::Closed("Ping failed".into());
                    }
                    pinged = Some(nonce);
                    deadline = Instant::now() + limits.pong_timeout;
                    continue;
                }
            };
            match message {
                Message::Binary(frame) => {
                    if !queue.push(frame, limits.max_queued_bytes) {
                        return End::Overflow;
                    }
                    if limits.max_silence.is_some() {
                        deadline = Instant::now() + patience;
                    }
                    if queue.bytes() > YIELD_BYTES {
                        tokio::task::yield_now().await;
                    }
                }
                Message::Pong(nonce) if pinged.as_ref() == Some(&nonce) => {
                    pinged = None;
                    deadline = Instant::now() + limits.ping_interval;
                }
                Message::Close(_) => return End::Closed("Connection closed".into()),
                _ => {}
            }
        }
    }
}

/// Received frames the consumer has not taken yet.
#[derive(Default)]
pub struct FrameQueue {
    state: Mutex<Queued>,
    changed: Notify,
}

#[derive(Default)]
struct Queued {
    frames: VecDeque<Bytes>,
    bytes: usize,
    closed: bool,
}

impl FrameQueue {
    /// False when the frame does not fit. One frame always fits an empty queue.
    fn push(&self, frame: Bytes, max_bytes: usize) -> bool {
        let mut state = self.state.lock().unwrap();
        if !state.frames.is_empty() && state.bytes + frame.len() > max_bytes {
            return false;
        }
        state.bytes += frame.len();
        state.frames.push_back(frame);
        self.changed.notify_one();
        true
    }

    fn bytes(&self) -> usize {
        self.state.lock().unwrap().bytes
    }

    pub fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.changed.notify_one();
    }

    /// The next frame, or `None` once the queue is closed and empty.
    pub async fn pop(&self) -> Option<Bytes> {
        loop {
            {
                let mut state = self.state.lock().unwrap();
                if let Some(frame) = state.frames.pop_front() {
                    state.bytes -= frame.len();
                    return Some(frame);
                }
                if state.closed {
                    return None;
                }
            }
            self.changed.notified().await;
        }
    }
}

fn subscribe_url(service: &str, cursor: Option<u64>) -> String {
    let base = service.strip_suffix('/').unwrap_or(service);
    let query = cursor.map(|seq| format!("?cursor={seq}"));
    format!(
        "{base}/xrpc/com.atproto.sync.subscribeRepos{}",
        query.unwrap_or_default()
    )
}

/// Where a relay stands after `cursor`, or at the live head without one. Frames
/// such as `#info` are skipped, as are repeated sequences.
pub async fn probe(service: &str, cursor: Option<u64>, limit: Duration) -> Result<Position> {
    let sample = async {
        let mut socket = Socket::open(service, cursor).await?;
        let (mut first, mut newest): (Option<u64>, Option<u64>) = (None, None);
        let mut stamps = Vec::with_capacity(seek::STAMPS);
        let mut frames = 0;
        while let Some(message) = socket.0.next().await {
            let Message::Binary(bytes) = message? else {
                continue;
            };
            frames += 1;
            ensure!(
                frames <= MAX_PROBE_FRAMES,
                "Relay probe found too few usable event times"
            );
            let body = frame::decode(&bytes)?.body;
            let Some(seq) = body.seq().filter(|seq| {
                crate::cursor::is_valid_seq(*seq) && newest.is_none_or(|newest| *seq > newest)
            }) else {
                continue;
            };
            newest = Some(seq);
            let first = *first.get_or_insert(seq);
            let now = progress::now_ms();
            stamps.extend(
                body.time()
                    .and_then(|time| progress::trusted_time(time, now)),
            );
            if let Some(time_ms) = seek::arrival_time(stamps.iter().copied()) {
                return Ok(Position {
                    seq: first,
                    time_ms,
                });
            }
        }
        anyhow::bail!("Relay probe closed before enough events")
    };
    timeout(limit, sample)
        .await
        .with_context(|| format!("Relay probe timed out after {}ms", limit.as_millis()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{fixture, progress::iso_time, test_relay::TestRelay};

    const LIMIT: Duration = Duration::from_secs(10);

    fn stamped(seq: u64, time_ms: i64) -> Vec<u8> {
        fixture::identity_at(seq, &iso_time(time_ms).unwrap())
    }

    #[tokio::test]
    async fn a_probe_samples_distinct_events_with_usable_times() {
        let future = progress::now_ms() + 3_600_000;
        let relay = TestRelay::new([
            (10, stamped(10, future)),
            (11, fixture::identity_at(11, "garbage")),
            (12, stamped(12, 0)),
            // Delivered again, which must not count as another event.
            (13, stamped(12, 9_000)),
        ])
        .await;
        for seq in 14..=19 {
            relay.push(seq, stamped(seq, seq as i64 * 100));
        }
        let error = probe(&relay.url, Some(9), Duration::from_millis(300)).await;
        assert!(error.unwrap_err().to_string().contains("timed out"));

        relay.push(20, stamped(20, 2_000));
        let position = probe(&relay.url, Some(9), LIMIT).await.unwrap();
        assert_eq!(
            position,
            Position {
                seq: 10,
                time_ms: 1_900
            }
        );
    }

    #[tokio::test]
    async fn a_probe_reads_a_bounded_number_of_frames() {
        let future = progress::now_ms() + 3_600_000;
        let log = (1..=MAX_PROBE_FRAMES as u64 + 1).map(|seq| (seq, stamped(seq, future)));
        let relay = TestRelay::new(log).await;
        let error = probe(&relay.url, Some(0), LIMIT).await.unwrap_err();
        assert!(error.to_string().contains("too few usable"), "{error}");
    }

    #[test]
    fn builds_the_subscription_url() {
        assert_eq!(
            subscribe_url("wss://relay.example/", Some(42)),
            "wss://relay.example/xrpc/com.atproto.sync.subscribeRepos?cursor=42"
        );
        assert_eq!(
            subscribe_url("ws://localhost:3300", None),
            "ws://localhost:3300/xrpc/com.atproto.sync.subscribeRepos"
        );
    }

    #[tokio::test]
    async fn the_queue_is_bounded_by_bytes_but_takes_any_single_frame() {
        let queue = FrameQueue::default();
        assert!(queue.push(Bytes::from_static(&[0; 100]), 10));
        assert!(!queue.push(Bytes::from_static(&[1]), 10));
        assert_eq!(queue.pop().await.unwrap().len(), 100);
        assert!(queue.push(Bytes::from_static(&[2; 6]), 10));
        assert!(queue.push(Bytes::from_static(&[3; 4]), 10));
        assert_eq!(queue.bytes(), 10);
        queue.close();
        assert_eq!(queue.pop().await.unwrap()[0], 2);
        assert_eq!(queue.pop().await.unwrap()[0], 3);
        assert_eq!(queue.pop().await, None);
    }
}

//! A relay that replays a scripted log over real websockets.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{ErrorResponse, Request, Response},
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Manner {
    Working,
    /// Hangs up right after the handshake.
    HangsUp,
    /// Completes the handshake, then neither reads nor writes.
    Deaf,
}

#[derive(Clone)]
pub struct TestRelay {
    pub url: String,
    script: Arc<Mutex<Script>>,
    changed: watch::Sender<()>,
}

struct Script {
    log: BTreeMap<u64, Vec<u8>>,
    manner: Manner,
    /// Where a subscription without a cursor starts.
    live_after: u64,
    cursors: Vec<Option<u64>>,
    open: usize,
}

impl TestRelay {
    pub async fn new(log: impl IntoIterator<Item = (u64, Vec<u8>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = Self {
            url: format!("ws://{}", listener.local_addr().unwrap()),
            script: Arc::new(Mutex::new(Script {
                log: log.into_iter().collect(),
                manner: Manner::Working,
                live_after: 0,
                cursors: vec![],
                open: 0,
            })),
            changed: watch::Sender::new(()),
        };
        let serving = relay.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let relay = serving.clone();
                tokio::spawn(async move { relay.serve(stream).await });
            }
        });
        relay
    }

    fn script(&self) -> std::sync::MutexGuard<'_, Script> {
        self.script.lock().unwrap()
    }

    pub fn push(&self, seq: u64, frame: Vec<u8>) {
        self.script().log.insert(seq, frame);
        self.changed.send_replace(());
    }

    pub fn behave(&self, manner: Manner) {
        self.script().manner = manner;
        self.changed.send_replace(());
    }

    pub fn live_after(&self, seq: u64) {
        self.script().live_after = seq;
    }

    /// The cursor of every subscription so far.
    pub fn cursors(&self) -> Vec<Option<u64>> {
        self.script().cursors.clone()
    }

    pub fn open(&self) -> usize {
        self.script().open
    }

    #[allow(clippy::result_large_err)]
    async fn serve(self, stream: TcpStream) {
        let mut cursor = None;
        let read_cursor = |request: &Request, response: Response| -> Result<_, ErrorResponse> {
            let query = request.uri().query().unwrap_or_default();
            cursor = query
                .strip_prefix("cursor=")
                .map(|seq| seq.parse().unwrap());
            Ok(response)
        };
        let Ok(mut socket) = accept_hdr_async(stream, read_cursor).await else {
            return;
        };
        let mut position = {
            let mut script = self.script();
            script.cursors.push(cursor);
            script.open += 1;
            cursor.unwrap_or(script.live_after)
        };
        let _open = Closing(&self);
        let mut changed = self.changed.subscribe();
        loop {
            let manner = self.script().manner;
            match manner {
                Manner::Working => {}
                Manner::HangsUp => {
                    let _ = socket.close(None).await;
                    return;
                }
                Manner::Deaf => {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    return;
                }
            }
            let next = {
                let script = self.script();
                let mut rest = script.log.range(position + 1..);
                rest.next().map(|(seq, frame)| (*seq, frame.clone()))
            };
            if let Some((seq, frame)) = next {
                position = seq;
                if socket.send(Message::binary(frame)).await.is_err() {
                    return;
                }
                continue;
            }
            tokio::select! {
                _ = changed.changed() => {}
                // Reading also answers pings.
                message = socket.next() => if !matches!(message, Some(Ok(_))) { return },
            }
        }
    }
}

struct Closing<'a>(&'a TestRelay);

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        self.0.script().open -= 1;
    }
}

/// Wait until something becomes true, or fail loudly.
pub async fn until(what: &str, mut check: impl FnMut() -> bool) {
    for _ in 0..1_500 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting: {what}");
}

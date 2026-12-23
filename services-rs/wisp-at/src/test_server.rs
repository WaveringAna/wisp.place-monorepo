//! A tiny HTTP/1.1 server on loopback that can also misbehave.
use crate::At;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use wisp_runtime::Env;

pub const DID: &str = "did:plc:abcdefghijklmnopqrstuvwx";

pub enum Body {
    Sized(Vec<u8>),
    /// Without a declared length, in several pieces.
    Chunked(Vec<u8>),
    /// Declares one byte more than it sends, then closes.
    Truncated(Vec<u8>),
    /// Declares one byte more than it sends, then waits for the client.
    Stalled(Vec<u8>),
}

pub struct Reply {
    status: u16,
    headers: String,
    body: Body,
}

impl Reply {
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self::with_body(status, Body::Sized(body.into()))
    }

    pub fn with_body(status: u16, body: Body) -> Self {
        Self {
            status,
            headers: String::new(),
            body,
        }
    }

    pub fn json(status: u16, body: serde_json::Value) -> Self {
        Self::new(status, body.to_string())
    }

    pub fn redirect(to: &str) -> Self {
        Self::new(302, "moved").header("Location", to)
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push_str(&format!("{name}: {value}\r\n"));
        self
    }
}

pub struct Server {
    pub origin: String,
    pub port: u16,
    pub connections: Arc<AtomicUsize>,
    /// Request heads, in order of arrival.
    pub requests: Arc<Mutex<Vec<String>>>,
    accepting: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.accepting.abort();
    }
}

impl Server {
    /// `respond` gets the request target, path and query.
    pub async fn start(respond: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (count, log) = (connections.clone(), requests.clone());
        let respond = Arc::new(respond);
        let accepting = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let (log, respond) = (log.clone(), respond.clone());
                tokio::spawn(async move {
                    let _ = serve(stream, &log, &*respond).await;
                });
            }
        });
        Self {
            origin: format!("http://127.0.0.1:{port}"),
            port,
            connections,
            requests,
            accepting,
        }
    }

    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// Request targets, in order of arrival.
    pub fn targets(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        let target = |head: &String| head.split(' ').nth(1).unwrap().to_owned();
        requests.iter().map(target).collect()
    }

    /// An [`At`] in development mode that uses this server as its PLC
    /// directory (`/plc`) and handle resolver (`/resolve`).
    pub fn at(&self) -> At {
        wisp_runtime::init();
        let env = Env::from([
            (
                "WISP_PLC_DIRECTORY_URL".into(),
                format!("{}/plc/", self.origin),
            ),
            (
                "WISP_HANDLE_RESOLVER_URL".into(),
                format!("{}/resolve", self.origin),
            ),
        ]);
        At::build(&env, true, None).unwrap()
    }
}

async fn serve(
    mut stream: TcpStream,
    log: &Mutex<Vec<String>>,
    respond: &(dyn Fn(&str) -> Reply + Send + Sync),
) -> std::io::Result<()> {
    let mut buffered = Vec::new();
    loop {
        let end = loop {
            if let Some(at) = buffered.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                break at + 4;
            }
            if stream.read_buf(&mut buffered).await? == 0 {
                return Ok(());
            }
        };
        let head = String::from_utf8(buffered.drain(..end).collect()).unwrap();
        let reply = respond(head.split(' ').nth(1).unwrap());
        log.lock().unwrap().push(head);
        let mut head = format!("HTTP/1.1 {} Whatever\r\n{}", reply.status, reply.headers);
        match reply.body {
            Body::Sized(body) => {
                head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
                stream.write_all(head.as_bytes()).await?;
                stream.write_all(&body).await?;
            }
            Body::Chunked(body) => {
                head.push_str("Transfer-Encoding: chunked\r\n\r\n");
                stream.write_all(head.as_bytes()).await?;
                for piece in body.chunks(8 * 1024) {
                    let size = format!("{:x}\r\n", piece.len());
                    stream.write_all(size.as_bytes()).await?;
                    stream.write_all(piece).await?;
                    stream.write_all(b"\r\n").await?;
                }
                stream.write_all(b"0\r\n\r\n").await?;
            }
            Body::Truncated(body) => {
                head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len() + 1));
                stream.write_all(head.as_bytes()).await?;
                stream.write_all(&body).await?;
                return Ok(());
            }
            Body::Stalled(body) => {
                head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len() + 1));
                stream.write_all(head.as_bytes()).await?;
                stream.write_all(&body).await?;
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        }
    }
}

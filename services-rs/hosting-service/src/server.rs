//! The HTTP listener: accepting, timing out and draining connections.
use crate::router::{Backend, Router};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use std::convert::Infallible;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::time::{Sleep, sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

const BACKLOG: u32 = 1024;
/// Longer than the two minutes Caddy keeps an idle upstream connection, so the proxy closes first
/// and never sends a request into a connection this side is closing.
const IDLE_CONNECTION: Duration = Duration::from_secs(150);
/// A client that takes nothing for this long gives back its connection and the file behind it.
const STALLED_WRITE: Duration = Duration::from_secs(60);
/// Bounds a request head, and the response bytes a connection holds.
const CONNECTION_BUFFER: usize = 64 * 1024;
/// Out of descriptors or memory: wait for connections to end rather than spin.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// Listen on every address, IPv4 included; hosts without IPv6 fall back to IPv4 alone.
pub fn listen(port: u16) -> io::Result<TcpListener> {
    let on = |address: SocketAddr| {
        let socket = if address.is_ipv6() {
            TcpSocket::new_v6()?
        } else {
            TcpSocket::new_v4()?
        };
        socket.set_reuseaddr(true)?;
        socket.bind(address)?;
        socket.listen(BACKLOG)
    };
    match on((Ipv6Addr::UNSPECIFIED, port).into()) {
        Err(error) if error.kind() != io::ErrorKind::AddrInUse => {
            on((Ipv4Addr::UNSPECIFIED, port).into())
        }
        listener => listener,
    }
}

/// Connections accepted so far, to drain once the listener has stopped.
pub struct Connections {
    tasks: TaskTracker,
    force: CancellationToken,
}

impl Connections {
    /// Let requests in flight finish for `grace`, then close what is left. Whether that was needed.
    pub async fn drain(self, grace: Duration) -> bool {
        self.tasks.close();
        let forced = timeout(grace, self.tasks.wait()).await.is_err();
        self.force.cancel();
        forced
    }
}

/// Accept and serve connections until `stop`.
pub async fn serve<B: Backend>(
    listener: TcpListener,
    router: Arc<Router<B>>,
    stop: CancellationToken,
) -> Connections {
    let connections = Connections {
        tasks: TaskTracker::new(),
        force: CancellationToken::new(),
    };
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(IDLE_CONNECTION)
        .max_buf_size(CONNECTION_BUFFER);

    while let Some(accepted) = stop.run_until_cancelled(listener.accept()).await {
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(error) => {
                if !is_connection_error(&error) {
                    tracing::warn!(errorKind = %error.kind(), "Accepting a connection failed");
                    sleep(ACCEPT_RETRY).await;
                }
                continue;
            }
        };
        // Small responses go out at once.
        let _ = stream.set_nodelay(true);
        let router = router.clone();
        let service = service_fn(move |request: http::Request<hyper::body::Incoming>| {
            let router = router.clone();
            async move { Ok::<_, Infallible>(router.handle(&request.into_parts().0).await) }
        });
        let connection = http
            .serve_connection(TokioIo::new(Unstalled::new(stream)), service)
            .with_upgrades();
        // Every poll of a connection checks its token, so give each its own lock.
        let (stop, force) = (stop.child_token(), connections.force.clone());
        connections.tasks.spawn(async move {
            tokio::pin!(connection);
            // An error here is the client's: a reset, a bad request head or a stalled download.
            tokio::select! {
                _ = connection.as_mut() => return,
                () = stop.cancelled() => connection.as_mut().graceful_shutdown(),
            }
            let _ = force.run_until_cancelled(connection).await;
        });
    }
    connections
}

fn is_connection_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

/// A connection that fails once its peer has taken nothing of a pending write for too long.
struct Unstalled {
    stream: TcpStream,
    /// Runs only while a write is pending.
    stall: Option<Pin<Box<Sleep>>>,
}

impl Unstalled {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            stall: None,
        }
    }

    fn watch(
        &mut self,
        cx: &mut Context<'_>,
        written: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        if written.is_ready() {
            self.stall = None;
            return written;
        }
        let stall = self
            .stall
            .get_or_insert_with(|| Box::pin(sleep(STALLED_WRITE)));
        ready!(stall.as_mut().poll(cx));
        Poll::Ready(Err(io::ErrorKind::TimedOut.into()))
    }
}

impl AsyncRead for Unstalled {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buffer)
    }
}

impl AsyncWrite for Unstalled {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write(cx, bytes);
        self.watch(cx, written)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        parts: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write_vectored(cx, parts);
        self.watch(cx, written)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

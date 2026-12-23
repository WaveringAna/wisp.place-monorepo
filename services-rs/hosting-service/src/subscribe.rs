//! `com.atproto.sync.subscribeRepos` for at-sdp sites.
//!
//! Such a site is its own did:web PDS and pre-signs its firehose frames into `xrpc/_sdp/events/`. A
//! relay only indexes a repo by dialling the PDS host, so wisp answers the upgrade on the site's own
//! hostname and forwards those frames as they are, by the cursor table of at-sdp's bridge.
use crate::env::bounded_integer;
use crate::event_log::{EventLog, Frame, parse_cursor};
use crate::router::{SUBSCRIBE_REPOS_PATH, json};
use crate::ws::{self, Control};
use axum::body::Body;
use bytes::Bytes;
use http::request::Parts;
use http::{HeaderValue, Response, StatusCode, header};
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Notify, OnceCell, mpsc, watch};
use tokio::task::AbortHandle;
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use url::Url;
use wisp_runtime::Env;
use wispplace_core::redirects::{MAX_REDIRECT_FILE_BYTES, parse_redirects_file_bytes};

/// The `_redirects` target a site opts in with. It names no file, so wherever wisp does not answer
/// the upgrade itself the rule is an ordinary 404.
const OPT_IN_TARGET: &str = "wisp:firehose";
const EVENTS_DIR: &str = "xrpc/_sdp/events";
const MAX_INDEX_BYTES: usize = 1 << 20;
/// at-sdp's default event-log budget, above which it publishes a #sync instead.
const MAX_FRAME_BYTES: usize = 256 * 1024;
/// Frames never change once written, so subscribers at the same point share one read of each; enough
/// for every caught-up relay to take the newest from one copy.
const SHARED_FRAMES_PER_SITE: usize = 4;
const CONTROL_BACKLOG: usize = 4;
/// How long a closing peer gets to take the close frame and end the connection.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// The site files and account facts a subscription is answered from.
pub trait Source: Send + Sync + 'static {
    /// A stored file with no `_redirects` applied; `None` when the site has none within `limit`,
    /// an error when storage cannot say.
    fn read(
        &self,
        did: &str,
        rkey: &str,
        path: &str,
        limit: usize,
    ) -> impl Future<Output = anyhow::Result<Option<Bytes>>> + Send;
    fn is_supporter(&self, did: &str) -> impl Future<Output = bool> + Send;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_sockets: usize,
    /// Per site, so one relay can follow any number of sites; above 1 so a half-open socket cannot
    /// block a redial.
    pub max_sockets_per_client_per_site: usize,
    /// Frames being written across all sockets. Past it, sends wait for others to finish.
    pub max_buffered_bytes: usize,
    /// A relay that has not taken a frame in this long is dropped, as relays drop slow consumers; it
    /// redials with its cursor and resumes where it was.
    pub slow_reader: Duration,
    /// Long enough for the read replica and the lookup caches to show an update, and for a burst of
    /// updates to one site to collapse into one reload.
    pub reload_delay: Duration,
    /// Long enough for a deploy's frames to reach storage. Past it a relay gets the checkpoint
    /// rather than waiting on a frame that may never come.
    pub missing_frame: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_sockets: 1000,
            max_sockets_per_client_per_site: 4,
            max_buffered_bytes: 16 * 1024 * 1024,
            slow_reader: Duration::from_secs(60),
            reload_delay: Duration::from_secs(15),
            missing_frame: Duration::from_secs(5 * 60),
        }
    }
}

impl Limits {
    pub fn from_env(env: &Env) -> Self {
        let defaults = Self::default();
        let read = |name, fallback: usize, range| {
            bounded_integer(env, name, fallback as u64, range) as usize
        };
        Self {
            max_sockets: read(
                "SUBSCRIBE_REPOS_MAX_SOCKETS",
                defaults.max_sockets,
                (1, 100_000),
            ),
            max_buffered_bytes: read(
                "SUBSCRIBE_REPOS_MAX_BUFFERED_BYTES",
                defaults.max_buffered_bytes,
                (MAX_FRAME_BYTES as u64, 1 << 30),
            ),
            ..defaults
        }
    }
}

type SharedFrame = Arc<OnceCell<Option<Bytes>>>;

struct Site {
    did: String,
    rkey: String,
    /// The last good log; `None` once the site drops its opt-in, which stops new frames. Every
    /// reload wakes the site's sockets, also one that leaves the log as it was.
    log: watch::Sender<Option<Arc<EventLog>>>,
    state: Mutex<SiteState>,
}

#[derive(Default)]
struct SiteState {
    /// Open sockets by client.
    clients: HashMap<String, usize>,
    frames: VecDeque<(Frame, SharedFrame)>,
    reload: Option<AbortHandle>,
}

impl Site {
    fn state(&self) -> MutexGuard<'_, SiteState> {
        lock(&self.state)
    }

    fn frame(&self, frame: Frame) -> SharedFrame {
        let frames = &mut self.state().frames;
        let known = frames.iter().position(|(key, _)| *key == frame);
        let shared = known
            .and_then(|index| frames.remove(index))
            .map_or_else(SharedFrame::default, |(_, shared)| shared);
        frames.push_back((frame, shared.clone()));
        if frames.len() > SHARED_FRAMES_PER_SITE {
            frames.pop_front();
        }
        shared
    }

    fn forget_frame(&self, missing: &SharedFrame) {
        self.state()
            .frames
            .retain(|(_, shared)| !Arc::ptr_eq(shared, missing));
    }
}

#[derive(Default)]
struct Sockets {
    sites: HashMap<String, Arc<Site>>,
    count: usize,
}

struct Shared<S> {
    source: S,
    limits: Limits,
    sockets: Mutex<Sockets>,
    budget: Budget,
    closing: CancellationToken,
    tasks: TaskTracker,
}

/// Followers of the sites that publish an event log here.
pub struct SubscribeRepos<S>(Arc<Shared<S>>);

impl<S> Clone for SubscribeRepos<S> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn site_key(did: &str, rkey: &str) -> String {
    format!("{did}/{rkey}")
}

impl<S: Source> SubscribeRepos<S> {
    pub fn new(source: S, limits: Limits) -> Self {
        Self(Arc::new(Shared {
            source,
            limits,
            sockets: Mutex::default(),
            budget: Budget::new(limits.max_buffered_bytes),
            closing: CancellationToken::new(),
            tasks: TaskTracker::new(),
        }))
    }

    /// Answer subscribeRepos for a site reached through its custom domain, or `None` to serve the
    /// path as any other: only a supporter's site whose `_redirects` opts in and whose event log
    /// parses is answered.
    pub async fn handle(
        &self,
        request: &Parts,
        url: &Url,
        did: &str,
        rkey: &str,
    ) -> Option<Response<Body>> {
        let shared = &self.0;
        if !shared.source.is_supporter(did).await {
            return None;
        }
        let followed = lock(&shared.sockets)
            .sites
            .get(&site_key(did, rkey))
            .and_then(|site| site.log.borrow().clone());
        let log = match followed {
            Some(log) => log,
            None => match shared.read_log(did, rkey).await {
                Ok(OptIn::Log(log)) => Arc::new(log),
                _ => return None,
            },
        };

        if !ws::wants_upgrade(&request.headers) {
            return Some(not_a_socket());
        }
        let cursor = url
            .query_pairs()
            .find_map(|(name, value)| (name == "cursor").then_some(value));
        let Some(last) = parse_cursor(cursor.as_deref()) else {
            return Some(refuse(
                StatusCode::BAD_REQUEST,
                "InvalidRequest",
                "cursor must be a non-negative integer",
            ));
        };
        let upgrade = request.extensions.get::<OnUpgrade>().cloned();
        let (Some(accept), Some(upgrade)) = (ws::accept_key(request), upgrade) else {
            return Some(not_a_socket());
        };
        // The proxy's own entry is the last one, also when the header is repeated.
        let forwarded = request
            .headers
            .get_all("x-forwarded-for")
            .iter()
            .next_back();
        let client = wisp_cache::request_client(forwarded.and_then(|value| value.to_str().ok()));
        let Some(place) = Place::take(shared, did, rkey, client, log) else {
            return Some(refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "NotEnoughResources",
                "Too many subscribers; try again later",
            ));
        };

        shared.tasks.spawn(async move {
            if let Ok(socket) = upgrade.await {
                place.follow(TokioIo::new(socket), last).await;
            }
        });
        Some(switching_protocols(&accept))
    }

    /// Reload a followed site's log once its update has settled. Sites nobody follows cost nothing.
    pub fn site_updated(&self, did: &str, rkey: &str) {
        let site = lock(&self.0.sockets)
            .sites
            .get(&site_key(did, rkey))
            .cloned();
        if let Some(site) = site {
            Shared::schedule(&self.0, &site);
        }
    }

    /// Refuse new subscribers and close every socket as going away, so relays redial another
    /// instance.
    pub fn close_all(&self) {
        self.0.closing.cancel();
        self.0.tasks.close();
    }

    /// Wait for the sockets `close_all` is closing.
    pub async fn closed(&self) {
        self.0.tasks.wait().await;
    }
}

enum OptIn {
    /// The site does not opt in.
    No,
    /// It does, but its log is missing or invalid.
    Unusable,
    Log(EventLog),
}

impl<S: Source> Shared<S> {
    /// Errs when storage cannot say, so a reload retries a blip and does not read it as an opt-out.
    async fn read_log(&self, did: &str, rkey: &str) -> anyhow::Result<OptIn> {
        let redirects = self
            .source
            .read(did, rkey, "_redirects", MAX_REDIRECT_FILE_BYTES)
            .await?;
        let opted_in = redirects
            .and_then(|file| parse_redirects_file_bytes(&file))
            .is_some_and(|rules| {
                rules
                    .iter()
                    .any(|rule| rule.from == SUBSCRIBE_REPOS_PATH && rule.to == OPT_IN_TARGET)
            });
        if !opted_in {
            return Ok(OptIn::No);
        }
        let index = self
            .source
            .read(
                did,
                rkey,
                &format!("{EVENTS_DIR}/head.json"),
                MAX_INDEX_BYTES,
            )
            .await?;
        Ok(index
            .and_then(|index| EventLog::parse(&index))
            .map_or(OptIn::Unusable, OptIn::Log))
    }

    /// One frame, read once for every subscriber that wants it. A missing frame is not kept, since
    /// it may still be on its way to storage.
    async fn read_frame(&self, site: &Site, frame: Frame) -> Option<Bytes> {
        let shared = site.frame(frame);
        let bytes = shared
            .get_or_init(|| async {
                let path = format!("{EVENTS_DIR}/{}", frame.file());
                let read = self
                    .source
                    .read(&site.did, &site.rkey, &path, MAX_FRAME_BYTES);
                read.await.unwrap_or(None)
            })
            .await
            .clone();
        if bytes.is_none() {
            site.forget_frame(&shared);
        }
        bytes
    }

    /// Reload the site's log after the delay, replacing a reload that has not started yet. A running
    /// one is left alone: whichever finds the newer log wins.
    fn schedule(shared: &Arc<Self>, site: &Arc<Site>) {
        let (hub, target) = (shared.clone(), site.clone());
        let mut state = site.state();
        if let Some(waiting) = state.reload.take() {
            waiting.abort();
        }
        let delay = shared.limits.reload_delay;
        let waiting = tokio::spawn(async move {
            sleep(delay).await;
            // Its own task, so aborting the wait can never cut a reload short.
            tokio::spawn(async move { hub.reload(&target).await });
        });
        state.reload = Some(waiting.abort_handle());
    }

    async fn reload(self: Arc<Self>, site: &Arc<Site>) {
        let read = self.read_log(&site.did, &site.rkey).await;
        let followed = lock(&self.sockets)
            .sites
            .get(&site_key(&site.did, &site.rkey))
            .is_some_and(|current| Arc::ptr_eq(current, site));
        if !followed {
            return;
        }
        let settled = match read {
            Ok(OptIn::No) => {
                site.log.send_replace(None);
                true
            }
            // at-sdp seqs only grow, so a log behind the held one is a slow read that lost a race or
            // a lagging replica. Keep forwarding the last good one and look again.
            Ok(OptIn::Log(log)) => {
                let log = Arc::new(log);
                site.log.send_if_modified(|held| {
                    let current = held.as_ref().is_none_or(|held| log.head >= held.head);
                    if current {
                        *held = Some(log);
                    }
                    current
                })
            }
            Ok(OptIn::Unusable) | Err(_) => false,
        };
        if !settled {
            Self::schedule(&self, site);
        }
    }
}

/// One socket's place among its site's followers, given back when dropped.
struct Place<S> {
    shared: Arc<Shared<S>>,
    site: Arc<Site>,
    client: String,
}

impl<S: Source> Place<S> {
    fn take(
        shared: &Arc<Shared<S>>,
        did: &str,
        rkey: &str,
        client: String,
        log: Arc<EventLog>,
    ) -> Option<Self> {
        let key = site_key(did, rkey);
        let mut sockets = lock(&shared.sockets);
        if shared.closing.is_cancelled() || sockets.count >= shared.limits.max_sockets {
            return None;
        }
        let site = match sockets.sites.get(&key) {
            Some(site) => {
                let held = site.state().clients.get(&client).copied().unwrap_or(0);
                if held >= shared.limits.max_sockets_per_client_per_site {
                    return None;
                }
                site.log.send_if_modified(|held| {
                    let adopts = held.is_none();
                    if adopts {
                        *held = Some(log);
                    }
                    adopts
                });
                site.clone()
            }
            None => {
                let site = Arc::new(Site {
                    did: did.to_owned(),
                    rkey: rkey.to_owned(),
                    log: watch::Sender::new(Some(log)),
                    state: Mutex::default(),
                });
                sockets.sites.insert(key, site.clone());
                // An update that settled while nobody followed the site was not heard, and this log
                // may predate it: a relay dials as soon as at-sdp's notify asks, right after the
                // deploy.
                Shared::schedule(shared, &site);
                site
            }
        };
        *site.state().clients.entry(client.clone()).or_default() += 1;
        sockets.count += 1;
        Some(Self {
            shared: shared.clone(),
            site,
            client,
        })
    }

    /// Serve one relay until either side is done. Dropping the socket frees it at once, also behind
    /// a backlog the relay is not reading.
    async fn follow(self, socket: impl AsyncRead + AsyncWrite, last: i64) {
        let (reader, mut writer) = tokio::io::split(socket);
        let (tx, controls) = mpsc::channel(CONTROL_BACKLOG);
        tokio::select! {
            () = ws::read(reader, &tx) => {}
            () = self.write(&mut writer, controls, last) => {}
        }
    }

    async fn write(
        &self,
        socket: &mut (impl AsyncWrite + Unpin),
        mut controls: mpsc::Receiver<Control>,
        last: i64,
    ) {
        let mut log = self.site.log.subscribe();
        let mut sent = Sent {
            last,
            missing_since: None,
        };
        loop {
            // Marked seen first, so a reload during the pass starts another one.
            let current = log.borrow_and_update().clone();
            if let Some(current) = current {
                let passed = self.pass(socket, &mut controls, &current, &mut sent).await;
                match passed {
                    Pass::Sent => {}
                    Pass::Missing => {
                        if log.has_changed().is_ok_and(|changed| !changed) {
                            Shared::schedule(&self.shared, &self.site);
                        }
                    }
                    Pass::Ended => return,
                }
            }
            tokio::select! {
                changed = log.changed() => if changed.is_err() { return },
                Some(control) = controls.recv() => {
                    if !self.answer(socket, &control).await { return }
                }
                () = self.shared.closing.cancelled() => {
                    let goodbye = ws::close(ws::GOING_AWAY, "server shutting down");
                    self.answer(socket, &goodbye).await;
                    return;
                }
            }
        }
    }

    /// Send the frames `log` holds after the last one sent.
    async fn pass(
        &self,
        socket: &mut (impl AsyncWrite + Unpin),
        controls: &mut mpsc::Receiver<Control>,
        log: &EventLog,
        sent: &mut Sent,
    ) -> Pass {
        for mut frame in log.after(sent.last) {
            let mut bytes = self.shared.read_frame(&self.site, frame).await;
            // A frame is usually missing only until a deploy finishes reaching storage, and skipping
            // it would leave a gap in the relay's copy of the repo, so wait for it. Past the grace
            // period send the checkpoint: a #sync at head is atproto's way of saying events may have
            // been missed.
            if bytes.is_none() {
                let since = *sent.missing_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= self.shared.limits.missing_frame {
                    frame = Frame::Checkpoint(log.head);
                    bytes = self.shared.read_frame(&self.site, frame).await;
                }
            }
            let Some(bytes) = bytes else {
                return Pass::Missing;
            };
            let _held = self.shared.budget.hold(bytes.len()).await;
            let written = timeout(self.shared.limits.slow_reader, ws::send(socket, &bytes)).await;
            if !matches!(written, Ok(Ok(()))) {
                return Pass::Ended;
            }
            *sent = Sent {
                last: frame.seq(),
                missing_since: None,
            };
            // Between frames is the only place a control frame may go.
            while let Ok(control) = controls.try_recv() {
                if !self.answer(socket, &control).await {
                    return Pass::Ended;
                }
            }
            // The rest of this pass is at or below the checkpoint's seq.
            if self.shared.closing.is_cancelled() || matches!(frame, Frame::Checkpoint(_)) {
                break;
            }
        }
        Pass::Sent
    }

    /// Whether the socket goes on after `control`.
    async fn answer(&self, socket: &mut (impl AsyncWrite + Unpin), control: &Control) -> bool {
        let sent = timeout(CLOSE_GRACE, ws::send_control(socket, control)).await;
        matches!(sent, Ok(Ok(()))) && !matches!(control, Control::Close(_))
    }
}

struct Sent {
    /// The highest seq sent; the cursor table is applied to it again on every log change.
    last: i64,
    /// When the frame after `last` was first found missing.
    missing_since: Option<Instant>,
}

enum Pass {
    Sent,
    Missing,
    Ended,
}

impl<S> Drop for Place<S> {
    fn drop(&mut self) {
        let mut sockets = lock(&self.shared.sockets);
        sockets.count -= 1;
        let mut state = self.site.state();
        if let Some(count) = state.clients.get_mut(&self.client) {
            *count -= 1;
            if *count == 0 {
                state.clients.remove(&self.client);
            }
        }
        if state.clients.is_empty() {
            if let Some(waiting) = state.reload.take() {
                waiting.abort();
            }
            sockets
                .sites
                .remove(&site_key(&self.site.did, &self.site.rkey));
        }
    }
}

/// Bytes being written to all sockets together.
struct Budget {
    max: usize,
    held: Mutex<usize>,
    released: Notify,
}

impl Budget {
    fn new(max: usize) -> Self {
        Self {
            max,
            held: Mutex::new(0),
            released: Notify::new(),
        }
    }

    /// Take `bytes` once they fit. A frame larger than the whole budget goes alone.
    async fn hold(&self, bytes: usize) -> Held<'_> {
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            // Registered before the check, so a release in between is not lost.
            released.as_mut().enable();
            {
                let mut held = lock(&self.held);
                if *held == 0 || *held + bytes <= self.max {
                    *held += bytes;
                    return Held {
                        budget: self,
                        bytes,
                    };
                }
            }
            released.await;
        }
    }
}

struct Held<'a> {
    budget: &'a Budget,
    bytes: usize,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        *lock(&self.budget.held) -= self.bytes;
        self.budget.released.notify_waiters();
    }
}

/// Nothing at this URL may be cached: an edge cache replaying a 404 or 302 would answer a relay's
/// next upgrade.
fn refuse(status: StatusCode, error: &str, message: &str) -> Response<Body> {
    let mut response = json(
        status,
        &serde_json::json!({ "error": error, "message": message }),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn not_a_socket() -> Response<Body> {
    refuse(
        StatusCode::UPGRADE_REQUIRED,
        "InvalidRequest",
        "subscribeRepos is a WebSocket endpoint",
    )
}

fn switching_protocols(accept: &str) -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = response.headers_mut();
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    if let Ok(accept) = HeaderValue::from_str(accept) {
        headers.insert(header::SEC_WEBSOCKET_ACCEPT, accept);
    }
    response
}

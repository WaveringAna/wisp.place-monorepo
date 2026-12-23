//! HTTP GET for URLs that strangers choose: DID documents, PDS endpoints and
//! whatever those redirect to.
//!
//! Every DNS answer has to be a public address, and the socket connects to
//! one of the answers just checked, so a second lookup can never redirect it
//! (DNS rebinding). Connections are reused, which is safe for the same reason:
//! a pooled socket already goes to an address that passed. Redirects are
//! followed here, one checked hop at a time.
use crate::res::{Aborted, Resources};
use bytes::{Bytes, BytesMut};
use reqwest::{
    StatusCode, Url,
    dns::{Addrs, Name, Resolve, Resolving},
    header::{self, HeaderMap, HeaderValue},
};
use serde::de::DeserializeOwned;
use std::{
    error::Error,
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::time::Instant;
use url::Host;
use wispplace_core::identity::{is_loopback_host, is_loopback_ip, is_public_ip};

pub const MAX_RESPONSE_SIZE: usize = 10 * 1024 * 1024;
pub const MAX_JSON_SIZE: usize = 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REDIRECTS: usize = 5;
const USER_AGENT: &str = "wisp-place hosting-service";
const BLOCKED_HOST: &str = "metadata.google.internal";
/// How long a connection to a since-changed DNS answer can survive unused.
const POOL_IDLE: Duration = Duration::from_secs(30);
/// JSON this deep is hostile: 128 nested site directories need less than 400.
const MAX_JSON_DEPTH: usize = 400;

/// The server answered, but not with success.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpError {
    pub status: u16,
    pub retry_after: Option<Duration>,
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = StatusCode::from_u16(self.status)
            .ok()
            .and_then(|status| status.canonical_reason());
        write!(f, "HTTP {}: {}", self.status, reason.unwrap_or_default())
    }
}

impl Error for HttpError {}

/// Messages never contain the URL: it can carry identifiers or a token.
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("Invalid URL")]
    InvalidUrl,
    #[error("Blocked non-public destination")]
    Blocked,
    #[error("DNS resolution failed")]
    Dns(#[source] io::Error),
    #[error("Request timeout")]
    Timeout,
    #[error("Redirect refused")]
    Redirect,
    #[error("Response exceeds max size: {limit} bytes")]
    TooLarge { limit: usize },
    #[error(transparent)]
    Http(#[from] HttpError),
    #[error("Request failed")]
    Transport(#[source] reqwest::Error),
    #[error("Response is not valid JSON")]
    Json(#[source] Option<serde_json::Error>),
    #[error(transparent)]
    Aborted(#[from] Aborted),
}

impl FetchError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidUrl => "invalid_url",
            Self::Blocked => "blocked_destination",
            Self::Dns(_) => "dns",
            Self::Timeout => "timeout",
            Self::Redirect => "redirect",
            Self::TooLarge { .. } => "response_too_large",
            Self::Http(_) => "http",
            Self::Transport(_) => "transport",
            Self::Json(_) => "json",
            Self::Aborted(_) => "aborted",
        }
    }

    /// The HTTP status, when a response is what went wrong.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Http(error) => Some(error.status),
            _ => None,
        }
    }
}

/// What a lookup refused; travels through hyper's connector as a source.
#[derive(Debug, thiserror::Error)]
enum ResolveError {
    #[error("non-public address")]
    Blocked,
    #[error(transparent)]
    Dns(#[from] io::Error),
}

impl From<reqwest::Error> for FetchError {
    fn from(error: reqwest::Error) -> Self {
        let mut source = error.source();
        while let Some(cause) = source {
            match cause.downcast_ref::<ResolveError>() {
                Some(ResolveError::Blocked) => return Self::Blocked,
                Some(ResolveError::Dns(error)) => {
                    return Self::Dns(io::Error::new(error.kind(), error.to_string()));
                }
                None => source = cause.source(),
            }
        }
        if error.is_timeout() {
            return Self::Timeout;
        }
        Self::Transport(error.without_url())
    }
}

#[derive(Clone, Debug)]
pub struct Opts {
    /// Cap on the body, declared or streamed. Defaults to 10 MiB, or 1 MiB for
    /// [`Client::json`].
    pub max_size: Option<usize>,
    /// For the whole exchange, body and redirects included.
    pub timeout: Duration,
    pub headers: HeaderMap,
    /// Permit `localhost`, `*.localhost` and loopback literals. Only works in
    /// a client that was built with the development gate open.
    pub allow_localhost: bool,
    pub follow_redirects: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            max_size: None,
            timeout: DEFAULT_TIMEOUT,
            headers: HeaderMap::new(),
            allow_localhost: false,
            follow_redirects: true,
        }
    }
}

impl Opts {
    pub fn accept_json() -> Self {
        let accept = HeaderValue::from_static("application/json");
        Self {
            headers: HeaderMap::from_iter([(header::ACCEPT, accept)]),
            ..Self::default()
        }
    }
}

/// A fully read response of any status.
#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// A response whose body has not been read. Dropping it closes the socket.
pub struct Incoming {
    response: reqwest::Response,
    limit: usize,
    received: usize,
    deadline: Instant,
    res: Option<Resources>,
}

impl Incoming {
    pub fn status(&self) -> u16 {
        self.response.status().as_u16()
    }

    pub fn is_success(&self) -> bool {
        self.response.status().is_success()
    }

    /// Go on with a successful response only.
    pub fn success(self) -> Result<Self, FetchError> {
        if self.is_success() {
            Ok(self)
        } else {
            Err(self.http_error().into())
        }
    }

    pub fn http_error(&self) -> HttpError {
        let retry_after = self.response.headers().get(header::RETRY_AFTER);
        HttpError {
            status: self.status(),
            retry_after: retry_after
                .and_then(|value| value.to_str().ok())
                .and_then(retry_after_delay),
        }
    }

    /// Bytes still to come, if the server declared a length; 0 if not.
    pub(crate) fn declared_length(&self) -> usize {
        let declared = self.response.content_length().unwrap_or(0);
        usize::try_from(declared).unwrap_or(usize::MAX)
    }

    /// The next piece of the body, charged to the size cap and the budget.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, FetchError> {
        let too_large = FetchError::TooLarge { limit: self.limit };
        if self.declared_length() > self.limit {
            return Err(too_large);
        }
        let read = within(self.deadline, self.res.as_ref(), self.response.chunk());
        let Some(chunk) = read.await?? else {
            return Ok(None);
        };
        if let Some(res) = &self.res {
            res.consume(chunk.len() as u64)?;
        }
        self.received += chunk.len();
        if self.received > self.limit {
            return Err(too_large);
        }
        Ok(Some(chunk))
    }

    pub async fn bytes(mut self) -> Result<Bytes, FetchError> {
        let Some(first) = self.chunk().await? else {
            return Ok(Bytes::new());
        };
        let Some(second) = self.chunk().await? else {
            return Ok(first);
        };
        let known = first.len() + second.len() + self.declared_length();
        let mut body = BytesMut::with_capacity(known);
        body.extend_from_slice(&first);
        body.extend_from_slice(&second);
        drop((first, second));
        while let Some(chunk) = self.chunk().await? {
            body.extend_from_slice(&chunk);
        }
        Ok(body.freeze())
    }

    /// Parse the body, whatever the status.
    pub async fn json<T: DeserializeOwned>(self) -> Result<T, FetchError> {
        parse_json(&self.bytes().await?)
    }
}

/// Seconds, or an HTTP date.
fn retry_after_delay(value: &str) -> Option<Duration> {
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse().ok().map(Duration::from_secs);
    }
    let at = httpdate::parse_http_date(value).ok()?;
    Some(at.duration_since(SystemTime::now()).unwrap_or_default())
}

async fn within<T>(
    deadline: Instant,
    res: Option<&Resources>,
    work: impl Future<Output = T>,
) -> Result<T, FetchError> {
    let work = tokio::time::timeout_at(deadline, work);
    match res {
        Some(res) => res.run(work).await?,
        None => work.await,
    }
    .map_err(|_| FetchError::Timeout)
}

/// `JSON.parse(new TextDecoder().decode(bytes))`: tolerates a byte order mark
/// and invalid UTF-8, and nests deeper than serde_json does by default.
fn parse_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, FetchError> {
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    if json_depth(text) > MAX_JSON_DEPTH {
        return Err(FetchError::Json(None));
    }
    let mut parser = serde_json::Deserializer::from_str(text);
    parser.disable_recursion_limit();
    T::deserialize(&mut parser)
        .and_then(|value| parser.end().map(|()| value))
        .map_err(|error| FetchError::Json(Some(error)))
}

fn json_depth(text: &str) -> usize {
    let (mut depth, mut deepest) = (0usize, 0);
    let (mut quoted, mut escaped) = (false, false);
    for byte in text.bytes() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if quoted => escaped = true,
            b'"' => quoted = !quoted,
            b'[' | b'{' if !quoted => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b']' | b'}' if !quoted => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

type Lookup = Arc<dyn Fn(String) -> LookupFuture + Send + Sync>;
type LookupFuture = std::pin::Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send>>;

fn system_lookup() -> Lookup {
    Arc::new(|host| {
        Box::pin(async move {
            let answers = tokio::net::lookup_host((host, 0)).await?;
            Ok(answers.map(|answer| answer.ip()).collect())
        })
    })
}

/// Hands the connector checked addresses only. One bad answer among good ones
/// refuses the name.
struct CheckedDns {
    lookup: Lookup,
    allowed: fn(IpAddr) -> bool,
}

impl Resolve for CheckedDns {
    fn resolve(&self, name: Name) -> Resolving {
        let answers = (self.lookup)(name.as_str().to_owned());
        let allowed = self.allowed;
        Box::pin(async move {
            let answers = answers.await.map_err(ResolveError::Dns)?;
            if answers.is_empty() {
                let empty = io::Error::new(io::ErrorKind::NotFound, "no addresses");
                return Err(ResolveError::Dns(empty).into());
            }
            if !answers.iter().copied().all(allowed) {
                return Err(ResolveError::Blocked.into());
            }
            let sockets = answers.into_iter().map(|ip| SocketAddr::new(ip, 0));
            Ok(Box::new(sockets) as Addrs)
        })
    }
}

/// Cheap to clone; clones share the connection pool.
#[derive(Clone)]
pub struct Client {
    public: reqwest::Client,
    /// Exists only in local development.
    loopback: Option<reqwest::Client>,
}

impl Client {
    pub(crate) fn new(allow_loopback: bool) -> reqwest::Result<Self> {
        Self::with_lookup(system_lookup(), allow_loopback)
    }

    fn with_lookup(lookup: Lookup, allow_loopback: bool) -> reqwest::Result<Self> {
        let build = |allowed: fn(IpAddr) -> bool| {
            let lookup = lookup.clone();
            reqwest::Client::builder()
                .dns_resolver(Arc::new(CheckedDns { lookup, allowed }))
                .redirect(reqwest::redirect::Policy::none())
                // A proxy would do its own, unchecked, lookup.
                .no_proxy()
                // Bodies are hashed and counted as sent.
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .no_zstd()
                .http1_only()
                .connect_timeout(DEFAULT_TIMEOUT / 2)
                .pool_idle_timeout(POOL_IDLE)
                .pool_max_idle_per_host(4)
                .build()
        };
        Ok(Self {
            public: build(is_public_ip)?,
            loopback: allow_loopback
                .then(|| build(|ip| is_public_ip(ip) || is_loopback_ip(ip)))
                .transpose()?,
        })
    }

    /// Check everything about a URL that does not need DNS, and pick the
    /// connection pool it may use. The connector never resolves IP literals,
    /// so those are decided here.
    fn route(&self, url: &Url, allow_localhost: bool) -> Result<&reqwest::Client, FetchError> {
        let credentials = !url.username().is_empty() || url.password().is_some();
        if !matches!(url.scheme(), "http" | "https") || credentials {
            return Err(FetchError::InvalidUrl);
        }
        if is_loopback_host(url) {
            return self
                .loopback
                .as_ref()
                .filter(|_| allow_localhost)
                .ok_or(FetchError::Blocked);
        }
        let public = match url.host().ok_or(FetchError::InvalidUrl)? {
            Host::Domain(name) => name.trim_end_matches('.') != BLOCKED_HOST,
            Host::Ipv4(ip) => is_public_ip(ip.into()),
            Host::Ipv6(ip) => is_public_ip(ip.into()),
        };
        public.then_some(&self.public).ok_or(FetchError::Blocked)
    }

    /// Send the request and follow redirects; the body is still unread.
    pub async fn open(
        &self,
        url: &str,
        opts: &Opts,
        res: Option<&Resources>,
    ) -> Result<Incoming, FetchError> {
        let deadline = Instant::now() + opts.timeout;
        let response = within(deadline, res, self.follow(url, opts)).await??;
        Ok(Incoming {
            response,
            limit: opts.max_size.unwrap_or(MAX_RESPONSE_SIZE),
            received: 0,
            deadline,
            res: res.cloned(),
        })
    }

    async fn follow(&self, url: &str, opts: &Opts) -> Result<reqwest::Response, FetchError> {
        let mut url = Url::parse(url).map_err(|_| FetchError::InvalidUrl)?;
        let mut headers = opts.headers.clone();
        headers.remove(header::HOST);
        headers
            .entry(header::USER_AGENT)
            .or_insert(HeaderValue::from_static(USER_AGENT));
        for _ in 0..=MAX_REDIRECTS {
            let client = self.route(&url, opts.allow_localhost)?;
            let request = client.get(url.clone()).headers(headers.clone());
            let response = request.send().await?;
            if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            if !opts.follow_redirects {
                return Err(FetchError::Redirect);
            }
            let Some(location) = response.headers().get(header::LOCATION) else {
                return Ok(response);
            };
            url = std::str::from_utf8(location.as_bytes())
                .ok()
                .and_then(|location| url.join(location).ok())
                .ok_or(FetchError::Redirect)?;
            for credential in [
                header::AUTHORIZATION,
                header::COOKIE,
                header::PROXY_AUTHORIZATION,
            ] {
                headers.remove(credential);
            }
        }
        Err(FetchError::Redirect)
    }

    /// A response of any status, read completely.
    pub async fn get(
        &self,
        url: &str,
        opts: &Opts,
        res: Option<&Resources>,
    ) -> Result<Response, FetchError> {
        let incoming = self.open(url, opts, res).await?;
        Ok(Response {
            status: incoming.status(),
            headers: incoming.response.headers().clone(),
            body: incoming.bytes().await?,
        })
    }

    /// A successful JSON response; any other status is [`FetchError::Http`].
    pub async fn json<T: DeserializeOwned>(
        &self,
        url: &str,
        opts: &Opts,
        res: Option<&Resources>,
    ) -> Result<T, FetchError> {
        let mut incoming = self.open(url, opts, res).await?.success()?;
        incoming.limit = opts.max_size.unwrap_or(MAX_JSON_SIZE);
        incoming.json().await
    }
}

#[cfg(test)]
mod tests;

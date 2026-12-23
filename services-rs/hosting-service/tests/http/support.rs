//! A router over stand-in sites, served on a real socket.
use axum::body::Body;
use hosting_service::directory::{LookupError, Mapping};
use hosting_service::hosts::HostConfig;
use hosting_service::router::{Backend, Router};
use hosting_service::server::{self, Connections};
use hosting_service::visibility::{NotFound, ResponseLabels};
use hosting_service::{AccountAddresses, AddressRow};
use http::Response;
use http::request::Parts;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use url::Url;
use wisp_files::{FileRequest, Origin, RedirectNotFound};
use wisp_private::PrivateRequest;

pub const ALICE: &str = "did:plc:abcdefghijklmnopqrstuvwx";
pub const BOB: &str = "did:plc:bbbbbbbbbbbbbbbbbbbbbbbb";
const BUNNY: &str = "did:plc:bunnybunnybunnybunnybunn";
const LONG: &str = "did:plc:longlonglonglonglonglong";
const BROKEN: &str = "did:plc:brokenbrokenbrokenbroken";

/// The sites the recorded responses in `../fixtures/routes.json` were served from.
#[derive(Default)]
pub struct Sites {
    pub seen: Mutex<Vec<Value>>,
    pub healthy: bool,
    /// As before the first takedown list has loaded.
    pub takedowns_unknown: bool,
}

impl Sites {
    fn saw(&self, event: Value) {
        self.seen.lock().unwrap().push(event);
    }
}

fn site(did: &str, rkey: Option<&str>) -> Option<Arc<Mapping>> {
    Some(Arc::new(Mapping {
        did: did.into(),
        rkey: rkey.map(Into::into),
    }))
}

fn long_claim() -> String {
    format!("{}.wisp.place", "l".repeat(45))
}

fn claim(domain: &str, default: bool, age: f64, pin: Option<&str>) -> AddressRow {
    AddressRow {
        domain: domain.into(),
        sites_default: Some(default),
        created_at: Some(age),
        pinned_rkey: pin.map(Into::into),
    }
}

impl Backend for Sites {
    async fn wisp_domain(&self, domain: &str) -> Result<Option<Arc<Mapping>>, LookupError> {
        Ok(match domain {
            "alice.wisp.place" => site(ALICE, Some("blog")),
            "idle.wisp.place" => site(ALICE, None),
            "badkey.wisp.place" => site(ALICE, Some("a b")),
            "bob.wisp.place" => site(BOB, Some("home")),
            "bunny.wisp.place" => site(BUNNY, Some("blog")),
            "other.wisp.place" => site(BUNNY, None),
            "broken.wisp.place" => site(BROKEN, None),
            "short.wisp.place" => site(LONG, None),
            "fail.wisp.place" => return Err(Arc::new(anyhow::anyhow!("db"))),
            domain if domain == long_claim() => site(LONG, None),
            _ => None,
        })
    }

    async fn custom_domain(&self, domain: &str) -> Result<Option<Arc<Mapping>>, LookupError> {
        let known = ["blog.example.com", "xn--bcher-kva.example"].contains(&domain);
        Ok(known.then(|| site(ALICE, Some("blog"))).flatten())
    }

    async fn custom_domain_by_hash(&self, hash: &str) -> Result<Option<Arc<Mapping>>, LookupError> {
        let known = hash == "0123456789abcdef";
        Ok(known.then(|| site(ALICE, Some("blog"))).flatten())
    }

    async fn addresses(&self, did: &str) -> Result<Arc<AccountAddresses>, LookupError> {
        let rows = match did {
            BROKEN => return Err(Arc::new(anyhow::anyhow!("permission denied"))),
            BUNNY => vec![
                claim("other.wisp.place", false, 1.0, Some("notes")),
                claim("bunny.wisp.place", true, 2.0, None),
            ],
            LONG => vec![
                claim(&long_claim(), true, 1.0, None),
                claim("short.wisp.place", false, 2.0, None),
            ],
            _ => Vec::new(),
        };
        Ok(Arc::new(AccountAddresses::from_rows(rows)))
    }

    async fn resolve(&self, identifier: &str) -> Option<Arc<str>> {
        identifier.starts_with("did:").then(|| identifier.into())
    }

    fn is_taken_down(&self, did: &str, _: &str) -> Option<bool> {
        (!self.takedowns_unknown).then_some(did == BOB)
    }

    async fn serve(
        &self,
        request: FileRequest<'_>,
        origin: Origin<'_>,
    ) -> anyhow::Result<Response<Body>> {
        let missing = |body: &'static str| {
            Response::builder()
                .status(404)
                .header("content-type", "text/html")
                .body(Body::from(body))
                .unwrap()
        };
        match request.path {
            "boom" => anyhow::bail!("boom"),
            "panic" => panic!("a bug in serving"),
            "slow" => tokio::time::sleep(Duration::from_millis(300)).await,
            "never" => std::future::pending().await,
            "gone" => {
                let mut response = missing("gone");
                response.extensions_mut().insert(RedirectNotFound);
                return Ok(response);
            }
            "missing.css" => return Ok(missing("missing")),
            _ => {}
        }
        let (via, base) = match origin {
            Origin::Domain => ("domain", None),
            Origin::Address => ("address", None),
            Origin::Shared { base_path } => ("shared", Some(base_path)),
        };
        let body = json!({
            "via": via,
            "did": request.did,
            "rkey": request.rkey,
            "path": request.path,
            "base": base,
            "query": request.query,
            "method": request.method.as_str(),
        })
        .to_string();
        Ok(Response::builder()
            .header("content-type", "text/html")
            .header("x-cache-tier", "hot")
            .header("content-length", body.len())
            .header("access-control-allow-origin", "https://evil.example")
            .header("x-site", "1")
            .body(Body::from(body))?)
    }

    async fn serve_private(&self, request: PrivateRequest<'_>) -> Response<Body> {
        Response::new(Body::from(format!(
            "{} {} {}",
            request.site_id, request.path, request.url
        )))
    }

    async fn subscribe_repos(
        &self,
        _: &Parts,
        _: &Url,
        did: &str,
        rkey: &str,
    ) -> Option<Response<Body>> {
        self.saw(json!(["subscribe", did, rkey]));
        None
    }

    fn health(&self) -> (bool, Value) {
        (self.healthy, json!({ "status": "probed" }))
    }

    fn visited(&self, did: &str, rkey: &str) {
        self.saw(json!(["visit", did, rkey]));
    }

    fn responded(&self, labels: ResponseLabels, _: Duration) {
        self.saw(json!([
            "response",
            labels.tier,
            labels.status_class,
            labels.kind
        ]));
    }

    fn not_found(&self, reason: NotFound, host: &str) {
        self.saw(json!(["404", reason.as_str(), host]));
    }
}

pub fn hosts() -> HostConfig {
    let env = [
        ("PRIVATE_HOST", "priv.wisp.place"),
        ("PREVIEW_HOST", "preview.wisp.place"),
    ];
    HostConfig::from_env(
        &env.map(|(name, value)| (name.to_owned(), value.to_owned()))
            .into(),
    )
}

pub struct Running<B> {
    pub router: Arc<Router<B>>,
    pub address: SocketAddr,
    pub stop: CancellationToken,
    pub serving: JoinHandle<Connections>,
}

pub fn start<B: Backend>(backend: B) -> Running<B> {
    let router = Arc::new(Router::new(hosts(), backend));
    let listener = server::listen(0).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = CancellationToken::new();
    let serving = tokio::spawn(server::serve(listener, router.clone(), stop.clone()));
    Running {
        router,
        address: ([127, 0, 0, 1], port).into(),
        stop,
        serving,
    }
}

#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Answer {
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut found = self.headers.iter().filter(|(key, _)| key == name);
        let value = found.next().map(|(_, value)| value.as_str());
        assert!(found.next().is_none(), "{name} is sent once");
        value
    }

    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }

    fn parse(raw: &[u8]) -> Self {
        let end = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("a response head");
        let head = std::str::from_utf8(&raw[..end]).unwrap();
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap().split(' ').nth(1).unwrap();
        Self {
            status: status.parse().unwrap(),
            headers: lines
                .map(|line| {
                    let (name, value) = line.split_once(':').unwrap();
                    (name.to_ascii_lowercase(), value.trim().to_owned())
                })
                .collect(),
            body: raw[end + 4..].to_vec(),
        }
    }
}

/// Send one raw request on its own connection and read everything it is answered with.
pub async fn request(
    address: SocketAddr,
    method: &str,
    target: &str,
    host: Option<&str>,
    headers: &[&str],
) -> Answer {
    let mut raw = format!("{method} {target} HTTP/1.1\r\n");
    if let Some(host) = host {
        raw += &format!("Host: {host}\r\n");
    }
    for header in headers {
        raw += &format!("{header}\r\n");
    }
    raw += "Connection: close\r\n\r\n";
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    Answer::parse(&answer)
}

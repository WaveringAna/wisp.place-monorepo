//! Which site, if any, answers a request.
use crate::address::AccountAddresses;
use crate::directory::{LookupError, Mapping, error_code};
use crate::hosts::{self, HostConfig};
use crate::takedowns::takedown_response;
use crate::visibility::{NotFound, RequestTimer, ResponseLabels, SiteTraffic};
use axum::body::Body;
use futures_util::FutureExt;
use http::request::Parts;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode, header};
use std::borrow::Cow;
use std::collections::HashSet;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use url::Url;
use wisp_files::{FileRequest, Origin, RedirectNotFound, is_valid_rkey};
use wisp_private::PrivateRequest;
use wispplace_core::path::{decode_uri_component, normalize_request_path};

pub const SUBSCRIBE_REPOS_PATH: &str = "/xrpc/com.atproto.sync.subscribeRepos";

const EXPOSED_HEADERS: &str =
    "Content-Length,Content-Type,Content-Encoding,Content-Range,Accept-Ranges,Cache-Control,ETag";
const TEXT_PLAIN: &str = "text/plain; charset=UTF-8";

/// Everything the router reaches outside itself: lookups, serving and visibility sinks.
pub trait Backend: Send + Sync + 'static {
    fn wisp_domain(
        &self,
        domain: &str,
    ) -> impl Future<Output = Result<Option<Arc<Mapping>>, LookupError>> + Send;
    fn custom_domain(
        &self,
        domain: &str,
    ) -> impl Future<Output = Result<Option<Arc<Mapping>>, LookupError>> + Send;
    fn custom_domain_by_hash(
        &self,
        hash: &str,
    ) -> impl Future<Output = Result<Option<Arc<Mapping>>, LookupError>> + Send;
    /// The claims, default and pins that decide each of an account's site addresses.
    fn addresses(
        &self,
        did: &str,
    ) -> impl Future<Output = Result<Arc<AccountAddresses>, LookupError>> + Send;
    /// The DID a valid identifier names.
    fn resolve(&self, identifier: &str) -> impl Future<Output = Option<Arc<str>>> + Send;

    /// `None` while it is not known which sites are taken down.
    fn is_taken_down(&self, did: &str, rkey: &str) -> Option<bool>;
    fn serve(
        &self,
        request: FileRequest<'_>,
        origin: Origin<'_>,
    ) -> impl Future<Output = anyhow::Result<Response<Body>>> + Send;
    fn serve_private(
        &self,
        request: PrivateRequest<'_>,
    ) -> impl Future<Output = Response<Body>> + Send;
    /// Answers subscribeRepos for a site on its own custom domain; `None` leaves it an ordinary path.
    fn subscribe_repos(
        &self,
        request: &Parts,
        url: &Url,
        did: &str,
        rkey: &str,
    ) -> impl Future<Output = Option<Response<Body>>> + Send;

    /// Whether the service is ready, and the body that says why.
    fn health(&self) -> (bool, serde_json::Value);
    /// Note a read a public site answered, so background work can favour the sites visited here.
    fn visited(&self, did: &str, rkey: &str);
    fn responded(&self, labels: ResponseLabels, elapsed: Duration);
    fn not_found(&self, reason: NotFound, host: &str);
}

/// Why a request ended in 404, set by the code that chose to answer it. `host` replaces the
/// request's own where many sites share one.
#[derive(Clone)]
struct NotFoundTag {
    reason: NotFound,
    host: Option<String>,
}

type Answer = Result<Response<Body>, Failure>;

/// An unexpected failure: logged, and answered as a bare 500.
#[derive(Debug)]
enum Failure {
    Lookup(LookupError),
    Internal(anyhow::Error),
}

impl From<LookupError> for Failure {
    fn from(error: LookupError) -> Self {
        Self::Lookup(error)
    }
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

/// One request on a site host, with its path decoded and checked.
struct SiteRequest<'a> {
    parts: &'a Parts,
    url: &'a Url,
    host: &'a str,
    /// Without its leading slash; a trailing one is kept, so `docs/` asks for the directory's index
    /// and not a file named docs.
    path: &'a str,
}

impl SiteRequest<'_> {
    fn method(&self) -> &Method {
        &self.parts.method
    }

    /// The public scheme: TLS ends at the proxy, so the URL built here says http.
    fn scheme(&self) -> &str {
        let forwarded = self
            .parts
            .headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .map_or("", str::trim);
        if forwarded.eq_ignore_ascii_case("https") {
            "https"
        } else {
            "http"
        }
    }

    fn query_suffix(&self) -> String {
        match self.url.query().filter(|query| !query.is_empty()) {
            Some(query) => format!("?{query}"),
            None => String::new(),
        }
    }

    /// The same request at `path` on another host, port and query kept.
    fn moved_to(&self, host: &str, path: &str) -> Response<Body> {
        let port = self
            .url
            .port()
            .map(|port| format!(":{port}"))
            .unwrap_or_default();
        let location = format!(
            "{}://{host}{port}{path}{}",
            self.scheme(),
            self.query_suffix()
        );
        redirect(StatusCode::PERMANENT_REDIRECT, &location)
    }
}

pub struct Router<B> {
    hosts: HostConfig,
    backend: B,
    /// Kinds of address lookup failure already logged: a read role without SELECT on the table
    /// fails every lookup the same way, and one line says so.
    logged_lookup_failures: Mutex<HashSet<String>>,
}

impl<B: Backend> Router<B> {
    pub fn new(hosts: HostConfig, backend: B) -> Self {
        if let Some(preview) = hosts
            .preview
            .as_deref()
            .filter(|_| hosts.preview_shares_base())
        {
            tracing::warn!(
                "PREVIEW_HOST {preview} is under {}; previews will share its cookie scope",
                hosts.base
            );
        }
        Self {
            hosts,
            backend,
            logged_lookup_failures: Mutex::default(),
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub async fn handle(&self, parts: &Parts) -> Response<Body> {
        let head = parts.method == Method::HEAD;
        if has_line_break(parts.uri.path()) {
            return if head {
                without_body(no_route())
            } else {
                no_route()
            };
        }
        if parts.method == Method::OPTIONS {
            return preflight();
        }
        let mut response = self.answer(parts).await;
        set_static(
            response.headers_mut(),
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            "*",
        );
        response.headers_mut().insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            const { HeaderValue::from_static(EXPOSED_HEADERS) },
        );
        if head {
            without_body(response)
        } else {
            response
        }
    }

    async fn answer(&self, parts: &Parts) -> Response<Body> {
        let route = Route::of(parts);
        let timer = RequestTimer::start(route.template(), parts.method.clone());
        let probe = match route {
            Route::Health => {
                let (ok, body) = self.backend.health();
                // Fail closed: orchestrators read any 200 as ready.
                let status = if ok {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                };
                Some(json(status, &body))
            }
            // The process is up and serving; whether its dependencies are is /health.
            Route::Live => Some(json(StatusCode::OK, &serde_json::json!({ "status": "ok" }))),
            // Probes would dilute the site latency, also mistaken ones.
            Route::None { probe: true } => Some(no_route()),
            Route::Site | Route::None { probe: false } => None,
        };
        if let Some(response) = probe {
            timer.finish(response.status());
            return response;
        }

        let url = request_url(parts);
        let answered = AssertUnwindSafe(async {
            match &url {
                _ if route != Route::Site => Ok(no_route()),
                Some(url) => self.site(parts, url).await,
                None => Ok(text(StatusCode::BAD_REQUEST, "Invalid host")),
            }
        })
        .catch_unwind()
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("request handler panicked").into()));
        let response = answered.unwrap_or_else(|failure| {
            log_failure(parts, &failure);
            text(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
        });

        let elapsed = timer.finish(response.status());
        if let Some(labels) = ResponseLabels::of(response.status(), response.headers()) {
            self.backend.responded(labels, elapsed);
        }
        if response.status() == StatusCode::NOT_FOUND {
            let tag = response.extensions().get::<NotFoundTag>();
            let own_host = url
                .as_ref()
                .and_then(Url::host_str)
                .map_or("", hosts::trim_root);
            self.backend.not_found(
                tag.map_or(NotFound::Other, |tag| tag.reason),
                tag.and_then(|tag| tag.host.as_deref()).unwrap_or(own_host),
            );
        }
        response
    }

    async fn site(&self, parts: &Parts, url: &Url) -> Answer {
        let path = url.path();
        let decoded = if path.contains('%') {
            decode_uri_component(path).map(Cow::Owned)
        } else {
            Some(Cow::Borrowed(path))
        };
        let Some(decoded) = decoded.filter(|path| !path.contains('\0')) else {
            return Ok(text(StatusCode::BAD_REQUEST, "Invalid URL encoding"));
        };
        // atproto links put `at://did:...` in the path. Its empty segment cannot name a file, so
        // such a request only reaches the site's _redirects rules and its SPA or 404 fallbacks.
        let raw = decoded.strip_prefix('/');
        let Some((raw, normalized)) = raw.and_then(|raw| Some((raw, normalize_request_path(raw)?)))
        else {
            return Ok(text(StatusCode::BAD_REQUEST, "Invalid path"));
        };
        let host = hosts::trim_root(url.host_str().unwrap_or(""));
        tracing::debug!("Request: hostname={host} path={raw}");

        if let Some(site_id) = wisp_private::site_id_from_hostname(host, &self.hosts.private) {
            let request = PrivateRequest {
                site_id: &site_id,
                path: normalized,
                url,
                headers: &parts.headers,
            };
            return Ok(private(self.backend.serve_private(request).await));
        }
        if host == self.hosts.private {
            return Ok(private(wisp_private::not_found()));
        }

        let request = SiteRequest {
            parts,
            url,
            host,
            path: raw,
        };
        if host == self.hosts.shared_sites {
            return self.shared_site(&request, normalized).await;
        }
        if let Some((rkey, label)) = hosts::parse_site_address(host, &self.hosts.shared_sites) {
            return self.site_address(&request, rkey, label).await;
        }
        if let Some(preview) = self.hosts.preview.as_deref()
            && (host == preview || hosts::is_under(host, preview))
        {
            return self.preview(&request, preview).await;
        }
        self.public_domain(&request).await
    }

    async fn public_domain(&self, request: &SiteRequest<'_>) -> Answer {
        let mut own_domain = false;
        let (mapping, missing) = if let Some((hash, base)) = hosts::parse_dns_hash(request.host) {
            if base != self.hosts.base {
                return Ok(text(StatusCode::BAD_REQUEST, "Invalid base domain"));
            }
            let mapping = self.backend.custom_domain_by_hash(hash).await?;
            (mapping, NotFound::UnknownCustomDomain)
        } else if hosts::is_under(request.host, &self.hosts.base) {
            let mapping = self.backend.wisp_domain(request.host).await?;
            (mapping, NotFound::UnregisteredSubdomain)
        } else {
            own_domain = true;
            let mapping = self.backend.custom_domain(request.host).await?;
            (mapping, NotFound::UnknownCustomDomain)
        };
        let Some(mapping) = mapping else {
            return Ok(not_found(missing));
        };
        let Some(rkey) = mapping.rkey.as_deref().filter(|rkey| !rkey.is_empty()) else {
            return Ok(not_found(NotFound::UnmappedDomain));
        };
        // Only a custom domain is the site's own PDS host. A relay's domain ban matches by suffix,
        // so one ban on a wisp subdomain's site would take out every site under the base host.
        if own_domain
            && request.path == &SUBSCRIBE_REPOS_PATH[1..]
            && is_valid_rkey(rkey)
            && self.backend.is_taken_down(&mapping.did, rkey) == Some(false)
            && let Some(response) = self
                .backend
                .subscribe_repos(request.parts, request.url, &mapping.did, rkey)
                .await
        {
            return Ok(response);
        }
        self.mapped(request, &mapping.did, rkey).await
    }

    async fn preview(&self, request: &SiteRequest<'_>, preview: &str) -> Answer {
        let Some((rkey, claim)) = hosts::parse_preview(request.host, preview) else {
            return Ok(not_found(NotFound::PreviewNotFound));
        };
        let claim = format!("{claim}.{}", self.hosts.base);
        match self.backend.wisp_domain(&claim).await? {
            Some(owner) => self.mapped(request, &owner.did, rkey).await,
            None => Ok(not_found(NotFound::PreviewNotFound)),
        }
    }

    async fn mapped(&self, request: &SiteRequest<'_>, did: &str, rkey: &str) -> Answer {
        if !is_valid_rkey(rkey) {
            return Ok(text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Invalid site configuration",
            ));
        }
        self.serve(request, did, rkey, request.path, Origin::Domain)
            .await
    }

    /// Serve one public site, unless it was taken down or may have been.
    async fn serve(
        &self,
        request: &SiteRequest<'_>,
        did: &str,
        rkey: &str,
        path: &str,
        origin: Origin<'_>,
    ) -> Answer {
        match self.backend.is_taken_down(did, rkey) {
            Some(false) => {}
            Some(true) => return Ok(takedown_response(request.method())),
            None => return Ok(unavailable("Site temporarily unavailable")),
        }
        let traffic = SiteTraffic::start(did, rkey, request.method());
        let shared_path = match origin {
            Origin::Shared { base_path } => Some(base_path),
            Origin::Domain | Origin::Address => None,
        };
        let file = FileRequest {
            did,
            rkey,
            path,
            query: request.url.query(),
            method: request.method(),
            headers: &request.parts.headers,
        };
        let mut response = match self.backend.serve(file, origin).await {
            Ok(response) => response,
            Err(error) => {
                traffic.finish(StatusCode::INTERNAL_SERVER_ERROR, &HeaderMap::new());
                return Err(error.into());
            }
        };
        traffic.finish(response.status(), response.headers());
        // Only reads the site answered: probes for missing paths or sites are not visits.
        if request.method() == Method::GET && response.status().as_u16() < 400 {
            self.backend.visited(did, rkey);
        }
        if response.status() == StatusCode::NOT_FOUND {
            let reason = if response.extensions().get::<RedirectNotFound>().is_some() {
                NotFound::Redirect404
            } else {
                NotFound::FileNotFound
            };
            response.extensions_mut().insert(NotFoundTag {
                reason,
                host: shared_path.map(|path| {
                    format!("{}{}", self.hosts.shared_sites, path.trim_end_matches('/'))
                }),
            });
        }
        Ok(response)
    }

    /// `{rkey}--{label}.sites.{base}`: one of an owner's sites at its own host. A site answers at
    /// exactly one of its owner's claims; the others redirect there.
    async fn site_address(&self, request: &SiteRequest<'_>, rkey: &str, label: &str) -> Answer {
        let claim = format!("{label}.{}", self.hosts.base);
        let Some(owner) = self.backend.wisp_domain(&claim).await? else {
            return Ok(not_found(NotFound::UnregisteredSubdomain));
        };
        // Without the owner's addresses this host cannot tell its own sites from ones that moved.
        let Some(addresses) = self.addresses(&owner.did).await else {
            return Ok(unavailable("Site address temporarily unavailable"));
        };
        match addresses.canonical_claim(rkey) {
            Some(canonical) if canonical != claim => {
                let path = request.url.path();
                Ok(match hosts::site_address(canonical, rkey, &self.hosts) {
                    Some(host) => request.moved_to(&host, path),
                    // Its own claim is too long to hold this rkey, so the site lives on the shared
                    // path and not under a shorter claim.
                    None => request.moved_to(
                        &self.hosts.shared_sites,
                        &format!("/{}/{rkey}{path}", owner.did),
                    ),
                })
            }
            _ => {
                self.serve(request, &owner.did, rkey, request.path, Origin::Address)
                    .await
            }
        }
    }

    /// `sites.{base}/{identifier}/{rkey}/...`. Old shared links keep working by redirecting to the
    /// owner's address; owners without a claim, and anyone whose lookup fails, are served here.
    async fn shared_site(&self, request: &SiteRequest<'_>, path: &str) -> Answer {
        let bad = |message| Ok(text(StatusCode::BAD_REQUEST, message));
        let Some((identifier, rest)) = path.split_once('/') else {
            return bad("Invalid path format. Expected: /identifier/sitename/path");
        };
        let (rkey, file) = rest.split_once('/').unwrap_or((rest, ""));
        if !wisp_at::is_valid_identifier(identifier) {
            return bad("Invalid identifier");
        }
        if rkey.is_empty() {
            return bad("Site name required");
        }
        if !is_valid_rkey(rkey) {
            return bad("Invalid site name");
        }
        let Some(did) = self.backend.resolve(identifier).await else {
            return bad("Invalid identifier");
        };

        let addresses = self.addresses(&did).await;
        let address = addresses
            .as_deref()
            .and_then(|addresses| addresses.canonical_claim(rkey))
            .and_then(|claim| hosts::site_address(claim, rkey, &self.hosts));
        if let Some(host) = address {
            // The address puts the rkey in the host, so keep only what follows it in the path.
            let rest = request.url.path().splitn(4, '/').nth(3).unwrap_or("");
            return Ok(request.moved_to(&host, &format!("/{rest}")));
        }
        if file.is_empty() && !request.url.path().ends_with('/') {
            let location = format!("{}/{}", request.url.path(), request.query_suffix());
            return Ok(redirect(StatusCode::MOVED_PERMANENTLY, &location));
        }
        let base_path = format!("/{identifier}/{rkey}/");
        self.serve(
            request,
            &did,
            rkey,
            file,
            Origin::Shared {
                base_path: &base_path,
            },
        )
        .await
    }

    async fn addresses(&self, did: &str) -> Option<Arc<AccountAddresses>> {
        let error = match self.backend.addresses(did).await {
            Ok(addresses) => return Some(addresses),
            Err(error) => error,
        };
        let kind = error
            .downcast_ref::<sqlx::Error>()
            .and_then(error_code)
            .unwrap_or_else(|| "unknown".to_owned());
        let mut logged = self
            .logged_lookup_failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !logged.contains(&kind) {
            tracing::error!(errorKind = %kind, error = %error, "Site address lookup failed");
            logged.insert(kind);
        }
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    Health,
    Live,
    Site,
    /// No handler: a probe path or a site path asked with a method nothing answers.
    None {
        probe: bool,
    },
}

impl Route {
    fn of(parts: &Parts) -> Self {
        let path = parts.uri.path();
        let decoded = path.contains('%').then(|| decode_uri_component(path));
        let route = match decoded.flatten().as_deref().unwrap_or(path) {
            "/health" => Self::Health,
            "/live" => Self::Live,
            _ => Self::Site,
        };
        if parts.method == Method::GET || parts.method == Method::HEAD {
            route
        } else {
            Self::None {
                probe: route != Self::Site,
            }
        }
    }

    /// The matched route, the only form of a path that may be a metric label.
    fn template(self) -> &'static str {
        match self {
            Self::Health => "/health",
            Self::Live => "/live",
            Self::Site | Self::None { .. } => "/*",
        }
    }
}

/// The request's URL by the WHATWG rules, which resolve dot segments and normalize the host. `None`
/// without a Host header naming exactly a host, whatever an absolute-form target claims.
fn request_url(parts: &Parts) -> Option<Url> {
    let host = parts.headers.get(header::HOST)?.to_str().ok()?;
    if host.is_empty() || host.contains(['/', '\\', '?', '#', '@', ' ', '\t']) {
        return None;
    }
    let target = parts.uri.path_and_query()?;
    Url::parse(&format!("http://{host}{target}")).ok()
}

fn log_failure(parts: &Parts, failure: &Failure) {
    // The path only: a query can carry a share token.
    let route = format!("{} {}", parts.method, parts.uri.path());
    let error: &(dyn std::error::Error + 'static) = match failure {
        Failure::Lookup(error) => &***error,
        Failure::Internal(error) => &**error,
    };
    tracing::error!(statusCode = 500, error, "Request failed: {route}");
}

fn set_static(headers: &mut HeaderMap, name: HeaderName, value: &'static str) {
    headers.insert(name, HeaderValue::from_static(value));
}

fn respond(status: StatusCode, content_type: &'static str, body: Body) -> Response<Body> {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    set_static(response.headers_mut(), header::CONTENT_TYPE, content_type);
    response
}

fn text(status: StatusCode, message: &'static str) -> Response<Body> {
    respond(status, TEXT_PLAIN, Body::from(message))
}

/// What the answer depends on could not be read; it may be soon.
fn unavailable(message: &'static str) -> Response<Body> {
    let mut response = text(StatusCode::SERVICE_UNAVAILABLE, message);
    set_static(response.headers_mut(), header::CACHE_CONTROL, "no-store");
    set_static(response.headers_mut(), header::RETRY_AFTER, "5");
    response
}

pub(crate) fn json(status: StatusCode, body: &serde_json::Value) -> Response<Body> {
    respond(status, "application/json", Body::from(body.to_string()))
}

/// The answer to HEAD. One that does not state the length of its page says 0, as it always has.
fn without_body(mut response: Response<Body>) -> Response<Body> {
    *response.body_mut() = Body::empty();
    response
        .headers_mut()
        .entry(header::CONTENT_LENGTH)
        .or_insert(HeaderValue::from_static("0"));
    response
}

/// Whether a path decodes to one with a line break, which no route has ever matched.
fn has_line_break(path: &str) -> bool {
    path.contains('%')
        && ["%0a", "%0d", "%e2%80%a8", "%e2%80%a9"]
            .iter()
            .any(|line_break| path.to_ascii_lowercase().contains(line_break))
}

fn redirect(status: StatusCode, location: &str) -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    // Hosts and paths of a parsed URL are ASCII without controls.
    if let Ok(location) = HeaderValue::from_str(location) {
        response.headers_mut().insert(header::LOCATION, location);
    }
    response
}

fn no_route() -> Response<Body> {
    text(StatusCode::NOT_FOUND, "404 Not Found")
}

fn not_found(reason: NotFound) -> Response<Body> {
    let message = match reason {
        NotFound::UnknownCustomDomain => "Custom domain not found or not verified",
        NotFound::UnregisteredSubdomain => "Subdomain not registered",
        NotFound::UnmappedDomain => "Domain not mapped to a site",
        NotFound::PreviewNotFound => "Preview not found",
        _ => "Not found",
    };
    let mut response = text(StatusCode::NOT_FOUND, message);
    response
        .extensions_mut()
        .insert(NotFoundTag { reason, host: None });
    response
}

fn private(mut response: Response<Body>) -> Response<Body> {
    if response.status() == StatusCode::NOT_FOUND {
        response.extensions_mut().insert(NotFoundTag {
            reason: NotFound::PrivateNotFound,
            host: None,
        });
    }
    response
}

fn preflight() -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NO_CONTENT;
    let headers = response.headers_mut();
    for (name, value) in [
        (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        (header::ACCESS_CONTROL_EXPOSE_HEADERS, EXPOSED_HEADERS),
        (header::ACCESS_CONTROL_MAX_AGE, "86400"),
        (header::ACCESS_CONTROL_ALLOW_METHODS, "GET,HEAD,OPTIONS"),
        (
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            "Content-Type,Authorization",
        ),
        (header::VARY, "Access-Control-Request-Headers"),
    ] {
        set_static(headers, name, value);
    }
    response
}

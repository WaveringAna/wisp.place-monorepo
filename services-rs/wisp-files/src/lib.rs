//! Serving published sites: from a site's manifest and stored files to HTTP responses.
//!
//! The manifest decides which paths exist, so a missing file costs no storage read. Every body
//! is checked against the source CID the manifest names before it is sent, and anything storage
//! should have but does not is a retryable 503 with a repair request, never a cacheable 404.
use std::{pin::pin, sync::Arc};

use anyhow::bail;
use axum::response::Response;
use bytes::Bytes;
use futures_util::future::BoxFuture;
use http::{HeaderMap, Method, StatusCode, header};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use wisp_cache::{Cache, Unknown, request_client};
use wisp_runtime::Runtime;
use wisp_store::Store;

mod backend;
mod content;
mod engine;
mod listing;
mod request;
mod respond;
mod rules;
mod serve;
mod settings;
#[cfg(test)]
mod tests;
mod trace;
mod unavailable;

pub use settings::is_valid_mime_type;
pub use wispplace_core::record::is_record_key as is_valid_rkey;

use backend::{Sites, Storage};
use engine::Engine;
use respond::Client;
use serve::Visit;
use trace::Trace;
use unavailable::Cause;

/// How a host presents a site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin<'a> {
    /// A domain of its own: custom domains, wisp subdomains and previews.
    Domain,
    /// `{rkey}--{label}.sites.wisp.place`: at the root, but sharing a domain with other sites.
    Address,
    /// `sites.wisp.place{base_path}`, where `base_path` is `/{identifier}/{rkey}/`.
    Shared { base_path: &'a str },
}

/// A GET or HEAD request for a site already identified by its host or path.
#[derive(Clone, Copy)]
pub struct FileRequest<'a> {
    pub did: &'a str,
    pub rkey: &'a str,
    /// Decoded and normalized, without a leading slash; a trailing one asks for a directory.
    pub path: &'a str,
    /// As sent, without the question mark.
    pub query: Option<&'a str>,
    pub method: &'a Method,
    pub headers: &'a HeaderMap,
}

/// Marks a 404 that a `_redirects` rule asked for, rather than a missing file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RedirectNotFound;

/// Serves the files of published sites. Clones share their caches.
#[derive(Clone)]
pub struct FileServer(Arc<Engine<Store, Cache>>);

impl FileServer {
    pub fn new(rt: &Runtime, store: Store, cache: Cache) -> Self {
        let engine = Arc::new(Engine::new(&rt.env, store, cache));
        engine.sites.on_invalidate(engine.clone());
        Self(engine)
    }

    /// Run periodic maintenance until cancelled; the last 503 summary is logged on the way out.
    pub fn start(&self, cancel: CancellationToken) -> JoinHandle<()> {
        let engine = self.0.clone();
        tokio::spawn(async move { engine.maintain(cancel).await })
    }

    /// Answer a request. An error is unexpected; outages and missing files are responses.
    /// Dropping the future or the body abandons the work behind it.
    pub fn serve<'a>(
        &'a self,
        request: FileRequest<'a>,
        origin: Origin<'a>,
    ) -> BoxFuture<'a, anyhow::Result<Response>> {
        Box::pin(self.0.serve(request, origin))
    }

    /// A site file's decoded bytes, ignoring redirect rules and settings. `None` when the site has
    /// none within `limit`, which is checked before the body is read; an error when storage
    /// cannot say.
    pub fn read_file<'a>(
        &'a self,
        did: &'a str,
        rkey: &'a str,
        path: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, anyhow::Result<Option<Bytes>>> {
        Box::pin(self.0.read_file(did, rkey, path, limit))
    }
}

impl<S: Storage, C: Sites> Engine<S, C> {
    async fn serve(
        self: &Arc<Self>,
        request: FileRequest<'_>,
        origin: Origin<'_>,
    ) -> anyhow::Result<Response> {
        let trace = Trace::new(self.trace_requests);
        let response = self.answer(request, origin, &trace).await;
        trace.log(request.path);
        let response = response?;
        if let Some(cause) = response.extensions().get::<Cause>() {
            self.unavailable.record(request.did, request.rkey, *cause);
        }
        Ok(respond::frame(response))
    }

    async fn answer(
        self: &Arc<Self>,
        request: FileRequest<'_>,
        origin: Origin<'_>,
        trace: &Trace,
    ) -> anyhow::Result<Response> {
        let FileRequest {
            did,
            rkey,
            path,
            query,
            method,
            headers,
        } = request;
        let client = Client {
            headers,
            head: method == Method::HEAD,
            settings: None,
            shared_origin: origin != Origin::Domain,
            is_404: false,
        };
        if self.sites.is_updating(did, rkey) {
            return Ok(serve::updating_site(&client));
        }
        let site = {
            let load = pin!(self.sites.load(did, rkey));
            trace.span(|| "db:siteCache".into(), load).await
        };
        let Some((manifest, settings)) = site.map_err(|error| anyhow::anyhow!("{error:#}"))? else {
            let forwarded =
                request::header_text(headers, header::HeaderName::from_static("x-forwarded-for"));
            let visitor = request_client(forwarded.as_deref());
            return Ok(match self.sites.unknown_site(did, rkey, &visitor).await {
                Unknown::Absent => respond::not_found(&client),
                Unknown::Miss { revalidate } => serve::unknown_site(&client, revalidate),
            });
        };
        let visit = Visit {
            engine: self,
            did,
            rkey,
            manifest: &manifest,
            origin,
            client: Client {
                settings: settings.as_deref(),
                ..client
            },
            trace,
        };
        let response = visit.respond(path, query).await?;
        // Only now, so warming other pages cannot delay the one that was asked for.
        self.sites.warm_html(did, rkey, &manifest);
        Ok(response)
    }

    async fn read_file(
        self: &Arc<Self>,
        did: &str,
        rkey: &str,
        path: &str,
        limit: usize,
    ) -> anyhow::Result<Option<Bytes>> {
        let site = self.sites.load(did, rkey).await;
        let Some((manifest, _)) = site.map_err(|error| anyhow::anyhow!("{error:#}"))? else {
            return Ok(None);
        };
        let visit = Visit {
            engine: self,
            did,
            rkey,
            manifest: &manifest,
            origin: Origin::Domain,
            client: Client {
                headers: &HeaderMap::new(),
                head: false,
                settings: None,
                shared_origin: false,
                is_404: false,
            },
            trace: &Trace::new(false),
        };
        let response = visit.file(path, &settings::index_files(None)).await?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Ok(None),
            status => bail!("{path}: HTTP {status}"),
        }
        let length = response.headers()[header::CONTENT_LENGTH].to_str()?;
        if length.parse::<usize>()? > limit {
            return Ok(None);
        }
        let body = axum::body::to_bytes(response.into_body(), limit).await?;
        Ok(Some(body))
    }
}

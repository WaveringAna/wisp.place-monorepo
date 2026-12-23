//! The router's collaborators as they are in production.
use crate::address::AccountAddresses;
use crate::directory::{Directory, LookupError, Mapping};
use crate::router::Backend;
use crate::subscribe::{Source, SubscribeRepos};
use crate::takedowns::Takedowns;
use crate::visibility::{NotFound, NotFoundLog, ResponseLabels, record_not_found, record_response};
use crate::visits::Visits;
use axum::body::Body;
use bytes::Bytes;
use http::Response;
use http::request::Parts;
use std::sync::Arc;
use std::time::Duration;
use url::Url;
use wisp_cache::{Cache, EdgeHooks};
use wisp_files::{FileRequest, FileServer, Origin};
use wisp_private::{Private, PrivateRequest};
use wisp_store::Store;

/// What this edge knows of domains, takedowns and visits.
#[derive(Clone)]
pub struct Known {
    pub directory: Arc<Directory>,
    pub takedowns: Arc<Takedowns>,
    pub visits: Arc<Visits>,
}

impl EdgeHooks for Known {
    fn domain_changed(&self, domain: &str, kind: Option<&str>, custom_domain_id: Option<&str>) {
        self.directory
            .domain_changed(domain, kind, custom_domain_id);
    }

    fn addresses_changed(&self, did: &str) {
        self.directory.addresses_changed(did);
    }

    fn clear_all(&self) {
        self.directory.clear();
    }

    /// Until the list loads every site may be: background work must not fetch one that is.
    fn is_taken_down(&self, did: &str, rkey: &str) -> bool {
        self.takedowns.contains(did, rkey).unwrap_or(true)
    }

    fn recent_visits(&self) -> Vec<(String, String)> {
        let visits = self.visits.recent().into_iter();
        visits.map(|visit| (visit.did, visit.rkey)).collect()
    }
}

/// The files and accounts subscribeRepos answers from.
pub struct EventLogs {
    pub files: FileServer,
    pub directory: Arc<Directory>,
}

impl Source for EventLogs {
    async fn read(
        &self,
        did: &str,
        rkey: &str,
        path: &str,
        limit: usize,
    ) -> anyhow::Result<Option<Bytes>> {
        self.files.read_file(did, rkey, path, limit).await
    }

    async fn is_supporter(&self, did: &str) -> bool {
        self.directory.is_supporter(did).await.unwrap_or(false)
    }
}

pub struct Edge {
    pub known: Known,
    pub cache: Cache,
    pub store: Store,
    pub files: FileServer,
    pub private: Private,
    pub subscribers: SubscribeRepos<EventLogs>,
    pub not_found: NotFoundLog,
}

impl Backend for Edge {
    async fn wisp_domain(&self, domain: &str) -> Result<Option<Arc<Mapping>>, LookupError> {
        self.known.directory.wisp_domain(domain).await
    }

    async fn custom_domain(&self, domain: &str) -> Result<Option<Arc<Mapping>>, LookupError> {
        self.known.directory.custom_domain(domain).await
    }

    async fn custom_domain_by_hash(&self, hash: &str) -> Result<Option<Arc<Mapping>>, LookupError> {
        self.known.directory.custom_domain_by_hash(hash).await
    }

    async fn addresses(&self, did: &str) -> Result<Arc<AccountAddresses>, LookupError> {
        self.known.directory.addresses(did).await
    }

    async fn resolve(&self, identifier: &str) -> Option<Arc<str>> {
        self.known.directory.resolve(identifier).await
    }

    fn is_taken_down(&self, did: &str, rkey: &str) -> Option<bool> {
        self.known.takedowns.contains(did, rkey)
    }

    async fn serve(
        &self,
        request: FileRequest<'_>,
        origin: Origin<'_>,
    ) -> anyhow::Result<Response<Body>> {
        self.files.serve(request, origin).await
    }

    async fn serve_private(&self, request: PrivateRequest<'_>) -> Response<Body> {
        self.private.serve(request).await
    }

    async fn subscribe_repos(
        &self,
        request: &Parts,
        url: &Url,
        did: &str,
        rkey: &str,
    ) -> Option<Response<Body>> {
        self.subscribers.handle(request, url, did, rkey).await
    }

    fn health(&self) -> (bool, serde_json::Value) {
        let storage = self.store.read_health();
        let (ok, mut body) =
            wisp_cache::health_json(&self.cache.health(), self.cache.configured(), &storage);
        if self.known.takedowns.is_loaded() {
            return (ok, body);
        }
        body["status"] = "degraded".into();
        body["takedowns"] = "not-loaded".into();
        (false, body)
    }

    fn visited(&self, did: &str, rkey: &str) {
        self.known.visits.record(did, rkey);
    }

    fn responded(&self, labels: ResponseLabels, elapsed: Duration) {
        record_response(labels, elapsed);
    }

    fn not_found(&self, reason: NotFound, host: &str) {
        record_not_found(reason);
        self.not_found.record(reason, host);
    }
}

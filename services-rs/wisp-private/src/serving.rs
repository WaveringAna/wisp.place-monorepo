//! The request flow: credentials first, then the session, then the file.

use crate::PrivateRequest;
use crate::credentials::{
    Credential, NewSession, hash, is_secure, location_without_credentials, session_hash,
};
use crate::database::{HandoffGrant, Repository, ShareGrant};
use crate::manifest::Manifest;
use crate::responses::{SignIn, invalid_path, not_found, private};
use crate::spool::{Limits, Spool};
use axum::body::Body;
use http::{HeaderValue, Response, StatusCode, header};
use moka::sync::Cache;
use std::{sync::Arc, time::Duration};
use tokio_util::task::TaskTracker;
use wisp_runtime::Env;
use wisp_store::{Body as StoreBody, HostingConfig, Store};
use wispplace_core::{blob::mime_for, path::normalize_site_path};

const MANIFEST_CACHE_BYTES: u64 = 4 * 1024 * 1024;
const MANIFEST_TTL: Duration = Duration::from_secs(60);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// The uncached private namespace of the object store.
pub trait Files: Send + Sync + 'static {
    /// The body and its exact length, once nothing upstream can cut it short any more.
    /// `Ok(None)` is an authoritative miss.
    fn open(&self, key: &str) -> impl Future<Output = anyhow::Result<Option<(Body, u64)>>> + Send;
}

/// The object store, read to the end before anything is sent from it.
pub struct Objects {
    store: Store,
    spool: Spool,
}

impl Objects {
    pub fn new(env: &Env, store: Store) -> anyhow::Result<Self> {
        let directory = HostingConfig::resolve(env)?.cache_dir;
        Ok(Self {
            store,
            spool: Spool::new(directory, Limits::default()),
        })
    }
}

impl Files for Objects {
    async fn open(&self, key: &str) -> anyhow::Result<Option<(Body, u64)>> {
        let Some(object) = self.store.get_stream(key).await? else {
            return Ok(None);
        };
        Ok(Some(match object.body {
            StoreBody::Full(data) => {
                let length = data.len() as u64;
                (Body::from(data), length)
            }
            // Already on this machine's disk.
            StoreBody::File(file) => {
                let length = file.len();
                (Body::from_stream(file.stream(0..length)), length)
            }
            StoreBody::Stream(body) => {
                let length = object.info.size;
                (self.spool.receive(body, length).await?, length)
            }
        }))
    }
}

pub struct Serving<R, F> {
    repository: R,
    files: F,
    sign_in: SignIn,
    /// Parsed file lists by site id. An entry is only read after the database
    /// has authorized the request and confirmed that its version is current.
    manifests: Cache<String, Arc<Manifest>>,
    share_uses: TaskTracker,
}

impl<R: Repository, F: Files> Serving<R, F> {
    pub fn new(env: &Env, repository: R, files: F) -> Self {
        Self {
            repository,
            files,
            sign_in: SignIn::new(env),
            manifests: Cache::builder()
                .max_capacity(MANIFEST_CACHE_BYTES)
                .weigher(|_, manifest: &Arc<Manifest>| manifest.weight())
                .time_to_live(MANIFEST_TTL)
                .build(),
            share_uses: TaskTracker::new(),
        }
    }

    pub async fn serve(&self, request: PrivateRequest<'_>) -> Response<Body> {
        let site_id = request.site_id;
        if !is_valid_site_id(site_id) {
            return not_found();
        }
        // A path of `//host` would make the redirect below leave the site.
        let Some(path) = normalize_site_path(request.path, false)
            .filter(|_| !request.url.path().starts_with("//"))
        else {
            return invalid_path();
        };

        let secure = is_secure(request.url, request.headers);
        if let Some(credential) = Credential::from_url(request.url) {
            return self.exchange(&request, credential, secure).await;
        }
        let Some(session) = session_hash(request.headers, secure) else {
            return self.sign_in.anonymous(site_id);
        };
        match self.authorized_manifest(site_id, &session).await {
            Ok(Access::Granted(manifest)) => self.serve_file(site_id, path, &manifest).await,
            Ok(Access::SignedOut) => self.sign_in.anonymous(site_id),
            Ok(Access::InvalidManifest) => not_found(),
            Err(error) => {
                tracing::warn!(
                    siteId = site_id,
                    failureKind = "authorized-site-load-failed",
                    errorKind = error_kind(&error),
                    "[PrivateSite] Authorized site lookup failed"
                );
                not_found()
            }
        }
    }

    /// Trades a credential for a session cookie and redirects to the bare address.
    async fn exchange(
        &self,
        request: &PrivateRequest<'_>,
        credential: Credential,
        secure: bool,
    ) -> Response<Body> {
        let site_id = request.site_id;
        let (source, granted) = match &credential {
            Credential::Handoff(secret) => ("handoff", self.spend_handoff(site_id, secret).await),
            Credential::Share(token) => ("share", self.redeem_share(site_id, token).await),
        };
        match granted {
            Ok(Grant::Session { session, share_id }) => {
                if let Some(share_id) = share_id {
                    self.record_share_use(site_id, share_id);
                }
                redirect(
                    &location_without_credentials(request.url),
                    &session.cookie(secure),
                )
            }
            Ok(Grant::OtherAccount {
                token,
                audience_did,
            }) => {
                tracing::info!(siteId = site_id, "[PrivateSite] Scoped share needs sign-in");
                self.sign_in.scoped(site_id, token, &audience_did)
            }
            Ok(Grant::Denied) => {
                tracing::info!(
                    siteId = site_id,
                    source,
                    "[PrivateSite] Credential exchange denied"
                );
                not_found()
            }
            Err(error) => {
                tracing::warn!(
                    siteId = site_id,
                    failureKind = format!("{source}-exchange-failed"),
                    errorKind = error.downcast_ref().map_or("no-randomness", error_kind),
                    "[PrivateSite] Credential exchange unavailable"
                );
                not_found()
            }
        }
    }

    async fn spend_handoff(&self, site_id: &str, secret: &str) -> anyhow::Result<Grant<'_>> {
        let session = NewSession::generate()?;
        let grant = self
            .repository
            .exchange_handoff(site_id, &hash(secret), &session)
            .await?;
        Ok(match grant {
            Some(HandoffGrant::Owner) => Grant::Session {
                session,
                share_id: None,
            },
            Some(HandoffGrant::Share(share_id)) => Grant::Session {
                session,
                share_id: Some(share_id),
            },
            None => Grant::Denied,
        })
    }

    async fn redeem_share<'t>(&self, site_id: &str, token: &'t str) -> anyhow::Result<Grant<'t>> {
        let session = NewSession::generate()?;
        let grant = self
            .repository
            .exchange_share(site_id, &hash(token), &session)
            .await?;
        Ok(match grant {
            Some(ShareGrant::Session { share_id }) => Grant::Session {
                session,
                share_id: Some(share_id),
            },
            Some(ShareGrant::AudienceMismatch { audience_did }) => Grant::OtherAccount {
                token,
                audience_did,
            },
            None => Grant::Denied,
        })
    }

    /// Best effort and never awaited by the visitor; `close` waits for it.
    fn record_share_use(&self, site_id: &str, share_id: String) {
        let repository = self.repository.clone();
        let site_id = site_id.to_owned();
        self.share_uses.spawn(async move {
            if let Err(error) = repository.touch_share(&share_id).await {
                tracing::warn!(
                    siteId = site_id,
                    failureKind = "share-touch-failed",
                    errorKind = error_kind(&error),
                    "[PrivateSite] Could not record share use"
                );
            }
        });
    }

    /// The database decides on every request; the cache only spares it from
    /// sending the same file list again.
    async fn authorized_manifest(&self, site_id: &str, session: &str) -> sqlx::Result<Access> {
        let known = self.manifests.get(site_id);
        let known_version = known.as_ref().map(|manifest| manifest.version.as_str());
        let Some(authorized) = self
            .repository
            .authorize(site_id, session, known_version)
            .await?
        else {
            return Ok(Access::SignedOut);
        };
        let manifest = match authorized.files {
            None => known.filter(|manifest| manifest.version == authorized.version),
            Some(files) => Manifest::new(authorized.version, files).map(|manifest| {
                let manifest = Arc::new(manifest);
                self.manifests.insert(site_id.to_owned(), manifest.clone());
                manifest
            }),
        };
        Ok(manifest.map_or(Access::InvalidManifest, Access::Granted))
    }

    async fn serve_file(&self, site_id: &str, path: &str, manifest: &Manifest) -> Response<Body> {
        let Some((target, mime_type)) = manifest.resolve(path) else {
            return not_found();
        };
        match self
            .files
            .open(&format!("private/{site_id}/{target}"))
            .await
        {
            Ok(Some((body, length))) => {
                let mime_type = mime_type.map_or_else(|| mime_for(target), str::to_owned);
                let content_type = HeaderValue::try_from(mime_type)
                    .unwrap_or(HeaderValue::from_static("application/octet-stream"));
                let mut response = private(StatusCode::OK, body);
                let headers = response.headers_mut();
                headers.insert(header::CONTENT_TYPE, content_type);
                headers.insert(header::CONTENT_LENGTH, length.into());
                response
            }
            Ok(None) => {
                tracing::warn!(
                    siteId = site_id,
                    path = target,
                    "[PrivateSite] Stored file missing"
                );
                not_found()
            }
            Err(_) => {
                tracing::warn!(
                    siteId = site_id,
                    path = target,
                    failureKind = "private-storage-read-failed",
                    "[PrivateSite] Stored file unavailable"
                );
                not_found()
            }
        }
    }

    pub async fn close(&self) {
        self.share_uses.close();
        let settled = tokio::time::timeout(CLOSE_TIMEOUT, async {
            self.share_uses.wait().await;
            self.repository.close().await;
        });
        if settled.await.is_err() {
            tracing::error!("[PrivateSite] Database pool failed to close cleanly");
        }
    }
}

enum Access {
    Granted(Arc<Manifest>),
    /// No live session, or no such site: the two look the same.
    SignedOut,
    InvalidManifest,
}

enum Grant<'t> {
    Session {
        session: NewSession,
        share_id: Option<String>,
    },
    OtherAccount {
        token: &'t str,
        audience_did: String,
    },
    Denied,
}

fn redirect(location: &str, cookie: &str) -> Response<Body> {
    let (Ok(location), Ok(cookie)) = (
        HeaderValue::from_str(location),
        HeaderValue::from_str(cookie),
    ) else {
        return not_found();
    };
    let mut response = private(StatusCode::FOUND, Body::empty());
    response.headers_mut().insert(header::LOCATION, location);
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    response
}

/// `word-word-word-0000`: three lowercase words of 2 to 12 letters and four digits.
fn is_valid_site_id(site_id: &str) -> bool {
    let parts: Vec<&str> = site_id.split('-').collect();
    let [words @ .., number] = parts.as_slice() else {
        return false;
    };
    words.len() == 3
        && words.iter().all(|word| {
            (2..=12).contains(&word.len()) && word.bytes().all(|byte| byte.is_ascii_lowercase())
        })
        && number.len() == 4
        && number.bytes().all(|byte| byte.is_ascii_digit())
}

/// A name for the log. Driver messages can quote connection details.
fn error_kind(error: &sqlx::Error) -> &'static str {
    match error {
        sqlx::Error::Database(_) => "database",
        sqlx::Error::Io(_) => "io",
        sqlx::Error::Tls(_) => "tls",
        sqlx::Error::PoolTimedOut => "pool-timeout",
        sqlx::Error::PoolClosed => "pool-closed",
        _ => "other",
    }
}

#[cfg(test)]
mod tests;

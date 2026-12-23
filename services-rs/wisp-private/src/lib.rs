//! Private sites: one host label per site, opened by a share link or an owner
//! handoff and then by a session cookie. Every request is authorized on the
//! primary database before any file is read, and every failure answers with the
//! same uncacheable 404.

mod credentials;
mod database;
mod manifest;
mod responses;
mod serving;
mod spool;

use axum::body::Body;
use http::{HeaderMap, Response};
use std::sync::Arc;
use url::Url;
use wisp_runtime::Runtime;
use wisp_store::Store;

use database::Database;
use serving::{Objects, Serving};

pub use responses::not_found;

/// One request on a private site's own host.
pub struct PrivateRequest<'a> {
    pub site_id: &'a str,
    /// Decoded, normalized path without its leading or trailing slash.
    pub path: &'a str,
    /// The absolute request URL. Its query can carry a credential: never log it.
    pub url: &'a Url,
    pub headers: &'a HeaderMap,
}

/// Serves private sites. Clones share one database pool and one manifest cache.
#[derive(Clone)]
pub struct Private {
    serving: Arc<Serving<Database, Objects>>,
}

impl Private {
    /// Opens a pool of its own on `DATABASE_URL`: the runtime's pool may follow a
    /// read replica, which could still honour a revoked share.
    pub fn new(rt: &Runtime, store: &Store) -> anyhow::Result<Self> {
        Ok(Self {
            serving: Arc::new(Serving::new(
                &rt.env,
                Database::connect(&rt.env)?,
                Objects::new(&rt.env, store.private())?,
            )),
        })
    }

    /// Answers HEAD as GET; the caller drops the body.
    pub async fn serve(&self, request: PrivateRequest<'_>) -> Response<Body> {
        self.serving.serve(request).await
    }

    /// Settles share-use writes and closes the pool, within five seconds.
    pub async fn close(&self) {
        self.serving.close().await;
    }
}

/// The label in front of the private host, or `None` when `hostname` is not
/// exactly one label below it. The label may still not be a valid site id.
pub fn site_id_from_hostname(hostname: &str, private_host: &str) -> Option<String> {
    let label = hostname.strip_suffix(private_host)?.strip_suffix('.')?;
    (!label.is_empty() && !label.contains('.')).then(|| label.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostnames_hold_exactly_one_label() {
        let host = "priv.wisp.place";
        assert_eq!(
            site_id_from_hostname("bright-brook-fox-1234.priv.wisp.place", host).as_deref(),
            Some("bright-brook-fox-1234")
        );
        for other in [
            "priv.wisp.place",
            ".priv.wisp.place",
            "a.b.priv.wisp.place",
            "evilpriv.wisp.place",
            "sites.wisp.place",
            "evil.com",
            "",
        ] {
            assert_eq!(site_id_from_hostname(other, host), None, "{other}");
        }
    }
}

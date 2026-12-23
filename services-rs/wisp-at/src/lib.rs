//! AT Protocol reads for both services: who an identifier is, where their
//! repository lives and what is in it. Every URL here ultimately comes from
//! someone else, so all traffic goes through [`fetch::Client`].
mod blob;
pub mod fetch;
mod identity;
mod repo;
pub mod res;
#[cfg(test)]
mod test_server;

pub use blob::{
    BlobError, BlobIntegrityCode, BlobIntegrityDetails, BlobIntegrityError, BlobSource, verify_blob,
};
pub use fetch::{Client, FetchError, HttpError, Opts, Response};
pub use identity::{NoSigningKey, Pds, is_valid_identifier};
pub use repo::{
    CustomHeader, FsRecord, ListError, Listed, Lookup, LookupError, MAX_RECORD_RESPONSE_SIZE,
    RepoProbe, Settings, SiteState,
};
pub use res::{Aborted, Resources};
pub use wispplace_core::record::{self, InvalidRecord};

use anyhow::{Context, bail};
use identity::Directories;
use jacquard_common::types::crypto::PublicKey;
use std::{sync::Arc, time::Duration};
use url::{Origin, Url};
use wisp_runtime::{Env, Runtime};

const KEY_CACHE_ENTRIES: u64 = 10_000;
const KEY_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

/// Cheap to clone; clones share connections and caches.
#[derive(Clone)]
pub struct At {
    /// For other URLs that need the same protection.
    pub client: Client,
    inner: Arc<Inner>,
}

struct Inner {
    /// Whether loopback identity servers and PDSes may be used.
    local: bool,
    directories: Directories,
    rewrite: Option<Rewrite>,
    keys: moka::sync::Cache<String, PublicKey<'static>>,
}

impl At {
    /// For the hosting service.
    pub fn new(rt: &Runtime) -> anyhow::Result<Self> {
        Self::build(&rt.env, loopback_allowed(&rt.env), None)
    }

    /// For the firehose service: loopback additionally needs `LOCAL_DEV=true`,
    /// and `PDS_FETCH_REWRITE_FROM`/`_TO` apply.
    pub fn firehose(rt: &Runtime) -> anyhow::Result<Self> {
        let local = loopback_allowed(&rt.env) && is_local_dev(&rt.env);
        Self::build(&rt.env, local, Rewrite::from_env(&rt.env)?)
    }

    fn build(env: &Env, local: bool, rewrite: Option<Rewrite>) -> anyhow::Result<Self> {
        Ok(Self {
            client: Client::new(local).context("HTTP client")?,
            inner: Arc::new(Inner {
                local,
                directories: Directories::from_env(env, local),
                rewrite,
                keys: moka::sync::Cache::builder()
                    .max_capacity(KEY_CACHE_ENTRIES)
                    .time_to_live(KEY_CACHE_TTL)
                    .build(),
            }),
        })
    }
}

fn is_set(env: &Env, name: &str, value: &str) -> bool {
    env.get(name).is_some_and(|set| set == value)
}

/// Both have to be set, so that neither a forgotten flag nor a wrong
/// environment alone opens the host's own network.
fn loopback_allowed(env: &Env) -> bool {
    is_set(env, "NODE_ENV", "development") && is_set(env, "WISP_ALLOW_LOCALHOST_FETCH", "1")
}

fn is_local_dev(env: &Env) -> bool {
    is_set(env, "LOCAL_DEV", "true")
}

/// Sends requests for one PDS origin to another: the PDS in the local compose
/// stack announces a name only its containers can reach.
struct Rewrite {
    from: Origin,
    to: Url,
}

impl Rewrite {
    fn from_env(env: &Env) -> anyhow::Result<Option<Self>> {
        let set = |name: &str| env.get(name).filter(|value| !value.is_empty());
        let (from, to) = match (set("PDS_FETCH_REWRITE_FROM"), set("PDS_FETCH_REWRITE_TO")) {
            (None, None) => return Ok(None),
            (Some(from), Some(to)) => (from, to),
            _ => bail!("PDS_FETCH_REWRITE_FROM and PDS_FETCH_REWRITE_TO must be set together"),
        };
        if !is_local_dev(env) {
            bail!("PDS fetch rewriting requires LOCAL_DEV=true");
        }
        Ok(Some(Self {
            from: Url::parse(from).context("PDS_FETCH_REWRITE_FROM")?.origin(),
            to: Url::parse(to).context("PDS_FETCH_REWRITE_TO")?,
        }))
    }

    fn apply(&self, endpoint: &str) -> String {
        match Url::parse(endpoint) {
            Ok(original) if original.origin() == self.from => {
                let mut url = self.to.clone();
                url.set_path(original.path());
                url.set_query(original.query());
                url.set_fragment(original.fragment());
                let url = String::from(url);
                url.strip_suffix('/').map(str::to_owned).unwrap_or(url)
            }
            _ => endpoint.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        let own = |(name, value): &(&str, &str)| (name.to_string(), value.to_string());
        pairs.iter().map(own).collect()
    }

    async fn runtime(pairs: &[(&str, &str)]) -> Runtime {
        Runtime::new(env(pairs), false).await.unwrap()
    }

    #[tokio::test]
    async fn loopback_needs_every_flag() {
        const ALL: [(&str, &str); 3] = [
            ("NODE_ENV", "development"),
            ("WISP_ALLOW_LOCALHOST_FETCH", "1"),
            ("LOCAL_DEV", "true"),
        ];
        let rt = runtime(&ALL).await;
        assert!(At::new(&rt).unwrap().inner.local);
        assert!(At::firehose(&rt).unwrap().inner.local);
        let rt = runtime(&ALL[..2]).await;
        assert!(At::new(&rt).unwrap().inner.local);
        assert!(!At::firehose(&rt).unwrap().inner.local);
        for missing in 0..2 {
            let mut flags = ALL.to_vec();
            flags.remove(missing);
            let rt = runtime(&flags).await;
            assert!(!At::new(&rt).unwrap().inner.local);
            assert!(!At::firehose(&rt).unwrap().inner.local);
        }
        let rt = runtime(&[("NODE_ENV", "production"), ALL[1], ALL[2]]).await;
        assert!(!At::new(&rt).unwrap().inner.local);
    }

    #[tokio::test]
    async fn rewriting_is_development_only_and_all_or_nothing() {
        const FROM: (&str, &str) = ("PDS_FETCH_REWRITE_FROM", "https://pds.test");
        const TO: (&str, &str) = ("PDS_FETCH_REWRITE_TO", "http://localhost:3300/ignored");
        const LOCAL: (&str, &str) = ("LOCAL_DEV", "true");
        for refused in [&[FROM, LOCAL][..], &[TO, LOCAL], &[FROM, TO]] {
            let rt = runtime(refused).await;
            assert!(At::firehose(&rt).is_err(), "{refused:?}");
            // The hosting service never read these.
            assert!(At::new(&rt).is_ok());
        }
        let at = At::firehose(&runtime(&[FROM, TO, LOCAL]).await).unwrap();
        for (advertised, endpoint) in [
            ("https://pds.test", "http://localhost:3300"),
            ("https://pds.test/base", "http://localhost:3300/base"),
            ("https://pds.test:444", "https://pds.test:444"),
            ("https://other.test", "https://other.test"),
        ] {
            let pds = at.reachable(advertised.into());
            assert_eq!(pds.endpoint, endpoint);
            assert_eq!(pds.advertised, advertised);
        }
    }
}

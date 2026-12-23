//! The hosting service's read-only lookups of who owns which host, cached for seconds.
//!
//! Main-app publishes an invalidation when any of these change; the TTLs bound a lost one.
use crate::address::{AccountAddresses, AddressRow};
use sqlx::{PgConnection, PgPool};
use std::sync::Arc;
use std::time::Duration;
use wisp_at::At;
use wisp_cache::{Keep, LookupCache, retry_read};

/// A failed lookup, shared by every request that waited on it.
pub type LookupError = Arc<anyhow::Error>;

/// The site a domain points at; `rkey` is absent while the domain is claimed but unmapped.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Mapping {
    pub did: String,
    pub rkey: Option<String>,
}

const DOMAIN_TTL: Duration = Duration::from_secs(10);
/// Unknown and unmapped domains, so a newly mapped one appears quickly whatever `DOMAIN_TTL` is.
const UNMAPPED_TTL: Duration = Duration::from_secs(10);
const HANDLE_TTL: Duration = Duration::from_secs(10 * 60);
/// Supporters are added by hand, so minutes of staleness only delay a new one.
const SUPPORTER_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_ENTRIES: usize = 5000;

const WISP_DOMAIN: &str = "SELECT did, rkey FROM domains WHERE domain = $1 LIMIT 1";
const CUSTOM_DOMAIN: &str = "SELECT cd.did, cd.rkey
    FROM custom_domains cd
    LEFT JOIN site_cache sc ON sc.did = cd.did AND sc.rkey = cd.rkey
    WHERE cd.domain = $1 AND cd.verified = true
    ORDER BY
        (cd.rkey IS NOT NULL) DESC,
        (sc.did IS NOT NULL) DESC,
        cd.last_verified_at DESC NULLS LAST,
        cd.created_at DESC
    LIMIT 1";
const CUSTOM_DOMAIN_BY_HASH: &str =
    "SELECT did, rkey FROM custom_domains WHERE id = $1 AND verified = true LIMIT 1";
const SITE_ADDRESSES: &str = "SELECT d.domain, d.sites_default,
        d.created_at::float8 AS created_at, a.rkey AS pinned_rkey
    FROM domains d
    LEFT JOIN site_addresses a ON a.domain = d.domain AND a.did = d.did
    WHERE d.did = $1";
const SUPPORTER: &str = "SELECT EXISTS (SELECT 1 FROM supporter WHERE did = $1)";
/// Subjects whose newest `!takedown` label is neither negated nor expired. A label on one record
/// version (a cid) takes down the whole site.
const ACTIVE_TAKEDOWNS: &str = "SELECT uri FROM (
        SELECT DISTINCT ON (uri) uri, neg, exp FROM labeler_labels
        WHERE val = '!takedown' AND src = $1
        ORDER BY uri, seq DESC
    ) latest
    WHERE NOT neg AND (exp IS NULL OR exp::timestamptz > now())";
// The WAL receiver also hears from a quiet primary. A recent message alone is not enough:
// paused replay can leave a streaming receiver arbitrarily far ahead of the label table.
const STANDBY_REPLAY: &str = "SELECT pg_wal_lsn_diff(pg_last_wal_replay_lsn(), '0/0')::bigint
    FROM public.wisp_replica_receiver_status()
    WHERE pg_is_in_recovery() AND receiver_streaming
        AND clock_timestamp() - last_message_receipt_at BETWEEN interval '0' AND interval '30 seconds'
        AND NOT pg_is_wal_replay_paused()
        AND pg_last_wal_replay_lsn() >= pg_last_wal_receive_lsn()";

type Domains = LookupCache<Option<Arc<Mapping>>>;

pub struct Directory {
    db: PgPool,
    at: At,
    domains: Domains,
    custom_domains: Domains,
    handles: LookupCache<Option<Arc<str>>>,
    supporters: LookupCache<bool>,
    addresses: LookupCache<Arc<AccountAddresses>>,
}

impl Directory {
    pub fn new(db: PgPool, at: At) -> Self {
        Self {
            db,
            at,
            domains: LookupCache::new(DOMAIN_TTL, MAX_ENTRIES),
            custom_domains: LookupCache::new(DOMAIN_TTL, MAX_ENTRIES),
            handles: LookupCache::new(HANDLE_TTL, MAX_ENTRIES),
            supporters: LookupCache::new(SUPPORTER_TTL, MAX_ENTRIES),
            addresses: LookupCache::new(DOMAIN_TTL, MAX_ENTRIES),
        }
    }

    /// `domain` is lowercase, as every host the router looks up is.
    pub async fn wisp_domain(&self, domain: &str) -> Result<Option<Arc<Mapping>>, LookupError> {
        self.mapping(&self.domains, domain, WISP_DOMAIN, domain)
            .await
    }

    /// `domain` is lowercase, as every host the router looks up is.
    pub async fn custom_domain(&self, domain: &str) -> Result<Option<Arc<Mapping>>, LookupError> {
        self.mapping(&self.custom_domains, domain, CUSTOM_DOMAIN, domain)
            .await
    }

    pub async fn custom_domain_by_hash(
        &self,
        hash: &str,
    ) -> Result<Option<Arc<Mapping>>, LookupError> {
        let key = hash_key(hash);
        self.mapping(&self.custom_domains, &key, CUSTOM_DOMAIN_BY_HASH, hash)
            .await
    }

    async fn mapping(
        &self,
        cache: &Domains,
        key: &str,
        query: &'static str,
        argument: &str,
    ) -> Result<Option<Arc<Mapping>>, LookupError> {
        cache
            .get_or_fetch(key, || {
                let (db, argument) = (self.db.clone(), argument.to_owned());
                async move {
                    let row: Option<Mapping> =
                        retry_read(|| sqlx::query_as(query).bind(&argument).fetch_optional(&db))
                            .await?;
                    let keep = match &row {
                        Some(Mapping {
                            rkey: Some(rkey), ..
                        }) if !rkey.is_empty() => Keep::Default,
                        _ => Keep::For(UNMAPPED_TTL),
                    };
                    Ok((row.map(Arc::new), keep))
                }
            })
            .await
    }

    /// Every claim, default and pin that decides where an account's sites live.
    pub async fn addresses(&self, did: &str) -> Result<Arc<AccountAddresses>, LookupError> {
        self.addresses
            .get_or_fetch(did, || {
                let (db, did) = (self.db.clone(), did.to_owned());
                async move {
                    let rows: Vec<AddressRow> =
                        retry_read(|| sqlx::query_as(SITE_ADDRESSES).bind(&did).fetch_all(&db))
                            .await?;
                    Ok((Arc::new(AccountAddresses::from_rows(rows)), Keep::Default))
                }
            })
            .await
    }

    /// Cached, positive and negative alike: anyone can ask about any custom domain's owner.
    pub async fn is_supporter(&self, did: &str) -> Result<bool, LookupError> {
        self.supporters
            .get_or_fetch(did, || {
                let (db, did) = (self.db.clone(), did.to_owned());
                async move {
                    let found: bool =
                        retry_read(|| sqlx::query_scalar(SUPPORTER).bind(&did).fetch_one(&db))
                            .await?;
                    Ok((found, Keep::Default))
                }
            })
            .await
    }

    /// The DID a valid identifier names. A DID is itself; a handle that does not resolve is asked
    /// about again next time.
    pub async fn resolve(&self, identifier: &str) -> Option<Arc<str>> {
        if identifier.starts_with("did:") {
            return Some(identifier.into());
        }
        self.handles
            .get_or_fetch(identifier, || {
                let (at, handle) = (self.at.clone(), identifier.to_owned());
                async move {
                    let did = at.resolve_did(&handle).await.map(Arc::from);
                    let keep = if did.is_some() {
                        Keep::Default
                    } else {
                        Keep::No
                    };
                    Ok((did, keep))
                }
            })
            .await
            .unwrap_or_default()
    }

    /// A domain was claimed, mapped or released. `kind` is `wisp` or `custom` when the publisher
    /// said which, and `custom_id` is the hash its `<hash>.dns` host is looked up by.
    pub fn domain_changed(&self, domain: &str, kind: Option<&str>, custom_id: Option<&str>) {
        if kind != Some("custom") {
            self.domains.remove(domain);
        }
        if kind != Some("wisp") {
            self.custom_domains.remove(domain);
            if let Some(id) = custom_id {
                self.custom_domains.remove(&hash_key(id));
            }
        }
    }

    pub fn addresses_changed(&self, did: &str) {
        self.addresses.remove(did);
    }

    pub fn clear(&self) {
        self.domains.clear();
        self.custom_domains.clear();
        self.handles.clear();
        self.supporters.clear();
        self.addresses.clear();
    }

    /// Release expired entries; reads already refuse them.
    pub fn sweep(&self) {
        self.domains.sweep();
        self.custom_domains.sweep();
        self.handles.sweep();
        self.supporters.sweep();
        self.addresses.sweep();
    }
}

fn hash_key(hash: &str) -> String {
    format!("hash:{hash}")
}

/// Subjects the labeler has taken down. A missing table is an error like any other: taken for an
/// empty list, it would restore every site.
pub async fn active_takedowns(db: &PgPool, labeler: &str) -> Result<Vec<String>, sqlx::Error> {
    retry_read(|| {
        sqlx::query_scalar(ACTIVE_TAKEDOWNS)
            .bind(labeler)
            .fetch_all(db)
    })
    .await
}

/// Replay position in bytes, only for a live standby caught up with its receiver.
pub async fn standby_replay(connection: &mut PgConnection) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(STANDBY_REPLAY)
        .fetch_optional(connection)
        .await
}

/// `active_takedowns` on one connection, so they can follow a check of the server behind it.
pub async fn active_takedowns_on(
    connection: &mut PgConnection,
    labeler: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(ACTIVE_TAKEDOWNS)
        .bind(labeler)
        .fetch_all(connection)
        .await
}

/// The SQLSTATE of a database error: safe to log, unlike its message.
pub fn error_code(error: &sqlx::Error) -> Option<String> {
    error.as_database_error()?.code().map(Into::into)
}

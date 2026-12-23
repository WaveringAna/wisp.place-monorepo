//! The statements that authorize private requests, on the primary database only.
//! Each request runs one of them, and liveness is always judged by the
//! database's own clock and state: nothing here may be answered from a cache.

use crate::credentials::{NewSession, SESSION_MINUTES};
use crate::manifest::StoredFile;
use anyhow::anyhow;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::{ConnectOptions, Connection};
use std::{str::FromStr, time::Duration};
use wisp_runtime::Env;

const DEFAULT_URL: &str = "postgres://postgres:postgres@localhost:5432/wisp";
const MAX_CONNECTIONS: u32 = 5;
const IDLE_TIMEOUT: Duration = Duration::from_secs(20);
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections used more recently than this are handed out without a round trip.
const TRUSTED_IDLE: Duration = Duration::from_secs(5);
const MAX_MIME_TYPE_LENGTH: usize = 255;

macro_rules! live_site {
    () => {
        "site.state = 'ready' AND (site.expires_at IS NULL OR site.expires_at > NOW())"
    };
}

macro_rules! live_share {
    () => {
        "share.site_id = site.site_id AND share.revoked_at IS NULL \
         AND (share.expires_at IS NULL OR share.expires_at > NOW())"
    };
}

/// A site whose session just proved live.
pub struct Authorized {
    /// Changes whenever the site row does. Files are written with the row, before it goes live.
    pub version: String,
    /// `None` when the caller already holds the files of this version.
    pub files: Option<Vec<StoredFile>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HandoffGrant {
    Owner,
    Share(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum ShareGrant {
    Session {
        share_id: String,
    },
    /// The token is live but only for this account, so no session was created.
    AudienceMismatch {
        audience_did: String,
    },
}

/// What serving needs from the database; tests stand in for its failures.
pub trait Repository: Clone + Send + Sync + 'static {
    /// The site behind a live session, or `None`. Files come along unless `known_version` is current.
    fn authorize(
        &self,
        site_id: &str,
        session_hash: &str,
        known_version: Option<&str>,
    ) -> impl Future<Output = sqlx::Result<Option<Authorized>>> + Send;

    /// Spends a one-time handoff and creates its session, or does neither.
    fn exchange_handoff(
        &self,
        site_id: &str,
        handoff_hash: &str,
        session: &NewSession,
    ) -> impl Future<Output = sqlx::Result<Option<HandoffGrant>>> + Send;

    /// Creates a session for a live share token that any account may use.
    fn exchange_share(
        &self,
        site_id: &str,
        token_hash: &str,
        session: &NewSession,
    ) -> impl Future<Output = sqlx::Result<Option<ShareGrant>>> + Send;

    fn touch_share(&self, share_id: &str) -> impl Future<Output = sqlx::Result<()>> + Send;

    fn close(&self) -> impl Future<Output = ()> + Send;
}

#[derive(Clone)]
pub struct Database {
    pool: PgPool,
}

impl Database {
    /// Reads `DATABASE_URL` and nothing else; connects on first use.
    pub fn connect(env: &Env) -> anyhow::Result<Self> {
        let url = env
            .get("DATABASE_URL")
            .filter(|url| !url.is_empty())
            .map_or(DEFAULT_URL, String::as_str);
        let options = PgConnectOptions::from_str(url)
            .map_err(|_| anyhow!("invalid private sites database configuration"))?
            .disable_statement_logging();
        let pool = PgPoolOptions::new()
            .max_connections(MAX_CONNECTIONS)
            .idle_timeout(IDLE_TIMEOUT)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .test_before_acquire(false)
            .before_acquire(|connection, meta| {
                Box::pin(async move {
                    if meta.idle_for > TRUSTED_IDLE {
                        connection.ping().await?;
                    }
                    Ok(true)
                })
            })
            .connect_lazy_with(options);
        Ok(Self { pool })
    }
}

type AuthorizedRow = (String, Option<Vec<String>>, Option<Vec<Option<String>>>);

impl Repository for Database {
    async fn authorize(
        &self,
        site_id: &str,
        session_hash: &str,
        known_version: Option<&str>,
    ) -> sqlx::Result<Option<Authorized>> {
        let row: Option<AuthorizedRow> = sqlx::query_as(concat!(
            "WITH live AS (
                SELECT site.site_id,
                    extract(epoch FROM site.created_at)::TEXT || '/' ||
                    extract(epoch FROM site.updated_at)::TEXT AS version
                FROM private_sites AS site
                JOIN private_site_sessions AS session ON session.site_id = site.site_id
                LEFT JOIN private_site_shares AS share ON share.share_id = session.share_id
                WHERE site.site_id = $1
                  AND session.secret_hash = $2
                  AND session.expires_at > NOW()
                  AND ",
            live_site!(),
            " AND (
                    (session.kind = 'owner' AND session.owner_did = site.owner_did
                        AND session.share_id IS NULL)
                    OR (session.kind = 'share' AND session.share_id IS NOT NULL AND ",
            live_share!(),
            ")
                  )
                LIMIT 1
            )
            SELECT live.version, listed.paths, listed.mime_types
            FROM live
            CROSS JOIN LATERAL (
                SELECT array_agg(file.path) AS paths, array_agg(file.mime_type) AS mime_types
                FROM private_site_files AS file
                WHERE file.site_id = live.site_id AND live.version IS DISTINCT FROM $3
            ) AS listed"
        ))
        .bind(site_id)
        .bind(session_hash)
        .bind(known_version)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|(version, paths, mime_types)| Authorized {
            files: (known_version != Some(&version)).then(|| {
                paths
                    .unwrap_or_default()
                    .into_iter()
                    .zip(mime_types.unwrap_or_default())
                    .map(|(path, mime_type)| StoredFile {
                        path,
                        mime_type: mime_type.as_deref().and_then(safe_mime_type),
                    })
                    .collect()
            }),
            version,
        }))
    }

    async fn exchange_handoff(
        &self,
        site_id: &str,
        handoff_hash: &str,
        session: &NewSession,
    ) -> sqlx::Result<Option<HandoffGrant>> {
        let row: Option<(Option<String>,)> = sqlx::query_as(concat!(
            "WITH consumed AS (
                UPDATE private_site_handoffs AS handoff
                SET consumed_at = NOW()
                FROM private_sites AS site
                WHERE handoff.secret_hash = $2
                  AND handoff.site_id = $1
                  AND handoff.consumed_at IS NULL
                  AND handoff.expires_at > NOW()
                  AND site.site_id = handoff.site_id
                  AND ",
            live_site!(),
            " AND (
                    (handoff.owner_did = site.owner_did AND handoff.share_id IS NULL)
                    OR (handoff.owner_did IS NULL AND EXISTS (
                        SELECT 1 FROM private_site_shares AS share
                        WHERE share.share_id = handoff.share_id AND ",
            live_share!(),
            "))
                  )
                RETURNING handoff.site_id, handoff.owner_did, handoff.share_id
            )
            INSERT INTO private_site_sessions
                (session_id, secret_hash, site_id, kind, owner_did, share_id, expires_at)
            SELECT $3, $4, site_id, CASE WHEN owner_did IS NULL THEN 'share' ELSE 'owner' END,
                owner_did, share_id, NOW() + make_interval(mins => $5)
            FROM consumed
            RETURNING share_id"
        ))
        .bind(site_id)
        .bind(handoff_hash)
        .bind(&session.id)
        .bind(&session.secret_hash)
        .bind(SESSION_MINUTES as i32)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|(share_id,)| share_id.map_or(HandoffGrant::Owner, HandoffGrant::Share)))
    }

    async fn exchange_share(
        &self,
        site_id: &str,
        token_hash: &str,
        session: &NewSession,
    ) -> sqlx::Result<Option<ShareGrant>> {
        let row: Option<(String, Option<String>)> = sqlx::query_as(concat!(
            "WITH candidate AS (
                SELECT site.site_id, share.share_id, share.audience_did
                FROM private_sites AS site
                JOIN private_site_shares AS share ON ",
            live_share!(),
            " WHERE site.site_id = $1 AND share.token_hash = $2 AND ",
            live_site!(),
            " LIMIT 1
            ), created AS (
                INSERT INTO private_site_sessions
                    (session_id, secret_hash, site_id, kind, share_id, expires_at)
                SELECT $3, $4, site_id, 'share', share_id, NOW() + make_interval(mins => $5)
                FROM candidate
                WHERE audience_did IS NULL
                RETURNING share_id
            )
            SELECT share_id, NULL AS audience_did FROM created
            UNION ALL
            SELECT share_id, audience_did FROM candidate WHERE audience_did IS NOT NULL"
        ))
        .bind(site_id)
        .bind(token_hash)
        .bind(&session.id)
        .bind(&session.secret_hash)
        .bind(SESSION_MINUTES as i32)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|(share_id, audience_did)| match audience_did {
            Some(audience_did) => ShareGrant::AudienceMismatch { audience_did },
            None => ShareGrant::Session { share_id },
        }))
    }

    async fn touch_share(&self, share_id: &str) -> sqlx::Result<()> {
        sqlx::query("UPDATE private_site_shares SET last_used_at = NOW() WHERE share_id = $1")
            .bind(share_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn close(&self) {
        self.pool.close().await;
    }
}

/// Older rows can hold any text, and this value becomes a response header. As in
/// TypeScript a blank one stays: it is sent as an empty Content-Type.
fn safe_mime_type(value: &str) -> Option<String> {
    let safe = !value.is_empty()
        && value.len() <= MAX_MIME_TYPE_LENGTH
        && value.bytes().all(|byte| matches!(byte, b' '..=b'~'));
    safe.then(|| value.trim_matches(' ').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_types_reach_the_header_as_in_typescript() {
        let golden: serde_json::Value =
            serde_json::from_str(include_str!("../tests/golden/typescript.json")).unwrap();
        for case in golden["mimeTypes"].as_array().unwrap() {
            let (stored, header) = (case[0].as_str(), case[1].as_str());
            assert_eq!(
                stored.and_then(safe_mime_type).as_deref(),
                header,
                "{stored:?}"
            );
        }
    }

    #[test]
    fn a_bad_url_is_reported_without_its_contents() {
        let env = Env::from([(
            "DATABASE_URL".into(),
            "postgres://u:hunter2@h:port/x".into(),
        )]);
        let error = Database::connect(&env).err().unwrap();
        assert!(!format!("{error:?}").contains("hunter2"));
    }

    #[tokio::test]
    async fn only_the_primary_is_ever_used() {
        let env = Env::from([
            ("DATABASE_URL".into(), "postgres://u@primary/x".into()),
            ("DATABASE_READ_URL".into(), "postgres://u@replica/x".into()),
        ]);
        let database = Database::connect(&env).unwrap();
        assert_eq!(database.pool.connect_options().get_host(), "primary");
    }
}

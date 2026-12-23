//! Production adapters for the two authorities a leader must hold.

use std::{str::FromStr, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use redis::Value;
use sqlx::{ConnectOptions, Connection, PgConnection, Row, postgres::PgConnectOptions};

use super::{PrimarySession, RedisLease, config::SupervisorConfig};
use crate::bounded_redis::{BoundedRedis, integer_reply, string_reply};

const ACQUIRE_LEASE_SCRIPT: &str = "
if redis.call('set', KEYS[1], ARGV[1], 'NX', 'PX', tonumber(ARGV[2])) then
  return redis.call('incr', KEYS[2])
end
return 0
";

const RENEW_LEASE_SCRIPT: &str = "
if redis.call('get', KEYS[1]) == ARGV[1] then
  return redis.call('set', KEYS[1], ARGV[1], 'XX', 'PX', tonumber(ARGV[2]))
end
return false
";

const RELEASE_LEASE_SCRIPT: &str = "
if redis.call('get', KEYS[1]) == ARGV[1] then
  return redis.call('del', KEYS[1])
end
return 0
";

pub struct Lease {
    redis: BoundedRedis,
    lease_key: String,
    epoch_key: String,
    token: String,
    ttl: String,
}

impl Lease {
    pub fn new(config: &SupervisorConfig) -> Result<Self> {
        Ok(Self {
            redis: BoundedRedis::new(&config.redis_url, config.command_timeout)?,
            lease_key: config.redis_lease_key.clone(),
            epoch_key: config.redis_epoch_key.clone(),
            token: uuid::Uuid::new_v4().to_string(),
            ttl: config.lease_ttl.as_millis().to_string(),
        })
    }
}

impl RedisLease for Lease {
    async fn acquire(&mut self) -> Result<Option<i64>> {
        let keys = [self.lease_key.as_str(), self.epoch_key.as_str()];
        let reply = self
            .redis
            .eval(ACQUIRE_LEASE_SCRIPT, &keys, &[&self.token, &self.ttl])
            .await?;
        Ok(match reply {
            Value::Nil | Value::Int(0) => None,
            // An unreadable epoch is reported as an invalid one, which fails closed.
            reply => Some(integer_reply(&reply).unwrap_or(-1)),
        })
    }

    async fn renew(&mut self) -> Result<bool> {
        // Repeating a renewal is safe: the script extends the lease only while it holds this token.
        let reply = self
            .redis
            .eval_resending(
                RENEW_LEASE_SCRIPT,
                &[&self.lease_key],
                &[&self.token, &self.ttl],
            )
            .await?;
        Ok(string_reply(&reply) == Some("OK"))
    }

    async fn release(&mut self) -> Result<bool> {
        let reply = self
            .redis
            .eval(RELEASE_LEASE_SCRIPT, &[&self.lease_key], &[&self.token])
            .await?;
        Ok(integer_reply(&reply) == Some(1))
    }

    async fn close(&mut self) {
        self.redis.close().await;
    }
}

/// One dedicated primary connection holding a session-level advisory lock.
pub struct AdvisorySession {
    options: PgConnectOptions,
    timeout: Duration,
    lock_id: i64,
    connection: Option<PgConnection>,
    /// The backend and role that took the lock.
    holder: Option<Backend>,
}

#[derive(Debug, PartialEq, Eq)]
struct Backend {
    pid: i32,
    role: String,
}

impl AdvisorySession {
    pub fn new(database_url: &str, lock_id: i64, timeout: Duration) -> Result<Self> {
        Ok(Self {
            options: PgConnectOptions::from_str(database_url)
                .map_err(|_| anyhow!("Invalid DATABASE_URL"))?
                .disable_statement_logging(),
            timeout,
            lock_id,
            connection: None,
            holder: None,
        })
    }

    async fn connection(&mut self) -> Result<&mut PgConnection> {
        if self.connection.is_none() {
            let connection = self
                .options
                .connect()
                .await
                .context("Postgres connect failed")?;
            self.connection = Some(connection);
        }
        Ok(self.connection.as_mut().expect("connected above"))
    }

    /// The backend behind the current session, if it can write to the primary.
    async fn primary_backend(&mut self) -> Result<Option<Backend>> {
        let row = sqlx::query(
            "SELECT NOT pg_is_in_recovery()
                AND current_setting('transaction_read_only') = 'off'
                AND has_database_privilege(current_user, current_database(), 'CONNECT') AS primary,
                pg_backend_pid() AS pid,
                current_user::text AS role",
        )
        .fetch_one(self.connection().await?)
        .await?;
        let is_primary: bool = row.try_get("primary")?;
        Ok(is_primary.then_some(Backend {
            pid: row.try_get("pid")?,
            role: row.try_get("role")?,
        }))
    }
}

impl PrimarySession for AdvisorySession {
    async fn acquire(&mut self) -> Result<bool> {
        let Some(backend) = self.primary_backend().await? else {
            return Ok(false);
        };
        let lock_id = self.lock_id;
        let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(lock_id)
            .fetch_one(self.connection().await?)
            .await?;
        self.holder = locked.then_some(backend);
        Ok(locked)
    }

    async fn verify(&mut self) -> Result<bool> {
        if self.holder.is_none() || self.connection.is_none() {
            return Ok(false);
        }
        if self.primary_backend().await? != self.holder {
            return Ok(false);
        }
        let lock_id = self.lock_id;
        // Bigint advisory locks use objsubid 1; 2 is the two-integer-key API.
        let held: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM pg_locks
                WHERE pid = pg_backend_pid()
                    AND locktype = 'advisory'
                    AND granted
                    AND objsubid = 1
                    AND ((classid::bigint << 32) | objid::bigint) = $1
            )",
        )
        .bind(lock_id)
        .fetch_one(self.connection().await?)
        .await?;
        Ok(held)
    }

    async fn release(&mut self) -> Result<()> {
        if self.holder.is_none() {
            return Ok(());
        }
        let lock_id = self.lock_id;
        let unlocked: bool = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
            .bind(lock_id)
            .fetch_one(self.connection().await?)
            .await?;
        ensure!(unlocked, "Postgres advisory unlock was not confirmed");
        self.holder = None;
        Ok(())
    }

    fn reset(&mut self) {
        self.holder = None;
        self.connection = None;
    }

    async fn close(&mut self) {
        self.holder = None;
        if let Some(connection) = self.connection.take() {
            let _ = tokio::time::timeout(self.timeout, connection.close()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bounded_redis::tests::{Answer, DROP, NIL, OK, ScriptedRedis},
        supervisor::advisory_lock_id,
    };

    async fn scripted_lease(scripts: &[&[Answer]]) -> (ScriptedRedis, Lease) {
        let server = ScriptedRedis::start(scripts).await;
        let lease = Lease {
            redis: BoundedRedis::new(&server.url, Duration::from_secs(5)).unwrap(),
            lease_key: "lease".to_owned(),
            epoch_key: "epoch".to_owned(),
            token: "token".to_owned(),
            ttl: "30000".to_owned(),
        };
        (server, lease)
    }

    #[tokio::test]
    async fn a_renewal_survives_a_dropped_connection_with_the_same_token() {
        let (mut server, mut lease) = scripted_lease(&[&[OK, DROP], &[OK]]).await;
        assert!(lease.renew().await.unwrap());
        assert!(lease.renew().await.unwrap());
        let renewal = ["EVAL", RENEW_LEASE_SCRIPT, "1", "lease", "token", "30000"];
        let received = server.received();
        assert!(received.iter().all(|(_, command)| *command == renewal));
        let connections: Vec<_> = received.iter().map(|(index, _)| *index).collect();
        assert_eq!(connections, [0, 0, 1]);
    }

    #[tokio::test]
    async fn a_lease_taken_over_during_the_drop_is_lost() {
        let (mut server, mut lease) = scripted_lease(&[&[DROP], &[NIL], &[OK]]).await;
        assert!(!lease.renew().await.unwrap());
        assert_eq!(server.connections(), [0, 1]);
    }

    #[tokio::test]
    async fn acquisition_and_release_are_sent_once() {
        let (mut server, mut lease) = scripted_lease(&[&[DROP], &[OK]]).await;
        assert!(lease.acquire().await.is_err());
        assert_eq!(server.connections(), [0]);

        let (mut server, mut lease) = scripted_lease(&[&[DROP], &[OK]]).await;
        assert!(lease.release().await.is_err());
        assert_eq!(server.connections(), [0]);
    }

    #[tokio::test]
    async fn the_session_lock_is_exclusive_verified_and_dies_with_its_session() {
        let Ok(url) = std::env::var("FIREHOSE_TEST_DATABASE_URL") else {
            return;
        };
        let lock_id = advisory_lock_id(&format!("test:{}", uuid::Uuid::new_v4()));
        let session = || AdvisorySession::new(&url, lock_id, Duration::from_secs(3)).unwrap();
        let (mut first, mut second) = (session(), session());

        assert!(!first.verify().await.unwrap());
        assert!(first.acquire().await.unwrap());
        assert!(first.verify().await.unwrap());
        assert!(!second.acquire().await.unwrap());
        assert!(!second.verify().await.unwrap());

        first.release().await.unwrap();
        assert!(!first.verify().await.unwrap());
        assert!(second.acquire().await.unwrap());
        assert!(second.verify().await.unwrap());

        // Dropping an uncertain session gives its lock up without a statement.
        second.reset();
        let mut reacquired = false;
        for _ in 0..50 {
            reacquired = first.acquire().await.unwrap();
            if reacquired {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(reacquired);
        first.close().await;
        second.close().await;
    }

    #[tokio::test]
    async fn a_read_only_session_is_not_a_primary() {
        let Ok(url) = std::env::var("FIREHOSE_TEST_DATABASE_URL") else {
            return;
        };
        let separator = if url.contains('?') { '&' } else { '?' };
        let url = format!("{url}{separator}options=-c%20default_transaction_read_only%3Don");
        let mut session = AdvisorySession::new(&url, 1, Duration::from_secs(3)).unwrap();
        assert!(!session.acquire().await.unwrap());
        session.close().await;
    }
}

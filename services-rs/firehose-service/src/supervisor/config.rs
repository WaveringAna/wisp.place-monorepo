use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use wisp_runtime::Env;

use crate::config::{
    bounded_integer, first_nonempty, has_fragment, has_hostname, has_query, parse_integer,
    parse_url,
};

const DEFAULT_LEASE_KEY: &str = "wisp:firehose-leader";
const DEFAULT_EPOCH_KEY: &str = "wisp:firehose-leader-epoch";
const DEFAULT_ADVISORY_LOCK_KEY: &str = "wisp:firehose-leader";

/// Only the supervisor's authority configuration; no worker or storage settings are read.
#[derive(Clone, Debug)]
pub struct SupervisorConfig {
    pub redis_url: String,
    pub database_url: String,
    pub redis_lease_key: String,
    pub redis_epoch_key: String,
    pub advisory_lock_id: i64,
    pub lease_ttl: Duration,
    pub renew_interval: Duration,
    pub poll_interval: Duration,
    pub command_timeout: Duration,
    pub parent_pid: u32,
    pub watchdog_path: Option<String>,
}

/// A namespace-init PID cannot be killed by its in-namespace supervisor.
pub fn ensure_signallable_worker_pid(pid: u32) -> Result<()> {
    ensure!(
        pid > 1,
        "Leadership-supervised firehose worker must run below a real init process"
    );
    Ok(())
}

pub fn advisory_lock_id(key: &str) -> i64 {
    let digest: [u8; 32] = Sha256::digest(key).into();
    let (prefix, _) = digest
        .split_first_chunk()
        .expect("a digest is longer than 8 bytes");
    i64::from_be_bytes(*prefix) & i64::MAX
}

fn required_url(env: &Env, field: &str, schemes: &[&str], allow_query: bool) -> Result<String> {
    let value = env
        .get(field)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("{field} is required"))?;
    let url = parse_url(value, field)?;
    if !schemes.contains(&url.scheme())
        || !has_hostname(&url)
        || has_fragment(&url)
        || (!allow_query && has_query(&url))
    {
        bail!("Invalid {field}");
    }
    Ok(value.clone())
}

fn bounded_name(env: &Env, field: &str, fallback: &str) -> Result<String> {
    let name = env.get(field).map_or(fallback, String::as_str);
    let valid = (1..=256).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b":_./-".contains(&b));
    ensure!(valid, "Invalid {field}");
    Ok(name.to_owned())
}

fn parent_pid(env: &Env, args: &[String]) -> Result<u32> {
    let value = args
        .iter()
        .find_map(|arg| arg.strip_prefix("--parent-pid="))
        .or_else(|| env.get("SUPERVISOR_PARENT_PID").map(String::as_str))
        .and_then(parse_integer)
        .context("SUPERVISOR_PARENT_PID is required")?;
    u32::try_from(value)
        .ok()
        .filter(|pid| *pid > 0)
        .context("Invalid SUPERVISOR_PARENT_PID")
}

impl SupervisorConfig {
    pub fn resolve(env: &Env, args: &[String]) -> Result<Self> {
        let milliseconds = |name: &str, fallback, minimum, maximum| {
            Duration::from_millis(bounded_integer(env.get(name), fallback, minimum, maximum))
        };
        let parent_pid = parent_pid(env, args)?;
        let redis_url = required_url(env, "REDIS_URL", &["redis", "rediss"], false)?;
        let database_url = required_url(env, "DATABASE_URL", &["postgres", "postgresql"], true)?;

        let lease_ttl = milliseconds("LEADER_TTL_MS", 30_000, 1_000, 300_000);
        let renew_interval = milliseconds("LEADER_RENEW_INTERVAL_MS", 10_000, 100, 299_999)
            .min((lease_ttl / 2).max(Duration::from_millis(100)));
        let command_timeout = milliseconds("SUPERVISOR_COMMAND_TIMEOUT_MS", 2_000, 50, 30_000);
        ensure!(
            command_timeout < lease_ttl,
            "SUPERVISOR_COMMAND_TIMEOUT_MS must be below LEADER_TTL_MS"
        );

        let redis_lease_key = bounded_name(env, "SUPERVISOR_REDIS_LEASE_KEY", DEFAULT_LEASE_KEY)?;
        let redis_epoch_key = bounded_name(env, "SUPERVISOR_REDIS_EPOCH_KEY", DEFAULT_EPOCH_KEY)?;
        ensure!(
            redis_lease_key != redis_epoch_key,
            "SUPERVISOR_REDIS_LEASE_KEY and epoch key must differ"
        );
        let advisory_lock_key = bounded_name(
            env,
            "SUPERVISOR_ADVISORY_LOCK_KEY",
            DEFAULT_ADVISORY_LOCK_KEY,
        )?;

        Ok(Self {
            redis_url,
            database_url,
            redis_lease_key,
            redis_epoch_key,
            advisory_lock_id: advisory_lock_id(&advisory_lock_key),
            lease_ttl,
            renew_interval,
            poll_interval: milliseconds("LEADER_POLL_INTERVAL_MS", 5_000, 100, 60_000),
            command_timeout,
            parent_pid,
            watchdog_path: first_nonempty(
                env,
                &[
                    "FIREHOSE_WATCHDOG_PATH",
                    "LEADERSHIP_WATCHDOG_PATH",
                    "WATCHDOG_PATH",
                ],
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(overrides: &[(&str, &str)]) -> Env {
        [
            ("REDIS_URL", "rediss://redis.example.invalid:6379/0"),
            (
                "DATABASE_URL",
                "postgres://user:password@db.example.invalid:5432/wisp?sslmode=require",
            ),
            ("SUPERVISOR_PARENT_PID", "1234"),
        ]
        .iter()
        .chain(overrides)
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
    }

    #[test]
    fn resolves_authority_settings_without_worker_configuration() {
        let config = SupervisorConfig::resolve(&env(&[]), &["--parent-pid=99".to_owned()]).unwrap();
        assert_eq!(config.parent_pid, 99);
        assert!(config.database_url.contains("sslmode=require"));
        assert!(config.command_timeout < config.lease_ttl);
        assert_eq!(config.renew_interval, Duration::from_secs(10));
        // The TypeScript supervisor's lock id, so both exclude each other during a rollout.
        assert_eq!(config.advisory_lock_id, 5_648_461_287_199_298_605);
    }

    #[test]
    fn rejects_unusable_authority_settings() {
        for (overrides, message) in [
            (
                &[("SUPERVISOR_PARENT_PID", "")][..],
                "SUPERVISOR_PARENT_PID is required",
            ),
            (
                &[("SUPERVISOR_PARENT_PID", "0")],
                "Invalid SUPERVISOR_PARENT_PID",
            ),
            (&[("REDIS_URL", "")], "REDIS_URL is required"),
            (
                &[("REDIS_URL", "redis://h/0?password=x")],
                "Invalid REDIS_URL",
            ),
            (&[("DATABASE_URL", "mysql://h/db")], "Invalid DATABASE_URL"),
            (
                &[
                    ("LEADER_TTL_MS", "1000"),
                    ("SUPERVISOR_COMMAND_TIMEOUT_MS", "1000"),
                ],
                "SUPERVISOR_COMMAND_TIMEOUT_MS must be below LEADER_TTL_MS",
            ),
            (
                &[
                    ("SUPERVISOR_REDIS_EPOCH_KEY", "same"),
                    ("SUPERVISOR_REDIS_LEASE_KEY", "same"),
                ],
                "SUPERVISOR_REDIS_LEASE_KEY and epoch key must differ",
            ),
        ] {
            let error = SupervisorConfig::resolve(&env(overrides), &[]).unwrap_err();
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn rejects_a_worker_that_is_namespace_init() {
        assert!(ensure_signallable_worker_pid(1).is_err());
        assert!(ensure_signallable_worker_pid(0).is_err());
        assert!(ensure_signallable_worker_pid(2).is_ok());
    }
}

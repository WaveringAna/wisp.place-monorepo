//! Environment configuration, resolved once at startup as a pure function. Storage, writer and
//! revalidation settings belong to the crates that use them.
//!
//! Errors never echo a raw value because endpoint URLs can contain credentials.

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use url::Url;
use wisp_relay::SourceMode;
use wisp_repair::QueueOptions;
use wisp_runtime::Env;
use wispplace_core::identity::is_loopback_host;

const DEFAULT_DATABASE_URL: &str = "postgres://postgres:postgres@localhost:5432/wisp";
const DEFAULT_FIREHOSE_SERVICE: &str = "wss://bsky.network";

#[derive(Clone, Debug)]
pub struct Config {
    pub database_url: String,

    pub source_mode: SourceMode,
    pub firehose_service: String,
    pub firehose_service_secondary: Option<String>,
    pub max_concurrency: usize,
    pub max_pending_events: usize,
    pub drain_grace: Duration,

    pub health_port: u16,
    pub redis_url: Option<String>,
    pub queue: QueueOptions,
    pub leader: LeaderConfig,

    pub is_db_fill_only: bool,
    pub is_backfill: bool,
    pub backfill_concurrency: usize,
    pub hydrant_url: Option<String>,
}

#[derive(Clone, Debug)]
pub struct LeaderConfig {
    pub election: bool,
    pub supervised: bool,
    pub supervisor_path: Option<String>,
    pub ttl: Duration,
    pub renew_interval: Duration,
    pub poll_interval: Duration,
    pub cursor_save_interval: Duration,
}

impl LeaderConfig {
    /// Whether this process checkpoints its cursor under a leadership authority.
    pub fn has_authority(&self) -> bool {
        self.election || self.supervised
    }
}

struct Context {
    production: bool,
    development_or_test: bool,
}

/// Parses canonical nonnegative decimals; anything else is not an integer.
pub(crate) fn parse_integer(value: &str) -> Option<u64> {
    let canonical = value == "0"
        || (!value.starts_with('0')
            && !value.is_empty()
            && value.bytes().all(|b| b.is_ascii_digit()));
    canonical.then(|| value.parse().ok()).flatten()
}

pub(crate) fn bounded_integer(
    value: Option<&String>,
    fallback: u64,
    minimum: u64,
    maximum: u64,
) -> u64 {
    value
        .and_then(|value| parse_integer(value))
        .filter(|parsed| (minimum..=maximum).contains(parsed))
        .unwrap_or(fallback)
}

fn strict_boolean(value: Option<&String>, fallback: bool, field: &str) -> Result<bool> {
    match value.map(String::as_str) {
        None => Ok(fallback),
        Some("true") => Ok(true),
        Some("false") => Ok(false),
        Some(_) => bail!("Invalid {field}"),
    }
}

fn bounded_name(value: Option<&String>, fallback: &str, field: &str) -> Result<String> {
    let name = value.map_or(fallback, String::as_str);
    let valid = (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'));
    if !valid {
        bail!("Invalid {field}");
    }
    Ok(name.to_owned())
}

pub(crate) fn parse_url(value: &str, field: &str) -> Result<Url> {
    Url::parse(value).map_err(|_| anyhow!("Invalid {field}"))
}

pub(crate) fn has_hostname(url: &Url) -> bool {
    url.host_str().is_some_and(|host| !host.is_empty())
}

pub(crate) fn has_query(url: &Url) -> bool {
    url.query().is_some_and(|query| !query.is_empty())
}

pub(crate) fn has_fragment(url: &Url) -> bool {
    url.fragment().is_some_and(|fragment| !fragment.is_empty())
}

fn has_forbidden_parts(url: &Url) -> bool {
    !url.username().is_empty()
        || url.password().is_some_and(|password| !password.is_empty())
        || has_query(url)
        || has_fragment(url)
}

fn validate_relay_url(value: &str, field: &str, production: bool) -> Result<String> {
    let url = parse_url(value, field)?;
    let scheme_allowed = url.scheme() == "wss" || (url.scheme() == "ws" && !production);
    if !scheme_allowed || !has_hostname(&url) || has_forbidden_parts(&url) {
        bail!("Invalid {field}");
    }
    Ok(value.to_owned())
}

/// HTTPS, or HTTP to a loopback host outside production.
fn validate_http_url(
    value: Option<&String>,
    field: &str,
    production: bool,
) -> Result<Option<String>> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let url = parse_url(value, field)?;
    let scheme_allowed = url.scheme() == "https"
        || (!production && url.scheme() == "http" && is_loopback_host(&url));
    if !scheme_allowed || !has_hostname(&url) || has_forbidden_parts(&url) {
        bail!("Invalid {field}");
    }
    Ok(Some(value.clone()))
}

fn validate_redis_url(value: Option<&String>) -> Result<Option<String>> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let url = parse_url(value, "REDIS_URL")?;
    if !matches!(url.scheme(), "redis" | "rediss")
        || !has_hostname(&url)
        || has_query(&url)
        || has_fragment(&url)
    {
        bail!("Invalid REDIS_URL");
    }
    Ok(Some(value.clone()))
}

fn resolve_database_url(env: &Env, production: bool) -> Result<String> {
    let fallback = if production { "" } else { DEFAULT_DATABASE_URL };
    let value = env.get("DATABASE_URL").map_or(fallback, String::as_str);
    if production && value.is_empty() {
        bail!("DATABASE_URL is required in production");
    }
    let url = parse_url(value, "DATABASE_URL")?;
    if !matches!(url.scheme(), "postgres" | "postgresql") || !has_hostname(&url) {
        bail!("Invalid DATABASE_URL");
    }
    Ok(value.to_owned())
}

fn resolve_queue(env: &Env, leader_ttl: Duration) -> Result<QueueOptions> {
    let max_len = |name: &str| bounded_integer(env.get(name), 10_000, 1, 1_000_000);
    let name = |field: &str, fallback: String| bounded_name(env.get(field), &fallback, field);
    let defaults = QueueOptions::default();
    Ok(QueueOptions {
        revalidate_stream: name("WISP_REVALIDATE_STREAM", defaults.revalidate_stream)?,
        group: name("WISP_REVALIDATE_GROUP", defaults.group)?,
        dlq_stream: name("WISP_REVALIDATE_DLQ_STREAM", defaults.dlq_stream)?,
        stream_max_len: max_len("WISP_REVALIDATE_STREAM_MAXLEN"),
        dedupe_ttl_seconds: bounded_integer(
            env.get("WISP_REVALIDATE_DEDUPE_TTL_SECONDS"),
            60,
            1,
            86_400,
        ),
        dlq_max_len: max_len("WISP_REVALIDATE_DLQ_STREAM_MAXLEN"),
        // Well under the leader lease, so a slow Redis cannot outlast leadership.
        command_timeout: (leader_ttl / 4).clamp(Duration::from_millis(100), Duration::from_secs(5)),
    })
}

fn resolve_leader(env: &Env, production: bool, has_redis: bool) -> Result<LeaderConfig> {
    let ttl_ms = bounded_integer(env.get("LEADER_TTL_MS"), 30_000, 1_000, 300_000);
    let configured_renew =
        bounded_integer(env.get("LEADER_RENEW_INTERVAL_MS"), 10_000, 100, 299_999);
    // Leave room for bounded Redis latency and transient failures before the lease deadline.
    let renew_ms = configured_renew.min((ttl_ms / 4).max(100));

    let election = strict_boolean(env.get("LEADER_ELECTION"), production, "LEADER_ELECTION")?;
    if production && !election {
        bail!("LEADER_ELECTION must be enabled in production");
    }
    if (production || election) && !has_redis {
        bail!("REDIS_URL is required for durable firehose operation");
    }
    let supervised = strict_boolean(
        env.get("LEADERSHIP_SUPERVISOR_ENABLED")
            .or_else(|| env.get("FIREHOSE_SUPERVISOR_ENABLED"))
            .or_else(|| env.get("SUPERVISOR_ENABLED")),
        election,
        "LEADERSHIP_SUPERVISOR_ENABLED",
    )?;
    if production && !supervised {
        bail!("LEADERSHIP_SUPERVISOR_ENABLED must be enabled in production");
    }

    Ok(LeaderConfig {
        election,
        supervised,
        supervisor_path: first_nonempty(
            env,
            &[
                "FIREHOSE_SUPERVISOR_PATH",
                "LEADERSHIP_SUPERVISOR_PATH",
                "SUPERVISOR_PATH",
            ],
        ),
        ttl: Duration::from_millis(ttl_ms),
        renew_interval: Duration::from_millis(renew_ms),
        poll_interval: Duration::from_millis(bounded_integer(
            env.get("LEADER_POLL_INTERVAL_MS"),
            5_000,
            100,
            60_000,
        )),
        cursor_save_interval: Duration::from_millis(bounded_integer(
            env.get("CURSOR_SAVE_INTERVAL_MS"),
            5_000,
            100,
            300_000,
        )),
    })
}

pub(crate) fn first_nonempty(env: &Env, names: &[&str]) -> Option<String> {
    names
        .iter()
        .filter_map(|name| env.get(*name))
        .find(|value| !value.is_empty())
        .cloned()
}

fn resolve_source_mode(env: &Env, service: &str, context: &Context) -> Result<SourceMode> {
    match env.get("FIREHOSE_SOURCE_MODE").map(String::as_str) {
        None | Some("relay") => return Ok(SourceMode::Relay),
        Some("dev-pds") => {}
        Some(_) => bail!("Invalid FIREHOSE_SOURCE_MODE"),
    }
    if !context.development_or_test {
        bail!("FIREHOSE_SOURCE_MODE dev-pds requires development or test");
    }
    let url = parse_url(service, "FIREHOSE_SERVICE")?;
    if !is_loopback_host(&url) && !matches!(url.host_str(), Some("pds" | "host.docker.internal")) {
        bail!("FIREHOSE_SOURCE_MODE dev-pds requires a local PDS");
    }
    if first_nonempty(env, &["FIREHOSE_SERVICE_SECONDARY"]).is_some() {
        bail!("FIREHOSE_SOURCE_MODE dev-pds cannot use a secondary relay");
    }
    Ok(SourceMode::DevPds)
}

impl Config {
    /// Resolves configuration from an environment and command-line arguments only.
    pub fn resolve(env: &Env, args: &[String]) -> Result<Self> {
        let mode = env.get("NODE_ENV").map(String::as_str);
        let context = Context {
            production: mode == Some("production"),
            development_or_test: matches!(mode, Some("development" | "test")),
        };
        let production = context.production;

        let database_url = resolve_database_url(env, production)?;
        let redis_url = validate_redis_url(env.get("REDIS_URL"))?;
        let leader = resolve_leader(env, production, redis_url.is_some())?;
        let queue = resolve_queue(env, leader.ttl)?;

        let firehose_service = validate_relay_url(
            env.get("FIREHOSE_SERVICE")
                .map_or(DEFAULT_FIREHOSE_SERVICE, String::as_str),
            "FIREHOSE_SERVICE",
            production,
        )?;
        let source_mode = resolve_source_mode(env, &firehose_service, &context)?;
        let firehose_service_secondary = first_nonempty(env, &["FIREHOSE_SERVICE_SECONDARY"])
            .map(|value| validate_relay_url(&value, "FIREHOSE_SERVICE_SECONDARY", production))
            .transpose()?;

        // wisp-at reads this one itself but only ignores an unusable value.
        validate_http_url(
            env.get("WISP_PLC_DIRECTORY_URL"),
            "WISP_PLC_DIRECTORY_URL",
            production,
        )?;

        let has_flag = |flag: &str| args.iter().any(|arg| arg == flag);
        let is_enabled = |name: &str| env.get(name).is_some_and(|value| value == "true");
        let is_db_fill_only = has_flag("--db-fill-only") || is_enabled("DB_FILL_ONLY");

        Ok(Self {
            database_url,
            source_mode,
            firehose_service,
            firehose_service_secondary,
            max_concurrency: bounded_integer(env.get("FIREHOSE_MAX_CONCURRENCY"), 5, 1, 20)
                as usize,
            max_pending_events: bounded_integer(
                env.get("FIREHOSE_MAX_PENDING_EVENTS"),
                10_000,
                1,
                100_000,
            ) as usize,
            drain_grace: Duration::from_millis(bounded_integer(
                env.get("FIREHOSE_DRAIN_GRACE_MS"),
                30_000,
                0,
                300_000,
            )),
            health_port: bounded_integer(env.get("HEALTH_PORT"), 3001, 1, 65_535) as u16,
            redis_url,
            queue,
            leader,
            is_db_fill_only,
            is_backfill: has_flag("--backfill") || is_db_fill_only || is_enabled("BACKFILL"),
            backfill_concurrency: bounded_integer(env.get("BACKFILL_CONCURRENCY"), 5, 1, 20)
                as usize,
            hydrant_url: validate_http_url(env.get("HYDRANT_URL"), "HYDRANT_URL", production)?,
        })
    }

    pub fn mode(&self) -> &'static str {
        if self.is_db_fill_only {
            "db-fill-only"
        } else if self.is_backfill {
            "backfill"
        } else {
            "firehose"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(base: &[(&str, &str)], overrides: &[(&str, &str)]) -> Env {
        base.iter()
            .chain(overrides)
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    fn development(overrides: &[(&str, &str)]) -> Env {
        env(
            &[
                (
                    "DATABASE_URL",
                    "postgres://user:password@localhost:5432/wisp",
                ),
                ("NODE_ENV", "test"),
            ],
            overrides,
        )
    }

    fn production(overrides: &[(&str, &str)]) -> Env {
        env(
            &[
                (
                    "DATABASE_URL",
                    "postgres://user:password@db.example.invalid:5432/wisp",
                ),
                ("NODE_ENV", "production"),
                ("REDIS_URL", "rediss://redis.example.invalid:6379/0"),
            ],
            overrides,
        )
    }

    fn resolve(env: Env) -> Result<Config> {
        Config::resolve(&env, &[])
    }

    fn rejection(env: Env) -> String {
        resolve(env)
            .expect_err("configuration must be rejected")
            .to_string()
    }

    #[test]
    fn malformed_integers_fall_back_and_renewal_stays_below_ttl() {
        let config = resolve(development(&[
            ("HEALTH_PORT", "3001junk"),
            ("FIREHOSE_MAX_CONCURRENCY", "999999"),
            ("FIREHOSE_MAX_PENDING_EVENTS", "not-a-number"),
            ("FIREHOSE_DRAIN_GRACE_MS", "300001"),
            ("WISP_REVALIDATE_DEDUPE_TTL_SECONDS", "-1"),
            ("LEADER_TTL_MS", "1000"),
            ("LEADER_RENEW_INTERVAL_MS", "1000"),
            ("LEADER_POLL_INTERVAL_MS", "0"),
            ("CURSOR_SAVE_INTERVAL_MS", "NaN"),
            ("BACKFILL_CONCURRENCY", "21"),
        ]))
        .unwrap();

        assert_eq!(config.health_port, 3001);
        assert_eq!(config.max_concurrency, 5);
        assert_eq!(config.max_pending_events, 10_000);
        assert_eq!(config.drain_grace, Duration::from_secs(30));
        assert_eq!(config.queue.dedupe_ttl_seconds, 60);
        assert_eq!(config.leader.ttl, Duration::from_secs(1));
        assert_eq!(config.leader.renew_interval, Duration::from_millis(250));
        assert_eq!(config.leader.poll_interval, Duration::from_secs(5));
        assert_eq!(config.leader.cursor_save_interval, Duration::from_secs(5));
        assert_eq!(config.backfill_concurrency, 5);
    }

    #[test]
    fn only_canonical_decimals_are_integers() {
        for (value, expected) in [
            ("0", Some(0)),
            ("42", Some(42)),
            ("", None),
            ("007", None),
            ("+1", None),
            ("1.0", None),
            (" 1", None),
            ("99999999999999999999999", None),
        ] {
            assert_eq!(parse_integer(value), expected, "{value:?}");
        }
    }

    #[test]
    fn production_requires_a_database_without_exposing_a_value() {
        assert_eq!(
            rejection(env(&[("NODE_ENV", "production")], &[])),
            "DATABASE_URL is required in production"
        );
    }

    #[test]
    fn production_requires_redis_and_supervision() {
        let config = resolve(production(&[])).unwrap();
        assert!(config.leader.election && config.leader.supervised);
        assert!(rejection(production(&[("REDIS_URL", "")])).contains("REDIS_URL is required"));
        for (overrides, message) in [
            (
                ("LEADER_ELECTION", "false"),
                "LEADER_ELECTION must be enabled in production",
            ),
            (
                ("SUPERVISOR_ENABLED", "false"),
                "LEADERSHIP_SUPERVISOR_ENABLED must be enabled in production",
            ),
        ] {
            assert_eq!(rejection(production(&[overrides])), message);
        }
    }

    #[test]
    fn quiet_sources_are_normal_only_for_a_local_pds() {
        let dev_pds = |overrides: &[(&str, &str)]| {
            let mut env = development(&[
                ("FIREHOSE_SOURCE_MODE", "dev-pds"),
                ("FIREHOSE_SERVICE", "ws://localhost:3300"),
            ]);
            env.extend(
                overrides
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string())),
            );
            env
        };
        assert_eq!(
            resolve(development(&[])).unwrap().source_mode,
            SourceMode::Relay
        );
        assert_eq!(
            resolve(dev_pds(&[])).unwrap().source_mode,
            SourceMode::DevPds
        );
        assert_eq!(
            rejection(dev_pds(&[("FIREHOSE_SOURCE_MODE", "jetstream")])),
            "Invalid FIREHOSE_SOURCE_MODE"
        );
        assert_eq!(
            rejection(dev_pds(&[("FIREHOSE_SERVICE", "wss://bsky.network")])),
            "FIREHOSE_SOURCE_MODE dev-pds requires a local PDS"
        );
        assert_eq!(
            rejection(dev_pds(&[(
                "FIREHOSE_SERVICE_SECONDARY",
                "wss://relay.example.invalid"
            )])),
            "FIREHOSE_SOURCE_MODE dev-pds cannot use a secondary relay"
        );
        assert_eq!(
            rejection(production(&[("FIREHOSE_SOURCE_MODE", "dev-pds")])),
            "FIREHOSE_SOURCE_MODE dev-pds requires development or test"
        );
    }

    #[test]
    fn rejects_relay_secrets_and_insecure_production_relays() {
        for service in [
            "wss://user:secret@example.invalid",
            "wss://example.invalid/?token=secret",
            "http://example.invalid",
        ] {
            assert_eq!(
                rejection(development(&[("FIREHOSE_SERVICE", service)])),
                "Invalid FIREHOSE_SERVICE"
            );
        }
        assert_eq!(
            rejection(production(&[(
                "FIREHOSE_SERVICE",
                "ws://relay.example.invalid"
            )])),
            "Invalid FIREHOSE_SERVICE"
        );
    }

    #[test]
    fn plain_http_is_only_for_local_development_endpoints() {
        let local = resolve(development(&[
            ("WISP_PLC_DIRECTORY_URL", "http://localhost:2583"),
            ("HYDRANT_URL", "http://127.0.0.1:3000"),
            ("REDIS_URL", "redis://:password@localhost:6379/0"),
        ]))
        .unwrap();
        assert_eq!(local.hydrant_url.as_deref(), Some("http://127.0.0.1:3000"));

        for (name, value) in [
            ("WISP_PLC_DIRECTORY_URL", "http://plc.example.invalid"),
            ("HYDRANT_URL", "https://user:secret@example.invalid"),
            ("REDIS_URL", "https://redis.example.invalid"),
        ] {
            assert_eq!(
                rejection(development(&[(name, value)])),
                format!("Invalid {name}")
            );
        }
    }

    #[test]
    fn bounds_stream_names_and_derives_modes_from_arguments() {
        assert_eq!(
            rejection(development(&[("WISP_REVALIDATE_STREAM", "has whitespace")])),
            "Invalid WISP_REVALIDATE_STREAM"
        );
        assert_eq!(
            rejection(development(&[("WISP_REVALIDATE_GROUP", &"x".repeat(129))])),
            "Invalid WISP_REVALIDATE_GROUP"
        );
        let config = Config::resolve(&development(&[]), &["--db-fill-only".into()]).unwrap();
        assert!(config.is_db_fill_only && config.is_backfill);
        assert_eq!(config.mode(), "db-fill-only");
    }
}

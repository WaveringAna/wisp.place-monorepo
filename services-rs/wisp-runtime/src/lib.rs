//! Shared configuration and lazy database clients. Subscribers, blocking
//! reads and leadership leases each open their own Redis connections.
use anyhow::{Result, anyhow};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::{collections::HashMap, sync::Arc, time::Duration};

pub mod takedowns;

pub type Env = HashMap<String, String>;

/// Finite values of JavaScript's Number(text) for legacy numeric settings.
pub fn js_number(value: &str) -> Option<f64> {
    let value =
        value.trim_matches(|ch: char| ch == '\u{feff}' || (ch != '\u{85}' && ch.is_whitespace()));
    if value.is_empty() {
        return Some(0.0);
    }
    let radix = match value.as_bytes() {
        [b'0', b'x' | b'X', ..] => 16,
        [b'0', b'o' | b'O', ..] => 8,
        [b'0', b'b' | b'B', ..] => 2,
        _ => return value.parse::<f64>().ok().filter(|n| n.is_finite()),
    };
    let digits = &value[2..];
    if digits.starts_with('+') {
        return None;
    }
    u64::from_str_radix(digits, radix).ok().map(|n| n as f64)
}

pub fn bounded_integer(value: Option<&str>, fallback: u64, minimum: u64, maximum: u64) -> u64 {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    value
        .filter(|s| !s.trim().is_empty())
        .and_then(js_number)
        .filter(|n| n.fract() == 0.0 && (0.0..=MAX_SAFE_INTEGER).contains(n))
        .map(|n| n as u64)
        .filter(|n| (minimum..=maximum).contains(n))
        .unwrap_or(fallback)
}

#[derive(Clone)]
pub struct Runtime {
    pub env: Arc<Env>,
    pub db: PgPool,
    pub redis_client: Option<redis::Client>,
}

pub fn init() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

fn database_url(env: &Env, hosting: bool) -> &str {
    env.get("DATABASE_READ_URL")
        .filter(|url| hosting && !url.is_empty())
        .or_else(|| env.get("DATABASE_URL").filter(|url| !url.is_empty()))
        .map_or(
            "postgres://postgres:postgres@localhost:5432/wisp",
            String::as_str,
        )
}

impl Runtime {
    pub async fn new(env: Env, hosting: bool) -> Result<Self> {
        init();
        let db = PgPoolOptions::new()
            .max_connections(10)
            // The edge retries idempotent reads, so it needs no extra round trip per lookup.
            .test_before_acquire(!hosting)
            .idle_timeout(Duration::from_secs(20))
            .acquire_timeout(Duration::from_secs(10))
            .connect_lazy(database_url(&env, hosting))
            .map_err(|_| anyhow!("invalid database configuration"))?;
        let redis_client = env
            .get("REDIS_URL")
            .filter(|s| !s.is_empty())
            .map(|url| redis::Client::open(url.as_str()))
            .transpose()
            .map_err(|_| anyhow!("invalid Redis configuration"))?;
        Ok(Self {
            env: Arc::new(env),
            db,
            redis_client,
        })
    }
}

pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = term.recv() => {},
            _ = tokio::signal::ctrl_c() => {},
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c()
        .await
        .expect("install interrupt handler");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_settings_keep_js_spelling_and_safe_integer_limits() {
        for text in ["16", "0o20", "0X10", " 0b10000 ", "1.6e1", "16."] {
            assert_eq!(bounded_integer(Some(text), 3, 0, 16), 16);
        }
        for text in [
            "",
            " ",
            "-2",
            "0x+1",
            "1.1",
            "1e20",
            "9007199254740992",
            "NaN",
            "inf",
        ] {
            assert_eq!(bounded_integer(Some(text), 3, 0, u64::MAX), 3);
        }
        assert_eq!(js_number(" "), Some(0.0));
    }

    #[test]
    fn ingestion_never_uses_the_read_replica() {
        let mut env = Env::from([
            ("DATABASE_URL".into(), "primary".into()),
            ("DATABASE_READ_URL".into(), "replica".into()),
        ]);
        assert_eq!(database_url(&env, true), "replica");
        assert_eq!(database_url(&env, false), "primary");
        env.insert("DATABASE_READ_URL".into(), String::new());
        assert_eq!(database_url(&env, true), "primary");
    }

    #[tokio::test]
    async fn startup_is_lazy_without_redis_and_redacts_invalid_urls() {
        let runtime = Runtime::new(Env::new(), true).await.unwrap();
        assert_eq!(runtime.db.size(), 0);
        assert!(runtime.redis_client.is_none());
        for key in ["DATABASE_URL", "REDIS_URL"] {
            let env = Env::from([(key.into(), "bad credentials".into())]);
            let err = Runtime::new(env, false).await.err().unwrap();
            assert!(!format!("{err:#}").contains("credentials"));
        }
    }
}

use std::time::Duration;

pub(crate) use wisp_runtime::js_number as number;
use wisp_runtime::{Env, bounded_integer as bounded};

const HOUR_MS: u64 = 60 * 60 * 1000;

/// Tunables of the worker. A malformed or out-of-range value keeps its default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerConfig {
    pub consumer: String,
    pub batch_size: usize,
    /// How long another consumer's entry must be untouched before it is taken over.
    pub claim_idle: Duration,
    pub block: Duration,
    pub blocking_grace: Duration,
    pub socket_timeout: Duration,
    pub failure_backoff_seconds: u64,
    pub reconnect_min: Duration,
    pub reconnect_max: Duration,
    /// Deliveries before an entry is quarantined.
    pub max_attempts: u64,
    /// Wall-clock and transfer bounds of one settings reconciliation.
    pub deadline: Duration,
    pub transfer_budget_bytes: u64,
    pub retry_backoff_base: Duration,
    pub retry_backoff_max: Duration,
}

impl WorkerConfig {
    pub fn from_env(env: &Env) -> Self {
        let read = |names: &[&str], fallback, minimum, maximum| {
            let value = names.iter().find_map(|name| env.get(*name));
            bounded(value.map(String::as_str), fallback, minimum, maximum)
        };
        let ms = |names: &[&str], fallback, minimum, maximum| {
            Duration::from_millis(read(names, fallback, minimum, maximum))
        };
        let block = ms(&["WISP_REVALIDATE_BLOCK_MS"], 5_000, 1_000, 60_000);
        let blocking_grace = ms(&["WISP_REVALIDATE_BLOCKING_GRACE_MS"], 1_000, 100, 10_000);
        let block_bound = block + blocking_grace;
        let default_socket_timeout = block_bound.as_millis() as u64 + 10_000;
        let socket_timeout = ms(
            &["WISP_REVALIDATE_SOCKET_TIMEOUT_MS"],
            default_socket_timeout,
            1,
            5 * 60_000,
        );
        let reconnect_min = ms(&["WISP_REVALIDATE_RECONNECT_MIN_MS"], 250, 10, 5 * 60_000);
        let reconnect_max = ms(
            &["WISP_REVALIDATE_RECONNECT_MAX_MS"],
            30_000,
            10,
            5 * 60_000,
        );
        let retry_backoff_base = ms(
            &[
                "WISP_REVALIDATE_RETRY_BACKOFF_BASE_MS",
                "WISP_REVALIDATE_RETRY_BASE_MS",
                "FIREHOSE_REVALIDATE_RETRY_BASE_MS",
            ],
            60_000,
            100,
            HOUR_MS,
        );
        let retry_backoff_max = ms(
            &[
                "WISP_REVALIDATE_RETRY_BACKOFF_MAX_MS",
                "WISP_REVALIDATE_RETRY_MAX_MS",
                "FIREHOSE_REVALIDATE_RETRY_MAX_MS",
            ],
            15 * 60_000,
            retry_backoff_base.as_millis() as u64,
            HOUR_MS,
        );
        Self {
            consumer: consumer_name(env),
            batch_size: read(&["WISP_REVALIDATE_BATCH_SIZE"], 10, 1, 100) as usize,
            claim_idle: ms(&["WISP_REVALIDATE_CLAIM_IDLE_MS"], 60_000, 1_000, HOUR_MS),
            block,
            blocking_grace,
            socket_timeout: socket_timeout.max(block_bound + Duration::from_secs(1)),
            failure_backoff_seconds: read(
                &["WISP_REVALIDATE_FAILURE_BACKOFF_SECONDS"],
                600,
                1,
                24 * 60 * 60,
            ),
            reconnect_min,
            reconnect_max: reconnect_max.max(reconnect_min),
            max_attempts: read(
                &[
                    "WISP_REVALIDATE_MAX_ATTEMPTS",
                    "WISP_REVALIDATE_MAX_DELIVERIES",
                    "FIREHOSE_REVALIDATE_MAX_ATTEMPTS",
                ],
                3,
                1,
                20,
            ),
            deadline: ms(
                &[
                    "WISP_REVALIDATE_DEADLINE_MS",
                    "WISP_REVALIDATE_WALL_DEADLINE_MS",
                    "FIREHOSE_REVALIDATION_DEADLINE_MS",
                ],
                5 * 60_000,
                1_000,
                30 * 60_000,
            ),
            transfer_budget_bytes: read(
                &[
                    "WISP_REVALIDATE_TRANSFER_BUDGET_BYTES",
                    "WISP_REVALIDATE_TRANSFER_BUDGET",
                    "FIREHOSE_REVALIDATION_TRANSFER_BUDGET_BYTES",
                ],
                1 << 30,
                1,
                10 << 40,
            ),
            retry_backoff_base,
            retry_backoff_max: retry_backoff_max.max(retry_backoff_base),
        }
    }

    /// Delay before delivery `attempt + 1`.
    pub(crate) fn retry_backoff(&self, attempt: u64) -> Duration {
        let doublings = attempt.saturating_sub(1).min(30) as u32;
        self.retry_backoff_base
            .saturating_mul(1 << doublings)
            .min(self.retry_backoff_max)
    }

    /// Full-jitter delay before reconnect `attempt + 1`; `random` is in `[0, 1)`.
    pub(crate) fn reconnect_delay(&self, attempt: u32, random: f64) -> Duration {
        let cap = self
            .reconnect_min
            .saturating_mul(1 << attempt.min(30))
            .min(self.reconnect_max);
        cap.mul_f64(random)
    }
}

fn consumer_name(env: &Env) -> String {
    let configured = env
        .get("WISP_REVALIDATE_CONSUMER")
        .filter(|name| !name.is_empty());
    configured.cloned().unwrap_or_else(|| {
        let host = gethostname::gethostname();
        format!("{}:{}", host.to_string_lossy(), std::process::id())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(vars: &[(&str, &str)]) -> WorkerConfig {
        let mut env: Env = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        env.insert("WISP_REVALIDATE_CONSUMER".into(), "test".into());
        WorkerConfig::from_env(&env)
    }

    #[test]
    fn defaults_match_the_typescript_worker() {
        let config = resolve(&[]);
        assert_eq!(config.batch_size, 10);
        assert_eq!(config.claim_idle, Duration::from_secs(60));
        assert_eq!(config.block, Duration::from_secs(5));
        assert_eq!(config.blocking_grace, Duration::from_secs(1));
        assert_eq!(config.socket_timeout, Duration::from_secs(16));
        assert_eq!(config.failure_backoff_seconds, 600);
        assert_eq!(config.reconnect_min, Duration::from_millis(250));
        assert_eq!(config.reconnect_max, Duration::from_secs(30));
        assert_eq!(config.max_attempts, 3);
        assert_eq!(config.deadline, Duration::from_secs(300));
        assert_eq!(config.transfer_budget_bytes, 1024 * 1024 * 1024);
        assert_eq!(config.retry_backoff_base, Duration::from_secs(60));
        assert_eq!(config.retry_backoff_max, Duration::from_secs(900));
    }

    #[test]
    fn malformed_unsafe_and_out_of_range_values_keep_the_defaults() {
        let config = resolve(&[
            ("WISP_REVALIDATE_BATCH_SIZE", "0"),
            ("WISP_REVALIDATE_CLAIM_IDLE_MS", "1"),
            ("WISP_REVALIDATE_BLOCK_MS", "not-a-number"),
            ("WISP_REVALIDATE_BLOCKING_GRACE_MS", "999999"),
            ("WISP_REVALIDATE_SOCKET_TIMEOUT_MS", "-1"),
            ("WISP_REVALIDATE_FAILURE_BACKOFF_SECONDS", "1.5"),
            ("WISP_REVALIDATE_MAX_ATTEMPTS", "21"),
            ("WISP_REVALIDATE_TRANSFER_BUDGET_BYTES", "1e300"),
            ("WISP_REVALIDATE_DEADLINE_MS", ""),
        ]);
        assert_eq!(config, resolve(&[]));
    }

    #[test]
    fn values_are_bounded_against_each_other() {
        let config = resolve(&[
            ("WISP_REVALIDATE_BLOCK_MS", "10000"),
            ("WISP_REVALIDATE_BLOCKING_GRACE_MS", "2000"),
            ("WISP_REVALIDATE_SOCKET_TIMEOUT_MS", "500"),
            ("WISP_REVALIDATE_RECONNECT_MIN_MS", "4000"),
            ("WISP_REVALIDATE_RECONNECT_MAX_MS", "1000"),
            ("WISP_REVALIDATE_RETRY_BASE_MS", "1000000"),
        ]);
        assert_eq!(config.socket_timeout, Duration::from_millis(13_000));
        assert_eq!(config.reconnect_max, Duration::from_millis(4_000));
        assert_eq!(config.retry_backoff_base, Duration::from_millis(1_000_000));
        assert_eq!(config.retry_backoff_max, Duration::from_millis(1_000_000));
    }

    #[test]
    fn the_first_set_alias_wins_even_when_it_is_invalid() {
        let config = resolve(&[
            ("WISP_REVALIDATE_MAX_ATTEMPTS", "nope"),
            ("WISP_REVALIDATE_MAX_DELIVERIES", "7"),
        ]);
        assert_eq!(config.max_attempts, 3);
        assert_eq!(
            resolve(&[("FIREHOSE_REVALIDATE_MAX_ATTEMPTS", "7")]).max_attempts,
            7
        );
    }

    #[test]
    fn backoffs_double_up_to_their_cap() {
        let config = resolve(&[]);
        let seconds = |attempt| config.retry_backoff(attempt).as_secs();
        assert_eq!(
            [1, 2, 3, 4, 5, 60].map(seconds),
            [60, 120, 240, 480, 900, 900]
        );
        assert_eq!(config.reconnect_delay(0, 0.5), Duration::from_millis(125));
        assert_eq!(config.reconnect_delay(1, 0.5), Duration::from_millis(250));
        assert_eq!(config.reconnect_delay(99, 0.5), Duration::from_secs(15));
    }
}

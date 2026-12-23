use std::time::Duration;

use wisp_runtime::{Env, bounded_integer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// How long a blob is left alone after its PDS answered HTTP 500.
    pub blob_500_backoff: Duration,
    /// Blobs held in memory at once, across all sites being written.
    pub download_concurrency: usize,
    /// Bytes of heavy files held in memory at once, and as many again of their
    /// decoded copies.
    pub memory_window: u32,
}

impl Config {
    /// A value outside its safe range falls back to the default.
    pub fn from_env(env: &Env) -> Self {
        let bounded = |name: &str, fallback, min, max| {
            bounded_integer(env.get(name).map(String::as_str), fallback, min, max)
        };
        Self {
            blob_500_backoff: Duration::from_millis(bounded(
                "BLOB_500_BACKOFF_MS",
                600_000,
                1_000,
                86_400_000,
            )),
            download_concurrency: bounded("FIREHOSE_DOWNLOAD_CONCURRENCY", 3, 1, 3) as usize,
            memory_window: 256 * 1024 * 1024,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(pairs: &[(&str, &str)]) -> Config {
        Config::from_env(
            &pairs
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        )
    }

    #[test]
    fn unsafe_values_fall_back() {
        let default = config(&[]);
        assert_eq!(default.blob_500_backoff, Duration::from_secs(600));
        assert_eq!(default.download_concurrency, 3);
        for (backoff, concurrency) in [
            ("not-a-number", "20"),
            ("0", "0"),
            ("86400001", "-1"),
            ("1000.5", ""),
        ] {
            let resolved = config(&[
                ("BLOB_500_BACKOFF_MS", backoff),
                ("FIREHOSE_DOWNLOAD_CONCURRENCY", concurrency),
            ]);
            assert_eq!(resolved, default);
        }
    }

    #[test]
    fn numbers_are_read_as_javascript_reads_them() {
        for (raw, ms) in [
            ("0x7D0", 2000),
            (" 2e3 ", 2000),
            ("2000.0", 2000),
            ("1_500", 600_000),
        ] {
            let resolved = config(&[("BLOB_500_BACKOFF_MS", raw)]);
            assert_eq!(resolved.blob_500_backoff.as_millis(), ms, "{raw}");
        }
    }

    #[test]
    fn values_in_range_apply() {
        let resolved = config(&[
            ("BLOB_500_BACKOFF_MS", "1000"),
            ("FIREHOSE_DOWNLOAD_CONCURRENCY", "2"),
        ]);
        assert_eq!(resolved.blob_500_backoff, Duration::from_secs(1));
        assert_eq!(resolved.download_concurrency, 2);
    }
}

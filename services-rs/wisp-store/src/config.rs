//! Storage settings, resolved from the environment exactly as the TypeScript services do.
use anyhow::{Result, anyhow, bail};
use std::path::{Component, Path, PathBuf};
use url::Url;
use wisp_runtime::{Env, bounded_integer};
use wispplace_core::identity::is_loopback_host;

const DEFAULT_CACHE_DIR: &str = "./cache/sites";
const DEFAULT_S3_PREFIX: &str = "sites/";
const DEFAULT_PRIVATE_S3_PREFIX: &str = "private-sites/";
const DEFAULT_S3_REGION: &str = "us-east-1";
/// The firehose's disk fallback is not configurable.
const FIREHOSE_DISK_BYTES: u64 = 10 * 1024 * 1024 * 1024;
const MAX_CACHE_BYTES: u64 = 1 << 40;
const MAX_CACHE_ITEMS: u64 = 1_000_000;
const MAX_HOT_TTL_SECONDS: u64 = 365 * 24 * 60 * 60;
const MAX_PATH_LENGTH: usize = 1024;
const MAX_PREFIX_LENGTH: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvictionPolicy {
    Lru,
    Fifo,
    Size,
}

impl EvictionPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lru => "lru",
            Self::Fifo => "fifo",
            Self::Size => "size",
        }
    }
}

#[derive(Clone)]
pub struct S3Config {
    pub bucket: String,
    pub prefix: String,
    pub region: String,
    pub endpoint: Option<String>,
    pub force_path_style: bool,
    /// Access key id and secret; without them the AWS default chain applies.
    pub credentials: Option<(String, String)>,
}

#[derive(Clone)]
pub struct HostingConfig {
    pub cache_dir: PathBuf,
    pub hot_bytes: u64,
    pub hot_items: usize,
    pub hot_max_object_bytes: u64,
    pub hot_ttl_seconds: u64,
    pub warm_bytes: u64,
    pub warm_policy: EvictionPolicy,
    /// `None` is disk-source mode: the disk tier is the source of truth.
    pub s3: Option<S3Config>,
    pub private_s3: Option<S3Config>,
    pub allow_disk_source: bool,
}

#[derive(Clone)]
pub enum FirehoseConfig {
    S3(S3Config),
    Disk { cache_dir: PathBuf, max_bytes: u64 },
}

fn var<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    env.get(name).map(String::as_str)
}

/// `env.X?.trim() || undefined`
fn trimmed<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    var(env, name).map(str::trim).filter(|v| !v.is_empty())
}

/// A positive integer up to `maximum`; anything else falls back, it never fails startup.
fn positive(env: &Env, name: &str, fallback: u64, maximum: u64) -> u64 {
    bounded_integer(var(env, name), fallback, 1, maximum)
}

/// Node's `path.resolve`: absolute and lexically normalized.
fn resolve_path(path: &Path) -> Result<PathBuf> {
    let absolute = std::env::current_dir()?.join(path);
    let mut out = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            part => out.push(part),
        }
    }
    Ok(out)
}

fn cache_dir(value: Option<&str>) -> Result<PathBuf> {
    let invalid = || anyhow!("Invalid CACHE_DIR");
    let raw = value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_CACHE_DIR);
    if raw.encode_utf16().count() > MAX_PATH_LENGTH || raw.contains('\0') {
        return Err(invalid());
    }
    let resolved = resolve_path(Path::new(raw))?;
    let cwd = resolve_path(Path::new(""))?;
    let unsafe_root = |path: &Path| path == Path::new("/") || path == cwd;
    if unsafe_root(&resolved) {
        return Err(invalid());
    }
    // An existing symlink must not lead the cache (and its evictions) somewhere unsafe either.
    if resolved.exists() {
        let real = resolved.canonicalize().map_err(|_| invalid())?;
        if unsafe_root(&real) || cwd.canonicalize().is_ok_and(|cwd| cwd == real) {
            return Err(invalid());
        }
    }
    Ok(resolved)
}

fn hosting_prefix(env: &Env, name: &str, fallback: &str) -> Result<String> {
    let mut prefix = var(env, name)
        .filter(|v| !v.is_empty())
        .unwrap_or(fallback)
        .to_owned();
    if !prefix.ends_with('/') {
        prefix.push('/');
    }
    let segments_ok = prefix[..prefix.len() - 1]
        .split('/')
        .all(|s| !s.is_empty() && s != "." && s != "..");
    let bytes_ok = prefix
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'));
    if prefix.len() > MAX_PREFIX_LENGTH || !segments_ok || !bytes_ok {
        bail!("Invalid {name}");
    }
    Ok(prefix)
}

/// The firehose accepts any printable prefix, so its rules stay separate from hosting's.
fn firehose_prefix(env: &Env) -> Result<String> {
    let mut prefix = var(env, "S3_PREFIX")
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_S3_PREFIX)
        .to_owned();
    if !prefix.ends_with('/') {
        prefix.push('/');
    }
    let unsafe_char = |c: char| {
        c == '\\'
            || c <= '\u{1f}'
            || c == '\u{7f}'
            || c == '\u{feff}'
            || (c.is_whitespace() && c != '\u{85}')
    };
    if prefix.encode_utf16().count() > MAX_PREFIX_LENGTH
        || prefix.starts_with('/')
        || prefix.chars().any(unsafe_char)
        || prefix.split('/').any(|s| s == "." || s == "..")
    {
        bail!("Invalid S3_PREFIX");
    }
    Ok(prefix)
}

fn endpoint(value: Option<&str>, allow_local_http: bool) -> Result<Option<String>> {
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let invalid = || anyhow!("Invalid S3_ENDPOINT");
    let url = Url::parse(value).map_err(|_| invalid())?;
    let scheme_ok = url.scheme() == "https"
        || (allow_local_http && url.scheme() == "http" && is_loopback_host(&url));
    if !scheme_ok
        || url.host_str().is_none_or(str::is_empty)
        || !url.username().is_empty()
        || url.password().is_some_and(|p| !p.is_empty())
        || url.query().is_some_and(|q| !q.is_empty())
        || url.fragment().is_some_and(|f| !f.is_empty())
    {
        return Err(invalid());
    }
    Ok(Some(value.to_owned()))
}

fn valid_redis_url(value: Option<&str>) -> bool {
    value.and_then(|v| Url::parse(v).ok()).is_some_and(|url| {
        matches!(url.scheme(), "redis" | "rediss")
            && url.host_str().is_some_and(|h| !h.is_empty())
            && url.query().is_none_or(str::is_empty)
            && url.fragment().is_none_or(str::is_empty)
    })
}

fn credentials(env: &Env) -> Option<(String, String)> {
    let get = |name| var(env, name).filter(|v| !v.is_empty()).map(str::to_owned);
    get("AWS_ACCESS_KEY_ID").zip(get("AWS_SECRET_ACCESS_KEY"))
}

impl HostingConfig {
    /// `resolveHostingStorageConfig`. S3 and Redis are required unless disk-source mode is chosen;
    /// an unknown `NODE_ENV` is treated as production.
    pub fn resolve(env: &Env) -> Result<Self> {
        let local = matches!(var(env, "NODE_ENV"), Some("development" | "test"));
        let disk_opt_in = var(env, "HOSTING_ALLOW_DISK_SOURCE") == Some("true");
        let bucket = trimmed(env, "S3_BUCKET");
        let private_bucket = trimmed(env, "PRIVATE_S3_BUCKET");
        if disk_opt_in && (bucket.is_some() || private_bucket.is_some()) {
            bail!("HOSTING_ALLOW_DISK_SOURCE cannot be used with S3_BUCKET");
        }
        let allow_disk_source = local || disk_opt_in;
        let endpoint = endpoint(trimmed(env, "S3_ENDPOINT"), local)?;
        let prefix = hosting_prefix(env, "S3_PREFIX", DEFAULT_S3_PREFIX)?;
        let private_prefix = hosting_prefix(env, "PRIVATE_S3_PREFIX", DEFAULT_PRIVATE_S3_PREFIX)?;
        let warm_policy = match trimmed(env, "WARM_EVICTION_POLICY") {
            None | Some("lru") => EvictionPolicy::Lru,
            Some("fifo") => EvictionPolicy::Fifo,
            Some("size") => EvictionPolicy::Size,
            Some(_) => bail!("Invalid WARM_EVICTION_POLICY"),
        };
        if !allow_disk_source {
            if bucket.is_none() {
                bail!("S3_BUCKET is required unless disk-source mode is explicitly enabled");
            }
            if !valid_redis_url(var(env, "REDIS_URL")) {
                bail!("REDIS_URL is required unless disk-source mode is explicitly enabled");
            }
        }
        let s3 = |bucket: &str, prefix: String| S3Config {
            bucket: bucket.to_owned(),
            prefix,
            region: trimmed(env, "S3_REGION")
                .unwrap_or(DEFAULT_S3_REGION)
                .to_owned(),
            endpoint: endpoint.clone(),
            force_path_style: var(env, "S3_FORCE_PATH_STYLE") != Some("false"),
            credentials: credentials(env),
        };
        Ok(Self {
            cache_dir: cache_dir(var(env, "CACHE_DIR"))?,
            hot_bytes: positive(env, "HOT_CACHE_SIZE", 32 * 1024 * 1024, MAX_CACHE_BYTES),
            hot_items: positive(env, "HOT_CACHE_COUNT", 500, MAX_CACHE_ITEMS) as usize,
            hot_max_object_bytes: positive(
                env,
                "HOT_CACHE_MAX_OBJECT_SIZE",
                256 * 1024,
                MAX_CACHE_BYTES,
            ),
            hot_ttl_seconds: positive(env, "HOT_CACHE_TTL", 60, MAX_HOT_TTL_SECONDS),
            warm_bytes: positive(
                env,
                "WARM_CACHE_SIZE",
                10 * 1024 * 1024 * 1024,
                MAX_CACHE_BYTES,
            ),
            warm_policy,
            s3: bucket.map(|bucket| s3(bucket, prefix)),
            private_s3: private_bucket
                .or(bucket)
                .map(|bucket| s3(bucket, private_prefix)),
            allow_disk_source,
        })
    }
}

fn strict_bool(env: &Env, name: &str, fallback: bool) -> Result<bool> {
    match var(env, name) {
        None => Ok(fallback),
        Some("true") => Ok(true),
        Some("false") => Ok(false),
        Some(_) => bail!("Invalid {name}"),
    }
}

fn valid_bucket(bucket: &str) -> bool {
    let bytes = bucket.as_bytes();
    let parts: Vec<&str> = bucket.split('.').collect();
    let ip_like = parts.len() == 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    (3..=63).contains(&bytes.len())
        && !ip_like
        && !bucket.contains("..")
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
        && [bytes[0], bytes[bytes.len() - 1]]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

impl FirehoseConfig {
    /// The storage half of the firehose's `resolveFirehoseConfig`.
    pub fn resolve(env: &Env) -> Result<Self> {
        let node_env = var(env, "NODE_ENV");
        let allow_disk = strict_bool(env, "FIREHOSE_ALLOW_DISK_STORAGE", node_env == Some("test"))?;
        if allow_disk && !matches!(node_env, Some("development" | "test")) {
            bail!("FIREHOSE_ALLOW_DISK_STORAGE is only allowed in development or test");
        }
        let bucket = var(env, "S3_BUCKET").filter(|v| !v.is_empty());
        if bucket.is_some_and(|b| !valid_bucket(b)) {
            bail!("Invalid S3_BUCKET");
        }
        let region = var(env, "S3_REGION").unwrap_or(DEFAULT_S3_REGION);
        if !(1..=64).contains(&region.len())
            || !region
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            bail!("Invalid S3_REGION");
        }
        let endpoint = endpoint(var(env, "S3_ENDPOINT"), node_env != Some("production"))?;
        let prefix = firehose_prefix(env)?;
        let set = |name| var(env, name).filter(|v| !v.is_empty());
        let (key, secret) = (set("AWS_ACCESS_KEY_ID"), set("AWS_SECRET_ACCESS_KEY"));
        if key.is_some() != secret.is_some() {
            bail!("AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY must be set together");
        }
        let unsafe_text = |v: &str| {
            v.chars()
                .any(|c| c.is_whitespace() || c <= '\u{1f}' || c == '\u{7f}')
        };
        if key.is_some_and(unsafe_text) || secret.is_some_and(unsafe_text) {
            bail!("Invalid AWS credentials");
        }
        let force_path_style = strict_bool(env, "S3_FORCE_PATH_STYLE", true)?;
        let Some(bucket) = bucket else {
            if !allow_disk {
                bail!(
                    "S3_BUCKET is required unless FIREHOSE_ALLOW_DISK_STORAGE is enabled for development or test"
                );
            }
            if endpoint.is_some() || key.is_some() {
                bail!("S3_BUCKET is required when S3 endpoint or credentials are configured");
            }
            let dir = set("CACHE_DIR").unwrap_or(DEFAULT_CACHE_DIR);
            return Ok(Self::Disk {
                cache_dir: resolve_path(Path::new(dir))?,
                max_bytes: FIREHOSE_DISK_BYTES,
            });
        };
        Ok(Self::S3(S3Config {
            bucket: bucket.to_owned(),
            prefix,
            region: region.to_owned(),
            endpoint,
            force_path_style,
            credentials: credentials(env),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn production(extra: &[(&str, &str)]) -> Env {
        let mut base = env(&[
            ("NODE_ENV", "production"),
            ("CACHE_DIR", "/cache/sites"),
            ("S3_BUCKET", "wisp-sites"),
            ("S3_ENDPOINT", "https://storage.example"),
            ("REDIS_URL", "rediss://redis.example:6379"),
        ]);
        base.extend(env(extra));
        base
    }

    fn hosting_error(env: Env) -> String {
        HostingConfig::resolve(&env)
            .err()
            .expect("must be rejected")
            .to_string()
    }

    fn firehose_error(pairs: &[(&str, &str)]) -> String {
        FirehoseConfig::resolve(&env(pairs))
            .err()
            .expect("must be rejected")
            .to_string()
    }

    #[test]
    fn invalid_numbers_fall_back() {
        let config = HostingConfig::resolve(&env(&[
            ("NODE_ENV", "test"),
            ("CACHE_DIR", "/cache/sites"),
            ("HOT_CACHE_SIZE", "NaN"),
            ("HOT_CACHE_COUNT", "0"),
            ("WARM_CACHE_SIZE", "-1"),
            ("HOT_CACHE_TTL", "9007199254740992"),
            ("HOT_CACHE_MAX_OBJECT_SIZE", "1.5"),
        ]))
        .unwrap();
        assert_eq!(config.hot_bytes, 32 * 1024 * 1024);
        assert_eq!(config.hot_items, 500);
        assert_eq!(config.warm_bytes, 10 * 1024 * 1024 * 1024);
        assert_eq!(config.hot_ttl_seconds, 60);
        assert_eq!(config.hot_max_object_bytes, 256 * 1024);
        assert!(config.s3.is_none() && config.private_s3.is_none());
    }

    #[test]
    fn unknown_environment_is_production() {
        assert!(
            hosting_error(env(&[("CACHE_DIR", "/cache/sites")]))
                .starts_with("S3_BUCKET is required")
        );
        let mut no_redis = production(&[]);
        no_redis.remove("REDIS_URL");
        no_redis.remove("NODE_ENV");
        assert!(hosting_error(no_redis).starts_with("REDIS_URL is required"));
        assert!(
            hosting_error(production(&[("REDIS_URL", "http://redis.example")]))
                .starts_with("REDIS_URL")
        );
        assert!(
            hosting_error(production(&[("REDIS_URL", "redis://h:1/?a=b")]))
                .starts_with("REDIS_URL")
        );
    }

    #[test]
    fn disk_source_needs_a_local_mode_or_the_flag() {
        for (name, value) in [
            ("NODE_ENV", "development"),
            ("NODE_ENV", "test"),
            ("HOSTING_ALLOW_DISK_SOURCE", "true"),
        ] {
            let config =
                HostingConfig::resolve(&env(&[(name, value), ("CACHE_DIR", "/cache/sites")]))
                    .unwrap();
            assert!(config.allow_disk_source);
        }
        assert_eq!(
            hosting_error(production(&[("HOSTING_ALLOW_DISK_SOURCE", "true")])),
            "HOSTING_ALLOW_DISK_SOURCE cannot be used with S3_BUCKET"
        );
    }

    #[test]
    fn endpoint_prefix_and_policy_are_validated() {
        assert_eq!(
            hosting_error(production(&[("S3_ENDPOINT", "http://storage.example")])),
            "Invalid S3_ENDPOINT"
        );
        for bad in [
            "https://u:p@storage.example",
            "https://storage.example/?a=1",
            "https://storage.example/#x",
            "nope",
        ] {
            assert_eq!(
                hosting_error(production(&[("S3_ENDPOINT", bad)])),
                "Invalid S3_ENDPOINT",
                "{bad}"
            );
        }
        for bad in [
            "../other/",
            "sites//other/",
            "/sites/",
            "sites\\other/",
            "sites/./other/",
            "si tes/",
        ] {
            assert_eq!(
                hosting_error(production(&[("S3_PREFIX", bad)])),
                "Invalid S3_PREFIX",
                "{bad}"
            );
            assert_eq!(
                hosting_error(production(&[("PRIVATE_S3_PREFIX", bad)])),
                "Invalid PRIVATE_S3_PREFIX",
                "{bad}"
            );
        }
        assert_eq!(
            hosting_error(production(&[("WARM_EVICTION_POLICY", "random")])),
            "Invalid WARM_EVICTION_POLICY"
        );
        let config =
            HostingConfig::resolve(&production(&[("S3_PREFIX", "nested/namespace")])).unwrap();
        assert_eq!(config.s3.unwrap().prefix, "nested/namespace/");
        assert_eq!(config.private_s3.unwrap().prefix, "private-sites/");
        let local = HostingConfig::resolve(&production(&[
            ("NODE_ENV", "development"),
            ("S3_ENDPOINT", "http://127.0.0.1:9000"),
        ]))
        .unwrap();
        assert_eq!(
            local.s3.unwrap().endpoint.as_deref(),
            Some("http://127.0.0.1:9000")
        );
    }

    #[test]
    fn cache_dir_must_not_be_root_or_the_working_directory() {
        let cwd = std::env::current_dir().unwrap();
        let too_long = format!("/{}", "a".repeat(1025));
        for bad in [
            "/",
            "/tmp/..",
            ".",
            cwd.to_str().unwrap(),
            "/a\0b",
            &too_long,
        ] {
            assert_eq!(
                hosting_error(production(&[("CACHE_DIR", bad)])),
                "Invalid CACHE_DIR",
                "{bad}"
            );
        }
        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().join("cache");
        std::os::unix::fs::symlink("/", &link).unwrap();
        assert_eq!(
            hosting_error(production(&[("CACHE_DIR", link.to_str().unwrap())])),
            "Invalid CACHE_DIR"
        );
    }

    #[test]
    fn firehose_rules() {
        assert_eq!(
            firehose_error(&[
                ("NODE_ENV", "production"),
                ("FIREHOSE_ALLOW_DISK_STORAGE", "true")
            ]),
            "FIREHOSE_ALLOW_DISK_STORAGE is only allowed in development or test"
        );
        assert!(
            firehose_error(&[("NODE_ENV", "development")])
                .starts_with("S3_BUCKET is required unless")
        );
        assert!(
            firehose_error(&[("NODE_ENV", "test"), ("S3_ENDPOINT", "https://s3.example")])
                .starts_with("S3_BUCKET is required when")
        );
        assert!(
            firehose_error(&[("AWS_ACCESS_KEY_ID", "a"), ("S3_BUCKET", "bucket")])
                .contains("set together")
        );
        assert_eq!(
            firehose_error(&[("S3_FORCE_PATH_STYLE", "1"), ("S3_BUCKET", "bucket")]),
            "Invalid S3_FORCE_PATH_STYLE"
        );
        assert_eq!(
            firehose_error(&[("S3_REGION", "us east"), ("S3_BUCKET", "bucket")]),
            "Invalid S3_REGION"
        );
        for bad in ["ab", "Upper", "1.2.3.4", "a..b", "end-", "-start"] {
            assert_eq!(
                firehose_error(&[("S3_BUCKET", bad)]),
                "Invalid S3_BUCKET",
                "{bad}"
            );
        }
        for bad in ["/x/", "a\\b", "a b", "a/../b"] {
            assert_eq!(
                firehose_error(&[("S3_BUCKET", "bucket"), ("S3_PREFIX", bad)]),
                "Invalid S3_PREFIX",
                "{bad}"
            );
        }
        assert!(matches!(
            FirehoseConfig::resolve(&env(&[("NODE_ENV", "test")])).unwrap(),
            FirehoseConfig::Disk {
                max_bytes: FIREHOSE_DISK_BYTES,
                ..
            }
        ));
    }
}

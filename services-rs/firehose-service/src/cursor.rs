//! Durable relay cursors.
//!
//! Keys are scoped to a non-secret relay fingerprint because relay sequence spaces are local.

use std::{future::Future, sync::Arc};

use anyhow::{Result, bail};
use futures_util::{FutureExt, future::BoxFuture};
use redis::Value;
use tracing::{error, info, warn};
use url::Url;
use wisp_relay::{CursorRead, CursorStore, relay_fingerprint};

use crate::{
    bounded_redis::{BoundedRedis, integer_reply, string_reply},
    config::{Config, parse_integer},
};

const CURSOR_KEY_PREFIX: &str = "wisp:firehose-cursor";
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const MAX_MIGRATION_ATTEMPTS: usize = 3;

macro_rules! cursor_script {
    ($body:literal) => {
        concat!(
            r#"
local maxSafe = '9007199254740991'
local function valid(value)
  if not value or value == '' then return false end
  if value == '0' then return true end
  if not string.match(value, '^[1-9][0-9]*$') then return false end
  if string.len(value) < string.len(maxSafe) then return true end
  return string.len(value) == string.len(maxSafe) and value <= maxSafe
end
local function atLeast(left, right)
  if string.len(left) ~= string.len(right) then return string.len(left) > string.len(right) end
  return left >= right
end
"#,
            $body
        )
    };
}

/// Atomically keeps the greatest cursor in one relay's sequence space.
const SAVE_SCRIPT: &str = cursor_script!(
    r#"
local current = redis.call('get', KEYS[1])
local next = ARGV[1]
if valid(current) and atLeast(current, next) then
  return 0
end
redis.call('set', KEYS[1], next)
return 1
"#
);

/// Copies the same-relay legacy cursor into the hashed key without moving it backwards.
const MIGRATE_SCRIPT: &str = cursor_script!(
    r#"
local current = redis.call('get', KEYS[1])
local legacy = redis.call('get', KEYS[2])
if not valid(legacy) then
  return {0, current or ''}
end

local selected = legacy
if valid(current) and atLeast(current, legacy) then selected = current end
if not valid(current) or current ~= selected then redis.call('set', KEYS[1], selected) end
return {1, selected}
"#
);

/// Removes a legacy cursor only while the hashed cursor is provably at least as new.
///
/// Returns 1 deleted, 0 already absent, -1 malformed legacy, -2 malformed hashed value,
/// -3 legacy became newer, -4 hashed value fell below the cursor the client re-read.
const DELETE_MIGRATED_SCRIPT: &str = cursor_script!(
    r#"
local current = redis.call('get', KEYS[1])
local legacy = redis.call('get', KEYS[2])
local expected = ARGV[1]
if not valid(current) then return -2 end
if not valid(expected) then return -4 end
if legacy and valid(legacy) and not atLeast(current, legacy) then return -3 end
if not atLeast(current, expected) then return -4 end
if not legacy then return 0 end
if not valid(legacy) then return -1 end
return redis.call('del', KEYS[2])
"#
);

pub fn parse_cursor(value: &str) -> Option<u64> {
    parse_integer(value).filter(|cursor| *cursor <= MAX_SAFE_INTEGER)
}

pub fn cursor_key(service: &str) -> String {
    format!("{CURSOR_KEY_PREFIX}:{}", relay_fingerprint(service))
}

/// Previous releases keyed cursors by host, which cannot tell paths on one host apart.
pub fn legacy_cursor_key(service: &str) -> Option<String> {
    let url = Url::parse(service).ok()?;
    let host = url.host_str()?;
    let port = url
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    Some(format!("{CURSOR_KEY_PREFIX}:{host}{port}"))
}

/// The two Redis operations cursor migration needs, so its races can be tested.
trait CursorRedis {
    fn get(&self, key: &str) -> impl Future<Output = Result<Option<String>>> + Send;
    fn eval(
        &self,
        script: &'static str,
        keys: &[&str],
        args: &[&str],
    ) -> impl Future<Output = Result<Value>> + Send;
}

impl CursorRedis for BoundedRedis {
    async fn get(&self, key: &str) -> Result<Option<String>> {
        let mut command = redis::cmd("GET");
        command.arg(key);
        match self.command(command).await? {
            Value::Nil => Ok(None),
            // A non-UTF-8 value is a corrupt cursor, not a missing one.
            value => Ok(Some(string_reply(&value).unwrap_or("\u{fffd}").to_owned())),
        }
    }

    async fn eval(&self, script: &'static str, keys: &[&str], args: &[&str]) -> Result<Value> {
        BoundedRedis::eval(self, script, keys, args).await
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ReadDetails {
    cursor: Option<u64>,
    migrated: bool,
    /// A value was stored but is not a cursor.
    corrupt: bool,
}

impl ReadDetails {
    fn from_value(value: Option<&str>) -> Self {
        let cursor = value.and_then(parse_cursor);
        Self {
            cursor,
            migrated: false,
            corrupt: cursor.is_none() && value.is_some(),
        }
    }

    fn found(cursor: u64, migrated: bool) -> Self {
        Self {
            cursor: Some(cursor),
            migrated,
            corrupt: false,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error(
    "Ambiguous legacy cursor for a non-root relay path; preseed {0} with the correct checkpoint before startup"
)]
struct AmbiguousLegacyCursor(String);

/// Reads a cursor, migrating the previous host-scoped key for root relay URLs.
///
/// The legacy key is deleted only after the migrated value was re-read from the hashed key, so a
/// failed read or a racing newer value never destroys the only recoverable checkpoint.
async fn read_with_migration(redis: &impl CursorRedis, service: &str) -> Result<ReadDetails> {
    let key = cursor_key(service);
    let legacy_key = legacy_cursor_key(service);
    let is_root_path = Url::parse(service).is_ok_and(|url| url.path() == "/");

    let Some(legacy_key) = legacy_key else {
        return Ok(ReadDetails::from_value(redis.get(&key).await?.as_deref()));
    };
    if !is_root_path {
        let details = ReadDetails::from_value(redis.get(&key).await?.as_deref());
        if details.cursor.is_none() && redis.get(&legacy_key).await?.is_some() {
            return Err(AmbiguousLegacyCursor(key).into());
        }
        return Ok(details);
    }

    for _ in 0..MAX_MIGRATION_ATTEMPTS {
        let keys = [key.as_str(), legacy_key.as_str()];
        let reply = redis.eval(MIGRATE_SCRIPT, &keys, &[]).await?;
        let (has_legacy, value) = parse_migration(&reply)?;
        if !has_legacy {
            return Ok(ReadDetails::from_value(
                Some(value).filter(|value| !value.is_empty()),
            ));
        }
        let Some(migrated) = parse_cursor(value) else {
            bail!("Redis legacy cursor migration produced an invalid cursor");
        };

        let reread = redis.get(&key).await?.as_deref().and_then(parse_cursor);
        let Some(reread) = reread.filter(|cursor| *cursor >= migrated) else {
            bail!("Redis cursor changed before legacy migration was confirmed");
        };

        let reply = redis
            .eval(DELETE_MIGRATED_SCRIPT, &keys, &[&reread.to_string()])
            .await?;
        match integer_reply(&reply) {
            Some(0 | 1) => return Ok(ReadDetails::found(reread, true)),
            // The legacy value became malformed; keep it for recovery.
            Some(-1) => return Ok(ReadDetails::found(reread, false)),
            Some(-2 | -4) => bail!("Redis cursor changed before legacy migration was confirmed"),
            // A newer legacy value won the race: migrate again.
            Some(-3) => {}
            _ => bail!("Redis legacy cursor deletion returned an invalid result"),
        }
    }
    bail!("Redis legacy cursor migration changed concurrently")
}

fn parse_migration(reply: &Value) -> Result<(bool, &str)> {
    if let Value::Array(items) = reply
        && let [status, value, ..] = items.as_slice()
        && let (Some(status @ (0 | 1)), Some(value)) = (integer_reply(status), string_reply(value))
    {
        return Ok((status == 1, value));
    }
    bail!("Redis cursor migration returned an invalid result")
}

/// Cursor checkpoints on Redis. An unavailable store is distinct from a missing checkpoint, so
/// the relay never subscribes from an unknown position.
#[derive(Clone)]
pub struct DurableCursors {
    redis: Option<BoundedRedis>,
    primary: Arc<str>,
    secondary: Option<Arc<str>>,
}

impl DurableCursors {
    pub fn new(config: &Config, redis: Option<BoundedRedis>) -> Self {
        Self {
            redis,
            primary: config.firehose_service.as_str().into(),
            secondary: config.firehose_service_secondary.as_deref().map(Arc::from),
        }
    }

    pub fn relay_label(&self, service: &str) -> String {
        if service == &*self.primary {
            "primary".into()
        } else if Some(service) == self.secondary.as_deref() {
            "secondary".into()
        } else {
            format!("relay-{}", relay_fingerprint(service))
        }
    }

    pub async fn load(&self, service: &str) -> CursorRead {
        let relay = self.relay_label(service);
        let Some(redis) = &self.redis else {
            warn!(
                relay,
                "[Leader] Failed to read cursor: Redis is not configured"
            );
            return CursorRead::Unavailable;
        };
        match read_with_migration(redis, service).await {
            Ok(details) => {
                if details.migrated {
                    info!("[Leader] Migrated same-relay legacy cursor checkpoint");
                }
                if details.corrupt {
                    warn!(
                        relay,
                        "[Leader] Ignoring corrupt saved cursor; starting live"
                    );
                }
                details
                    .cursor
                    .map_or(CursorRead::Missing, CursorRead::Found)
            }
            Err(error) if error.is::<AmbiguousLegacyCursor>() => {
                error!(
                    relay,
                    "[Leader] Ambiguous legacy cursor; preseed the path-scoped cursor before startup"
                );
                CursorRead::Unavailable
            }
            Err(error) => {
                warn!(relay, errorKind = %error, "[Leader] Failed to read cursor");
                CursorRead::Unavailable
            }
        }
    }

    /// The startup checkpoint. A confirmed missing or corrupt value starts live.
    pub async fn startup_cursor(&self, service: &str) -> Result<Option<u64>> {
        match self.load(service).await {
            CursorRead::Found(cursor) => Ok(Some(cursor)),
            CursorRead::Missing => Ok(None),
            CursorRead::Unavailable => bail!("Durable cursor store is unavailable"),
        }
    }

    /// Whether Redis durably holds `seq` or a later cursor for this relay.
    pub async fn store(&self, service: &str, seq: u64) -> bool {
        if seq > MAX_SAFE_INTEGER {
            warn!("[Leader] Refused to save an invalid cursor");
            return false;
        }
        let Some(redis) = &self.redis else {
            return false;
        };
        let result = redis
            .eval(SAVE_SCRIPT, &[&cursor_key(service)], &[&seq.to_string()])
            .await;
        match result.as_ref().map(integer_reply) {
            Ok(Some(0 | 1)) => true,
            Ok(_) => {
                warn!("[Leader] Redis cursor save returned an invalid result");
                false
            }
            Err(error) => {
                let relay = self.relay_label(service);
                warn!(relay, errorKind = %error, "[Leader] Failed to save cursor");
                false
            }
        }
    }
}

impl CursorStore for DurableCursors {
    fn read(&self, service: String) -> BoxFuture<'static, CursorRead> {
        let cursors = self.clone();
        async move { cursors.load(&service).await }.boxed()
    }

    fn save(&self, service: String, seq: u64) -> BoxFuture<'static, bool> {
        let cursors = self.clone();
        async move { cursors.store(&service, seq).await }.boxed()
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Mutex};

    use super::*;

    const SERVICE: &str = "wss://relay.example.invalid";
    const PATH_SERVICE: &str = "wss://relay.example.invalid/independent";

    type Hook = Box<dyn FnOnce(&mut HashMap<String, String>) + Send>;

    /// Runs the scripts' rules in memory, with hooks at the points where writers can race.
    #[derive(Default)]
    struct FakeRedis {
        values: Mutex<HashMap<String, String>>,
        before_read: Mutex<Option<Hook>>,
        before_deletion: Mutex<Option<Hook>>,
        fail: Option<&'static str>,
        evals: Mutex<Vec<&'static str>>,
        reads: Mutex<Vec<String>>,
    }

    impl FakeRedis {
        fn with(values: &[(String, &str)]) -> Self {
            Self {
                values: Mutex::new(
                    values
                        .iter()
                        .map(|(key, value)| (key.clone(), value.to_string()))
                        .collect(),
                ),
                ..Self::default()
            }
        }

        fn value(&self, key: &str) -> Option<String> {
            self.values.lock().unwrap().get(key).cloned()
        }
    }

    fn bulk(value: &str) -> Value {
        Value::BulkString(value.as_bytes().to_vec())
    }

    impl CursorRedis for FakeRedis {
        async fn get(&self, key: &str) -> Result<Option<String>> {
            self.reads.lock().unwrap().push(key.to_owned());
            let mut values = self.values.lock().unwrap();
            if let Some(hook) = self.before_read.lock().unwrap().take() {
                hook(&mut values);
            }
            Ok(values.get(key).cloned())
        }

        async fn eval(&self, script: &'static str, keys: &[&str], args: &[&str]) -> Result<Value> {
            self.evals.lock().unwrap().push(script);
            if self.fail == Some(script) {
                bail!("script unavailable");
            }
            let mut values = self.values.lock().unwrap();
            let [key, legacy_key] = *keys else {
                bail!("unexpected keys")
            };
            if script == DELETE_MIGRATED_SCRIPT
                && let Some(hook) = self.before_deletion.lock().unwrap().take()
            {
                hook(&mut values);
            }
            let stored = values.get(key).cloned();
            let current = stored.as_deref().and_then(parse_cursor);
            let legacy = values.get(legacy_key).and_then(|value| parse_cursor(value));
            if script == MIGRATE_SCRIPT {
                let Some(legacy) = legacy else {
                    return Ok(Value::Array(vec![
                        Value::Int(0),
                        bulk(&stored.unwrap_or_default()),
                    ]));
                };
                let selected = current
                    .map_or(legacy, |current| current.max(legacy))
                    .to_string();
                values.insert(key.to_owned(), selected.clone());
                return Ok(Value::Array(vec![Value::Int(1), bulk(&selected)]));
            }
            let expected = parse_cursor(args[0]).unwrap();
            Ok(Value::Int(match (current, legacy) {
                (None, _) => -2,
                (Some(current), Some(legacy)) if current < legacy => -3,
                (Some(current), _) if current < expected => -4,
                _ if !values.contains_key(legacy_key) => 0,
                (_, None) => -1,
                _ => {
                    values.remove(legacy_key);
                    1
                }
            }))
        }
    }

    fn legacy(service: &str) -> String {
        legacy_cursor_key(service).unwrap()
    }

    #[test]
    fn cursors_are_canonical_safe_integers() {
        assert_eq!(parse_cursor("0"), Some(0));
        assert_eq!(parse_cursor("9007199254740991"), Some(MAX_SAFE_INTEGER));
        for value in [
            "-1",
            "+1",
            "1.5",
            "1e3",
            " 1",
            "9007199254740992",
            "not-a-number",
            "",
        ] {
            assert_eq!(parse_cursor(value), None, "{value:?}");
        }
    }

    #[test]
    fn keys_are_stable_and_never_contain_credentials() {
        let clean = cursor_key("wss://relay.example.invalid/path");
        let credentialed = cursor_key("wss://user:secret@relay.example.invalid/path?token=secret");
        assert_eq!(clean, credentialed);
        assert_ne!(clean, cursor_key("wss://relay.example.invalid/other"));
        assert_eq!(
            legacy("wss://user:secret@relay.example.invalid:443/path?token=secret"),
            "wisp:firehose-cursor:relay.example.invalid"
        );
        assert_eq!(
            legacy("ws://localhost:3300"),
            "wisp:firehose-cursor:localhost:3300"
        );
        assert_eq!(legacy_cursor_key("not a URL"), None);
    }

    #[tokio::test]
    async fn migrates_rereads_then_removes_the_legacy_key() {
        for (hashed, expected) in [(None, 41), (Some("80"), 80), (Some("7"), 41)] {
            let mut values = vec![(legacy(SERVICE), "41")];
            values.extend(hashed.map(|value| (cursor_key(SERVICE), value)));
            let redis = FakeRedis::with(&values);
            let details = read_with_migration(&redis, SERVICE).await.unwrap();
            assert_eq!(details, ReadDetails::found(expected, true));
            assert_eq!(
                redis.value(&cursor_key(SERVICE)),
                Some(expected.to_string())
            );
            assert_eq!(redis.value(&legacy(SERVICE)), None);
            assert_eq!(*redis.reads.lock().unwrap(), [cursor_key(SERVICE)]);
        }
    }

    #[tokio::test]
    async fn keeps_a_malformed_legacy_value() {
        for (hashed, expected) in [(None, None), (Some("80"), Some(80))] {
            let mut values = vec![(legacy(SERVICE), "not-a-cursor")];
            values.extend(hashed.map(|value| (cursor_key(SERVICE), value)));
            let redis = FakeRedis::with(&values);
            let details = read_with_migration(&redis, SERVICE).await.unwrap();
            assert_eq!(details.cursor, expected);
            assert!(!details.migrated && !details.corrupt);
            assert_eq!(
                redis.value(&legacy(SERVICE)).as_deref(),
                Some("not-a-cursor")
            );
            assert_eq!(redis.evals.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn fails_closed_with_the_legacy_value_kept_when_a_script_fails() {
        for script in [MIGRATE_SCRIPT, DELETE_MIGRATED_SCRIPT] {
            let mut redis = FakeRedis::with(&[(legacy(SERVICE), "41")]);
            redis.fail = Some(script);
            assert!(read_with_migration(&redis, SERVICE).await.is_err());
            assert_eq!(redis.value(&legacy(SERVICE)).as_deref(), Some("41"));
        }
    }

    #[tokio::test]
    async fn resolves_races_between_migration_and_deletion() {
        let redis = FakeRedis::with(&[(legacy(SERVICE), "41")]);
        *redis.before_read.lock().unwrap() = Some(Box::new(|values| {
            values.insert(cursor_key(SERVICE), "77".into());
        }));
        let details = read_with_migration(&redis, SERVICE).await.unwrap();
        assert_eq!(details, ReadDetails::found(77, true));

        let redis = FakeRedis::with(&[(legacy(SERVICE), "41")]);
        *redis.before_deletion.lock().unwrap() = Some(Box::new(|values| {
            values.insert(legacy(SERVICE), "80".into());
        }));
        let details = read_with_migration(&redis, SERVICE).await.unwrap();
        assert_eq!(details, ReadDetails::found(80, true));
        assert_eq!(
            *redis.evals.lock().unwrap(),
            [
                MIGRATE_SCRIPT,
                DELETE_MIGRATED_SCRIPT,
                MIGRATE_SCRIPT,
                DELETE_MIGRATED_SCRIPT
            ]
        );
    }

    #[tokio::test]
    async fn never_confirms_a_hashed_value_that_changed_underneath() {
        let redis = FakeRedis::with(&[(legacy(SERVICE), "41")]);
        *redis.before_read.lock().unwrap() = Some(Box::new(|values| {
            values.insert(cursor_key(SERVICE), "corrupt".into());
        }));
        let error = read_with_migration(&redis, SERVICE).await.unwrap_err();
        assert!(error.to_string().contains("legacy migration was confirmed"));
        assert_eq!(redis.value(&legacy(SERVICE)).as_deref(), Some("41"));

        let redis = FakeRedis::with(&[(legacy(SERVICE), "41")]);
        *redis.before_deletion.lock().unwrap() = Some(Box::new(HashMap::clear));
        assert!(read_with_migration(&redis, SERVICE).await.is_err());
    }

    #[tokio::test]
    async fn refuses_an_ambiguous_legacy_cursor_for_a_path_relay() {
        for hashed in [None, Some("corrupt")] {
            let mut values = vec![(legacy(PATH_SERVICE), "41")];
            values.extend(hashed.map(|value| (cursor_key(PATH_SERVICE), value)));
            let redis = FakeRedis::with(&values);
            let error = read_with_migration(&redis, PATH_SERVICE).await.unwrap_err();
            assert!(error.is::<AmbiguousLegacyCursor>());
            assert_eq!(redis.value(&legacy(PATH_SERVICE)).as_deref(), Some("41"));
            assert!(redis.evals.lock().unwrap().is_empty());
        }

        let redis = FakeRedis::with(&[
            (cursor_key(PATH_SERVICE), "80"),
            (legacy(PATH_SERVICE), "41"),
        ]);
        let details = read_with_migration(&redis, PATH_SERVICE).await.unwrap();
        assert_eq!(details, ReadDetails::found(80, false));
        assert_eq!(*redis.reads.lock().unwrap(), [cursor_key(PATH_SERVICE)]);
    }

    #[tokio::test]
    async fn the_scripts_keep_cursors_monotonic_and_repair_corrupt_ones() {
        let Some(redis) = crate::bounded_redis::tests::live() else {
            return;
        };
        let service = format!("wss://{}.example.invalid", uuid::Uuid::new_v4());
        let config = Config::resolve(&wisp_runtime::Env::new(), &[]).unwrap();
        let cursors = DurableCursors::new(&config, Some(redis.clone()));
        let set = async |key: String, value: &str| {
            let mut command = redis::cmd("SET");
            command.arg(key).arg(value);
            redis.command(command).await.unwrap();
        };

        assert_eq!(cursors.load(&service).await, CursorRead::Missing);
        for (seq, stored) in [(41, 41), (9, 41), (100, 100)] {
            assert!(cursors.store(&service, seq).await);
            assert_eq!(cursors.load(&service).await, CursorRead::Found(stored));
        }
        assert!(!cursors.store(&service, MAX_SAFE_INTEGER + 1).await);

        for corrupt in ["9007199254740992", "corrupt", "01"] {
            set(cursor_key(&service), corrupt).await;
            assert_eq!(cursors.load(&service).await, CursorRead::Missing);
            assert!(cursors.store(&service, 42).await);
            assert_eq!(cursors.load(&service).await, CursorRead::Found(42));
        }

        set(legacy(&service), "7000").await;
        assert_eq!(cursors.load(&service).await, CursorRead::Found(7000));
        assert_eq!(redis.get(&legacy(&service)).await.unwrap(), None);

        let path = format!("{service}/path");
        set(legacy(&service), "7").await;
        assert_eq!(cursors.load(&path).await, CursorRead::Unavailable);
        assert!(cursors.startup_cursor(&path).await.is_err());

        for key in [cursor_key(&service), legacy(&service)] {
            let mut command = redis::cmd("DEL");
            command.arg(key);
            redis.command(command).await.unwrap();
        }
    }
}

//! Tells main-app which edges serve a finished deploy.
//!
//! The firehose service gives each deploy a token, carried by its invalidations. Once this edge has applied
//! the update from the durable stream it adds its ID to a Redis set named after the token. Only progress
//! reporting reads that set, so a failure here never holds back an invalidation.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use anyhow::ensure;
use redis::AsyncConnectionConfig;
use tokio::sync::Notify;
use wisp_runtime::Env;

use crate::env::non_empty;
use crate::invalidation::{TARGET, now_ms};
use crate::message::StreamId;
use crate::revalidate::error_kind;

/// How long an acknowledgement is kept. An update older than this is not acknowledged at all, so replaying
/// a whole stream does not recreate the sets of old deploys.
const ACK_TTL: Duration = Duration::from_secs(60 * 60);
/// The most edges main-app can wait for.
const MAX_EDGES: usize = 32;
/// Acknowledgements kept while Redis is unavailable. Past this the oldest are dropped.
const MAX_PENDING: usize = 1000;
const MAX_ID_LENGTH: usize = 32;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(1);
/// The most a shutdown waits to write what is still pending.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// Returns 0 when the set is full. The set never exists without an expiry.
const ACK_SCRIPT: &str = "
if redis.call('SISMEMBER', KEYS[1], ARGV[1]) == 1 then return 1 end
if redis.call('SCARD', KEYS[1]) >= tonumber(ARGV[2]) then return 0 end
redis.call('SADD', KEYS[1], ARGV[1])
redis.call('EXPIRE', KEYS[1], ARGV[3])
return 1
";

/// This edge's name in acknowledgements, or None when it does not send them.
pub(crate) fn edge_id_from_env(env: &Env) -> anyhow::Result<Option<String>> {
    let Some(id) = non_empty(env, "WISP_EDGE_ID") else {
        return Ok(None);
    };
    let alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    ensure!(
        id.len() <= MAX_ID_LENGTH
            && alphanumeric(id.as_bytes()[0])
            && id
                .bytes()
                .all(|byte| alphanumeric(byte) || b"_-".contains(&byte)),
        "Invalid WISP_EDGE_ID"
    );
    Ok(Some(id.to_owned()))
}

/// Whether `token` is a UUID as the firehose service writes it: lowercase and hyphenated.
fn is_deploy_token(token: &str) -> bool {
    token.len() == 36
        && token.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Ack {
    token: String,
    /// When the update was published, in Unix milliseconds.
    published: u64,
}

impl Ack {
    fn is_expired(&self) -> bool {
        let age = (now_ms() as u64).saturating_sub(self.published);
        u128::from(age) >= ACK_TTL.as_millis()
    }
}

pub(crate) struct Acks {
    edge_id: String,
    key_prefix: String,
    pending: Mutex<VecDeque<Ack>>,
    added: Notify,
}

impl Acks {
    pub fn new(edge_id: String, stream: &str) -> Self {
        Self {
            edge_id,
            key_prefix: format!("{stream}:deploy:v1:ack:"),
            pending: Mutex::default(),
            added: Notify::new(),
        }
    }

    fn pending(&self) -> MutexGuard<'_, VecDeque<Ack>> {
        self.pending.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Acknowledge the update with `token`, published as stream entry `id`, in the background.
    pub fn push(&self, token: &str, id: StreamId) {
        let ack = Ack {
            token: token.to_owned(),
            published: id.0,
        };
        if !is_deploy_token(token) || ack.is_expired() {
            return;
        }
        let mut pending = self.pending();
        if pending.len() == MAX_PENDING {
            pending.pop_front();
        }
        pending.push_back(ack);
        self.added.notify_one();
    }

    /// Write acknowledgements as they come, until dropped.
    pub async fn run(&self, client: &redis::Client) {
        let mut failing = false;
        loop {
            match self.write_pending(client).await {
                Ok(()) => {
                    failing = false;
                    self.added.notified().await;
                }
                Err(error) => {
                    if !failing {
                        tracing::warn!(
                            target: TARGET,
                            errorKind = error_kind(&error),
                            "[CacheInvalidation] Deploy acknowledgement failed; retrying"
                        );
                    }
                    failing = true;
                    self.postpone_first();
                    tokio::time::sleep(RETRY_DELAY).await;
                }
            }
        }
    }

    /// Move the first acknowledgement last: one that Redis keeps refusing must not hold back the others.
    fn postpone_first(&self) {
        let mut pending = self.pending();
        if let Some(ack) = pending.pop_front() {
            pending.push_back(ack);
        }
    }

    /// Try once more to write what is pending, within a short time.
    pub async fn flush(&self, client: &redis::Client) {
        let flushed = tokio::time::timeout(FLUSH_TIMEOUT, self.write_pending(client)).await;
        if !matches!(flushed, Ok(Ok(()))) {
            tracing::warn!(
                target: TARGET,
                "[CacheInvalidation] Deploy acknowledgements lost at shutdown"
            );
        }
    }

    /// Deploys are rare and an idle connection would be cut, so each batch opens its own.
    async fn write_pending(&self, client: &redis::Client) -> anyhow::Result<()> {
        let Some(mut ack) = self.next() else {
            return Ok(());
        };
        let config = AsyncConnectionConfig::new()
            .set_connection_timeout(COMMAND_TIMEOUT)
            .set_response_timeout(COMMAND_TIMEOUT);
        let mut redis = client
            .get_multiplexed_async_connection_with_config(&config)
            .await?;
        loop {
            let written: bool = redis::cmd("EVAL")
                .arg(ACK_SCRIPT)
                .arg(1)
                .arg(format!("{}{}", self.key_prefix, ack.token))
                .arg(&self.edge_id)
                .arg(MAX_EDGES)
                .arg(ACK_TTL.as_secs())
                .query_async(&mut redis)
                .await?;
            if !written {
                tracing::warn!(
                    target: TARGET,
                    token = ack.token,
                    "[CacheInvalidation] Too many edges acknowledged a deploy"
                );
            }
            // A full queue may have dropped it meanwhile.
            self.pending().pop_front_if(|first| *first == ack);
            match self.next() {
                Some(next) => ack = next,
                None => return Ok(()),
            }
        }
    }

    /// The first acknowledgement still worth writing.
    fn next(&self) -> Option<Ack> {
        let mut pending = self.pending();
        while pending.pop_front_if(|ack| ack.is_expired()).is_some() {}
        pending.front().cloned()
    }

    #[cfg(test)]
    pub fn tokens(&self) -> Vec<String> {
        let pending = self.pending();
        pending.iter().map(|ack| ack.token.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;
    use redis::AsyncCommands;

    const TOKEN: &str = "0b9f2c4e-6a1d-4c3b-8e5f-7a9d0c1b2e3f";

    fn now() -> StreamId {
        StreamId(now_ms() as u64, 0)
    }

    #[test]
    fn edge_ids_are_short_lowercase_names() {
        let read = |id: &str| edge_id_from_env(&Env::from([("WISP_EDGE_ID".into(), id.into())]));
        assert_eq!(edge_id_from_env(&Env::new()).unwrap(), None);
        assert_eq!(read("").unwrap(), None);
        for id in ["a", "9", "us-west_2", &"a".repeat(32)] {
            assert_eq!(read(id).unwrap().as_deref(), Some(id));
        }
        for id in [
            "-a",
            "_a",
            "A",
            "a b",
            "a,b",
            "\u{e9}",
            " a",
            &"a".repeat(33),
        ] {
            assert_eq!(read(id).unwrap_err().to_string(), "Invalid WISP_EDGE_ID");
        }
    }

    #[test]
    fn only_recent_updates_with_a_canonical_uuid_are_acknowledged() {
        let acks = Acks::new("a".into(), "s");
        for token in [
            "",
            "t",
            &TOKEN.to_uppercase(),
            &TOKEN.replace('-', ""),
            &TOKEN.replace('-', "0"),
            &format!("{{{TOKEN}}}"),
        ] {
            acks.push(token, now());
        }
        acks.push(TOKEN, StreamId(1, 0));
        assert!(acks.tokens().is_empty());
        acks.push(TOKEN, now());
        assert_eq!(acks.tokens(), [TOKEN]);
    }

    #[test]
    fn a_full_queue_drops_the_oldest() {
        let acks = Acks::new("a".into(), "s");
        let token = |n: usize| format!("0b9f2c4e-6a1d-4c3b-8e5f-{n:012x}");
        for n in 0..=MAX_PENDING {
            acks.push(&token(n), now());
        }
        let tokens = acks.tokens();
        assert_eq!(tokens.len(), MAX_PENDING);
        assert_eq!(tokens[0], token(1));
    }

    #[tokio::test]
    async fn live_each_edge_is_listed_once_in_an_expiring_capped_set() {
        let Some(url) = testing::live(testing::LIVE_REDIS) else {
            return;
        };
        let client = redis::Client::open(url).unwrap();
        let mut redis = client.get_multiplexed_async_connection().await.unwrap();
        let stream = testing::unique("test:acks:");
        let key = format!("{stream}:deploy:v1:ack:{TOKEN}");
        for n in 0..=MAX_EDGES {
            let acks = Acks::new(format!("edge-{n}"), &stream);
            for _ in 0..2 {
                acks.push(TOKEN, now());
            }
            acks.write_pending(&client).await.unwrap();
            assert!(acks.tokens().is_empty());
        }
        let mut edges: Vec<String> = redis.smembers(&key).await.unwrap();
        edges.sort();
        let mut expected: Vec<_> = (0..MAX_EDGES).map(|n| format!("edge-{n}")).collect();
        expected.sort();
        assert_eq!(edges, expected);
        let ttl: i64 = redis.ttl(&key).await.unwrap();
        assert!((1..=3600).contains(&ttl), "{ttl}");
        let _: () = redis.del(&key).await.unwrap();
    }
}

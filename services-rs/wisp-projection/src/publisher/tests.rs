use std::env;

use redis::{AsyncCommands, ConnectionAddr};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy},
    net::{TcpListener, TcpStream},
};

use super::*;

fn vars(entries: &[(&str, &str)]) -> Env {
    entries
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

#[test]
fn options_follow_the_service_environment() {
    let defaults = PublishOptions::from_env(&Env::new()).unwrap();
    assert_eq!(defaults.stream, "wisp:cache-invalidate-stream");
    assert_eq!(defaults.max_len, 10_000);
    assert_eq!(defaults.command_timeout, Duration::from_secs(5));

    for (raw, expected) in [
        ("1", 1),
        ("1000000", 1_000_000),
        ("0", 10_000),
        ("1000001", 10_000),
        ("007", 10_000),
        ("1e3", 10_000),
        ("-1", 10_000),
        ("", 10_000),
        ("99999999999999999999999", 10_000),
    ] {
        let env = vars(&[("WISP_CACHE_INVALIDATION_STREAM_MAXLEN", raw)]);
        assert_eq!(
            PublishOptions::from_env(&env).unwrap().max_len,
            expected,
            "{raw}"
        );
    }
    for (raw, expected) in [
        ("1000", 250),
        ("8001", 2_000),
        ("300000", 5_000),
        ("999", 5_000),
    ] {
        let options = PublishOptions::from_env(&vars(&[("LEADER_TTL_MS", raw)])).unwrap();
        assert_eq!(
            options.command_timeout,
            Duration::from_millis(expected),
            "{raw}"
        );
    }
    for bad in ["", "has space", "sémaphore", &"a".repeat(129)] {
        let env = vars(&[("WISP_CACHE_INVALIDATION_STREAM", bad)]);
        let error = PublishOptions::from_env(&env).unwrap_err();
        assert_eq!(error.to_string(), "Invalid WISP_CACHE_INVALIDATION_STREAM");
    }
}

#[test]
fn messages_keep_the_typescript_field_order() {
    let mut message = Message {
        did: "did:plc:a",
        rkey: "site",
        action: Action::Update,
        token: Some("t"),
        stream_id: "1-0",
    };
    let encode = |message: &Message| serde_json::to_string(message).unwrap();
    let full =
        r#"{"did":"did:plc:a","rkey":"site","action":"update","token":"t","streamId":"1-0"}"#;
    assert_eq!(encode(&message), full);
    message.token = None;
    assert_eq!(encode(&message), full.replace(r#""token":"t","#, ""));
    for action in [
        Action::Updating,
        Action::Update,
        Action::Delete,
        Action::Settings,
    ] {
        assert_eq!(serde_json::to_value(action).unwrap(), action.as_str());
    }
}

#[test]
fn stream_ids() {
    assert!(is_stream_id("1700000000000-0"));
    for bad in ["", "-", "1-", "-1", "1", "1-0-0", "a-0"] {
        assert!(!is_stream_id(bad), "{bad}");
    }
}

fn options(stream: String) -> PublishOptions {
    PublishOptions {
        stream,
        max_len: 100,
        command_timeout: Duration::from_millis(500),
    }
}

#[tokio::test]
async fn without_redis_only_a_strict_publish_fails() {
    let disabled = Publisher::with_options(None, options("unused".into()));
    disabled.publish("did", "site", Action::Update, None).await;
    let error = disabled
        .publish_strict("did", "site", Action::Update, None)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Cache invalidation requires Redis");

    let unreachable = redis::Client::open("redis://127.0.0.1:1").unwrap();
    let publisher = Publisher::with_options(Some(unreachable), options("unused".into()));
    let started = Instant::now();
    publisher.publish("did", "site", Action::Update, None).await;
    let error = publisher
        .publish_strict("did", "site", Action::Update, None)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Redis did not answer within 500ms");
    assert!(started.elapsed() < Duration::from_secs(3));
}

type Entry = (String, Vec<(String, String)>);

struct TestRedis {
    client: redis::Client,
    connection: MultiplexedConnection,
    /// Also the DID of this test's messages, since pub/sub reaches every test at once.
    name: String,
}

impl TestRedis {
    async fn new() -> Option<Self> {
        let client = redis::Client::open(env::var("WISP_TEST_REDIS_URL").ok()?).unwrap();
        let connection = client.get_multiplexed_async_connection().await.unwrap();
        let name = format!("projection-test:{}", uuid::Uuid::new_v4());
        Some(Self {
            client,
            connection,
            name,
        })
    }

    fn publisher(&self) -> Publisher {
        Publisher::with_options(Some(self.client.clone()), options(self.name.clone()))
    }

    /// A client whose connections open, and whose answers arrive, only after `delay`.
    async fn distant(&self, delay: Duration) -> redis::Client {
        let mut info = self.client.get_connection_info().clone();
        let ConnectionAddr::Tcp(host, port) = info.addr else {
            panic!("the test Redis must be plain TCP");
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let near = listener.local_addr().unwrap();
        info.addr = ConnectionAddr::Tcp(near.ip().to_string(), near.port());
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let far = (host.clone(), port);
                tokio::spawn(async move {
                    sleep(delay).await;
                    let (mut answers, mut commands) =
                        TcpStream::connect(far).await.unwrap().into_split();
                    let (mut from, mut to) = client.into_split();
                    let forward = copy(&mut from, &mut commands);
                    let backward = async {
                        let mut buffer = vec![0; 4096];
                        while let Ok(read @ 1..) = answers.read(&mut buffer).await {
                            sleep(delay).await;
                            if to.write_all(&buffer[..read]).await.is_err() {
                                break;
                            }
                        }
                    };
                    tokio::select! {
                        _ = forward => {}
                        () = backward => {}
                    }
                });
            }
        });
        redis::Client::open(info).unwrap()
    }

    async fn entries(&mut self) -> Vec<Entry> {
        let mut range = redis::cmd("XRANGE");
        range.arg(&self.name).arg("-").arg("+");
        range.query_async(&mut self.connection).await.unwrap()
    }

    async fn finish(mut self) {
        let () = self.connection.del(&self.name).await.unwrap();
    }
}

#[tokio::test]
async fn publishes_a_stream_entry_and_a_message_naming_it() {
    let Some(mut redis) = TestRedis::new().await else {
        return;
    };
    let mut subscriber = redis.client.get_async_pubsub().await.unwrap();
    subscriber.subscribe(CHANNEL).await.unwrap();
    let (publisher, did) = (redis.publisher(), redis.name.clone());

    let id = publisher
        .publish_strict(&did, "site", Action::Updating, Some("tok"))
        .await
        .unwrap();
    publisher
        .publish(&did, "site", Action::Settings, Some(""))
        .await;

    let entries = redis.entries().await;
    let fields = |entry: &Entry| -> Vec<(String, String)> {
        let (last, rest) = entry.1.split_last().unwrap();
        assert!(last.0 == "ts" && last.1.parse::<u64>().unwrap() > 1_600_000_000_000);
        rest.to_vec()
    };
    let named = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    };
    assert!(entries.len() == 2 && entries[0].0 == id);
    let updating = [
        ("did", &*did),
        ("rkey", "site"),
        ("action", "updating"),
        ("token", "tok"),
    ];
    assert_eq!(fields(&entries[0]), named(&updating));
    let settings = [("did", &*did), ("rkey", "site"), ("action", "settings")];
    assert_eq!(fields(&entries[1]), named(&settings));

    let message = timeout(Duration::from_secs(5), async {
        let mut messages = subscriber.into_on_message();
        loop {
            let message = std::future::poll_fn(|cx| {
                futures_util::Stream::poll_next(std::pin::Pin::new(&mut messages), cx)
            });
            let payload: String = message.await.unwrap().get_payload().unwrap();
            if payload.contains(&did) {
                return payload;
            }
        }
    });
    let expected = format!(
        r#"{{"did":"{did}","rkey":"site","action":"updating","token":"tok","streamId":"{id}"}}"#
    );
    assert_eq!(message.await.unwrap(), expected);
    redis.finish().await;
}

#[tokio::test]
async fn a_connection_cut_while_idle_costs_no_invalidation() {
    let Some(mut redis) = TestRedis::new().await else {
        return;
    };
    let publisher = redis.publisher();
    publisher
        .publish_strict("did", "site", Action::Update, None)
        .await
        .unwrap();
    let mut current = publisher
        .0
        .as_ref()
        .unwrap()
        .redis
        .current
        .lock()
        .await
        .clone()
        .unwrap();
    let id: i64 = redis::cmd("CLIENT")
        .arg("ID")
        .query_async(&mut current)
        .await
        .unwrap();
    let () = redis::cmd("CLIENT")
        .arg(&["KILL", "ID"])
        .arg(id)
        .query_async(&mut redis.connection)
        .await
        .unwrap();
    publisher
        .publish_strict("did", "site", Action::Delete, None)
        .await
        .unwrap();
    assert_eq!(redis.entries().await.len(), 2);

    publisher.close().await;
    assert!(
        publisher
            .publish_strict("did", "site", Action::Update, None)
            .await
            .is_err()
    );
    assert_eq!(redis.entries().await.len(), 2);
    redis.finish().await;
}

#[tokio::test]
async fn progress_gives_up_on_an_unreachable_redis_before_a_publish_would() {
    let unreachable = redis::Client::open("redis://127.0.0.1:1").unwrap();
    let options = PublishOptions {
        command_timeout: Duration::from_secs(5),
        ..options("unused".into())
    };
    let publisher = Publisher::with_options(Some(unreachable), options);
    let started = Instant::now();
    let superseded = Deployment::Superseded;
    publisher.progress("did", "site", "cid", superseded).await;
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[tokio::test]
async fn progress_reaches_a_distant_redis_over_a_new_connection() {
    let Some(mut redis) = TestRedis::new().await else {
        return;
    };
    let client = redis.distant(Duration::from_millis(100)).await;
    let options = PublishOptions {
        command_timeout: Duration::from_secs(5),
        ..options(redis.name.clone())
    };
    let publisher = Publisher::with_options(Some(client), options);
    let rejected = Deployment::Rejected {
        reason: "siteTooLarge",
    };
    publisher.progress("did", "site", "cid", rejected).await;

    let key = format!("{}:deploy:v1:record:did/site/cid", redis.name);
    let record: Option<String> = redis.connection.get(&key).await.unwrap();
    let record = record.expect("the report was given up");
    assert!(record.contains(r#""reason":"siteTooLarge""#), "{record}");
    let () = redis.connection.del(&key).await.unwrap();
    redis.finish().await;
}

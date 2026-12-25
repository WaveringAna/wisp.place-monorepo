//! `wispctl wait` and `deploy --wait`: follow one written manifest until every server has it.

use crate::{
    auth::WispAgent,
    cli::WaitArgs,
    deploy::repo::{Written, http_status, is_transport},
    xrpc::{self, items, text},
};
use anyhow::{Result, anyhow, bail};
use jacquard_common::types::{cid::Cid, string::Did};
use serde_json::{Value, json};
use std::{
    cmp::Ordering,
    hash::{BuildHasher, RandomState},
    path::Path,
    time::Duration,
};
use tokio::time::{Instant, sleep_until, timeout_at};
use wispplace_core::{constants::FS_COLLECTION, record::is_record_key};
use wispplace_lexicons::place_wisp::v2::site::await_record::AwaitRecord;
use wispplace_ui::{Step, StepState};

/// `wispctl wait` exits with this when it cannot say whether the deploy is live. 1 means it is not.
pub(super) const EXIT_UNCONFIRMED: i32 = 2;

/// Server names a line lists before it counts the rest.
const MAX_NAMED_SERVERS: usize = 4;

/// `at://<did>/place.wisp.fs/<rkey>`. The DID is also the account that has to ask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestUri {
    pub uri: String,
    pub did: String,
}

pub fn parse_manifest_uri(raw: &str) -> Result<ManifestUri> {
    let parts: Vec<_> = raw
        .strip_prefix("at://")
        .unwrap_or_default()
        .split('/')
        .collect();
    match parts.as_slice() {
        [did, FS_COLLECTION, rkey] if Did::new(*did).is_ok() && is_record_key(rkey) => {
            Ok(ManifestUri {
                uri: raw.to_owned(),
                did: (*did).to_owned(),
            })
        }
        _ => bail!("expected at://<did>/{FS_COLLECTION}/<site>, as `wispctl deploy` prints it"),
    }
}

pub fn parse_cid(raw: &str) -> Result<String> {
    if !Cid::str(raw).is_valid() {
        bail!("expected the CID `wispctl deploy` printed");
    }
    Ok(raw.to_owned())
}

/// How often and how long to ask.
#[derive(Clone, Copy)]
struct Pace {
    /// The whole wait, whatever the service answers.
    limit: Duration,
    /// One request. The service holds one for up to 5 s, so this only ends a dead connection.
    request: Duration,
    /// The least time between two requests, so quick answers do not become a busy loop.
    gap: Duration,
    /// The pause after a first failure; it doubles from there up to `max_backoff`.
    backoff: Duration,
    max_backoff: Duration,
}

const PACE: Pace = Pace {
    limit: Duration::from_secs(120),
    request: Duration::from_secs(15),
    gap: Duration::from_secs(1),
    backoff: Duration::from_secs(1),
    max_backoff: Duration::from_secs(10),
};

impl Pace {
    /// Between half and all of the doubled pause, so clients turned away together come back apart.
    fn pause(&self, failures: u32) -> Duration {
        let full = self
            .backoff
            .saturating_mul(1 << failures.min(16))
            .min(self.max_backoff);
        let random = RandomState::new().hash_one(failures) as f64 / u64::MAX as f64;
        full.mul_f64(0.5 + random / 2.0)
    }
}

#[derive(Debug)]
pub enum Outcome {
    /// The service gave a final answer; only [`verdict`] says whether it is a good one.
    Settled(Value),
    /// Time ran out first. Not a failure: the deploy stands and may still go live.
    Unconfirmed {
        last: Option<Value>,
        /// Why the service could not be asked, if it could not be at the end.
        trouble: Option<anyhow::Error>,
    },
}

fn is_final(snapshot: &Value) -> bool {
    matches!(text(snapshot, "status"), "live" | "rejected" | "superseded")
}

/// Failures that pass: the network, and a service that is busy or down.
fn retryable(error: &anyhow::Error) -> bool {
    let status = error
        .downcast_ref::<xrpc::Refused>()
        .map(|e| e.status)
        .or_else(|| http_status(error));
    is_transport(error)
        || status.is_some_and(|status| matches!(status, 408 | 429 | 500 | 502..=599))
}

/// Ask until the answer is final or `pace.limit` has passed. `show` gets every answer, and the
/// latest one again with `true` while the service cannot be reached. An error is a refusal that
/// asking again would not change.
async fn follow<F>(
    pace: Pace,
    poll: impl Fn(Option<u64>) -> F,
    mut show: impl FnMut(Option<&Value>, bool),
) -> Result<Outcome>
where
    F: Future<Output = Result<Value>>,
{
    let deadline = Instant::now() + pace.limit;
    let mut last: Option<Value> = None;
    let mut trouble = None;
    let mut failures = 0;
    while Instant::now() < deadline {
        let asked = Instant::now();
        let after = last.as_ref().and_then(|answer| answer["revision"].as_u64());
        let error = match timeout_at(deadline.min(asked + pace.request), poll(after)).await {
            Ok(Ok(answer)) if is_final(&answer) => return Ok(Outcome::Settled(answer)),
            Ok(Ok(answer)) => {
                show(Some(&answer), false);
                last = Some(answer);
                trouble = None;
                failures = 0;
                sleep_until(deadline.min(asked + pace.gap)).await;
                continue;
            }
            Ok(Err(error)) if !retryable(&error) => return Err(error),
            Ok(Err(error)) => error,
            // Our own deadline cut a healthy request short.
            Err(_) if Instant::now() >= deadline => break,
            Err(_) => anyhow!("the service did not answer"),
        };
        show(last.as_ref(), true);
        trouble = Some(error);
        sleep_until(deadline.min(Instant::now() + pace.pause(failures))).await;
        failures += 1;
    }
    Ok(Outcome::Unconfirmed { last, trouble })
}

/// `ams1, sin1` or `ams1, sin1, iad1, fra1 +3 more`.
fn pending_servers(snapshot: &Value) -> String {
    let names: Vec<_> = items(snapshot, "pendingEdges")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let shown = names[..names.len().min(MAX_NAMED_SERVERS)].join(", ");
    match names.len().saturating_sub(MAX_NAMED_SERVERS) {
        0 => shown,
        more => format!("{shown} +{more} more"),
    }
}

fn file_count(snapshot: &Value) -> Option<(u64, u64)> {
    let total = snapshot["filesTotal"].as_u64().filter(|total| *total > 0)?;
    let done = snapshot["filesCompleted"].as_u64().unwrap_or(0);
    Some((done.min(total), total))
}

/// The rows a snapshot looks like. A status this version does not know leaves the first one active.
fn steps(snapshot: Option<&Value>, reconnecting: bool) -> Vec<Step> {
    let snapshot = snapshot.unwrap_or(&Value::Null);
    let active = match text(snapshot, "status") {
        "processing" => 1,
        "propagating" => 2,
        _ => 0,
    };
    let servers = pending_servers(snapshot);
    let detail = if reconnecting {
        "reconnecting to the service".to_owned()
    } else if active == 2 && !servers.is_empty() {
        format!("waiting for {servers}")
    } else {
        String::new()
    };
    [
        "Finding the deploy",
        "Copying files",
        "Reaching every server",
    ]
    .into_iter()
    .enumerate()
    .map(|(index, label)| {
        let state = match index.cmp(&active) {
            Ordering::Less => StepState::Done,
            Ordering::Equal => StepState::Active,
            Ordering::Greater => StepState::Pending,
        };
        let current = state == StepState::Active;
        Step {
            state,
            label: label.to_owned(),
            count: file_count(snapshot).filter(|_| current && index == 1),
            detail: if current {
                detail.clone()
            } else {
                String::new()
            },
        }
    })
    .collect()
}

/// `Ok` only for a deploy every server has.
pub fn verdict(snapshot: &Value) -> Result<()> {
    match text(snapshot, "status") {
        "live" => Ok(()),
        "superseded" => bail!("A newer deploy of this site replaced this one"),
        _ => match text(snapshot, "reason") {
            "" => bail!("The service rejected this deploy"),
            reason => bail!("The service rejected this deploy ({reason})"),
        },
    }
}

/// What is known when time runs out.
pub fn unconfirmed(last: Option<&Value>, trouble: Option<&anyhow::Error>) -> String {
    let known = match (trouble, last) {
        (Some(error), _) => format!("the service could not be reached ({error:#})"),
        (None, None) => "the service did not answer in time".to_owned(),
        (None, Some(snapshot)) => match (text(snapshot, "status"), file_count(snapshot)) {
            ("processing", Some((done, total))) => {
                format!("it is still copying files ({done}/{total})")
            }
            ("processing", None) => "it is still copying files".to_owned(),
            ("propagating", _) => match pending_servers(snapshot) {
                servers if servers.is_empty() => "it is still reaching every server".to_owned(),
                servers => format!("it is still waiting for {servers}"),
            },
            _ => "the service has not picked it up yet".to_owned(),
        },
    };
    format!("Not confirmed live: {known}. It may still go live.")
}

/// Follow `manifest` with live steps, and say so when it is live.
pub async fn until_settled(
    agent: &WispAgent,
    service: &str,
    manifest: &Written,
) -> Result<Outcome> {
    let Written { uri, cid } = manifest;
    let progress = wispplace_ui::steps(steps(None, false));
    let poll = |after: Option<u64>| async move {
        let mut query = json!({"uri": uri, "cid": cid});
        if let Some(after) = after {
            query["after"] = json!(after);
        }
        let answer = xrpc::call::<AwaitRecord>(agent, service, query).await?;
        // An answer about another version says nothing about this one.
        if text(&answer, "uri") != uri || text(&answer, "cid") != cid {
            bail!("the service answered about a different deploy");
        }
        Ok(answer)
    };
    let outcome = follow(PACE, poll, |snapshot, reconnecting| {
        progress.set(steps(snapshot, reconnecting));
    })
    .await
    .map_err(|error| xrpc::relogin(error, "Following the deploy"))?;
    if matches!(&outcome, Outcome::Settled(snapshot) if verdict(snapshot).is_ok()) {
        progress.succeed("Live on every server");
    }
    Ok(outcome)
}

pub async fn run(args: WaitArgs) -> Result<()> {
    let ManifestUri { uri, did } = args.uri;
    let manifest = Written { uri, cid: args.cid };
    let followed = async {
        let (agent, service, _) = xrpc::authenticate_for_xrpc(Some(&did), &args.xrpc).await?;
        until_settled(&agent, &service, &manifest).await
    };
    let outcome = match followed.await {
        Ok(outcome) => outcome,
        // Failing to sign in or to ask says nothing about the deploy.
        Err(error) => {
            wispplace_ui::warning(format!("Could not follow this deploy: {error:#}"));
            wispplace_ui::exit(EXIT_UNCONFIRMED)
        }
    };
    match outcome {
        Outcome::Settled(answer) => {
            if args.xrpc.json {
                xrpc::json(&answer)?;
            }
            verdict(&answer)
        }
        Outcome::Unconfirmed { last, trouble } => {
            if args.xrpc.json
                && let Some(answer) = &last
            {
                xrpc::json(answer)?;
            }
            wispplace_ui::warning(unconfirmed(last.as_ref(), trouble.as_ref()));
            wispplace_ui::exit(EXIT_UNCONFIRMED)
        }
    }
}

/// `value` as one POSIX shell word.
fn shell_word(value: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_@%+:,./-".contains(c);
    if !value.is_empty() && value.chars().all(plain) {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

/// The command that follows `manifest` from any directory. The URI names the account; `service`
/// and `db` are only there when the deploy was given them. It never holds a password.
pub fn command(manifest: &Written, service: Option<&str>, db: Option<&Path>) -> String {
    let db = db.map(|path| {
        std::path::absolute(path)
            .unwrap_or_else(|_| path.to_owned())
            .display()
            .to_string()
    });
    let options = [("--service", service), ("--db", db.as_deref())]
        .into_iter()
        .filter_map(|(flag, value)| Some([flag, value?]))
        .flatten();
    ["wispctl", "wait", &manifest.uri, &manifest.cid]
        .into_iter()
        .chain(options)
        .map(shell_word)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use jacquard::{client::AgentError, error::ClientError};
    use std::cell::{Cell, RefCell};

    const URI: &str = "at://did:plc:untyra7qun43gbecoft5cglc/place.wisp.fs/blog";
    const CID: &str = "bafyreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku";

    fn http_error(status: u16) -> anyhow::Error {
        let status = http::StatusCode::from_u16(status).unwrap();
        AgentError::from(ClientError::http(status, Default::default(), None)).into()
    }

    /// Fast enough for a test, in the same proportions.
    const FAST: Pace = Pace {
        limit: Duration::from_millis(400),
        request: Duration::from_millis(100),
        gap: Duration::from_millis(1),
        backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(4),
    };

    #[test]
    fn manifest_uris_name_a_public_site_by_did() {
        let parsed = parse_manifest_uri(URI).unwrap();
        assert_eq!(parsed.uri, URI);
        assert_eq!(parsed.did, "did:plc:untyra7qun43gbecoft5cglc");
        for bad in [
            "",
            "did:plc:untyra7qun43gbecoft5cglc",
            "at://alice.test/place.wisp.fs/blog",
            "at://did:plc:untyra7qun43gbecoft5cglc/place.wisp.fs",
            "at://did:plc:untyra7qun43gbecoft5cglc/place.wisp.fs/",
            "at://did:plc:untyra7qun43gbecoft5cglc/place.wisp.fs/blog/x",
            "at://did:plc:untyra7qun43gbecoft5cglc/place.wisp.fs/blog#x",
            "at://did:plc:untyra7qun43gbecoft5cglc/place.wisp.subfs/blog",
        ] {
            assert!(parse_manifest_uri(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_cid(CID).unwrap(), CID);
        for bad in ["", "bafy", "not a cid"] {
            assert!(parse_cid(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn follows_revisions_through_trouble_until_live() {
        let answers = RefCell::new(
            vec![
                Ok(json!({"status": "waiting", "revision": 0})),
                Err(http_error(429)),
                Ok(json!({"status": "processing", "revision": 8})),
                Err(http_error(503)),
                Ok(json!({"status": "live", "revision": 9})),
            ]
            .into_iter(),
        );
        let asked = RefCell::new(Vec::new());
        let mut shown = Vec::new();
        let outcome = follow(
            FAST,
            |after| {
                asked.borrow_mut().push(after);
                let answer = answers.borrow_mut().next().unwrap();
                async { answer }
            },
            |snapshot, reconnecting| {
                shown.push((text(snapshot.unwrap(), "status").to_owned(), reconnecting));
            },
        )
        .await
        .unwrap();
        assert!(matches!(outcome, Outcome::Settled(answer) if verdict(&answer).is_ok()));
        assert_eq!(
            asked.into_inner(),
            [None, Some(0), Some(0), Some(8), Some(8)]
        );
        let shown: Vec<_> = shown
            .iter()
            .map(|(status, r)| (status.as_str(), *r))
            .collect();
        assert_eq!(
            shown,
            [
                ("waiting", false),
                ("waiting", true),
                ("processing", false),
                ("processing", true),
            ]
        );
    }

    #[test]
    fn structured_service_errors_also_back_off() {
        let error = |status| {
            anyhow::Error::new(xrpc::Refused {
                status,
                message: "retry".into(),
            })
        };
        assert!(retryable(&error(429)));
        assert!(retryable(&error(503)));
        assert!(!retryable(&error(403)));
    }

    #[tokio::test]
    async fn refusals_end_the_wait_at_once() {
        for status in [401, 403, 404, 501] {
            let calls = Cell::new(0);
            let result = follow(
                FAST,
                |_| {
                    calls.set(calls.get() + 1);
                    async move { Err(http_error(status)) }
                },
                |_, _| {},
            )
            .await;
            assert_eq!(http_status(&result.unwrap_err()), Some(status));
            assert_eq!(calls.get(), 1);
        }
    }

    #[tokio::test]
    async fn running_out_of_time_is_unconfirmed() {
        let pace = Pace {
            limit: Duration::from_millis(40),
            ..FAST
        };
        let still = json!({"status": "propagating", "revision": 3, "pendingEdges": ["sin1"]});
        let outcome = follow(pace, |_| async { Ok(still.clone()) }, |_, _| {}).await;
        let Ok(Outcome::Unconfirmed {
            last,
            trouble: None,
        }) = outcome
        else {
            panic!("expected unconfirmed");
        };
        assert_eq!(last, Some(still));

        // A request held past the deadline is cut off, and is not the service's fault.
        let outcome = follow(pace, |_| std::future::pending(), |_, _| {}).await;
        assert!(matches!(
            outcome,
            Ok(Outcome::Unconfirmed {
                last: None,
                trouble: None
            })
        ));

        let outcome = follow(pace, |_| async { Err(http_error(503)) }, |_, _| {}).await;
        let Ok(Outcome::Unconfirmed { trouble, .. }) = outcome else {
            panic!("expected unconfirmed");
        };
        assert_eq!(trouble.as_ref().and_then(http_status), Some(503));
    }

    #[test]
    fn backoff_doubles_to_its_cap_with_jitter() {
        for (failures, full) in [
            (0, 1_000),
            (1, 2_000),
            (3, 8_000),
            (4, 10_000),
            (90, 10_000),
        ] {
            let pause = PACE.pause(failures).as_millis();
            assert!((full / 2..=full).contains(&pause), "{failures}: {pause}");
        }
    }

    #[test]
    fn steps_follow_the_status() {
        let states = |snapshot: Option<&Value>| {
            steps(snapshot, false)
                .iter()
                .map(|step| step.state)
                .collect::<Vec<_>>()
        };
        use StepState::{Active, Done, Pending};
        assert_eq!(states(None), [Active, Pending, Pending]);
        assert_eq!(
            states(Some(&json!({"status": "later-invention"}))),
            [Active, Pending, Pending]
        );

        let processing = json!({"status": "processing", "filesCompleted": 47, "filesTotal": 120});
        assert_eq!(states(Some(&processing)), [Done, Active, Pending]);
        assert_eq!(steps(Some(&processing), false)[1].count, Some((47, 120)));
        assert_eq!(
            steps(Some(&processing), true)[1].detail,
            "reconnecting to the service"
        );

        let propagating = json!({
            "status": "propagating",
            "filesCompleted": 120,
            "filesTotal": 120,
            "pendingEdges": ["a", "b", "c", "d", "e", "f"],
        });
        assert_eq!(states(Some(&propagating)), [Done, Done, Active]);
        let last = &steps(Some(&propagating), false)[2];
        assert_eq!(last.count, None);
        assert_eq!(last.detail, "waiting for a, b, c, d +2 more");
    }

    #[test]
    fn only_live_is_success() {
        let judge = |snapshot: Value| verdict(&snapshot).map_err(|error| error.to_string());
        assert_eq!(judge(json!({"status": "live"})), Ok(()));
        assert_eq!(
            judge(json!({"status": "rejected", "reason": "siteTooLarge"})),
            Err("The service rejected this deploy (siteTooLarge)".into())
        );
        for status in ["rejected", "superseded", "propagating", ""] {
            assert!(judge(json!({"status": status})).is_err(), "{status}");
        }
    }

    #[test]
    fn unconfirmed_says_what_is_known() {
        let processing = json!({"status": "processing", "filesCompleted": 1, "filesTotal": 3});
        assert_eq!(
            unconfirmed(Some(&processing), None),
            "Not confirmed live: it is still copying files (1/3). It may still go live."
        );
        assert!(
            unconfirmed(Some(&processing), Some(&anyhow!("HTTP 503")))
                .contains("could not be reached (HTTP 503)")
        );
        assert!(unconfirmed(None, None).contains("did not answer"));
    }

    #[test]
    fn printed_commands_parse_back_to_the_same_deploy() {
        use clap::Parser as _;
        let manifest = Written {
            uri: URI.into(),
            cid: CID.into(),
        };
        assert_eq!(
            command(&manifest, None, None),
            format!("wispctl wait {URI} {CID}")
        );

        let service = "did:web:localhost%3A8000";
        let line = command(
            &manifest,
            Some(service),
            Some(Path::new("/tmp/state.sqlite")),
        );
        let cli = crate::cli::Cli::try_parse_from(line.split(' ')).unwrap();
        let Some(crate::cli::Command::Wait(args)) = cli.command else {
            panic!("expected wait");
        };
        assert_eq!(args.uri.uri, URI);
        assert_eq!(args.cid, CID);
        assert_eq!(args.xrpc.service.as_deref(), Some(service));
        assert_eq!(
            args.xrpc.db.db.as_deref(),
            Some(Path::new("/tmp/state.sqlite"))
        );
    }

    #[test]
    fn shell_words_cannot_escape_their_quotes() {
        assert_eq!(
            shell_word("did:web:localhost%3A8000"),
            "did:web:localhost%3A8000"
        );
        assert_eq!(shell_word(""), "''");
        assert_eq!(shell_word("did:x:$(id);`id`"), "'did:x:$(id);`id`'");
        assert_eq!(shell_word("a'b c"), r"'a'\''b c'");
    }
}

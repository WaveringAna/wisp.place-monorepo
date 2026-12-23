//! Runs the real worker, supervisor and watchdog processes against each other.
//!
//! Needs a disposable `FIREHOSE_TEST_DATABASE_URL` and `FIREHOSE_TEST_REDIS_URL`; skipped otherwise.

mod support;

use std::{os::unix::process::ExitStatusExt, process::Stdio, time::Duration};

use redis::AsyncCommands;
use serde_json::Value;
use support::{Backends, DEADLINE, FakeRelay, SUPERVISOR, Service, exited};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::{sleep, timeout},
};

/// A supervisor whose worker is an idle process, with this test holding the worker's pipes.
struct Supervised {
    worker: Child,
    supervisor: Child,
    stdin: Option<ChildStdin>,
    states: Lines<BufReader<ChildStdout>>,
}

impl Supervised {
    async fn start(backends: &Backends) -> Self {
        let worker = Command::new("sleep")
            .arg("600")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = worker.id().unwrap();
        let mut supervisor = backends
            .configure(&mut Command::new(SUPERVISOR))
            .arg(format!("--parent-pid={pid}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = supervisor.stdin.take().unwrap();
        let hello = format!("{{\"version\":1,\"type\":\"hello\",\"parentPid\":{pid}}}\n");
        stdin.write_all(hello.as_bytes()).await.unwrap();
        Self {
            worker,
            states: BufReader::new(supervisor.stdout.take().unwrap()).lines(),
            supervisor,
            stdin: Some(stdin),
        }
    }

    /// Reads states until `expected` and returns that message.
    async fn reach(&mut self, expected: &str) -> Value {
        let states = &mut self.states;
        timeout(DEADLINE, async {
            loop {
                let line = states.next_line().await.unwrap().expect("state");
                let state: Value = serde_json::from_str(&line).unwrap();
                if state["state"] == expected {
                    return state;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("supervisor never became {expected}"))
    }

    async fn release(&mut self) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin
            .write_all(b"{\"version\":1,\"type\":\"release\"}\n")
            .await
            .unwrap();
    }

    async fn worker_is_killed(&mut self) {
        let status = exited(&mut self.worker).await;
        assert_eq!(status.signal(), Some(9));
    }
}

#[tokio::test]
async fn authority_moves_to_a_standby_only_after_an_orderly_release() {
    let Some(backends) = Backends::from_env() else {
        return;
    };
    let mut leader = Supervised::start(&backends).await;
    let first = leader.reach("acquired").await["epoch"].as_u64().unwrap();
    let mut standby = Supervised::start(&backends).await;
    standby.reach("standby").await;
    sleep(Duration::from_millis(500)).await;
    assert!(standby.worker.try_wait().unwrap().is_none());

    leader.release().await;
    leader.reach("releasing").await;
    leader.reach("released").await;
    assert_eq!(exited(&mut leader.supervisor).await.code(), Some(0));
    let second = standby.reach("acquired").await["epoch"].as_u64().unwrap();
    assert!(second > first);
    // The released watchdog left its worker alone.
    sleep(Duration::from_millis(200)).await;
    assert!(leader.worker.try_wait().unwrap().is_none());

    // A standby or leader also releases on request without harm.
    standby.release().await;
    standby.reach("released").await;
    assert_eq!(backends.lease_holder().await, None);
}

#[tokio::test]
async fn losing_the_worker_pipe_kills_the_worker_and_frees_the_authority() {
    let Some(backends) = Backends::from_env() else {
        return;
    };
    let mut leader = Supervised::start(&backends).await;
    leader.reach("acquired").await;
    leader.stdin = None;
    leader.reach("fatal").await;
    leader.worker_is_killed().await;
    assert_eq!(exited(&mut leader.supervisor).await.code(), Some(1));
    assert_eq!(backends.lease_holder().await, None);
}

#[tokio::test]
async fn a_stolen_lease_kills_the_worker_and_leaves_the_thief_alone() {
    let Some(backends) = Backends::from_env() else {
        return;
    };
    let mut leader = Supervised::start(&backends).await;
    leader.reach("acquired").await;
    let key = backends.lease_key();
    let () = backends
        .redis()
        .await
        .set_ex(&key, "thief", 60)
        .await
        .unwrap();
    assert_eq!(leader.reach("fatal").await["reason"], "Redis lease lost");
    leader.worker_is_killed().await;
    exited(&mut leader.supervisor).await;
    assert_eq!(backends.lease_holder().await.as_deref(), Some("thief"));
    let () = backends.redis().await.del(&key).await.unwrap();
}

#[tokio::test]
async fn the_watchdog_kills_the_worker_when_the_supervisor_dies() {
    let Some(backends) = Backends::from_env() else {
        return;
    };
    let mut leader = Supervised::start(&backends).await;
    leader.reach("acquired").await;
    leader.supervisor.kill().await.unwrap();
    leader.worker_is_killed().await;
}

#[tokio::test]
async fn an_unusable_supervisor_configuration_kills_the_waiting_worker() {
    let mut worker = Command::new("sleep")
        .arg("600")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut supervisor = Command::new(SUPERVISOR)
        .env_clear()
        .arg(format!("--parent-pid={}", worker.id().unwrap()))
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    assert_eq!(exited(&mut supervisor).await.code(), Some(1));
    assert_eq!(exited(&mut worker).await.signal(), Some(9));
}

async fn stored_cursor(backends: &Backends, relay: u16) -> Option<u64> {
    let fingerprint = wisp_relay::relay_fingerprint(&format!("ws://127.0.0.1:{relay}"));
    let key = format!("wisp:firehose-cursor:{fingerprint}");
    backends.redis().await.get(key).await.unwrap()
}

#[tokio::test]
async fn supervised_workers_hand_over_and_resume_from_the_final_checkpoint() {
    let Some(backends) = Backends::from_env() else {
        return;
    };
    wisp_runtime::init();
    let relay = FakeRelay::default();
    let cursors = relay.cursors.clone();
    let port = relay.serve().await;
    let supervised = [("LEADER_ELECTION", "true")];

    let mut leader = Service::start(&backends, port, &[], &supervised);
    let (status, health) = leader.health(|health| health["ready"] == true).await;
    assert_eq!(status, 200);
    assert_eq!(health["leadership"]["state"], "acquired");
    assert!(health["leadership"]["epoch"].is_u64());
    assert_eq!(health["lifecycle"], "running");

    let mut standby = Service::start(&backends, port, &[], &supervised);
    let (status, health) = standby.health(|h| h["readiness"] == "standby").await;
    assert_eq!((status, &health["ready"]), (200, &Value::Bool(false)));
    assert_eq!(health["revalidation"]["enabled"], false);
    assert_eq!(cursors.lock().unwrap().len(), 1);

    assert_eq!(leader.terminate().await.code(), Some(0));
    let checkpoint = stored_cursor(&backends, port).await.unwrap();
    assert!(checkpoint > 1000);
    standby.health(|health| health["ready"] == true).await;
    // The first relay connection started live, the second from the handed-over cursor.
    assert_eq!(
        *cursors.lock().unwrap(),
        [None, Some(checkpoint.to_string())]
    );

    // A killed worker frees the authority through its supervisor.
    standby.process.kill().await.unwrap();
    let mut successor = Service::start(&backends, port, &[], &supervised);
    successor.health(|health| health["ready"] == true).await;
    assert_eq!(successor.terminate().await.code(), Some(0));
    assert_eq!(backends.lease_holder().await, None);
}

#[tokio::test]
async fn an_in_process_leader_checkpoints_and_releases_its_lease() {
    let Some(backends) = Backends::from_env() else {
        return;
    };
    wisp_runtime::init();
    let port = FakeRelay::default().serve().await;
    let mut service = Service::start(
        &backends,
        port,
        &[],
        &[
            ("LEADER_ELECTION", "true"),
            ("LEADERSHIP_SUPERVISOR_ENABLED", "false"),
        ],
    );
    let (_, health) = service.health(|health| health["ready"] == true).await;
    let instance: String = health["leader"]["instanceId"].as_str().unwrap().into();
    let holder: Option<String> = backends
        .redis()
        .await
        .get("wisp:firehose-leader")
        .await
        .unwrap();
    assert_eq!(holder, Some(instance));

    assert_eq!(service.terminate().await.code(), Some(0));
    assert!(stored_cursor(&backends, port).await.is_some());
    let holder: Option<String> = backends
        .redis()
        .await
        .get("wisp:firehose-leader")
        .await
        .unwrap();
    assert_eq!(holder, None);
}

#[tokio::test]
async fn an_unreachable_redis_keeps_a_healthy_standby() {
    let Some(mut backends) = Backends::from_env() else {
        return;
    };
    wisp_runtime::init();
    backends.redis_url = "redis://127.0.0.1:1".into();
    let relay = FakeRelay::default();
    let cursors = relay.cursors.clone();
    let port = relay.serve().await;
    let mut service = Service::start(&backends, port, &[], &[("LEADER_ELECTION", "true")]);
    let (status, _) = service.health(|h| h["readiness"] == "standby").await;
    assert_eq!(status, 200);
    assert!(cursors.lock().unwrap().is_empty());
    assert_eq!(service.terminate().await.code(), Some(0));
}

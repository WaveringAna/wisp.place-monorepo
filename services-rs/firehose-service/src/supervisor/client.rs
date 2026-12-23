//! The worker's view of its supervisor. It never owns or renews the authority itself.

use std::{process::Stdio, sync::Arc};

use anyhow::{Context, Result, anyhow, bail};
use tokio::{
    io::AsyncWriteExt,
    process::{ChildStdin, Command},
    sync::{Mutex, watch},
};

use crate::ipc::{Frame, FrameReader, SupervisorCommand, SupervisorState, SupervisorStatus};

const DEFAULT_EXECUTABLE: &str = "/usr/local/bin/firehose-supervisor";

#[derive(Clone, Debug, Default)]
struct Link {
    status: Option<SupervisorStatus>,
    /// Why the supervisor can no longer be trusted. Terminal.
    failure: Option<Arc<str>>,
}

impl Link {
    fn state(&self) -> Option<SupervisorState> {
        self.status.as_ref().map(|status| status.state)
    }
}

pub struct SupervisorClient {
    stdin: Mutex<ChildStdin>,
    link: watch::Receiver<Link>,
}

impl SupervisorClient {
    /// Starts the supervisor for this process.
    pub async fn start(executable: Option<&str>) -> Result<Self> {
        let parent_pid = std::process::id();
        let mut child = Command::new(executable.unwrap_or(DEFAULT_EXECUTABLE))
            .arg(format!("--parent-pid={parent_pid}"))
            .env("SUPERVISOR_PARENT_PID", parent_pid.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("Failed to start leadership supervisor")?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let mut statuses = FrameReader::new(child.stdout.take().expect("stdout is piped"));
        send(&mut stdin, &SupervisorCommand::hello(parent_pid)).await?;

        let (sender, link) = watch::channel(Link::default());
        tokio::spawn(async move {
            loop {
                let failure = match statuses.next::<SupervisorStatus>().await {
                    Ok(Some(status)) => {
                        let failure = (status.state == SupervisorState::Fatal).then(|| {
                            status
                                .reason
                                .clone()
                                .unwrap_or_else(|| "Leadership supervisor failed".into())
                        });
                        sender.send_modify(|link| link.status = Some(status));
                        failure
                    }
                    Ok(None) => Some("Leadership supervisor exited unexpectedly".into()),
                    Err(_) => Some("Leadership supervisor sent malformed state".into()),
                };
                let released = sender.borrow().state() == Some(SupervisorState::Released);
                if released {
                    break;
                }
                if let Some(failure) = failure {
                    sender.send_modify(|link| link.failure = Some(failure.into()));
                    break;
                }
            }
            let _ = child.wait().await;
        });
        Ok(Self {
            stdin: Mutex::new(stdin),
            link,
        })
    }

    pub fn status(&self) -> Option<SupervisorStatus> {
        self.link.borrow().status.clone()
    }

    pub async fn wait_for_acquired(&self) -> Result<SupervisorStatus> {
        self.wait_for(SupervisorState::Acquired).await
    }

    /// Resolves with the reason once the supervisor failed; never after an orderly release.
    pub async fn failed(&self) -> anyhow::Error {
        let mut link = self.link.clone();
        let failed = link.wait_for(|link| link.failure.is_some()).await;
        let error = failed.ok().map(|link| failure(&link));
        match error {
            Some(error) => error,
            None => std::future::pending().await,
        }
    }

    /// Hands the authority back. Call only after all firehose and cursor activity stopped.
    pub async fn release(&self) -> Result<()> {
        send(&mut *self.stdin.lock().await, &SupervisorCommand::release()).await?;
        self.wait_for(SupervisorState::Released).await.map(drop)
    }

    async fn wait_for(&self, state: SupervisorState) -> Result<SupervisorStatus> {
        let mut link = self.link.clone();
        let reached = link
            .wait_for(|link| link.state() == Some(state) || link.failure.is_some())
            .await
            .context("Leadership supervisor is gone")?;
        match &reached.status {
            Some(status) if status.state == state => Ok(status.clone()),
            _ => bail!(failure(&reached)),
        }
    }
}

fn failure(link: &Link) -> anyhow::Error {
    anyhow!(
        link.failure
            .as_deref()
            .unwrap_or("Leadership supervisor failed")
            .to_owned()
    )
}

async fn send(stdin: &mut ChildStdin, command: &SupervisorCommand) -> Result<()> {
    stdin
        .write_all(command.encode().as_bytes())
        .await
        .context("Leadership supervisor command pipe failed")
}

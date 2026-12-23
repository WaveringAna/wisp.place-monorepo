//! The watchdog kills the worker when its supervisor disappears.
//!
//! It holds one end of a pipe to the supervisor. End of file without an explicit release means the
//! supervisor died, so nothing is left to fence the worker before the locks expire.

use std::{process::Stdio, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use tokio::{
    io::{AsyncRead, AsyncWriteExt},
    process::{ChildStdin, Command},
    signal::unix::{SignalKind, signal},
    sync::oneshot,
    time::timeout,
};
use wisp_runtime::Env;

use crate::ipc::{
    Frame, FrameOutput, FrameReader, WatchdogCommand, WatchdogState, WatchdogStatus, kill_worker,
    pid_option,
};

const DEFAULT_EXECUTABLE: &str = "/usr/local/bin/firehose-watchdog";

/// Runs the watchdog process and returns its exit code. Every end except an explicit release kills the worker.
pub async fn watchdog_main(env: &Env, args: &[String]) -> i32 {
    let worker_pid = pid_option(args, "--worker-pid", None);
    let supervisor_pid = pid_option(
        args,
        "--supervisor-pid",
        env.get("WATCHDOG_SUPERVISOR_PID").cloned(),
    );
    let released = match (worker_pid, supervisor_pid) {
        (Some(_), Some(supervisor_pid)) => watch(supervisor_pid).await,
        _ => Err(anyhow::anyhow!("Watchdog PIDs are missing")),
    };
    if released.is_ok() {
        return 0;
    }
    if let Some(worker_pid) = worker_pid {
        // A worker that cannot be killed is still unsafe; the nonzero exit reports it.
        let _ = kill_worker(worker_pid);
    }
    1
}

async fn watch(supervisor_pid: u32) -> Result<()> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let output = FrameOutput::stdout()?;
    tokio::select! {
        result = serve(supervisor_pid, tokio::io::stdin(), |state| {
            output.send(&WatchdogStatus::new(state))
        }) => result,
        _ = terminate.recv() => bail!("Watchdog received SIGTERM"),
        _ = interrupt.recv() => bail!("Watchdog received SIGINT"),
    }
}

/// Returns `Ok` only after the supervisor that greeted this watchdog released it.
async fn serve(
    supervisor_pid: u32,
    input: impl AsyncRead + Unpin,
    send: impl Fn(WatchdogState) -> Result<()>,
) -> Result<()> {
    let mut commands = FrameReader::new(input);
    let mut greeted = false;
    while let Some(command) = commands.next().await? {
        match command {
            WatchdogCommand::Hello {
                supervisor_pid: pid,
                ..
            } => {
                ensure!(pid == supervisor_pid, "Supervisor PID changed");
                greeted = true;
                send(WatchdogState::Ready)?;
            }
            WatchdogCommand::Release { .. } => {
                ensure!(greeted, "Watchdog release arrived before handshake");
                return send(WatchdogState::Released);
            }
        }
    }
    bail!("Supervisor pipe closed")
}

/// The supervisor's side of its watchdog process.
pub struct WatchdogProcess {
    stdin: ChildStdin,
    released: oneshot::Receiver<()>,
    command_timeout: Duration,
}

impl WatchdogProcess {
    /// Starts a watchdog and waits until it guards the worker. `on_failure` runs if it is lost
    /// before being released.
    pub async fn start(
        executable: Option<&str>,
        worker_pid: u32,
        command_timeout: Duration,
        on_failure: impl FnOnce() + Send + 'static,
    ) -> Result<Self> {
        let supervisor_pid = std::process::id();
        let mut child = Command::new(executable.unwrap_or(DEFAULT_EXECUTABLE))
            .arg(format!("--worker-pid={worker_pid}"))
            .arg(format!("--supervisor-pid={supervisor_pid}"))
            .env("WATCHDOG_SUPERVISOR_PID", supervisor_pid.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("Failed to start watchdog")?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let mut statuses = FrameReader::new(child.stdout.take().expect("stdout is piped"));

        let ready = async {
            write_command(&mut stdin, &WatchdogCommand::hello(supervisor_pid)).await?;
            match statuses.next::<WatchdogStatus>().await? {
                Some(status) if status.state == WatchdogState::Ready => Ok(()),
                _ => bail!("Watchdog did not become ready"),
            }
        };
        timeout(command_timeout, ready)
            .await
            .context("Watchdog start timed out")??;

        let (released_sender, released) = oneshot::channel();
        tokio::spawn(async move {
            match statuses.next::<WatchdogStatus>().await {
                Ok(Some(status)) if status.state == WatchdogState::Released => {
                    let _ = released_sender.send(());
                }
                _ => on_failure(),
            }
            let _ = child.wait().await;
        });
        Ok(Self {
            stdin,
            released,
            command_timeout,
        })
    }

    /// Ends the watchdog without harming the worker.
    pub async fn stop(mut self) -> Result<()> {
        let release = async {
            write_command(&mut self.stdin, &WatchdogCommand::release()).await?;
            self.released
                .await
                .context("Watchdog exited before its release")
        };
        timeout(self.command_timeout, release)
            .await
            .context("Watchdog release timed out")?
    }
}

async fn write_command(stdin: &mut ChildStdin, command: &WatchdogCommand) -> Result<()> {
    stdin
        .write_all(command.encode().as_bytes())
        .await
        .context("Watchdog command pipe failed")
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    async fn run(commands: &[WatchdogCommand]) -> (Result<()>, Vec<WatchdogState>) {
        let input: String = commands.iter().map(Frame::encode).collect();
        let states = RefCell::new(Vec::new());
        let result = serve(7, input.as_bytes(), |state| {
            states.borrow_mut().push(state);
            Ok(())
        })
        .await;
        (result, states.into_inner())
    }

    #[tokio::test]
    async fn only_a_greeted_release_spares_the_worker() {
        let (result, states) = run(&[WatchdogCommand::hello(7), WatchdogCommand::release()]).await;
        assert!(result.is_ok());
        assert_eq!(states, [WatchdogState::Ready, WatchdogState::Released]);

        for commands in [
            &[][..],
            &[WatchdogCommand::hello(7)],
            &[WatchdogCommand::release()],
            &[WatchdogCommand::hello(8), WatchdogCommand::release()],
        ] {
            assert!(run(commands).await.0.is_err(), "{commands:?}");
        }
    }
}

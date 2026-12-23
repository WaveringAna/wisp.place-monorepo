//! Newline-delimited JSON between the worker, its leadership supervisor and the watchdog.
//!
//! The frames are the versioned protocol of the TypeScript processes, so mixed deployments work.

use std::io;

use anyhow::{Context, Result, bail, ensure};
use rustix::{
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    process::{Pid, Signal, kill_process},
    stdio::stdout,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt};

const VERSION: u8 = 1;
const MAX_BUFFER: usize = 64 * 1024;
const MAX_LINE: usize = 4096;
const MAX_REASON: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SupervisorState {
    Standby,
    Acquired,
    Releasing,
    Released,
    Fatal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatusType {
    #[serde(rename = "state")]
    Supervisor,
}

/// Supervisor to worker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorStatus {
    version: u8,
    r#type: StatusType,
    pub state: SupervisorState,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Worker to supervisor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SupervisorCommand {
    Hello {
        version: u8,
        #[serde(rename = "parentPid")]
        parent_pid: u32,
    },
    Release {
        version: u8,
    },
}

/// Supervisor to watchdog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum WatchdogCommand {
    Hello {
        version: u8,
        #[serde(rename = "supervisorPid")]
        supervisor_pid: u32,
    },
    Release {
        version: u8,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WatchdogState {
    Ready,
    Released,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WatchdogStatusType {
    #[serde(rename = "watchdog-state")]
    Watchdog,
}

/// Watchdog to supervisor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchdogStatus {
    version: u8,
    r#type: WatchdogStatusType,
    pub state: WatchdogState,
    pub pid: u32,
}

/// A protocol message which knows its own validity rules.
pub trait Frame: Serialize + DeserializeOwned {
    fn is_valid(&self) -> bool;

    fn encode(&self) -> String {
        let mut line = serde_json::to_string(self).expect("protocol frames always serialize");
        line.push('\n');
        line
    }

    fn decode(line: &str) -> Result<Self> {
        ensure!(line.len() <= MAX_LINE, "IPC frame is too large");
        // serde_json quotes the offending input, which is not ours to log.
        let frame: Self = serde_json::from_str(line)
            .ok()
            .context("IPC frame is malformed")?;
        ensure!(frame.is_valid(), "IPC frame is invalid");
        Ok(frame)
    }
}

impl SupervisorStatus {
    pub fn new(state: SupervisorState, epoch: Option<u64>, reason: Option<String>) -> Self {
        Self {
            version: VERSION,
            r#type: StatusType::Supervisor,
            state,
            pid: std::process::id(),
            epoch,
            reason,
        }
    }
}

impl Frame for SupervisorStatus {
    fn is_valid(&self) -> bool {
        self.version == VERSION
            && self.pid > 0
            && self.epoch != Some(0)
            && self
                .reason
                .as_ref()
                .is_none_or(|reason| reason.len() <= MAX_REASON)
            && (self.state != SupervisorState::Acquired || self.epoch.is_some())
    }
}

impl SupervisorCommand {
    pub fn hello(parent_pid: u32) -> Self {
        Self::Hello {
            version: VERSION,
            parent_pid,
        }
    }

    pub fn release() -> Self {
        Self::Release { version: VERSION }
    }
}

impl Frame for SupervisorCommand {
    fn is_valid(&self) -> bool {
        match self {
            Self::Hello {
                version,
                parent_pid,
            } => *version == VERSION && *parent_pid > 0,
            Self::Release { version } => *version == VERSION,
        }
    }
}

impl WatchdogCommand {
    pub fn hello(supervisor_pid: u32) -> Self {
        Self::Hello {
            version: VERSION,
            supervisor_pid,
        }
    }

    pub fn release() -> Self {
        Self::Release { version: VERSION }
    }
}

impl Frame for WatchdogCommand {
    fn is_valid(&self) -> bool {
        match self {
            Self::Hello {
                version,
                supervisor_pid,
            } => *version == VERSION && *supervisor_pid > 0,
            Self::Release { version } => *version == VERSION,
        }
    }
}

impl WatchdogStatus {
    pub fn new(state: WatchdogState) -> Self {
        Self {
            version: VERSION,
            r#type: WatchdogStatusType::Watchdog,
            state,
            pid: std::process::id(),
        }
    }
}

impl Frame for WatchdogStatus {
    fn is_valid(&self) -> bool {
        self.version == VERSION && self.pid > 0
    }
}

/// Reads frames from a peer without letting it grow the buffer without bound.
pub struct FrameReader<R> {
    reader: R,
    buffer: Vec<u8>,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            buffer: Vec::new(),
        }
    }

    /// The next frame, or `None` once the peer closed its end. Cancel safe.
    pub async fn next<F: Frame>(&mut self) -> Result<Option<F>> {
        loop {
            if let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                let line = std::str::from_utf8(&line).context("IPC frame is malformed")?;
                return F::decode(line.trim()).map(Some);
            }
            if self.buffer.len() > MAX_BUFFER {
                bail!("IPC buffer exceeded limit");
            }
            if self
                .reader
                .read_buf(&mut self.buffer)
                .await
                .context("IPC pipe failed")?
                == 0
            {
                return Ok(None);
            }
        }
    }
}

/// This process's stdout as a frame pipe that never blocks on a stalled reader.
pub struct FrameOutput(());

impl FrameOutput {
    pub fn stdout() -> io::Result<Self> {
        let flags = fcntl_getfl(stdout())?;
        fcntl_setfl(stdout(), flags | OFlags::NONBLOCK)?;
        Ok(Self(()))
    }

    pub fn send(&self, frame: &impl Frame) -> Result<()> {
        let line = frame.encode();
        let written = rustix::io::write(stdout(), line.as_bytes()).context("IPC pipe failed")?;
        ensure!(written == line.len(), "IPC pipe backpressure");
        Ok(())
    }
}

/// Kills a worker outright. One that already exited needs no killing.
pub fn kill_worker(pid: u32) -> io::Result<()> {
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    match kill_process(pid, Signal::KILL) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Parses a `--name=pid` argument, falling back to an environment variable.
pub fn pid_option(args: &[String], flag: &str, variable: Option<String>) -> Option<u32> {
    let argument = args
        .iter()
        .find_map(|arg| arg.strip_prefix(flag)?.strip_prefix('='))
        .map(str::to_owned);
    let pid = crate::config::parse_integer(&argument.or(variable)?)?;
    u32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 0 && *pid != std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_keep_the_typescript_wire_format() {
        let mut status = SupervisorStatus::new(SupervisorState::Acquired, Some(7), None);
        status.pid = 42;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&status.encode()).unwrap(),
            serde_json::json!({ "version": 1, "type": "state", "state": "acquired", "pid": 42, "epoch": 7 })
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&SupervisorCommand::hello(9).encode())
                .unwrap(),
            serde_json::json!({ "version": 1, "type": "hello", "parentPid": 9 })
        );
        assert_eq!(
            WatchdogCommand::decode(r#"{"version":1,"type":"hello","supervisorPid":5}"#).unwrap(),
            WatchdogCommand::hello(5)
        );
        assert_eq!(
            WatchdogStatus::decode(
                r#"{"version":1,"type":"watchdog-state","state":"ready","pid":3}"#
            )
            .unwrap()
            .state,
            WatchdogState::Ready
        );
    }

    #[test]
    fn rejects_frames_outside_the_protocol() {
        for line in [
            "",
            "[]",
            "null",
            r#"{"version":2,"type":"release"}"#,
            r#"{"version":1,"type":"kill"}"#,
            r#"{"version":1,"type":"hello"}"#,
            r#"{"version":1,"type":"hello","parentPid":0}"#,
            r#"{"version":1,"type":"hello","parentPid":1.5}"#,
        ] {
            assert!(SupervisorCommand::decode(line).is_err(), "{line}");
        }
        for line in [
            r#"{"version":1,"type":"state","state":"acquired","pid":1}"#.to_owned(),
            r#"{"version":1,"type":"state","state":"standby","pid":0}"#.to_owned(),
            r#"{"version":1,"type":"state","state":"standby","pid":1,"epoch":0}"#.to_owned(),
            r#"{"version":1,"type":"other","state":"standby","pid":1}"#.to_owned(),
            format!(
                r#"{{"version":1,"type":"state","state":"fatal","pid":1,"reason":"{}"}}"#,
                "x".repeat(513)
            ),
            " ".repeat(MAX_LINE + 1),
        ] {
            assert!(SupervisorStatus::decode(&line).is_err(), "{line}");
        }
    }

    #[tokio::test]
    async fn reads_frames_across_chunks_and_bounds_an_endless_line() {
        let input = SupervisorCommand::hello(9).encode() + &SupervisorCommand::release().encode();
        let (first, second) = input.split_at(10);
        let mut reader = FrameReader::new(first.as_bytes().chain(second.as_bytes()));
        assert_eq!(
            reader.next().await.unwrap(),
            Some(SupervisorCommand::hello(9))
        );
        assert_eq!(
            reader.next().await.unwrap(),
            Some(SupervisorCommand::release())
        );
        assert_eq!(reader.next::<SupervisorCommand>().await.unwrap(), None);

        let endless = vec![b'x'; MAX_BUFFER * 2];
        let mut reader = FrameReader::new(endless.as_slice());
        assert!(reader.next::<SupervisorCommand>().await.is_err());
    }

    #[test]
    fn pid_options_prefer_the_argument_and_exclude_this_process() {
        let args = |value: &str| vec!["bin".to_owned(), format!("--worker-pid={value}")];
        let parse = |value: &str| pid_option(&args(value), "--worker-pid", None);
        assert_eq!(parse("12"), Some(12));
        for invalid in ["", "0", "-1", "1x", "99999999999"] {
            assert_eq!(parse(invalid), None, "{invalid}");
        }
        assert_eq!(parse(&std::process::id().to_string()), None);
        assert_eq!(pid_option(&[], "--worker-pid", Some("12".into())), Some(12));
    }
}

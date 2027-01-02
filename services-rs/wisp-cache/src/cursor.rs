//! The replay cursor: the last invalidation this edge has fully applied, kept across restarts.

use std::path::{Component, Path, PathBuf};

use anyhow::Context;
use tokio::sync::{Mutex, watch};
use wisp_runtime::Env;

use crate::env::non_empty;
use crate::message::StreamId;

const DEFAULT_CACHE_DIR: &str = "./cache/sites";

pub(crate) fn path_from_env(env: &Env) -> PathBuf {
    match non_empty(env, "WISP_CACHE_INVALIDATION_CURSOR_FILE") {
        Some(path) => path.into(),
        None => state_path(env, "cache-invalidation.lastid"),
    }
}

/// Where a file that describes the disk cache is kept: beside it, so they are lost together.
pub fn state_path(env: &Env, name: &str) -> PathBuf {
    let cache_dir = Path::new(non_empty(env, "CACHE_DIR").unwrap_or(DEFAULT_CACHE_DIR));
    // Resolved by name, not by following links: next to the cache directory as it is configured.
    let mut path = PathBuf::new();
    for part in cache_dir.components() {
        match part {
            Component::ParentDir if path.file_name().is_some() => {
                path.pop();
            }
            Component::CurDir => {}
            part => path.push(part),
        }
    }
    path.pop();
    path.join(name)
}

/// Writes are atomic and coalesced: only the newest cursor matters.
pub(crate) struct Cursor {
    path: PathBuf,
    position: watch::Sender<Position>,
    /// Held while writing, so an older cursor can never land after a newer one.
    writing: Mutex<()>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Position {
    pub last: StreamId,
    /// Whether `last` was really reached, rather than being the start of the stream. Only a reached cursor
    /// can prove that entries after it were trimmed.
    pub established: bool,
}

impl Cursor {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            position: watch::Sender::new(Position::default()),
            writing: Mutex::new(()),
        }
    }

    pub fn position(&self) -> Position {
        *self.position.borrow()
    }

    pub async fn load(&self) {
        let stored = match tokio::fs::read_to_string(&self.path).await {
            Ok(stored) => stored,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::error!(
                    target: "cache-invalidation",
                    errorKind = %error.kind(),
                    "[CacheInvalidation] Cursor load failed"
                );
                return;
            }
        };
        let Ok(last) = stored.parse() else {
            tracing::warn!(
                target: "cache-invalidation",
                "[CacheInvalidation] Invalid cursor file ignored"
            );
            return;
        };
        self.position.send_replace(Position {
            last,
            established: true,
        });
        tracing::info!(
            target: "cache-invalidation",
            streamId = %last,
            "[CacheInvalidation] Replay cursor loaded"
        );
    }

    /// Move forward to `id`; [`Self::persist_changes`] writes it soon after.
    pub fn advance(&self, id: StreamId) {
        self.position.send_if_modified(|position| {
            let newer = id > position.last;
            if newer {
                *position = Position {
                    last: id,
                    established: true,
                };
            }
            newer
        });
    }

    /// Go back to the start of the stream. The file is written first: when that fails, so does the reset.
    pub async fn reset(&self) -> anyhow::Result<()> {
        let _writing = self.writing.lock().await;
        self.write(StreamId::default()).await?;
        self.position.send_replace(Position::default());
        Ok(())
    }

    async fn write(&self, id: StreamId) -> anyhow::Result<()> {
        if let Some(dir) = self.path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        let mut temporary = self.path.clone().into_os_string();
        temporary.push(".tmp");
        tokio::fs::write(&temporary, format!("{id}\n")).await?;
        tokio::fs::rename(&temporary, &self.path)
            .await
            .context("cannot replace the cursor file")
    }

    /// Write the current cursor now.
    pub async fn persist(&self) {
        let _writing = self.writing.lock().await;
        let id = self.position().last;
        if let Err(error) = self.write(id).await {
            tracing::error!(
                target: "cache-invalidation",
                streamId = %id,
                error = %error,
                "[CacheInvalidation] Cursor persistence failed"
            );
        }
    }

    /// Write the cursor whenever it has moved.
    pub async fn persist_changes(&self) {
        let mut moves = self.position.subscribe();
        // A sender never outlives `self`, which is borrowed here.
        while moves.changed().await.is_ok() {
            self.persist().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_path_is_beside_the_cache_directory() {
        let path = |pairs: &[(&str, &str)]| {
            path_from_env(
                &pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )
        };
        let name = "cache-invalidation.lastid";
        assert_eq!(path(&[]), Path::new("cache").join(name));
        assert_eq!(
            path(&[("CACHE_DIR", "/data/sites/")]),
            Path::new("/data").join(name)
        );
        assert_eq!(
            path(&[("CACHE_DIR", "/data/x/../sites")]),
            Path::new("/data").join(name)
        );
        assert_eq!(path(&[("CACHE_DIR", "sites")]), Path::new(name));
        let set = [
            ("WISP_CACHE_INVALIDATION_CURSOR_FILE", "/run/c"),
            ("CACHE_DIR", "/data/sites"),
        ];
        assert_eq!(path(&set), Path::new("/run/c"));
    }

    #[tokio::test]
    async fn survives_a_restart_and_ignores_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep/cursor");
        let cursor = Cursor::new(path.clone());
        cursor.load().await;
        assert_eq!(cursor.position(), Position::default());
        cursor.advance(StreamId(5, 1));
        cursor.advance(StreamId(4, 9));
        cursor.persist().await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "5-1\n");

        let restarted = Cursor::new(path.clone());
        restarted.load().await;
        assert_eq!(
            restarted.position(),
            Position {
                last: StreamId(5, 1),
                established: true
            }
        );
        restarted.reset().await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "0-0\n");
        assert_eq!(restarted.position(), Position::default());

        std::fs::write(&path, "nonsense").unwrap();
        let garbage = Cursor::new(path);
        garbage.load().await;
        assert!(!garbage.position().established);
    }

    #[tokio::test]
    async fn a_reset_that_cannot_be_written_keeps_the_cursor() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), "").unwrap();
        let cursor = Cursor::new(dir.path().join("file/cursor"));
        cursor.advance(StreamId(5, 1));
        assert!(cursor.reset().await.is_err());
        assert_eq!(cursor.position().last, StreamId(5, 1));
    }
}

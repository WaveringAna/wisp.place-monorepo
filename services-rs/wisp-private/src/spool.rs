//! Receives a whole object before any of it is served, so that an outage halfway
//! through still answers 404. Small objects stay in memory; larger ones wait in a
//! file that never has a name, so no private bytes outlive the response.

use anyhow::{Context, ensure};
use axum::body::Body;
use bytes::{Bytes, BytesMut};
use futures_util::{StreamExt, TryStreamExt};
use std::{fs::File, io, io::Write, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use wisp_store::{ByteStream, WarmFile};

const KIB: u64 = 1024;

pub struct Limits {
    /// How much of an object is held in memory, both to keep and between writes.
    pub memory_bytes: usize,
    /// Disk space for all objects being received or sent.
    pub disk_bytes: u64,
    /// How long a request waits for that space.
    pub wait: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory_bytes: 256 * 1024,
            disk_bytes: 1024 * 1024 * 1024,
            wait: Duration::from_secs(30),
        }
    }
}

pub struct Spool {
    directory: PathBuf,
    limits: Limits,
    /// Free disk space in KiB.
    free: Arc<Semaphore>,
}

impl Spool {
    /// `directory` must be on a real disk: a memory file system would defeat the purpose.
    pub fn new(directory: PathBuf, limits: Limits) -> Self {
        Self {
            directory,
            free: Arc::new(Semaphore::new((limits.disk_bytes / KIB) as usize)),
            limits,
        }
    }

    /// The complete body, or an error if it did not arrive as exactly `length` bytes.
    pub async fn receive(&self, mut body: ByteStream, length: u64) -> anyhow::Result<Body> {
        let space = if length > self.limits.memory_bytes as u64 {
            ensure!(length <= self.limits.disk_bytes, "larger than the spool");
            let space = self
                .free
                .clone()
                .acquire_many_owned(length.div_ceil(KIB) as u32);
            Some(tokio::time::timeout(self.limits.wait, space).await??)
        } else {
            None
        };

        let mut file = None;
        let mut buffer = BytesMut::new();
        let mut received = 0;
        while let Some(chunk) = body.try_next().await? {
            received += chunk.len() as u64;
            ensure!(received <= length, "longer than announced");
            buffer.extend_from_slice(&chunk);
            if space.is_some() && buffer.len() >= self.limits.memory_bytes {
                file = Some(self.append(file, buffer.split().freeze()).await?);
            }
        }
        ensure!(received == length, "shorter than announced");
        let Some(space) = space else {
            return Ok(Body::from(buffer.freeze()));
        };
        let file = self.append(file, buffer.freeze()).await?;
        let body = WarmFile::new(file, length).stream(0..length);
        // The space is free again once the response is sent or abandoned.
        Ok(Body::from_stream(body.inspect(move |_| {
            let _held = &space;
        })))
    }

    async fn append(&self, file: Option<File>, data: Bytes) -> anyhow::Result<File> {
        let directory = self.directory.clone();
        tokio::task::spawn_blocking(move || -> io::Result<File> {
            let mut file = match file {
                Some(file) => file,
                None => tempfile::tempfile_in(directory)?,
            };
            file.write_all(&data)?;
            Ok(file)
        })
        .await?
        .context("spool file")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use http_body_util::BodyExt;

    fn spool(directory: &std::path::Path) -> Spool {
        Spool::new(
            directory.to_owned(),
            Limits {
                memory_bytes: 4 * 1024,
                disk_bytes: 64 * 1024,
                wait: Duration::from_millis(50),
            },
        )
    }

    fn data(length: usize) -> Bytes {
        (0..length).map(|i| (i % 251) as u8).collect()
    }

    /// `data` in uneven pieces, then a failure if `cut`.
    fn arriving(data: &Bytes, cut: bool) -> ByteStream {
        let mut chunks: Vec<_> = data
            .chunks(1000)
            .map(Bytes::copy_from_slice)
            .map(Ok)
            .collect();
        if cut {
            chunks.push(Err(io::ErrorKind::ConnectionReset.into()));
        }
        Box::pin(stream::iter(chunks))
    }

    fn is_empty(directory: &std::path::Path) -> bool {
        std::fs::read_dir(directory).unwrap().next().is_none()
    }

    #[tokio::test]
    async fn bodies_of_any_size_arrive_whole_and_leave_no_name() {
        let directory = tempfile::tempdir().unwrap();
        let spool = spool(directory.path());
        for length in [0, 1, 4095, 4096, 4097, 8192, 60_000, 64 * 1024] {
            let data = data(length);
            let body = spool
                .receive(arriving(&data, false), length as u64)
                .await
                .unwrap();
            assert!(is_empty(directory.path()), "{length}");
            assert!(body.collect().await.unwrap().to_bytes() == data, "{length}");
            assert_eq!(spool.free.available_permits(), 64, "{length}");
        }
    }

    #[tokio::test]
    async fn a_body_cut_short_is_an_error_before_anything_is_sent() {
        let directory = tempfile::tempdir().unwrap();
        let spool = spool(directory.path());
        for length in [2000, 30_000] {
            let data = data(length);
            let length = length as u64;
            for (body, announced) in [
                (arriving(&data, true), length),
                (arriving(&data, true), length + 1),
                (arriving(&data, false), length + 1),
                (arriving(&data, false), length - 1),
            ] {
                assert!(spool.receive(body, announced).await.is_err(), "{announced}");
            }
            assert!(is_empty(directory.path()));
            assert_eq!(spool.free.available_permits(), 64);
        }
    }

    #[tokio::test]
    async fn disk_space_is_bounded_until_a_response_ends() {
        let directory = tempfile::tempdir().unwrap();
        let spool = spool(directory.path());
        let (large, small) = (data(40 * 1024), data(100));
        let receive = |data: &Bytes| spool.receive(arriving(data, false), data.len() as u64);

        let first = receive(&large).await.unwrap();
        assert!(
            receive(&large).await.is_err(),
            "no space while the first is unsent"
        );
        assert!(receive(&small).await.is_ok(), "memory needs none");
        drop(first);
        assert!(
            receive(&large).await.is_ok(),
            "an abandoned response frees its space"
        );
        assert!(receive(&data(64 * 1024 + 1)).await.is_err(), "never fits");

        let first = receive(&large).await.unwrap();
        let (second, _) = tokio::join!(receive(&large), async { drop(first) });
        assert!(second.is_ok(), "a waiting request gets the space");
    }

    #[tokio::test]
    async fn an_unwritable_directory_is_an_error() {
        let spool = spool(std::path::Path::new("/nonexistent/spool"));
        let data = data(10_000);
        assert!(spool.receive(arriving(&data, false), 10_000).await.is_err());
    }
}

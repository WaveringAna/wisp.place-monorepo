//! Bodies too large to buffer.
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, stream};
use std::{fs::File, io, ops::Range, os::unix::fs::FileExt, pin::Pin, sync::Arc};

pub type ByteStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

const FILE_CHUNK: u64 = 128 * 1024;

/// A streamed read's body. Dropping it stops the read.
pub enum Body {
    /// Already in memory: hot objects, and small ones from any tier.
    Full(Bytes),
    /// Open on the local disk; can be read from any offset.
    File(WarmFile),
    /// Arriving from the object store. A body cut short ends in an error.
    Stream(ByteStream),
}

impl Body {
    pub fn into_stream(self) -> ByteStream {
        match self {
            Self::Full(data) => Box::pin(stream::iter((!data.is_empty()).then_some(Ok(data)))),
            Self::File(file) => file.stream(0..file.len()),
            Self::Stream(stream) => stream,
        }
    }
}

/// An open file. It stays readable after the cache evicts it, and reads carry their own position,
/// so one handle serves any number of them.
#[derive(Clone)]
pub struct WarmFile {
    file: Arc<File>,
    len: u64,
}

impl WarmFile {
    pub fn new(file: File, len: u64) -> Self {
        Self {
            file: Arc::new(file),
            len,
        }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Stream the bytes of `range`, clamped to the file.
    pub fn stream(&self, range: Range<u64>) -> ByteStream {
        let end = range.end.min(self.len);
        let start = range.start.min(end);
        let file = self.file.clone();
        Box::pin(stream::try_unfold(
            (file, start),
            move |(file, at)| async move {
                if at >= end {
                    return Ok(None);
                }
                let want = FILE_CHUNK.min(end - at) as usize;
                let source = file.clone();
                let chunk = tokio::task::spawn_blocking(move || {
                    let mut chunk = BytesMut::zeroed(want);
                    source
                        .read_exact_at(&mut chunk, at)
                        .map(|()| chunk.freeze())
                })
                .await
                .map_err(io::Error::other)??;
                Ok(Some((chunk, (file, at + want as u64))))
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::TryStreamExt;
    use std::io::Write;

    async fn collect(stream: ByteStream) -> io::Result<Vec<u8>> {
        let chunks: Vec<_> = stream.try_collect().await?;
        Ok(chunks.concat())
    }

    #[tokio::test]
    async fn a_file_streams_any_range_repeatedly() {
        let data: Vec<u8> = (0..FILE_CHUNK as usize * 2 + 10)
            .map(|n| (n % 251) as u8)
            .collect();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&data).unwrap();
        let len = data.len() as u64;
        let body = WarmFile::new(file, len);
        for range in [
            0..len,
            0..2,
            5..FILE_CHUNK + 5,
            len - 1..len,
            0..0,
            len..len + 9,
            3..u64::MAX,
        ] {
            let end = (range.end as usize).min(data.len());
            assert_eq!(
                collect(body.stream(range.clone())).await.unwrap(),
                data[range.start as usize..end],
                "{range:?}"
            );
        }
        assert_eq!(collect(Body::File(body).into_stream()).await.unwrap(), data);
    }

    #[tokio::test]
    async fn a_truncated_file_ends_in_an_error() {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"abc").unwrap();
        let error = collect(WarmFile::new(file, 10).stream(0..10))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }
}

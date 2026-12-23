//! Response bodies: checking, decoding and slicing them without holding large ones in memory.
use std::{
    io::{self, Write},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::body::Body as ResponseBody;
use bytes::{Bytes, BytesMut};
use futures_util::{StreamExt, TryStreamExt, stream};
use sha2::{Digest, Sha256};
use tempfile::SpooledData;
use tokio::io::AsyncWriteExt;
use tokio_util::io::{StreamReader, SyncIoBridge};
use wisp_store::{Body, ByteStream, RangeReader, WarmFile};
use wispplace_core::{
    blob::{cid_from_digest, compute_cid},
    constants::MAX_BLOB_SIZE,
};
use wispplace_gzip::{GunzipError, gunzip_to};

/// Decoded bodies up to this size stay in memory; larger ones go to a temporary file.
const MAX_MEMORY: usize = 1024 * 1024;
/// Bodies whose decoded size is known to be at most this are decoded on the request's own thread.
const MAX_INLINE: usize = 256 * 1024;

/// Where bodies that must be read twice are kept. It sits beside the disk cache because `/tmp`
/// may be memory-backed. Files are unlinked as they are created, so nothing can leak.
#[derive(Clone)]
pub(crate) struct Spool {
    dir: Arc<Path>,
    /// The longest body that is verified or decoded, as stored or decoded.
    max_body: u64,
}

impl Spool {
    pub fn beside(cache_dir: &Path) -> Self {
        let absolute = std::path::absolute(cache_dir).unwrap_or_else(|_| cache_dir.to_owned());
        let parent = absolute.parent().map_or(PathBuf::from("/"), Path::to_owned);
        Self {
            dir: parent.join(".streams").into(),
            max_body: MAX_BLOB_SIZE,
        }
    }

    fn create(&self) -> io::Result<()> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&self.dir)
    }

    async fn file(&self) -> io::Result<tokio::fs::File> {
        let spool = self.clone();
        let file = tokio::task::spawn_blocking(move || {
            spool.create()?;
            tempfile::tempfile_in(&spool.dir)
        });
        Ok(tokio::fs::File::from_std(file.await??))
    }
}

/// A stored body on its way to a response.
pub(crate) enum Content {
    /// Shared with the memory tier.
    Full(Bytes),
    /// On disk, readable any number of times.
    File(WarmFile),
    /// From object storage, readable once.
    Stream {
        body: ByteStream,
        len: u64,
        /// Reads part of the same object without what comes before it.
        ranges: Option<RangeReader>,
    },
}

impl Content {
    /// `size` is the stored length, which only a stream does not know itself.
    pub fn new(body: Body, size: u64, ranges: Option<RangeReader>) -> Self {
        match body {
            Body::Full(bytes) => Self::Full(bytes),
            Body::File(file) => Self::File(file),
            Body::Stream(body) => Self::Stream {
                body,
                len: size,
                ranges,
            },
        }
    }

    pub fn len(&self) -> u64 {
        match self {
            Self::Full(bytes) => bytes.len() as u64,
            Self::File(file) => file.len(),
            Self::Stream { len, .. } => *len,
        }
    }

    pub async fn is_gzipped(&mut self) -> io::Result<bool> {
        if let Self::Full(bytes) = self {
            return Ok(wispplace_gzip::is_gzipped(bytes));
        }
        let mut head = BytesMut::new();
        match self {
            Self::Full(_) => unreachable!("handled above"),
            Self::File(file) => {
                let mut start = file.stream(0..file.len().min(2));
                while let Some(chunk) = start.try_next().await? {
                    head.extend_from_slice(&chunk);
                }
            }
            Self::Stream { body, .. } => {
                let mut chunks = Vec::new();
                while head.len() < 2
                    && let Some(chunk) = body.try_next().await?
                {
                    head.extend_from_slice(&chunk[..chunk.len().min(2)]);
                    chunks.push(Ok(chunk));
                }
                let rest = std::mem::replace(body, stream::empty().boxed());
                *body = stream::iter(chunks).chain(rest).boxed();
            }
        }
        Ok(wispplace_gzip::is_gzipped(&head))
    }

    fn into_stream(self, range: Range<u64>) -> ByteStream {
        match self {
            Self::Full(bytes) => stream::iter([Ok(slice(&bytes, range))]).boxed(),
            Self::File(file) => file.stream(range),
            Self::Stream { body, len, .. } if range == (0..len) => body,
            Self::Stream { body, .. } => skip_to(body, range),
        }
    }

    pub async fn into_body(self, range: Range<u64>) -> ResponseBody {
        match self {
            Self::Full(bytes) => slice(&bytes, range).into(),
            Self::Stream {
                body,
                len,
                ranges: Some(ranges),
            } if range != (0..len) => {
                // Without a separate read, the one already open still has the bytes.
                let part = Box::pin(ranges.open(range.clone())).await;
                ResponseBody::from_stream(part.unwrap_or_else(|| skip_to(body, range)))
            }
            other => ResponseBody::from_stream(other.into_stream(range)),
        }
    }

    pub async fn into_bytes(self) -> io::Result<Bytes> {
        if let Self::Full(bytes) = self {
            return Ok(bytes);
        }
        let len = self.len();
        let mut collected = BytesMut::with_capacity(len.min(MAX_MEMORY as u64) as usize);
        let mut body = self.into_stream(0..len);
        while let Some(chunk) = body.try_next().await? {
            collected.extend_from_slice(&chunk);
        }
        Ok(collected.freeze())
    }

    /// Check a body against its source CID, returning it only when it matches. A stream is
    /// copied to disk as it is hashed, so nothing unverified is ever sent.
    pub async fn verified(self, cid: &str, spool: &Spool) -> io::Result<Option<Self>> {
        if self.len() > spool.max_body {
            return Ok(None);
        }
        let mut hash = Sha256::new();
        let (content, len) = match self {
            Self::Full(bytes) => {
                return Ok((compute_cid(&bytes) == cid).then_some(Self::Full(bytes)));
            }
            Self::File(file) => {
                let mut body = file.stream(0..file.len());
                while let Some(chunk) = body.try_next().await? {
                    hash.update(&chunk);
                }
                let len = file.len();
                (Self::File(file), len)
            }
            Self::Stream { body, .. } => {
                spooled(body, spool, spool.max_body, |chunk| hash.update(chunk)).await?
            }
        };
        let matches = len <= spool.max_body && cid_from_digest(&hash.finalize().into()) == cid;
        Ok(matches.then_some(content))
    }

    /// The decompressed body. `trusted_size` is the decoded size the writer recorded, if any.
    pub async fn gunzipped(
        self,
        spool: &Spool,
        trusted_size: Option<u64>,
    ) -> Result<Self, GunzipError> {
        if let Self::Full(bytes) = &self
            && trusted_size.is_some_and(|size| size <= MAX_INLINE as u64)
        {
            match wispplace_gzip::gunzip(bytes, MAX_INLINE) {
                // The recorded size was wrong, so take the path that expects anything.
                Err(GunzipError::Limit { .. }) => {}
                decoded => return Ok(Self::Full(decoded?.into())),
            }
        }
        let spool = spool.clone();
        self.decode(move |input, cancelled| {
            spool.create().map_err(GunzipError::Corrupt)?;
            let output = tempfile::spooled_tempfile_in(MAX_MEMORY, &spool.dir);
            let mut output = Cancellable { output, cancelled };
            let len = gunzip_to(input, spool.max_body as usize, &mut output)?;
            Ok(match output.output.into_inner() {
                SpooledData::InMemory(bytes) => Self::Full(bytes.into_inner().into()),
                SpooledData::OnDisk(file) => Self::File(WarmFile::new(file, len)),
            })
        })
        .await
    }

    /// Check that a gzip body decodes within the limit, and return it still compressed.
    pub async fn measured(mut self, spool: &Spool) -> Result<Self, GunzipError> {
        if let Self::Stream { body, .. } = self {
            self = spooled(body, spool, u64::MAX, |_| ())
                .await
                .map_err(GunzipError::Corrupt)?
                .0;
        }
        let copy = match &self {
            Self::Full(bytes) => Self::Full(bytes.clone()),
            Self::File(file) => Self::File(file.clone()),
            Self::Stream { .. } => unreachable!("copied to disk above"),
        };
        let limit = spool.max_body as usize;
        copy.decode(move |input, cancelled| {
            let output = io::sink();
            gunzip_to(input, limit, Cancellable { output, cancelled })
        })
        .await?;
        Ok(self)
    }

    /// Run CPU-bound work over the body on a blocking thread, stopped when the caller is dropped.
    async fn decode<T: Send + 'static>(
        self,
        work: impl FnOnce(Box<dyn io::BufRead + Send>, Arc<AtomicBool>) -> Result<T, GunzipError>
        + Send
        + 'static,
    ) -> Result<T, GunzipError> {
        let input: Box<dyn io::BufRead + Send> = match self {
            Self::Full(bytes) => Box::new(io::Cursor::new(bytes)),
            other => {
                let len = other.len();
                let body = StreamReader::new(other.into_stream(0..len));
                Box::new(SyncIoBridge::new(body))
            }
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let _guard = CancelOnDrop(cancelled.clone());
        tokio::task::spawn_blocking(move || work(input, cancelled))
            .await
            .map_err(|error| GunzipError::Corrupt(error.into()))?
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

struct Cancellable<W> {
    output: W,
    cancelled: Arc<AtomicBool>,
}

impl<W: Write> Write for Cancellable<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        self.output.write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

/// Copy a stream to disk, stopping once it exceeds `limit`; the length says whether it did.
async fn spooled(
    mut body: ByteStream,
    spool: &Spool,
    limit: u64,
    mut observe: impl FnMut(&[u8]),
) -> io::Result<(Content, u64)> {
    let mut file = spool.file().await?;
    let mut len = 0;
    while len <= limit
        && let Some(chunk) = body.try_next().await?
    {
        len += chunk.len() as u64;
        observe(&chunk);
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    let file = file.into_std().await;
    Ok((Content::File(WarmFile::new(file, len)), len))
}

fn slice(bytes: &Bytes, range: Range<u64>) -> Bytes {
    bytes.slice(range.start as usize..range.end as usize)
}

/// The part of a stream inside `range`; nothing past its end is read.
fn skip_to(body: ByteStream, range: Range<u64>) -> ByteStream {
    stream::try_unfold((body, 0), move |(mut body, mut position)| {
        let range = range.clone();
        async move {
            while position < range.end {
                let Some(chunk) = body.try_next().await? else {
                    break;
                };
                let start = position;
                position += chunk.len() as u64;
                let wanted = range.start.max(start)..range.end.min(position);
                if wanted.start < wanted.end {
                    let part = slice(&chunk, wanted.start - start..wanted.end - start);
                    return Ok(Some((part, (body, position))));
                }
            }
            Ok(None)
        }
    })
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wispplace_gzip::gzip;

    fn chunked(data: &[u8], size: usize) -> Content {
        let chunks: Vec<_> = data
            .chunks(size)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        Content::Stream {
            body: stream::iter(chunks).boxed(),
            len: data.len() as u64,
            ranges: None,
        }
    }
    fn on_disk(data: &[u8]) -> Content {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(data).unwrap();
        Content::File(WarmFile::new(file, data.len() as u64))
    }
    fn every_kind(data: &[u8]) -> [Content; 4] {
        [
            Content::Full(Bytes::copy_from_slice(data)),
            on_disk(data),
            chunked(data, 1),
            chunked(data, 70_000),
        ]
    }
    fn spool() -> (tempfile::TempDir, Spool) {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::beside(&dir.path().join("sites"));
        (dir, spool)
    }
    fn assert_no_leftovers(dir: &tempfile::TempDir) {
        let left = std::fs::read_dir(dir.path().join(".streams"));
        assert_eq!(left.map_or(0, Iterator::count), 0);
    }
    async fn body(content: Content, range: Range<u64>) -> Vec<u8> {
        let body = content.into_body(range).await;
        axum::body::to_bytes(body, usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    #[tokio::test]
    async fn peeking_keeps_every_byte() {
        for data in [&b""[..], b"\x1f", b"\x1f\x8b", b"\x1f\x8brest", b"plain"] {
            for mut content in every_kind(data) {
                let expected = data.starts_with(b"\x1f\x8b");
                assert_eq!(content.is_gzipped().await.unwrap(), expected);
                assert_eq!(content.into_bytes().await.unwrap(), data);
            }
        }
    }

    #[tokio::test]
    async fn slices_every_kind() {
        let data = b"0123456789";
        for range in [0..10, 0..1, 3..8, 9..10, 0..0] {
            for content in every_kind(data) {
                let expected = &data[range.start as usize..range.end as usize];
                assert_eq!(body(content, range.clone()).await, expected, "{range:?}");
            }
            let content = chunked(data, 3);
            let expected = &data[range.start as usize..range.end as usize];
            assert_eq!(body(content, range).await, expected);
        }
    }

    #[tokio::test]
    async fn a_range_stops_reading_once_it_is_complete() {
        let body = stream::iter([
            Ok(Bytes::from_static(b"0123")),
            Ok(Bytes::from_static(b"45")),
        ])
        .chain(stream::iter([Err(io::Error::other("read past the range"))]))
        .boxed();
        let read = skip_to(body, 1..4).try_collect::<Vec<_>>().await.unwrap();
        assert_eq!(read, [Bytes::from_static(b"123")]);
    }

    #[tokio::test]
    async fn verification_replays_identical_bytes_or_nothing() {
        let (dir, spool) = spool();
        let data = vec![0x5a; 2 * 1024 * 1024];
        let cid = compute_cid(&data);
        for content in [
            Content::Full(data.clone().into()),
            on_disk(&data),
            chunked(&data, 99_999),
        ] {
            let verified = content.verified(&cid, &spool).await.unwrap().unwrap();
            assert_eq!(verified.len(), data.len() as u64);
            assert_eq!(verified.into_bytes().await.unwrap(), data);
        }
        for content in every_kind(b"wrong") {
            assert!(content.verified(&cid, &spool).await.unwrap().is_none());
        }
        assert_no_leftovers(&dir);
    }

    #[tokio::test]
    async fn verification_fails_with_its_source() {
        let (dir, spool) = spool();
        let partial = stream::iter([
            Ok(Bytes::from_static(b"partial")),
            Err(io::Error::other("broken source")),
        ]);
        let content = Content::Stream {
            body: partial.boxed(),
            len: 7,
            ranges: None,
        };
        let error = content.verified(&compute_cid(b"partial"), &spool).await;
        assert_eq!(error.err().unwrap().to_string(), "broken source");
        assert_no_leftovers(&dir);
    }

    #[tokio::test]
    async fn an_oversized_body_is_refused_whatever_length_it_claims() {
        let (dir, mut spool) = spool();
        spool.max_body = 35;
        let data = [0; 100];
        let cid = compute_cid(&data);
        for mut content in every_kind(&data) {
            if let Content::Stream { len, .. } = &mut content {
                *len = 1;
            }
            assert!(content.verified(&cid, &spool).await.unwrap().is_none());
        }
        assert_no_leftovers(&dir);
    }

    #[tokio::test]
    async fn decoding_and_measuring() {
        let (dir, spool) = spool();
        // One stays in memory, the other spills to disk.
        for plain in [
            b"identity text".repeat(100),
            b"identity text".repeat(200_000),
        ] {
            let compressed = gzip(&plain).unwrap();
            for content in every_kind(&compressed) {
                let decoded = content.gunzipped(&spool, None).await.unwrap();
                assert_eq!(decoded.len(), plain.len() as u64);
                assert_eq!(decoded.into_bytes().await.unwrap(), plain);
            }
            for content in every_kind(&compressed) {
                let measured = content.measured(&spool).await.unwrap();
                assert_eq!(measured.len(), compressed.len() as u64);
                assert_eq!(measured.into_bytes().await.unwrap(), compressed);
            }
            let full = Content::Full(compressed.into());
            let inline = full.gunzipped(&spool, Some(1)).await.unwrap();
            assert_eq!(inline.into_bytes().await.unwrap(), plain);
        }
        assert_no_leftovers(&dir);
    }

    #[tokio::test]
    async fn broken_gzip_never_becomes_a_body() {
        let (dir, spool) = spool();
        let mut truncated = gzip(b"broken gzip fixture").unwrap();
        truncated.truncate(12);
        for data in [&b"\x1f\x8b\0"[..], &truncated] {
            for content in every_kind(data) {
                assert!(content.gunzipped(&spool, None).await.is_err());
            }
            for content in every_kind(data) {
                assert!(content.measured(&spool).await.is_err());
            }
        }
        assert_no_leftovers(&dir);
    }

    #[tokio::test]
    async fn output_above_the_limit_is_refused() {
        let (dir, mut spool) = spool();
        spool.max_body = 3 * MAX_MEMORY as u64;
        for (size, allowed) in [(spool.max_body, true), (spool.max_body + 1, false)] {
            let compressed = gzip(&vec![0; size as usize]).unwrap();
            for content in every_kind(&compressed) {
                let decoded = content.gunzipped(&spool, None).await;
                assert_eq!(decoded.is_ok(), allowed);
                assert!(allowed || matches!(decoded, Err(GunzipError::Limit { .. })));
            }
            for content in every_kind(&compressed) {
                let measured = content.measured(&spool).await;
                assert_eq!(measured.is_ok(), allowed);
            }
        }
        // A recorded size that is too small does not raise the limit, nor lower it.
        let compressed = gzip(&vec![0; MAX_INLINE + 1]).unwrap();
        let decoded = Content::Full(compressed.into()).gunzipped(&spool, Some(1));
        assert_eq!(decoded.await.unwrap().len(), MAX_INLINE as u64 + 1);
        assert_no_leftovers(&dir);
    }

    #[test]
    fn spool_directory_is_beside_the_cache() {
        let spool = Spool::beside(Path::new("/data/cache/sites"));
        assert_eq!(&*spool.dir, Path::new("/data/cache/.streams"));
    }
}

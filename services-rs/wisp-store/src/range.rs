//! Parts of a large object, read without the bytes in front of them.
use crate::{Store, body::ByteStream, metadata::Metadata, source::Cold};
use futures_util::stream;
use std::{io, ops::Range, sync::Arc};

/// Skipping less than this on the body already arriving is cheaper than another request.
const MIN_SKIP: u64 = 1024 * 1024;

/// Reads parts of the object whose body is arriving, for as long as the store still has it.
#[derive(Clone)]
pub struct RangeReader {
    pub(crate) store: Store,
    /// Under the key it was read by, at the length the store announced.
    pub(crate) info: Arc<Metadata>,
    pub(crate) etag: String,
}

impl RangeReader {
    /// Request exactly `range` of the stored bytes. `None` leaves the caller with the original
    /// body: the range starts too near its beginning, or the store did not answer with that part of
    /// that object. A body cut short ends in an error. Nothing read here is cached.
    pub async fn open(&self, range: Range<u64>) -> Option<ByteStream> {
        let Cold::S3 { s3, .. } = &self.store.0.cold else {
            return None;
        };
        if range.start < MIN_SKIP || range.is_empty() || range.end > self.info.size {
            return None;
        }
        let left = range.end - range.start;
        // The breaker is not told: the source has just answered, and its answer is the fallback.
        let object = s3.get_range(&self.info, &self.etag, range).await?;
        Some(Box::pin(stream::try_unfold(
            (object, left),
            |(mut object, left)| async move {
                let Some(chunk) = object.chunk().await? else {
                    return match left {
                        0 => Ok(None),
                        _ => Err(io::ErrorKind::UnexpectedEof.into()),
                    };
                };
                let left = left
                    .checked_sub(chunk.len() as u64)
                    .ok_or(io::ErrorKind::InvalidData)?;
                Ok(Some((chunk, (object, left))))
            },
        )))
    }
}

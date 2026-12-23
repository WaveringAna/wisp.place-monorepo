//! Copying what lower tiers returned into the caches above them.
use crate::{
    LOG, Store,
    body::ByteStream,
    disk::{Payload, StagedWriter},
    fence::{Hold, Stamp},
    metadata::{Metadata, now_ms},
    s3::S3Object,
    store_on,
};
use bytes::{Bytes, BytesMut};
use futures_util::stream;
use parking_lot::Mutex;
use std::{collections::HashSet, io, sync::Arc};
use tokio::{sync::OwnedSemaphorePermit, task::JoinHandle};

/// Bytes on their way into the upper tiers.
pub(crate) enum WarmCopy {
    Bytes(Bytes),
    Staged(StagedWriter),
}

pub(crate) struct Promotion {
    pub hold: Hold,
    pub stamp: Stamp,
    pub info: Arc<Metadata>,
    pub hot: Option<Bytes>,
    pub warm: Option<WarmCopy>,
    /// What the warm tier records as the last access.
    pub accessed: i64,
    /// Released once the copies are written.
    pub slot: Option<CopySlot>,
    pub waiting: Option<OwnedSemaphorePermit>,
}

/// One stream copies a key at a time.
pub(crate) struct CopySlot {
    copying: Arc<Mutex<HashSet<Arc<str>>>>,
    key: Arc<str>,
}

impl Drop for CopySlot {
    fn drop(&mut self) {
        self.copying.lock().remove(&self.key);
    }
}

/// The placement rules' hot half: pages, styles and scripts belong in memory, media does not.
pub(crate) fn belongs_in_hot(key: &str) -> bool {
    let (dir, name) = key.rsplit_once('/').unwrap_or(("", key));
    name == "index.html"
        || name.ends_with(".css")
        || name.ends_with(".js")
        || (name.ends_with(".html") && dir.split('/').any(|s| s == ".rewritten"))
        || (dir == "cas" && (name.ends_with(".html") || name.ends_with(".htm")))
}

impl Store {
    /// Buffered reads go to memory by size alone; streamed ones must also be placed there.
    pub(crate) fn fits_hot(&self, key: &str, len: usize, placed: bool) -> bool {
        self.0.hot.is_some()
            && len as u64 <= self.0.hot_max_object_bytes
            && (!placed || belongs_in_hot(key))
    }

    /// Put bytes in memory at once, if nothing is changing the key right now. False leaves it to a
    /// promotion that waits its turn.
    pub(crate) fn set_hot(
        &self,
        hold: &Hold,
        stamp: Stamp,
        data: &Bytes,
        info: &Arc<Metadata>,
    ) -> bool {
        let Some(hot) = &self.0.hot else { return true };
        let (Ok(_turn), Ok(_upper)) = (hold.fence.turn.try_lock(), self.0.upper.try_read()) else {
            return false;
        };
        if hold.is_current(stamp) {
            hot.set(&hold.key, data.clone(), info.clone());
        }
        true
    }

    /// Write cache copies, unless the key changed or was invalidated since it was read. Runs on
    /// its own task: once begun, a caller going away must not leave it outside its locks.
    pub(crate) fn promote(&self, promotion: Promotion) -> JoinHandle<()> {
        let store = self.clone();
        self.0.promotions.spawn(async move {
            let Promotion {
                hold,
                stamp,
                info,
                hot,
                warm,
                accessed,
                slot,
                waiting,
            } = promotion;
            let _held = (slot, waiting);
            let inner = &store.0;
            let warm = match (warm, &inner.warm) {
                (Some(copy), Some(disk)) if disk.ready().await.is_ok() => match copy {
                    WarmCopy::Bytes(data) => Some((disk, Payload::Bytes(data))),
                    WarmCopy::Staged(writer) => writer.finish().await.ok().map(|f| (disk, Payload::Staged(f))),
                },
                _ => None,
            };
            let _turn = hold.fence.turn.lock().await;
            let _upper = inner.upper.read().await;
            if !hold.is_current(stamp) {
                return;
            }
            if let (Some(data), Some(tier)) = (hot, &inner.hot) {
                tier.set(&hold.key, data, info.clone());
            }
            if let Some((disk, payload)) = warm {
                let info = Metadata {
                    last_accessed: accessed,
                    ..(*info).clone()
                };
                if let Err(error) = store_on(disk, info, payload).await {
                    tracing::debug!(target: LOG, errorKind = ?error.kind(), "Warm copy was not written");
                }
            }
        })
    }

    pub(crate) fn claim(&self, key: &Arc<str>) -> Option<CopySlot> {
        self.0.copying.lock().insert(key.clone()).then(|| CopySlot {
            copying: self.0.copying.clone(),
            key: key.clone(),
        })
    }

    /// Pass an S3 body through while copying it into the caches. Each chunk goes on only once the
    /// copy has taken it, and the copy is published after the last byte, not after the end of the
    /// stream: an HTTP response with a length stops asking once it has them all.
    pub(crate) fn tee(
        &self,
        object: S3Object,
        info: Arc<Metadata>,
        hold: Hold,
        stamp: Stamp,
    ) -> ByteStream {
        struct Copy {
            hold: Hold,
            slot: CopySlot,
            staged: Option<StagedWriter>,
            hot: Option<BytesMut>,
        }
        struct Tee {
            store: Store,
            object: S3Object,
            remaining: Option<u64>,
            copy: Option<Copy>,
        }
        let len = object.len;
        // Staging before the index is built would be swept away with a dead process's leftovers.
        let staged = self
            .0
            .warm
            .as_ref()
            .filter(|warm| warm.is_ready())
            .cloned()
            .map(StagedWriter::new);
        let hot = len
            .filter(|len| self.fits_hot(&hold.key, *len as usize, true))
            .map(|len| BytesMut::with_capacity(len as usize));
        let copy = (len.is_some() && (staged.is_some() || hot.is_some()))
            .then(|| self.claim(&hold.key))
            .flatten()
            .map(|slot| Copy {
                hold,
                slot,
                staged,
                hot,
            });
        let tee = Tee {
            store: self.clone(),
            object,
            remaining: len,
            copy,
        };
        Box::pin(stream::try_unfold(
            (tee, info),
            move |(mut tee, info)| async move {
                let Some(chunk) = tee.object.chunk().await? else {
                    return match tee.remaining {
                        Some(1..) => Err(io::ErrorKind::UnexpectedEof.into()),
                        _ => Ok(None),
                    };
                };
                if let Some(remaining) = &mut tee.remaining {
                    *remaining = remaining
                        .checked_sub(chunk.len() as u64)
                        .ok_or(io::ErrorKind::InvalidData)?;
                }
                if let Some(copy) = &mut tee.copy {
                    if let Some(staged) = &mut copy.staged
                        && staged.write(chunk.clone()).await.is_err()
                    {
                        copy.staged = None;
                    }
                    if let Some(hot) = &mut copy.hot {
                        hot.extend_from_slice(&chunk);
                    }
                }
                if tee.remaining == Some(0)
                    && let Some(Copy {
                        hold,
                        slot,
                        staged,
                        hot,
                    }) = tee.copy.take()
                {
                    tee.store.promote(Promotion {
                        hold,
                        stamp,
                        info: info.clone(),
                        hot: hot.map(BytesMut::freeze),
                        warm: staged.map(WarmCopy::Staged),
                        accessed: now_ms(),
                        slot: Some(slot),
                        waiting: None,
                    });
                }
                Ok(Some((chunk, (tee, info))))
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_matches_the_typescript_rules() {
        let cid = "bafkreiaaaa.0a1b2c3d";
        for key in [
            "index.html",
            "did:plc:x/site/index.html",
            "did:plc:x/site/.rewritten/page.html",
            "did:plc:x/site/.rewritten/a/b/page.html",
            &format!("cas/{cid}.html"),
            &format!("cas/{cid}.htm"),
            &format!("cas/{cid}.css"),
            &format!("cas/{cid}.js"),
            "a/b.css",
        ] {
            assert!(belongs_in_hot(key), "{key}");
        }
        for key in [
            &format!("cas/{cid}.png"),
            &format!("cas/{cid}"),
            &format!("cas/{cid}.json"),
            "did:plc:x/site/page.html",
            "cas/deep/page.html",
            "did/site/.rewritten/page.htm",
            "did/site/app.mjs",
            "did/site/INDEX.HTML",
        ] {
            assert!(!belongs_in_hot(key), "{key}");
        }
    }
}

//! Bounds the bytes of site files held in memory, across every site at once.
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use wisp_at::Resources;

/// Files below this share of the window skip it. The file count bounds them
/// well enough, and they never queue behind a heavy one.
const LIGHT_SHARE: u64 = 32;

/// Three limits, always taken in this order so that waiting cannot deadlock:
/// downloaded bytes, number of files, then bytes of decoded copies.
pub struct Memory {
    window: u64,
    downloads: Arc<Semaphore>,
    files: Arc<Semaphore>,
    copies: Arc<Semaphore>,
}

/// What one file holds until its last clone is dropped. Blocking work keeps a
/// clone: it outlives an update that is dropped, and so does its memory.
#[derive(Clone)]
pub struct Held(Vec<Arc<OwnedSemaphorePermit>>);

impl Memory {
    /// `window` bytes of downloads and as many of decoded copies.
    pub fn new(files: usize, window: u32) -> Self {
        let bytes = || Arc::new(Semaphore::new(window as usize));
        Self {
            window: window.into(),
            downloads: bytes(),
            files: Arc::new(Semaphore::new(files)),
            copies: bytes(),
        }
    }

    /// Sizes up to this never wait for the window.
    pub fn light(&self) -> u64 {
        self.window / LIGHT_SHARE
    }

    /// Wait for room to hold one more file of `bytes`.
    pub async fn admit(&self, bytes: u64, res: &Resources) -> Result<Held> {
        let mut held = Held(Vec::new());
        self.take(&self.downloads, bytes, &mut held, res).await?;
        let file = res.run(self.files.clone().acquire_owned()).await??;
        held.0.push(Arc::new(file));
        Ok(held)
    }

    /// Wait for room to also hold `bytes` made from the file.
    pub async fn grow(&self, held: &mut Held, bytes: u64, res: &Resources) -> Result<()> {
        self.take(&self.copies, bytes, held, res).await
    }

    /// A file larger than the whole window takes all of it and runs alone.
    async fn take(
        &self,
        from: &Arc<Semaphore>,
        bytes: u64,
        held: &mut Held,
        res: &Resources,
    ) -> Result<()> {
        if bytes > self.light() {
            let credits = bytes.min(self.window) as u32;
            let permit = res.run(from.clone().acquire_many_owned(credits)).await??;
            held.0.push(Arc::new(permit));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;
    use tokio_util::sync::CancellationToken;
    use wisp_at::Aborted;

    use super::*;

    const WINDOW: u32 = 3200;

    fn unbounded() -> Resources {
        Resources::new(None, None, None)
    }

    async fn waits<T>(work: impl Future<Output = T>) -> bool {
        timeout(Duration::from_millis(20), work).await.is_err()
    }

    #[tokio::test]
    async fn heavy_files_share_the_window_and_light_ones_pass_them() {
        let (memory, res) = (Memory::new(3, WINDOW), unbounded());
        let first = memory.admit(2000, &res).await.unwrap();
        assert!(waits(memory.admit(2000, &res)).await);
        let _light = memory.admit(100, &res).await.unwrap();
        drop(first);
        memory.admit(2000, &res).await.unwrap();
    }

    #[tokio::test]
    async fn an_oversized_file_runs_alone_instead_of_never() {
        let (memory, res) = (Memory::new(3, WINDOW), unbounded());
        let whole = memory.admit(u64::MAX, &res).await.unwrap();
        assert!(waits(memory.admit(101, &res)).await);
        drop(whole);
        memory.admit(101, &res).await.unwrap();
    }

    #[tokio::test]
    async fn copies_have_their_own_window() {
        let (memory, res) = (Memory::new(3, WINDOW), unbounded());
        let mut one = memory.admit(1600, &res).await.unwrap();
        let mut two = memory.admit(1600, &res).await.unwrap();
        memory.grow(&mut one, 3000, &res).await.unwrap();
        assert!(waits(memory.grow(&mut two, 3000, &res)).await);
        drop(one);
        memory.grow(&mut two, 3000, &res).await.unwrap();
    }

    #[tokio::test]
    async fn blocking_work_keeps_its_share() {
        let (memory, res) = (Memory::new(3, WINDOW), unbounded());
        let held = memory.admit(3200, &res).await.unwrap();
        let in_thread = held.clone();
        drop(held);
        assert!(waits(memory.admit(3200, &res)).await);
        drop(in_thread);
        memory.admit(3200, &res).await.unwrap();
    }

    #[tokio::test]
    async fn cancelling_a_waiter_returns_what_it_took() {
        let memory = Memory::new(1, WINDOW);
        let running = memory.admit(0, &unbounded()).await.unwrap();
        let cancel = CancellationToken::new();
        let res = Resources::new(None, None, Some(&cancel));
        // Has the window, waits for a file slot.
        let (waiter, ()) = tokio::join!(memory.admit(3200, &res), async {
            tokio::task::yield_now().await;
            assert_eq!(memory.downloads.available_permits(), 0);
            cancel.cancel();
        });
        let error = waiter.err().unwrap();
        assert_eq!(error.downcast_ref(), Some(&Aborted::Cancelled));
        assert_eq!(memory.downloads.available_permits(), WINDOW as usize);
        drop(running);
        assert_eq!(memory.files.available_permits(), 1);
    }
}

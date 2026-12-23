use std::{collections::HashMap, sync::Mutex};

use anyhow::{Result, bail, ensure};
use wispplace_core::constants::MAX_BLOB_SIZE;

use crate::error::WriteError;

/// Logical sizes reserved by one site update before their bytes are written.
///
/// A reservation outlives a failed write, so retrying the same immutable blob
/// does not charge the site twice.
pub struct SizeBudget {
    limit: u64,
    reserved: Mutex<(u64, HashMap<String, u64>)>,
}

impl SizeBudget {
    pub fn new(limit: u64) -> Self {
        Self {
            limit,
            reserved: Mutex::default(),
        }
    }

    pub fn total(&self) -> u64 {
        self.reserved.lock().unwrap().0
    }

    pub fn size_of(&self, path: &str) -> Option<u64> {
        self.reserved.lock().unwrap().1.get(path).copied()
    }

    /// Forget a size that turned out wrong, so the real one can be reserved.
    pub fn release(&self, path: &str) {
        let mut reserved = self.reserved.lock().unwrap();
        let (total, sizes) = &mut *reserved;
        *total -= sizes.remove(path).unwrap_or(0);
    }

    pub fn reserve(&self, path: &str, size: u64) -> Result<()> {
        ensure!(
            size <= MAX_BLOB_SIZE,
            "File logical size must be a non-negative safe integer within the blob limit"
        );
        let mut reserved = self.reserved.lock().unwrap();
        let (total, sizes) = &mut *reserved;
        if let Some(previous) = sizes.get(path) {
            if *previous != size {
                bail!("Conflicting logical sizes for the same file path");
            }
            return Ok(());
        }
        if size > self.limit - *total {
            return Err(WriteError::SiteLogicalQuota {
                path: path.into(),
                attempted: size,
                total: *total,
                limit: self.limit,
            }
            .into());
        }
        *total += size;
        sizes.insert(path.into(), size);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_quota(result: Result<()>) -> bool {
        matches!(
            result.unwrap_err().downcast_ref(),
            Some(WriteError::SiteLogicalQuota { .. })
        )
    }

    #[test]
    fn counts_reused_files_before_new_writes() {
        let budget = SizeBudget::new(100);
        budget.reserve("unchanged.css", 60).unwrap();
        budget.reserve("new.css", 40).unwrap();
        assert!(is_quota(budget.reserve("one-too-many.css", 1)));
    }

    #[test]
    fn a_rejected_file_reserves_nothing() {
        let budget = SizeBudget::new(100);
        budget.reserve("first.css", 60).unwrap();
        assert!(is_quota(budget.reserve("bomb.css", 50)));
        budget.reserve("small.css", 40).unwrap();
    }

    #[test]
    fn a_retry_is_not_charged_twice_and_must_agree() {
        let budget = SizeBudget::new(100);
        budget.reserve("retry.css", 75).unwrap();
        budget.reserve("retry.css", 75).unwrap();
        assert!(budget.reserve("retry.css", 74).is_err());
        budget.reserve("rest.css", 25).unwrap();
    }

    #[test]
    fn a_released_size_can_be_replaced() {
        let budget = SizeBudget::new(100);
        budget.reserve("a.html", 10).unwrap();
        budget.release("a.html");
        budget.release("never.html");
        budget.reserve("a.html", 100).unwrap();
        assert_eq!(budget.total(), 100);
    }

    #[test]
    fn one_file_never_exceeds_the_blob_limit() {
        let budget = SizeBudget::new(u64::MAX);
        budget.reserve("max.bin", MAX_BLOB_SIZE).unwrap();
        assert!(budget.reserve("over.bin", MAX_BLOB_SIZE + 1).is_err());
    }
}

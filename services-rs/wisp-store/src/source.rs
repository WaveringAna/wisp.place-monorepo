//! The source of truth, and what its failures mean to a reader.
use crate::{
    LOG, Store,
    disk::Disk,
    health::{Health, Kind, StorageUnavailable},
    s3::{Failure, Opened, S3},
};
use std::{io, sync::Arc};

pub(crate) enum Cold {
    /// With health, the source is read-only and guarded by its breaker (hosting).
    S3 {
        s3: S3,
        health: Option<Arc<Health>>,
    },
    Disk(Arc<Disk>),
}

/// A failed read, shared by every caller that was waiting on it.
#[derive(Clone, Debug, thiserror::Error)]
pub(crate) enum ReadError {
    #[error(transparent)]
    Unavailable(#[from] StorageUnavailable),
    #[error(transparent)]
    S3(#[from] Failure),
    #[error("disk storage failed: {0}")]
    Disk(Arc<io::Error>),
}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        Self::Disk(Arc::new(error))
    }
}

/// `anyhow` must see the outage itself for [`crate::unavailable`] to find it.
pub(crate) fn report(error: ReadError) -> anyhow::Error {
    match error {
        ReadError::Unavailable(error) => error.into(),
        ReadError::S3(error) => error.into(),
        error => error.into(),
    }
}

impl Store {
    /// Run a read of the source under its breaker. `missing` is the answer when the source says
    /// there is nothing there; without one that is a failure like any other.
    pub(crate) async fn guarded<T>(
        &self,
        operation: &'static str,
        missing: Option<T>,
        work: impl Future<Output = Result<T, Failure>>,
    ) -> Result<T, ReadError> {
        let Cold::S3 {
            health: Some(health),
            ..
        } = &self.0.cold
        else {
            return Ok(work.await?);
        };
        let permit = health.begin(operation)?;
        match (work.await, missing) {
            (Ok(value), _) => {
                permit.success();
                Ok(value)
            }
            (Err(error), Some(missing))
                if error.status == Some(404) || error.name == "NoSuchVersion" =>
            {
                permit.success();
                Ok(missing)
            }
            (Err(error), _) => {
                permit.failure(error.kind);
                Err(outage(operation, error.kind, &error.digest))
            }
        }
    }

    pub(crate) async fn open_s3(
        &self,
        operation: &'static str,
        key: &str,
        full_limit: u64,
    ) -> Result<Option<Opened>, ReadError> {
        let Cold::S3 { s3, .. } = &self.0.cold else {
            return Ok(None);
        };
        self.guarded(operation, Some(None), s3.open(key, full_limit))
            .await
    }
}

fn outage(operation: &'static str, kind: Kind, digest: &str) -> ReadError {
    tracing::warn!(
        target: LOG,
        operation,
        errorKind = kind.as_str(),
        errorDigest = digest,
        "S3 read operation failed"
    );
    StorageUnavailable { operation, kind }.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unavailable;

    #[test]
    fn a_read_error_keeps_its_type_through_anyhow() {
        let outage = StorageUnavailable {
            operation: "get",
            kind: Kind::Timeout,
        };
        assert_eq!(unavailable(&report(outage.into())), Some(&outage));
        assert_eq!(unavailable(&report(io::Error::other("x").into())), None);
    }
}

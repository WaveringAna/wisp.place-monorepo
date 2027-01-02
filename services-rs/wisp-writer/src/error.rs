use chrono::{DateTime, SecondsFormat};
use thiserror::Error;
use wisp_at::{BlobError, FetchError};

/// Failures the writer itself decides on. Record, blob and SubFS failures keep
/// their own types inside `anyhow::Error`, so callers can classify them.
#[derive(Debug, Error)]
pub enum WriteError {
    /// Raised before a storage write would take the site past its plan limit.
    #[error("Site exceeds logical size limit")]
    SiteLogicalQuota {
        path: String,
        attempted: u64,
        total: u64,
        limit: u64,
    },
    #[error("{}", file_limit_message(path, *limit))]
    FileLogicalSize { path: String, size: u64, limit: u64 },
    #[error("Decompressed data exceeds the {limit}-byte limit")]
    DecompressionLimit { limit: u64 },
    /// Every failed file of the site is waiting out a PDS HTTP 500.
    #[error("Site blob fetch backoff active until {}", iso(*until_ms))]
    SiteBlobBackoff {
        did: String,
        rkey: String,
        until_ms: i64,
        failures: usize,
    },
    #[error("Blob fetch backoff active until {}", iso(*until_ms))]
    BlobBackoff { until_ms: i64 },
    /// Nothing may be read from the repository: it, or the site, was taken down.
    #[error("Site is taken down")]
    TakenDown,
}

impl WriteError {
    /// Limits that a second download of the same bytes cannot fix.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::SiteLogicalQuota { .. }
                | Self::FileLogicalSize { .. }
                | Self::DecompressionLimit { .. }
        )
    }
}

fn file_limit_message(path: &str, limit: u64) -> String {
    if wispplace_core::redirects::is_redirects_file(path) {
        format!("_redirects exceeds the {limit}-byte logical size limit")
    } else {
        "File exceeds logical size limit".into()
    }
}

pub(crate) fn iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn is_terminal(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<WriteError>()
        .is_some_and(WriteError::is_terminal)
}

/// Whether a read was refused because its site or account was taken down.
pub fn is_taken_down(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref(), Some(WriteError::TakenDown))
}

pub(crate) fn backoff_until(error: &anyhow::Error) -> Option<i64> {
    match error.downcast_ref::<WriteError>() {
        Some(WriteError::BlobBackoff { until_ms }) => Some(*until_ms),
        _ => None,
    }
}

pub(crate) fn is_blob_integrity(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<BlobError>(),
        Some(BlobError::Integrity(_))
    )
}

/// A PDS that answers 500 for a blob keeps doing so for a while.
pub(crate) fn is_http_500(error: &anyhow::Error) -> bool {
    let fetch = match error.downcast_ref::<BlobError>() {
        Some(BlobError::Fetch(fetch)) => Some(fetch),
        _ => error.downcast_ref::<FetchError>(),
    };
    fetch.and_then(FetchError::status) == Some(500)
}

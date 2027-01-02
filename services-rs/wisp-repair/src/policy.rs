//! What a failed repair means: whether another attempt can help, and what may be recorded about it.

use chrono::{DateTime, SecondsFormat};
use wisp_at::{Aborted, BlobError, FetchError, LookupError};
use wisp_projection::LockError;
use wisp_writer::WriteError;
use wispplace_core::subfs::ExpansionError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Another attempt at the same input cannot succeed.
    Permanent,
    Transient,
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Permanent => "permanent",
            Self::Transient => "transient",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub class: Class,
    pub code: String,
}

/// A failure this crate decides on itself.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Revalidation failed: {code}")]
pub struct ProcessingError {
    pub class: Class,
    pub code: &'static str,
}

impl ProcessingError {
    pub(crate) fn permanent(code: &'static str) -> Self {
        Self {
            class: Class::Permanent,
            code,
        }
    }
}

pub(crate) struct SiteBackoff {
    pub until_ms: i64,
    pub failures: usize,
}

pub(crate) fn site_backoff(error: &anyhow::Error) -> Option<SiteBackoff> {
    match error.downcast_ref() {
        Some(WriteError::SiteBlobBackoff {
            until_ms, failures, ..
        }) => Some(SiteBackoff {
            until_ms: *until_ms,
            failures: *failures,
        }),
        _ => None,
    }
}

/// Classify without echoing hostile response bodies or URLs. Anything unknown is transient.
pub fn classify(error: &anyhow::Error) -> Failure {
    let permanent = |code: &str| Failure {
        class: Class::Permanent,
        code: code.into(),
    };
    let transient = |code: &str| Failure {
        class: Class::Transient,
        code: code.into(),
    };

    if let Some(error) = error.downcast_ref::<ProcessingError>() {
        return Failure {
            class: error.class,
            code: error.code.into(),
        };
    }
    if let Some(error) = error.downcast_ref::<Aborted>() {
        return transient(aborted_code(error));
    }
    if let Some(error) = error.downcast_ref::<LookupError>() {
        return match error.code() {
            code @ ("INVALID_RECORD" | "MISSING_CID") => permanent(code),
            code => transient(code),
        };
    }
    if let Some(error) = error.downcast_ref::<BlobError>() {
        return match error {
            // The writer already fetched the blob twice before giving up on it.
            BlobError::Integrity(error) => permanent(error.code.as_str()),
            BlobError::Fetch(error) => classify_fetch(error),
        };
    }
    if let Some(error) = error.downcast_ref::<FetchError>() {
        return classify_fetch(error);
    }
    if let Some(error) = error.downcast_ref::<ExpansionError>() {
        return match error.code() {
            code @ "FETCH_FAILED" => transient(code),
            code => permanent(code),
        };
    }
    if let Some(error) = error.downcast_ref::<WriteError>() {
        return match error {
            WriteError::SiteLogicalQuota { .. } => permanent("SITE_LOGICAL_QUOTA"),
            WriteError::FileLogicalSize { .. } => permanent("FILE_LOGICAL_SIZE"),
            WriteError::DecompressionLimit { .. } => permanent("DECOMPRESSION_LIMIT"),
            WriteError::SiteBlobBackoff { .. } | WriteError::BlobBackoff { .. } => {
                transient("BLOB_500_BACKOFF")
            }
            // Lifting the takedown queues the site anew.
            WriteError::TakenDown => permanent("TAKEN_DOWN"),
        };
    }
    if is_invalid_payload(&error.to_string()) {
        return permanent("INVALID_PAYLOAD");
    }
    transient(error_kind(error))
}

fn classify_fetch(error: &FetchError) -> Failure {
    if let Some(status) = error.status() {
        let retryable = matches!(status, 408 | 425 | 429 | 500..);
        let class = if retryable {
            Class::Transient
        } else {
            Class::Permanent
        };
        return Failure {
            class,
            code: format!("HTTP_{status}"),
        };
    }
    let code = match error {
        FetchError::Aborted(reason) => aborted_code(reason),
        FetchError::Transport(_) => "FETCH_FAILED",
        _ => "SafeFetchError",
    };
    Failure {
        class: Class::Transient,
        code: code.into(),
    }
}

fn aborted_code(error: &Aborted) -> &'static str {
    match error {
        Aborted::Deadline => "REVALIDATION_DEADLINE",
        Aborted::TransferBudget { .. } => "TRANSFER_BUDGET_EXCEEDED",
        Aborted::Cancelled => "CANCELLED",
    }
}

/// Untyped complaints about the content itself, which downloading it again will not change.
fn is_invalid_payload(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    let exceeds_limit = message
        .split_once("exceeds ")
        .is_some_and(|(_, rest)| rest.contains("limit"));
    exceeds_limit
        || [
            "marked gzip",
            "valid gzip",
            "logical size",
            "invalid record",
            "invalid subject",
        ]
        .iter()
        .any(|phrase| message.contains(phrase))
}

/// A bounded name for logs and unclassified dead letters.
pub(crate) fn error_kind(error: &anyhow::Error) -> &'static str {
    if let Some(error) = error.downcast_ref::<Aborted>() {
        aborted_code(error)
    } else if error.is::<ProcessingError>() {
        "RevalidationProcessingError"
    } else if error.is::<LookupError>() {
        "AuthoritativeRecordError"
    } else if error.is::<BlobError>() || error.is::<FetchError>() {
        "FetchError"
    } else if error.is::<WriteError>() {
        "WriteError"
    } else if let Some(error) = error.downcast_ref::<LockError>() {
        match error {
            LockError::Acquire { .. } => "SiteWriteLockAcquisitionError",
            LockError::Lost { .. } => "SiteWriteLockLostError",
        }
    } else if error.is::<redis::RedisError>() {
        "RedisError"
    } else {
        "Error"
    }
}

/// What a broken blob's dead letter says about it: bounded identifiers, never response bytes.
pub(crate) fn blob_details(error: &anyhow::Error) -> Option<serde_json::Value> {
    match error.downcast_ref() {
        Some(BlobError::Integrity(error)) => serde_json::to_value(&error.details).ok(),
        _ => None,
    }
}

/// Text that is safe to store and print: no control characters, at most `limit` characters.
pub(crate) fn bounded_text(value: &str, limit: usize) -> String {
    value
        .chars()
        .map(|c| if c.is_ascii_control() { ' ' } else { c })
        .take(limit)
        .collect()
}

pub(crate) fn iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, anyhow};
    use wisp_at::HttpError;

    use super::*;

    fn class_and_code(error: anyhow::Error) -> (Class, String) {
        let failure = classify(&error);
        (failure.class, failure.code)
    }

    #[test]
    fn typed_failures_keep_their_class_through_context() {
        let error = Err::<(), _>(ProcessingError::permanent("MAX_ATTEMPTS")).context("while x");
        assert_eq!(
            class_and_code(error.unwrap_err()),
            (Class::Permanent, "MAX_ATTEMPTS".into())
        );
        let limit = WriteError::DecompressionLimit { limit: 1 };
        assert_eq!(
            class_and_code(limit.into()),
            (Class::Permanent, "DECOMPRESSION_LIMIT".into())
        );
        let backoff = || WriteError::SiteBlobBackoff {
            did: String::new(),
            rkey: String::new(),
            until_ms: 5,
            failures: 2,
        };
        assert_eq!(
            class_and_code(backoff().into()),
            (Class::Transient, "BLOB_500_BACKOFF".into())
        );
        let found = site_backoff(&backoff().into()).unwrap();
        assert_eq!((found.until_ms, found.failures), (5, 2));
    }

    #[test]
    fn a_failed_fetch_is_permanent_only_when_the_server_refused_it() {
        let http = |status| {
            FetchError::Http(HttpError {
                status,
                retry_after: None,
            })
        };
        for (error, class, code) in [
            (http(400), Class::Permanent, "HTTP_400"),
            (http(404), Class::Permanent, "HTTP_404"),
            (http(408), Class::Transient, "HTTP_408"),
            (http(425), Class::Transient, "HTTP_425"),
            (http(429), Class::Transient, "HTTP_429"),
            (http(503), Class::Transient, "HTTP_503"),
            (FetchError::Timeout, Class::Transient, "SafeFetchError"),
            (
                Aborted::Deadline.into(),
                Class::Transient,
                "REVALIDATION_DEADLINE",
            ),
        ] {
            assert_eq!(
                class_and_code(BlobError::from(error).into()),
                (class, code.into())
            );
        }
        let subfs = [
            (
                ExpansionError::FetchFailed,
                Class::Transient,
                "FETCH_FAILED",
            ),
            (
                ExpansionError::MissingRecord,
                Class::Permanent,
                "MISSING_RECORD",
            ),
        ];
        for (error, class, code) in subfs {
            assert_eq!(class_and_code(error.into()), (class, code.into()));
        }
    }

    #[test]
    fn untyped_payload_complaints_are_permanent_and_the_rest_transient() {
        for message in [
            "File is marked gzip but is not",
            "not valid gzip data",
            "Site exceeds logical size limit",
            "Record exceeds the 5-byte limit",
            "Invalid record: no root",
        ] {
            assert_eq!(
                classify(&anyhow!(message)).class,
                Class::Permanent,
                "{message}"
            );
        }
        for message in [
            "connection reset",
            "Response exceeds max size: 5 bytes",
            "limit",
        ] {
            assert_eq!(
                class_and_code(anyhow!(message)),
                (Class::Transient, "Error".into()),
                "{message}"
            );
        }
    }

    #[test]
    fn stored_text_is_bounded_and_printable() {
        assert_eq!(bounded_text("a\nb\u{7f}c\u{e9}", 5), "a b c");
        assert_eq!(bounded_text("\u{e9}\u{e9}\u{e9}", 2), "\u{e9}\u{e9}");
    }
}

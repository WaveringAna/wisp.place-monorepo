//! Blobs, accepted only when they are exactly what the record named.
use crate::{
    At,
    fetch::{FetchError, Opts},
    record::parse_cid,
    res::Resources,
};
use bytes::{Bytes, BytesMut};
use jacquard_api::com_atproto::sync::get_blob::GetBlob;
use jacquard_common::types::{
    cid::{ATP_CID_CODEC, ATP_CID_HASH, Cid},
    did::Did,
};
use reqwest::header::{ACCEPT_ENCODING, HeaderMap, HeaderValue};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{fmt, time::Duration};
use url::Url;
use wispplace_core::constants::MAX_BLOB_SIZE;

const BLOB_TIMEOUT: Duration = Duration::from_secs(300);

/// Which blob to fetch, where from, and which file it is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobSource {
    /// The endpoint requests go to ([`crate::Pds::endpoint`]).
    pub pds: String,
    pub record_cid: String,
    pub path: String,
    pub blob_cid: String,
    pub owner_did: String,
    /// As the record declares it; -1 for a legacy blob without a size.
    pub expected_size: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlobIntegrityCode {
    Missing,
    SizeMismatch,
    CidMismatch,
    InvalidCid,
    UnsupportedCid,
}

impl BlobIntegrityCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "BLOB_MISSING",
            Self::SizeMismatch => "BLOB_SIZE_MISMATCH",
            Self::CidMismatch => "BLOB_CID_MISMATCH",
            Self::InvalidCid => "BLOB_INVALID_CID",
            Self::UnsupportedCid => "BLOB_UNSUPPORTED_CID",
        }
    }
}

/// Safe to persist: bounded identifiers only, never response bytes, URL
/// credentials or query strings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobIntegrityDetails {
    /// Origin only.
    pub pds: String,
    pub record_cid: String,
    pub path: String,
    pub blob_cid: String,
    pub owner_did: String,
    pub expected_size: i64,
    pub actual_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobIntegrityError {
    pub code: BlobIntegrityCode,
    pub details: Box<BlobIntegrityDetails>,
}

impl BlobIntegrityError {
    pub fn new(
        code: BlobIntegrityCode,
        source: &BlobSource,
        actual_size: Option<u64>,
        status: Option<u16>,
    ) -> Self {
        let pds = Url::parse(&source.pds)
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_default();
        Self {
            code,
            details: Box::new(BlobIntegrityDetails {
                pds: bounded(&pds, 512),
                record_cid: bounded(&source.record_cid, 512),
                path: bounded(&source.path, 2048),
                blob_cid: bounded(&source.blob_cid, 512),
                owner_did: bounded(&source.owner_did, 2048),
                expected_size: source.expected_size,
                actual_size,
                status,
            }),
        }
    }
}

impl fmt::Display for BlobIntegrityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Blob integrity failed: {}", self.code.as_str())
    }
}

impl std::error::Error for BlobIntegrityError {}

/// At most `limit` UTF-16 units, as the rows already stored were cut.
fn bounded(text: &str, limit: usize) -> String {
    let mut units = 0;
    text.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= limit
        })
        .map(|c| if c.is_ascii_control() { ' ' } else { c })
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error(transparent)]
    Integrity(#[from] BlobIntegrityError),
    #[error(transparent)]
    Fetch(#[from] FetchError),
}

/// Compares received bytes against the CID and size a record declared.
struct Verifier<'a> {
    source: &'a BlobSource,
    hasher: Sha256,
    size: u64,
}

impl<'a> Verifier<'a> {
    fn new(source: &'a BlobSource) -> Self {
        Self {
            source,
            hasher: Sha256::new(),
            size: 0,
        }
    }

    /// Whether everything so far fits the declared size.
    fn update(&mut self, bytes: &[u8]) -> bool {
        self.size += bytes.len() as u64;
        let fits = i64::try_from(self.size).is_ok_and(|size| size <= self.source.expected_size);
        if fits {
            self.hasher.update(bytes);
        }
        fits
    }

    /// AT Protocol blobs are CIDv1, raw, SHA-256; nothing else is accepted.
    fn finish(self) -> Result<(), BlobIntegrityError> {
        let failed = |code| BlobIntegrityError::new(code, self.source, Some(self.size), None);
        if i64::try_from(self.size) != Ok(self.source.expected_size) {
            return Err(failed(BlobIntegrityCode::SizeMismatch));
        }
        let cid = parse_cid(&self.source.blob_cid);
        let cid = cid.ok_or_else(|| failed(BlobIntegrityCode::InvalidCid))?;
        let supported = cid.version() == jacquard_common::types::cid::IpldCid::default().version()
            && cid.codec() == ATP_CID_CODEC
            && cid.hash().code() == ATP_CID_HASH;
        if !supported {
            return Err(failed(BlobIntegrityCode::UnsupportedCid));
        }
        if cid.hash().digest() != self.hasher.finalize().as_slice() {
            return Err(failed(BlobIntegrityCode::CidMismatch));
        }
        Ok(())
    }
}

/// Check bytes already in memory the way [`At::blob`] checks a download.
pub fn verify_blob(source: &BlobSource, content: &[u8]) -> Result<(), BlobIntegrityError> {
    let mut verifier = Verifier::new(source);
    verifier.update(content);
    verifier.finish()
}

impl At {
    /// Download a blob as stored, still base64 or gzip encoded if it is, and
    /// verify it on the way in.
    pub async fn blob(
        &self,
        source: &BlobSource,
        res: Option<&Resources>,
    ) -> Result<Bytes, BlobError> {
        let request = GetBlob {
            cid: Cid::str(&source.blob_cid),
            did: Did::new(source.owner_did.as_str()).map_err(|_| FetchError::InvalidUrl)?,
        };
        let identity = HeaderValue::from_static("identity");
        let opts = Opts {
            max_size: usize::try_from(MAX_BLOB_SIZE).ok(),
            timeout: BLOB_TIMEOUT,
            headers: HeaderMap::from_iter([(ACCEPT_ENCODING, identity)]),
            ..Opts::default()
        };
        let mut response = self.query(&source.pds, &request, opts, res).await?;
        if !response.is_success() {
            let error = response.http_error();
            if matches!(error.status, 404 | 410) {
                let missing = BlobIntegrityCode::Missing;
                let status = Some(error.status);
                return Err(BlobIntegrityError::new(missing, source, None, status).into());
            }
            return Err(FetchError::from(error).into());
        }

        let mut verifier = Verifier::new(source);
        let expected = usize::try_from(source.expected_size).unwrap_or(0);
        let mut content = BytesMut::with_capacity(response.declared_length().min(expected));
        while let Some(chunk) = response.chunk().await? {
            if verifier.update(&chunk) {
                content.extend_from_slice(&chunk);
            } else {
                // Too long already. The rest only counts towards the size the
                // error reports, so there is no need to hold on to any of it.
                content = BytesMut::new();
            }
        }
        verifier.finish()?;
        if let Some(res) = res {
            res.check().map_err(FetchError::from)?;
        }
        Ok(content.freeze())
    }
}

#[cfg(test)]
mod tests;

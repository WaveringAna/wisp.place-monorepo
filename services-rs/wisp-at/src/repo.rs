//! What an account's PDS says about its `place.wisp.*` records.
use crate::{
    At, Pds,
    fetch::{FetchError, Incoming, Opts},
    record::{InvalidRecord, is_record_key, validate_settings, validate_tree},
    res::{Aborted, Resources},
};
use jacquard_api::com_atproto::repo::{get_record::GetRecord, list_records::ListRecords};
use jacquard_common::{
    types::{ident::AtIdentifier, nsid::Nsid, recordkey::RecordKey},
    xrpc::{CallOptions, XrpcRequest, build_http_request},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{collections::HashSet, io};
use wispplace_core::{
    constants::{FS_COLLECTION, SETTINGS_COLLECTION, SUBFS_COLLECTION},
    subfs::{SubfsSubject, normalize_tree, parse_subfs_subject},
};

/// Records carrying a chunked directory legitimately exceed 100 KiB.
pub const MAX_RECORD_RESPONSE_SIZE: usize = 1024 * 1024;
const MAX_CID_LENGTH: usize = 256;

const MAX_LIST_PAGES: usize = 20;
const MAX_LIST_PAGE_RECORDS: usize = 100;
const MAX_LIST_PAGE_SIZE: usize = 1024 * 1024;
const MAX_LIST_SIZE: usize = 10 * 1024 * 1024;
const MAX_LIST_CURSOR_LENGTH: usize = 4 * 1024;
const MAX_LIST_URI_LENGTH: usize = 4 * 1024;
const MAX_LIST_CID_LENGTH: usize = 512;

/// A validated `place.wisp.fs` record. `root` keeps its JSON form, with every
/// `$type` in place, for `wispplace_core::subfs::expand_subfs`.
#[derive(Clone, Debug, PartialEq)]
pub struct FsRecord {
    pub site: String,
    pub root: Value,
    pub file_count: Option<u64>,
    pub created_at: String,
}

impl FsRecord {
    pub fn parse(mut record: Value) -> Result<Self, InvalidRecord> {
        normalize_tree(&mut record, FS_COLLECTION);
        validate_tree(&record, FS_COLLECTION)?;
        let text = |key: &str| record[key].as_str().unwrap_or_default().to_owned();
        Ok(Self {
            site: text("site"),
            created_at: text("createdAt"),
            // An integer, though possibly spelled `5.0`.
            file_count: record["fileCount"].as_f64().map(|count| count as u64),
            root: record["root"].take(),
        })
    }
}

/// A validated `place.wisp.settings` record. What the record leaves out stays
/// `None`: readers of the stored row have their own defaults.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub directory_listing: Option<bool>,
    pub spa_mode: Option<String>,
    pub custom404: Option<String>,
    pub index_files: Option<Vec<String>>,
    pub clean_urls: Option<bool>,
    pub headers: Option<Vec<CustomHeader>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomHeader {
    pub name: String,
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Everything else the record says, `$type` included: the stored row keeps
    /// header objects as they are.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Settings {
    pub fn parse(record: Value) -> Result<Self, InvalidRecord> {
        validate_settings(&record)?;
        serde_json::from_value(record).map_err(|_| InvalidRecord)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Lookup<R> {
    Present {
        record: R,
        cid: String,
        /// Where the record came from, so its blobs need no second lookup.
        pds: Pds,
    },
    /// `confirmed` when the PDS itself said `RecordNotFound`. A bare 404 may
    /// come from a gateway in front of it, and is no reason to delete a site.
    Absent { confirmed: bool },
}

/// Why it is not known what the PDS has. Always worth another try.
#[derive(Debug, thiserror::Error)]
pub enum LookupError {
    #[error("Record lookup failed: PDS_UNRESOLVED")]
    PdsUnresolved,
    #[error("Record lookup failed: INVALID_RECORD")]
    InvalidRecord,
    #[error("Record lookup failed: MISSING_CID")]
    MissingCid,
    #[error(transparent)]
    Fetch(#[from] FetchError),
}

impl LookupError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::PdsUnresolved => "PDS_UNRESOLVED",
            Self::InvalidRecord => "INVALID_RECORD",
            Self::MissingCid => "MISSING_CID",
            Self::Fetch(_) => "FETCH_FAILED",
        }
    }
}

impl From<Aborted> for LookupError {
    fn from(reason: Aborted) -> Self {
        Self::Fetch(reason.into())
    }
}

impl From<InvalidRecord> for LookupError {
    fn from(_: InvalidRecord) -> Self {
        Self::InvalidRecord
    }
}

/// What the owner's PDS says about a site the edge has no row for. `Absent`
/// covers every answer ingestion would refuse for good as well.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SiteState {
    Present,
    Absent,
    Unknown,
}

/// What the owner's PDS says about the repo behind a site. `pds` is what the
/// DID document named at the time, so a migration shows as another value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepoProbe {
    Present,
    RecordAbsent {
        pds: String,
    },
    RepoAbsent {
        pds: String,
    },
    /// The PLC directory answered 410 for the DID.
    DidTombstoned,
    Unavailable {
        reason: String,
    },
}

impl RepoProbe {
    fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub rkey: String,
    pub cid: String,
}

/// A listing is complete or it is one of these; never partial.
#[derive(Debug, thiserror::Error)]
pub enum ListError {
    #[error("Site record listing failed: INVALID_DID")]
    InvalidDid,
    #[error("Site record listing failed: PDS_UNRESOLVED")]
    PdsUnresolved,
    #[error("Site record listing failed: MALFORMED_PAGE")]
    MalformedPage,
    #[error("Site record listing failed: PAGE_LIMIT")]
    PageLimit,
    #[error("Site record listing failed: LOGICAL_SIZE_LIMIT")]
    LogicalSizeLimit,
    #[error("Site record listing failed: CURSOR_LIMIT")]
    CursorLimit,
    #[error("Site record listing failed: REPEATED_CURSOR")]
    RepeatedCursor,
    #[error("Site record listing failed: INVALID_URI")]
    InvalidUri,
    #[error("Site record listing failed: INVALID_RECORD")]
    InvalidRecord,
    #[error(transparent)]
    Fetch(#[from] FetchError),
}

impl ListError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidDid => "INVALID_DID",
            Self::PdsUnresolved => "PDS_UNRESOLVED",
            Self::MalformedPage => "MALFORMED_PAGE",
            Self::PageLimit => "PAGE_LIMIT",
            Self::LogicalSizeLimit => "LOGICAL_SIZE_LIMIT",
            Self::CursorLimit => "CURSOR_LIMIT",
            Self::RepeatedCursor => "REPEATED_CURSOR",
            Self::InvalidUri => "INVALID_URI",
            Self::InvalidRecord => "INVALID_RECORD",
            Self::Fetch(_) => "FETCH_FAILED",
        }
    }
}

impl From<Aborted> for ListError {
    fn from(reason: Aborted) -> Self {
        Self::Fetch(reason.into())
    }
}

/// An XRPC error body, `{"error": "RecordNotFound", "message": "..."}`.
fn xrpc_error(body: &Value) -> &str {
    body.get("error").and_then(Value::as_str).unwrap_or("")
}

fn field_text(row: &Value, key: &str) -> Option<String> {
    row.get(key)?.as_str().map(str::to_owned)
}

impl At {
    /// Send a typed XRPC query to a PDS through the checked client.
    pub(crate) async fn query<R: XrpcRequest + Serialize>(
        &self,
        pds: &str,
        request: &R,
        opts: Opts,
        res: Option<&Resources>,
    ) -> Result<Incoming, FetchError> {
        use jacquard_common::deps::fluent_uri::Uri;
        let base = Uri::parse(pds).map_err(|_| FetchError::InvalidUrl)?;
        let request = build_http_request(&base, request, &CallOptions::default())
            .map_err(|_| FetchError::InvalidUrl)?;
        let mut headers = request.headers().clone();
        headers.extend(opts.headers);
        let opts = Opts {
            headers,
            allow_localhost: true,
            ..opts
        };
        self.client
            .open(&request.uri().to_string(), &opts, res)
            .await
    }

    async fn get_record(
        &self,
        pds: &str,
        repo: &str,
        collection: &str,
        rkey: &str,
        res: Option<&Resources>,
    ) -> Result<Incoming, FetchError> {
        let invalid = |_| FetchError::InvalidUrl;
        let request = GetRecord {
            cid: None,
            collection: Nsid::new(collection).map_err(invalid)?,
            repo: AtIdentifier::new(repo).map_err(invalid)?,
            rkey: RecordKey::any(rkey).map_err(invalid)?,
        };
        let opts = Opts {
            max_size: Some(MAX_RECORD_RESPONSE_SIZE),
            ..Opts::default()
        };
        self.query(pds, &request, opts, res).await
    }

    /// Whether the owner's PDS has a valid record for a site. The caller
    /// bounds the time by dropping the future.
    pub async fn lookup_site(&self, did: &str, rkey: &str) -> SiteState {
        let Ok(lookup) = self.find_pds(did, None).await else {
            return SiteState::Unknown;
        };
        let Some(pds) = lookup.pds else {
            // PLC answers 404 for a DID it never saw and 410 for a tombstone.
            let missing = did.starts_with("did:plc:") && matches!(lookup.status, 404 | 410);
            return if missing {
                SiteState::Absent
            } else {
                SiteState::Unknown
            };
        };
        let response = match self.get_record(&pds, did, FS_COLLECTION, rkey, None).await {
            Ok(response) => response,
            // No PDS can have a record under a key that is not one.
            Err(_) if !is_record_key(rkey) => return SiteState::Absent,
            Err(_) => return SiteState::Unknown,
        };
        if !response.is_success() {
            return match response.status() {
                408 | 425 | 429 | 500.. => SiteState::Unknown,
                _ => SiteState::Absent,
            };
        }
        let Ok(mut body) = response.json::<Value>().await else {
            return SiteState::Unknown;
        };
        let has_cid = body
            .get("cid")
            .and_then(Value::as_str)
            .is_some_and(|cid| !cid.is_empty());
        let record = body.get_mut("value").map(Value::take);
        match record.map(FsRecord::parse) {
            Some(Ok(_)) if has_cid => SiteState::Present,
            _ => SiteState::Absent,
        }
    }

    async fn record<R>(
        &self,
        pds: Pds,
        (did, collection, rkey): (&str, &str, &str),
        res: Option<&Resources>,
        parse: impl FnOnce(Value) -> Result<R, InvalidRecord>,
    ) -> Result<Lookup<R>, LookupError> {
        let response = self
            .get_record(&pds.endpoint, did, collection, rkey, res)
            .await?;
        if !response.is_success() {
            return absence(response).await;
        }
        let mut body = response.json::<Map<String, Value>>().await?;
        let record = parse(body.remove("value").ok_or(FetchError::Json(None))?)?;
        match body.remove("cid") {
            Some(Value::String(cid)) if (1..=MAX_CID_LENGTH).contains(&cid.len()) => {
                Ok(Lookup::Present { record, cid, pds })
            }
            _ => Err(LookupError::MissingCid),
        }
    }

    /// The site record as its owner's PDS has it now.
    pub async fn site_record(
        &self,
        did: &str,
        rkey: &str,
        res: Option<&Resources>,
    ) -> Result<Lookup<FsRecord>, LookupError> {
        let pds = self.pds(did, res).await?;
        let pds = pds.ok_or(LookupError::PdsUnresolved)?;
        self.record(pds, (did, FS_COLLECTION, rkey), res, FsRecord::parse)
            .await
    }

    /// The settings record as its owner's PDS has it now. Pass `pds` when it
    /// is already known.
    pub async fn settings_record(
        &self,
        did: &str,
        rkey: &str,
        pds: Option<&Pds>,
        res: Option<&Resources>,
    ) -> Result<Lookup<Settings>, LookupError> {
        let pds = match pds {
            Some(pds) => Some(pds.clone()),
            None => self.pds(did, res).await?,
        };
        let pds = pds.ok_or(LookupError::PdsUnresolved)?;
        self.record(pds, (did, SETTINGS_COLLECTION, rkey), res, Settings::parse)
            .await
    }

    /// The raw value of a SubFS record, for `expand_subfs` to count and
    /// validate. `None` when the response has no value; any other answer than
    /// success is an error, a missing record included.
    pub async fn subfs_record(
        &self,
        pds: &Pds,
        subject: &SubfsSubject,
        res: Option<&Resources>,
    ) -> Result<Option<Value>, FetchError> {
        let SubfsSubject { repo, rkey, .. } = subject;
        let response = self
            .get_record(&pds.endpoint, repo, SUBFS_COLLECTION, rkey, res)
            .await?;
        let mut body = response.success()?.json::<Map<String, Value>>().await?;
        Ok(body.remove("value"))
    }

    /// Ask afresh whether a site's repo still exists. Every failure is
    /// `Unavailable`.
    pub async fn probe_repo(&self, did: &str, rkey: &str, res: Option<&Resources>) -> RepoProbe {
        self.try_probe_repo(did, rkey, res)
            .await
            .unwrap_or_else(|_| RepoProbe::unavailable("FETCH_FAILED"))
    }

    async fn try_probe_repo(
        &self,
        did: &str,
        rkey: &str,
        res: Option<&Resources>,
    ) -> Result<RepoProbe, FetchError> {
        let lookup = self.find_pds(did, res).await?;
        let Some(advertised) = lookup.pds else {
            return Ok(if did.starts_with("did:plc:") && lookup.status == 410 {
                RepoProbe::DidTombstoned
            } else {
                RepoProbe::unavailable("PDS_UNRESOLVED")
            });
        };
        let Pds {
            endpoint,
            advertised: pds,
        } = self.reachable(advertised);
        let response = self
            .get_record(&endpoint, did, FS_COLLECTION, rkey, res)
            .await?;
        match response.status() {
            200..=299 => return Ok(RepoProbe::Present),
            400 => {}
            status => return Ok(RepoProbe::unavailable(format!("HTTP_{status}"))),
        }
        // A malformed or oversized body is not evidence of anything.
        let body = response.json::<Value>().await.unwrap_or_default();
        let message = body.get("message").and_then(Value::as_str).unwrap_or("");
        Ok(match xrpc_error(&body) {
            "RecordNotFound" => RepoProbe::RecordAbsent { pds },
            "RepoNotFound" => RepoProbe::RepoAbsent { pds },
            // The older reference PDS.
            "InvalidRequest" if message.starts_with("Could not find repo") => {
                RepoProbe::RepoAbsent { pds }
            }
            reason @ ("RepoDeactivated" | "RepoTakendown" | "RepoSuspended") => {
                RepoProbe::unavailable(reason)
            }
            _ => RepoProbe::unavailable("HTTP_400"),
        })
    }

    /// Every site an account has published, read from its PDS. The records are
    /// validated, but only their keys are kept.
    pub async fn list_sites(
        &self,
        did: &str,
        res: Option<&Resources>,
    ) -> Result<Vec<Listed>, ListError> {
        // The same DID grammar a SubFS subject has.
        if parse_subfs_subject(&format!("at://{did}/{SUBFS_COLLECTION}/x")).is_err() {
            return Err(ListError::InvalidDid);
        }
        let pds = self.pds(did, res).await?.ok_or(ListError::PdsUnresolved)?;
        let mut sites = Vec::new();
        let mut seen = HashSet::new();
        let mut cursor: Option<String> = None;
        let mut total_size = 0;
        for _ in 0..MAX_LIST_PAGES {
            let page = self
                .list_page(&pds.endpoint, did, cursor.as_deref(), res)
                .await?;
            total_size += json_length(&page);
            let (rows, next) = parse_page(page)?;
            if total_size > MAX_LIST_SIZE {
                return Err(ListError::LogicalSizeLimit);
            }
            for row in rows {
                sites.push(parse_row(row, did)?);
            }
            let Some(next) = next else {
                return Ok(sites);
            };
            if !seen.insert(next.clone()) {
                return Err(ListError::RepeatedCursor);
            }
            cursor = Some(next);
        }
        Err(ListError::PageLimit)
    }

    async fn list_page(
        &self,
        pds: &str,
        did: &str,
        cursor: Option<&str>,
        res: Option<&Resources>,
    ) -> Result<Value, FetchError> {
        let request = ListRecords {
            collection: Nsid::new(FS_COLLECTION).map_err(|_| FetchError::InvalidUrl)?,
            cursor,
            limit: Some(MAX_LIST_PAGE_RECORDS as i64),
            repo: AtIdentifier::new(did).map_err(|_| FetchError::InvalidUrl)?,
            reverse: None,
        };
        let opts = Opts {
            max_size: Some(MAX_LIST_PAGE_SIZE),
            ..Opts::default()
        };
        let response = self.query(pds, &request, opts, res).await?;
        response.success()?.json().await
    }
}

/// A PDS reports a missing record as 400 `RecordNotFound`, some gateways as
/// 404. Any other refusal (a deactivated repo, say) is not absence.
async fn absence<R>(response: Incoming) -> Result<Lookup<R>, LookupError> {
    let error = response.http_error();
    if !matches!(error.status, 400 | 404) {
        return Err(FetchError::from(error).into());
    }
    let confirmed = match response.json::<Value>().await {
        Ok(body) => xrpc_error(&body) == "RecordNotFound",
        Err(FetchError::Aborted(reason)) => return Err(reason.into()),
        Err(_) => false,
    };
    if confirmed || error.status == 404 {
        Ok(Lookup::Absent { confirmed })
    } else {
        Err(FetchError::from(error).into())
    }
}

/// The page's size as compact JSON, whatever whitespace it was sent with.
fn json_length(page: &Value) -> usize {
    struct Counter(usize);
    impl io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    // Neither the counter nor a `Value` can fail to serialize.
    let _ = serde_json::to_writer(&mut counter, page);
    counter.0
}

fn parse_page(page: Value) -> Result<(Vec<Value>, Option<String>), ListError> {
    let Value::Object(mut page) = page else {
        return Err(ListError::MalformedPage);
    };
    let rows = match page.remove("records") {
        Some(Value::Array(rows)) if rows.len() <= MAX_LIST_PAGE_RECORDS => rows,
        _ => return Err(ListError::MalformedPage),
    };
    let cursor = match page.remove("cursor") {
        None => None,
        Some(Value::String(cursor)) => Some(cursor),
        Some(_) => return Err(ListError::MalformedPage),
    };
    let within = |cursor: &String| (1..=MAX_LIST_CURSOR_LENGTH).contains(&cursor.len());
    if !cursor.as_ref().is_none_or(within) {
        return Err(ListError::CursorLimit);
    }
    Ok((rows, cursor))
}

fn parse_row(mut row: Value, did: &str) -> Result<Listed, ListError> {
    let uri = field_text(&row, "uri").ok_or(ListError::InvalidRecord)?;
    let cid = field_text(&row, "cid").ok_or(ListError::InvalidRecord)?;
    let printable = !cid.bytes().any(|b| b <= b' ' || b == 0x7f);
    if !(1..=MAX_LIST_CID_LENGTH).contains(&cid.len()) || !printable {
        return Err(ListError::InvalidRecord);
    }
    let value = row.get_mut("value").ok_or(ListError::InvalidRecord)?;
    let rkey = uri
        .strip_prefix("at://")
        .and_then(|rest| rest.strip_prefix(did))
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|rest| rest.strip_prefix(FS_COLLECTION))
        .and_then(|rest| rest.strip_prefix('/'))
        .filter(|rkey| uri.len() <= MAX_LIST_URI_LENGTH && is_record_key(rkey))
        .ok_or(ListError::InvalidUri)?;
    FsRecord::parse(value.take()).map_err(|_| ListError::InvalidRecord)?;
    Ok(Listed {
        rkey: rkey.to_owned(),
        cid,
    })
}

#[cfg(test)]
mod tests;

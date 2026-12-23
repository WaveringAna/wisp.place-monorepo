//! The object store, through the official SDK: the retry policy, error codes and credential chain
//! are the ones the TypeScript services get from its JavaScript counterpart.
use crate::{
    config::S3Config,
    health::Kind,
    metadata::{Metadata, Object, Source, short_digest},
    stats::TierSize,
};
use aws_sdk_s3::{
    Client,
    config::{
        BehaviorVersion, ConfigBag, Credentials, Intercept, Region, RuntimeComponents,
        interceptors::BeforeDeserializationInterceptorContextRef, retry::RetryConfig,
        timeout::TimeoutConfig,
    },
    error::{BoxError, DisplayErrorContext, ProvideErrorMetadata, SdkError},
    primitives::{ByteStream, SdkBody},
    types::{Delete, MetadataDirective, ObjectIdentifier},
};
use aws_smithy_http_client::tls::{Provider, rustls_provider::CryptoMode};
use bytes::{Bytes, BytesMut};
use std::{
    collections::{HashMap, HashSet},
    error::Error as StdError,
    io,
    ops::Range,
    time::{Duration, Instant},
};
use wispplace_core::redirects::encode_component;

/// A list that never ends (a broken continuation token) stops here.
const MAX_LIST_PAGES: usize = 10_000;
const DELETE_BATCH: usize = 1_000;
/// Per attempt, until response headers. Only for requests without a body to upload.
const READ_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(30);
/// Until response headers for part of an object, whose reader has the whole one open meanwhile.
const RANGE_TIMEOUT: Duration = Duration::from_secs(3);

/// A failed request. `name` is the service's error code or a transport class, and `Display`
/// says no more than that: driver messages can carry the endpoint, bucket and key.
#[derive(Clone, Debug, thiserror::Error)]
#[error("S3 {operation} failed: {name}{}", .status.map(|s| format!(" {s}")).unwrap_or_default())]
pub(crate) struct Failure {
    pub operation: &'static str,
    pub name: String,
    pub status: Option<u16>,
    pub kind: Kind,
    /// Tells failures apart in logs without repeating their text.
    pub digest: String,
}

impl Failure {
    fn local(operation: &'static str, name: &str) -> Self {
        Self {
            operation,
            name: name.into(),
            status: None,
            kind: Kind::Unknown,
            digest: short_digest(name),
        }
    }

    /// The object is not there (as opposed to the bucket, or an answer we could not get).
    pub fn is_missing(&self) -> bool {
        matches!(self.name.as_str(), "NoSuchKey" | "NotFound")
    }

    fn is_conditional(&self) -> bool {
        self.name == "PreconditionFailed" || self.status == Some(412)
    }
}

fn chain<'a>(
    error: &'a (dyn StdError + 'static),
) -> impl Iterator<Item = &'a (dyn StdError + 'static)> {
    std::iter::successors(Some(error), |&e| e.source())
}

/// The class of a request that got no usable answer.
fn transport_class(error: &(dyn StdError + 'static)) -> (&'static str, Kind) {
    if chain(error).any(|e| e.is::<aws_credential_types::provider::error::CredentialsError>()) {
        return ("CredentialsProviderError", Kind::Authentication);
    }
    let io = chain(error)
        .filter_map(|e| e.downcast_ref::<io::Error>())
        .last();
    match io.map(io::Error::kind) {
        Some(io::ErrorKind::TimedOut) => ("ETIMEDOUT", Kind::Timeout),
        Some(io::ErrorKind::ConnectionRefused) => ("ECONNREFUSED", Kind::Network),
        Some(io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe) => {
            ("ECONNRESET", Kind::Network)
        }
        _ => ("NetworkingError", Kind::Network),
    }
}

fn failure<E>(operation: &'static str, error: &SdkError<E>) -> Failure
where
    E: ProvideErrorMetadata + StdError + Send + Sync + 'static,
{
    let status = error.raw_response().map(|r| r.status().as_u16());
    let (name, kind) = match error {
        SdkError::TimeoutError(_) => ("TimeoutError".to_owned(), Kind::Timeout),
        SdkError::DispatchFailure(cause) if cause.is_timeout() => {
            ("TimeoutError".to_owned(), Kind::Timeout)
        }
        SdkError::ServiceError(cause) => {
            let name = cause.err().code().unwrap_or("UnknownError").to_owned();
            let kind = match (name.as_str(), status) {
                (_, Some(401 | 403))
                | (
                    "AccessDenied"
                    | "ExpiredToken"
                    | "InvalidAccessKeyId"
                    | "SignatureDoesNotMatch"
                    | "Unauthorized",
                    _,
                ) => Kind::Authentication,
                ("RequestTimeout", _) => Kind::Timeout,
                (_, Some(500..=599)) => Kind::Service,
                _ => Kind::Unknown,
            };
            (name, kind)
        }
        other => {
            let (name, kind) = transport_class(other);
            (name.to_owned(), kind)
        }
    };
    let digest = short_digest(&format!("{name}\0{}", DisplayErrorContext(error)));
    Failure {
        operation,
        name: name
            .chars()
            .filter(char::is_ascii_graphic)
            .take(48)
            .collect(),
        status,
        kind,
        digest,
    }
}

/// How an object was opened: read whole if it was within the caller's limit.
pub(crate) enum Opened {
    Full(Object),
    Stream(Box<S3Object>),
}

/// An object whose headers have arrived.
pub(crate) struct S3Object {
    pub info: Metadata,
    /// Length of the body as the store announced it.
    pub len: Option<u64>,
    pub etag: Option<String>,
    body: ByteStream,
}

/// An object another tool uploaded has none of our metadata, and is served as it is. TypeScript's
/// attempts to undo base64 and gzip on such objects never ran: its SDK always supplies a metadata
/// map, if an empty one.
fn metadata_of(raw: Option<&HashMap<String, String>>) -> Metadata {
    raw.map_or_else(|| Metadata::from_s3(&HashMap::new()), Metadata::from_s3)
}

impl S3Object {
    pub async fn chunk(&mut self) -> io::Result<Option<Bytes>> {
        self.body.try_next().await.map_err(io::Error::other)
    }

    /// Read the whole body into one allocation of its own, so a cached small body does not keep a
    /// larger network buffer alive.
    pub async fn collect(mut self) -> io::Result<(Bytes, Metadata)> {
        let mut data = BytesMut::with_capacity(self.len.unwrap_or(0).min(1 << 28) as usize);
        while let Some(chunk) = self.chunk().await? {
            data.extend_from_slice(&chunk);
        }
        if self.len.is_some_and(|len| len != data.len() as u64) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok((data.freeze(), self.info))
    }
}

/// Fails a range request that succeeds with anything but 206. The SDK takes every 2xx for an answer
/// and does not say which it was.
#[derive(Debug)]
struct RequirePartial;

impl Intercept for RequirePartial {
    fn name(&self) -> &'static str {
        "RequirePartial"
    }

    fn read_before_deserialization(
        &self,
        context: &BeforeDeserializationInterceptorContextRef<'_>,
        _: &RuntimeComponents,
        _: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        let status = context.response().status();
        if status.is_success() && status.as_u16() != 206 {
            return Err("a range was not answered with partial content".into());
        }
        Ok(())
    }
}

/// Reports one request to metrics, and public reads to the log.
struct Request {
    operation: &'static str,
    started: Instant,
    log_key: Option<String>,
}

pub(crate) struct S3 {
    client: Client,
    bucket: String,
    prefix: String,
    /// Log one line per GetObject, so repeat cold reads can be counted. Public hosting only.
    log_reads: bool,
}

impl S3 {
    pub async fn new(config: &S3Config, log_reads: bool) -> Self {
        let http = aws_smithy_http_client::Builder::new()
            .tls_provider(Provider::Rustls(CryptoMode::Ring))
            .build_https();
        let mut builder = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(config.region.clone()))
            .http_client(http.clone())
            .force_path_style(config.force_path_style);
        builder.set_endpoint_url(config.endpoint.clone());
        builder = match &config.credentials {
            Some((id, secret)) => builder.credentials_provider(Credentials::new(
                id,
                secret,
                None,
                None,
                "environment",
            )),
            None => {
                let shared = aws_config::defaults(BehaviorVersion::latest())
                    .region(Region::new(config.region.clone()))
                    .http_client(http)
                    .load()
                    .await;
                builder.set_credentials_provider(shared.credentials_provider());
                builder
            }
        };
        Self {
            client: Client::from_conf(builder.build()),
            bucket: config.bucket.clone(),
            prefix: config.prefix.clone(),
            log_reads,
        }
    }

    fn object_key(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }

    fn start(&self, operation: &'static str, object_key: Option<&str>) -> Request {
        Request {
            operation,
            started: Instant::now(),
            log_key: object_key
                .filter(|_| self.log_reads && operation == "GetObject")
                .map(str::to_owned),
        }
    }

    fn read_timeout() -> aws_sdk_s3::config::Builder {
        aws_sdk_s3::Config::builder().timeout_config(
            TimeoutConfig::builder()
                .operation_attempt_timeout(READ_ATTEMPT_TIMEOUT)
                .build(),
        )
    }

    pub async fn get(&self, key: &str) -> Result<Option<S3Object>, Failure> {
        let object_key = self.object_key(key);
        let request = self.start("GetObject", Some(&object_key));
        let sent = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(object_key)
            .customize()
            .config_override(Self::read_timeout())
            .send()
            .await;
        let Some(response) = missing_ok(request.finish(sent))? else {
            return Ok(None);
        };
        let len = response
            .content_length()
            .and_then(|n| u64::try_from(n).ok());
        Ok(Some(S3Object {
            info: metadata_of(response.metadata.as_ref()),
            len,
            etag: response.e_tag,
            body: response.body,
        }))
    }

    /// Read `range` of the object that had this metadata and ETag. `None` unless the store answers
    /// with exactly that; it is asked once, since the caller has another way to the bytes.
    pub async fn get_range(
        &self,
        info: &Metadata,
        etag: &str,
        range: Range<u64>,
    ) -> Option<S3Object> {
        let last = range.end.checked_sub(1)?;
        let request = self.start("GetObjectRange", None);
        let sent = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(self.object_key(&info.key))
            .range(format!("bytes={}-{last}", range.start))
            .if_match(etag)
            .customize()
            .interceptor(RequirePartial)
            .config_override(
                aws_sdk_s3::Config::builder()
                    .retry_config(RetryConfig::disabled())
                    .timeout_config(
                        TimeoutConfig::builder()
                            .operation_timeout(RANGE_TIMEOUT)
                            .build(),
                    ),
            )
            .send()
            .await;
        let response = request.finish(sent).ok()?;
        let len = range.end - range.start;
        let part = format!("bytes {}-{last}/{}", range.start, info.size);
        let current = metadata_of(response.metadata.as_ref());
        let is_exact = response.content_range() == Some(part.as_str())
            && response.content_length() == i64::try_from(len).ok()
            && response.e_tag() == Some(etag)
            && current.checksum == info.checksum
            && current.custom == info.custom;
        is_exact.then(|| S3Object {
            info: current,
            len: Some(len),
            etag: response.e_tag,
            body: response.body,
        })
    }

    /// Open an object, reading one of up to `full_limit` bytes to its end.
    pub async fn open(&self, key: &str, full_limit: u64) -> Result<Option<Opened>, Failure> {
        let Some(object) = self.get(key).await? else {
            return Ok(None);
        };
        if object.len.unwrap_or(u64::MAX) > full_limit {
            return Ok(Some(Opened::Stream(Box::new(object))));
        }
        let (data, info) = object.collect().await.map_err(|error| {
            let (name, kind) = transport_class(&error);
            Failure {
                kind,
                digest: short_digest(&format!("{name}\0{error}")),
                ..Failure::local("GetObject", name)
            }
        })?;
        let info = crate::describe(info, key, data.len() as u64);
        Ok(Some(Opened::Full(Object::from_parts(
            data,
            info,
            Source::Cold,
        ))))
    }

    /// Metadata and ETag, without the body.
    async fn head(&self, key: &str) -> Result<Option<(Metadata, Option<String>)>, Failure> {
        let object_key = self.object_key(key);
        let request = self.start("HeadObject", Some(&object_key));
        let sent = self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(object_key)
            .customize()
            .config_override(Self::read_timeout())
            .send()
            .await;
        let Some(response) = missing_ok(request.finish(sent))? else {
            return Ok(None);
        };
        let info = metadata_of(response.metadata.as_ref());
        Ok(Some((info, response.e_tag)))
    }

    pub async fn metadata(&self, key: &str) -> Result<Option<Metadata>, Failure> {
        Ok(self.head(key).await?.map(|(info, _)| info))
    }

    pub async fn put(&self, info: &Metadata, data: Bytes) -> Result<(), Failure> {
        let object_key = self.object_key(&info.key);
        let request = self.start("PutObject", Some(&object_key));
        let sent = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(object_key)
            .content_length(data.len() as i64)
            .set_metadata(Some(info.to_s3()))
            .body(ByteStream::new(SdkBody::from(data)))
            .send()
            .await;
        request.finish(sent).map(drop)
    }

    pub async fn delete(&self, key: &str) -> Result<(), Failure> {
        let object_key = self.object_key(key);
        let request = self.start("DeleteObject", Some(&object_key));
        let sent = self
            .client
            .delete_object()
            .bucket(&self.bucket)
            .key(object_key)
            .send()
            .await;
        missing_ok(request.finish(sent)).map(drop)
    }

    /// Delete many keys in as few requests as the protocol allows.
    pub async fn delete_many(&self, keys: &[String]) -> Result<(), Failure> {
        for batch in keys.chunks(DELETE_BATCH) {
            let request = self.start("DeleteObjects", None);
            let objects = batch
                .iter()
                .map(|key| {
                    ObjectIdentifier::builder()
                        .key(self.object_key(key))
                        .build()
                })
                .collect::<Result<_, _>>()
                .expect("every identifier has a key");
            let delete = Delete::builder()
                .set_objects(Some(objects))
                .build()
                .expect("objects are set");
            let sent = self
                .client
                .delete_objects()
                .bucket(&self.bucket)
                .delete(delete)
                .send()
                .await;
            if !request.finish(sent)?.errors().is_empty() {
                return Err(Failure::local("DeleteObjects", "PartialDelete"));
            }
        }
        Ok(())
    }

    /// Copy `from` to `to` under new metadata, provided `from` is still the object whose checksum
    /// the caller saw. The copy itself is fenced on the ETag, so a store that returns none cannot
    /// make that promise and counts as changed.
    pub async fn copy(
        &self,
        from: &str,
        to: &Metadata,
        expected_checksum: &str,
    ) -> Result<bool, Failure> {
        let Some((current, Some(etag))) = self.head(from).await? else {
            return Ok(false);
        };
        if current.checksum != expected_checksum {
            return Ok(false);
        }
        let path: Vec<_> = self
            .object_key(from)
            .split('/')
            .map(|s| encode_component(s, true))
            .collect();
        let object_key = self.object_key(&to.key);
        let request = self.start("CopyObject", Some(&object_key));
        let sent = self
            .client
            .copy_object()
            .bucket(&self.bucket)
            .key(object_key)
            .copy_source(format!("{}/{}", self.bucket, path.join("/")))
            .copy_source_if_match(etag)
            .set_metadata(Some(to.to_s3()))
            .metadata_directive(MetadataDirective::Replace)
            .send()
            .await;
        match request.finish(sent) {
            Ok(_) => Ok(true),
            Err(error) if error.is_missing() || error.is_conditional() => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub async fn list(&self, prefix: &str) -> Result<Vec<String>, Failure> {
        let mut keys = Vec::new();
        self.pages(prefix, |key, _| {
            keys.push(key.strip_prefix(&self.prefix).unwrap_or(key).to_owned());
        })
        .await?;
        Ok(keys)
    }

    pub async fn size(&self) -> Result<TierSize, Failure> {
        let mut total = TierSize::default();
        self.pages("", |_, bytes| {
            total.items += 1;
            total.bytes += bytes;
        })
        .await?;
        Ok(total)
    }

    /// Visit every object under `prefix`, or fail: a list cut short must not pass for a full one.
    async fn pages(&self, prefix: &str, mut visit: impl FnMut(&str, u64)) -> Result<(), Failure> {
        const OPERATION: &str = "ListObjectsV2";
        let mut token: Option<String> = None;
        let mut seen = HashSet::new();
        for _ in 0..MAX_LIST_PAGES {
            let request = self.start(OPERATION, None);
            let sent = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(self.object_key(prefix))
                .set_continuation_token(token.take())
                .customize()
                .config_override(Self::read_timeout())
                .send()
                .await;
            let page = request.finish(sent)?;
            for object in page.contents() {
                if let Some(key) = object.key() {
                    visit(key, object.size().unwrap_or(0).max(0) as u64);
                }
            }
            match page.next_continuation_token {
                Some(next) if !seen.insert(next.clone()) => {
                    return Err(Failure::local(OPERATION, "RepeatedContinuationToken"));
                }
                Some(next) => token = Some(next),
                None if page.is_truncated == Some(true) => {
                    return Err(Failure::local(OPERATION, "MissingContinuationToken"));
                }
                None => return Ok(()),
            }
        }
        Err(Failure::local(OPERATION, "PageLimitExceeded"))
    }
}

fn missing_ok<T>(result: Result<T, Failure>) -> Result<Option<T>, Failure> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.is_missing() => Ok(None),
        Err(error) => Err(error),
    }
}

impl Request {
    /// The time covers retries and ends at the response headers, before a body streams.
    fn finish<T, E>(self, sent: Result<T, SdkError<E>>) -> Result<T, Failure>
    where
        E: ProvideErrorMetadata + StdError + Send + Sync + 'static,
    {
        let duration_ms = self.started.elapsed().as_secs_f64() * 1000.0;
        let result = sent.map_err(|error| failure(self.operation, &error));
        let (outcome, error) = match &result {
            Ok(_) => ("ok", None),
            Err(error) if error.is_missing() => ("not-found", None),
            Err(error) => (
                "error",
                Some(match error.status {
                    Some(status) => format!("{} {status}", error.name),
                    None => error.name.clone(),
                }),
            ),
        };
        metrics::histogram!("s3_request_duration_ms", "operation" => self.operation, "outcome" => outcome)
            .record(duration_ms);
        if let Some(key) = self.log_key {
            // Never the key itself: it can name a site's file.
            tracing::info!(
                keyHash = short_digest(&key),
                keyKind = key_kind(&key),
                outcome,
                durationMs = duration_ms.round() as u64,
                error,
                "[S3] GetObject"
            );
        }
        result
    }
}

fn key_kind(key: &str) -> &'static str {
    if key.contains("/.rewritten/") {
        "rewritten"
    } else if key.starts_with("cas/") || key.contains("/cas/") {
        "cas"
    } else {
        "other"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::now_ms;

    #[test]
    fn keys_are_logged_by_kind_only() {
        assert_eq!(key_kind("sites/did/s/.rewritten/a.html"), "rewritten");
        assert_eq!(key_kind("sites/cas/baf.css"), "cas");
        assert_eq!(key_kind("sites/broadcas/x"), "other");
    }

    /// Runs against a real S3-compatible server when `WISP_STORE_TEST_S3_ENDPOINT` names one,
    /// with `WISP_STORE_TEST_S3_ACCESS_KEY` and `WISP_STORE_TEST_S3_SECRET_KEY`.
    #[tokio::test]
    async fn a_real_server_accepts_every_request() {
        let Ok(endpoint) = std::env::var("WISP_STORE_TEST_S3_ENDPOINT") else {
            eprintln!("skipped: WISP_STORE_TEST_S3_ENDPOINT is not set");
            return;
        };
        let secret = |name| std::env::var(name).expect(name);
        let config = S3Config {
            bucket: "test-store".into(),
            prefix: format!("run-{}-{}/", std::process::id(), now_ms()),
            region: "us-east-1".into(),
            endpoint: Some(endpoint),
            force_path_style: true,
            credentials: Some((
                secret("WISP_STORE_TEST_S3_ACCESS_KEY"),
                secret("WISP_STORE_TEST_S3_SECRET_KEY"),
            )),
        };
        let s3 = S3::new(&config, true).await;
        let _ = s3
            .client
            .create_bucket()
            .bucket(&config.bucket)
            .send()
            .await;

        let key = "did:plc:x/site/a b+c (1)!'*é😀%25.html";
        let custom = HashMap::from([("mimeType".to_owned(), "text/html; x=\"é\"".to_owned())]);
        let body = Bytes::from(vec![7; 9 * 1024 * 1024]);
        let info = Metadata::for_body(key, &body, custom);
        s3.put(&info, body.clone()).await.unwrap();
        let (read, read_info) = s3.get(key).await.unwrap().unwrap().collect().await.unwrap();
        assert!(read == body);
        assert_eq!(read_info, info);
        let etag = s3.get(key).await.unwrap().unwrap().etag.unwrap();
        let part = s3.get_range(&info, &etag, 5_000_000..5_000_010).await;
        let (part, part_info) = part.unwrap().collect().await.unwrap();
        assert_eq!((part, part_info), (body.slice(..10), info.clone()));
        let stale = s3.get_range(&info, "\"stale\"", 5_000_000..5_000_010);
        assert!(stale.await.is_none());
        s3.put(
            &Metadata::for_body("empty", b"", HashMap::new()),
            Bytes::new(),
        )
        .await
        .unwrap();
        assert!(
            s3.get("empty")
                .await
                .unwrap()
                .unwrap()
                .collect()
                .await
                .unwrap()
                .0
                .is_empty()
        );

        let copy = Metadata {
            key: "cas/copy.html".into(),
            ..info.clone()
        };
        assert!(s3.copy(key, &copy, &info.checksum).await.unwrap());
        assert!(
            s3.copy("cas/copy.html", &copy, &info.checksum)
                .await
                .unwrap(),
            "onto itself"
        );
        assert!(!s3.copy(key, &copy, "changed").await.unwrap());
        assert_eq!(s3.metadata("cas/copy.html").await.unwrap(), Some(copy));
        assert_eq!(s3.metadata("absent").await.unwrap(), None);
        assert!(s3.get("absent").await.unwrap().is_none());

        let many: Vec<_> = (0..1_050).map(|n| format!("many/{n:04}")).collect();
        for batch in many.chunks(50) {
            let puts = batch.iter().map(|key| async {
                s3.put(
                    &Metadata::for_body(key, b"x", HashMap::new()),
                    Bytes::from_static(b"x"),
                )
                .await
                .unwrap();
            });
            futures_util::future::join_all(puts).await;
        }
        assert_eq!(s3.list("many/").await.unwrap(), many);
        assert_eq!(s3.size().await.unwrap().items, 1_053);
        s3.delete(key).await.unwrap();
        s3.delete(key).await.unwrap();
        s3.delete_many(&s3.list("").await.unwrap()).await.unwrap();
        assert!(s3.list("").await.unwrap().is_empty());

        let wrong = S3Config {
            credentials: Some(("nobody".into(), "wrong".into())),
            ..config
        };
        let error = S3::new(&wrong, false).await.get(key).await.err().unwrap();
        assert_eq!(error.kind, Kind::Authentication);
    }
}

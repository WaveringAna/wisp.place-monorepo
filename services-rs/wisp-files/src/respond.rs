//! Turning stored files and generated pages into responses.
use std::io::Write;

use axum::{
    body::{Body, HttpBody},
    response::Response,
};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use wisp_cache::Settings;
use wispplace_core::{
    blob::{is_compressible_mime, mime_lookup},
    constants::MAX_BLOB_SIZE,
    html::{decode_text, rewrite_html_paths},
    pages::{NOT_FOUND, site_updating_response},
};
use wispplace_gzip::{GunzipError, gunzip};

use crate::{
    backend::{Sites, Storage},
    content::Content,
    engine::{Engine, Fail, Stored},
    request::{
        RangeRequest, accepts_gzip, add_vary, is_unmodified, latin1, requested_range, wants_page,
    },
    settings::{apply_headers, is_valid_mime_type},
    unavailable::Cause,
};

const STANDARD_CACHE_CONTROL: &str = "public, max-age=600";
const NO_STORE: &str = "no-store";
/// What Bun gives a response made from a string.
const TEXT: &str = "text/plain;charset=utf-8";

/// The request as responses see it, and the site rules that shape them.
#[derive(Clone, Copy)]
pub(crate) struct Client<'a> {
    pub headers: &'a HeaderMap,
    /// HEAD: the headers GET would send, without the body.
    pub head: bool,
    pub settings: Option<&'a Settings>,
    /// Whether the site shares its registrable domain with others.
    pub shared_origin: bool,
    /// The file is the body of a 404, which conditions and ranges do not apply to.
    pub is_404: bool,
}

/// The MIME type a file is served with: the stored one if it is safe in a header, else a guess.
pub(crate) fn mime_type<'a>(stored: &'a Stored, path: &str) -> &'a str {
    stored
        .metadata
        .get("mimeType")
        .map(String::as_str)
        .filter(|mime| is_valid_mime_type(mime))
        .unwrap_or_else(|| mime_lookup(path).unwrap_or("application/octet-stream"))
}

/// The decoded size the writer recorded for a gzip body.
enum DecodedSize {
    Known(u64),
    Unknown,
    TooLarge,
}

fn decoded_size(stored: &Stored) -> DecodedSize {
    let recorded = stored.metadata.get("uncompressedSize");
    let Some(digits) =
        recorded.filter(|size| !size.is_empty() && size.bytes().all(|b| b.is_ascii_digit()))
    else {
        return DecodedSize::Unknown;
    };
    match digits.parse() {
        Ok(size) if size <= MAX_BLOB_SIZE => DecodedSize::Known(size),
        // Including a number too large to parse.
        _ => DecodedSize::TooLarge,
    }
}

/// How a stored body relates to what the client accepts.
struct Encoding {
    /// Marked as gzip when it was written.
    declared: bool,
    has_magic: bool,
    compressible: bool,
    client_accepts: bool,
}

impl Encoding {
    async fn of(stored: &mut Stored, mime: &str, client: &Client<'_>) -> std::io::Result<Self> {
        let declared = stored.metadata.get("encoding").is_some_and(|e| e == "gzip");
        let compressible = is_compressible_mime(mime);
        let relevant = declared || compressible;
        Ok(Self {
            declared,
            has_magic: relevant && stored.content.is_gzipped().await?,
            compressible,
            client_accepts: compressible && accepts_gzip(client.headers),
        })
    }

    /// Older objects can lack the encoding; for text the magic bytes are proof enough.
    fn is_gzip(&self) -> bool {
        self.declared || self.has_magic
    }

    fn is_mislabelled(&self) -> bool {
        self.declared && !self.has_magic
    }
}

/// A stored gzip body that cannot be decoded within the limits.
struct Undecodable(&'static str);

impl From<GunzipError> for Undecodable {
    fn from(error: GunzipError) -> Self {
        Self(match error {
            GunzipError::NotGzip => "invalid-gzip",
            GunzipError::Limit { .. } => "output-limit",
            GunzipError::Corrupt(_) => "decode-failed",
        })
    }
}

fn empty(status: StatusCode, headers: HeaderMap) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

fn fixed_headers<const N: usize>(headers: [(HeaderName, &'static str); N]) -> HeaderMap {
    headers
        .into_iter()
        .map(|(name, value)| (name, HeaderValue::from_static(value)))
        .collect()
}

fn generated(
    client: &Client<'_>,
    status: StatusCode,
    mut headers: HeaderMap,
    text: impl Into<Bytes>,
) -> Response {
    let text = text.into();
    headers.insert(header::CONTENT_LENGTH, text.len().into());
    let mut response = empty(status, headers);
    if !client.head {
        *response.body_mut() = text.into();
    }
    response
}

pub(crate) fn page(client: &Client<'_>, status: StatusCode, html: impl Into<Bytes>) -> Response {
    let headers = fixed_headers([
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CACHE_CONTROL, STANDARD_CACHE_CONTROL),
    ]);
    generated(client, status, headers, html)
}

pub(crate) fn not_found(client: &Client<'_>) -> Response {
    page(client, StatusCode::NOT_FOUND, NOT_FOUND)
}

pub(crate) fn external_rewrite(client: &Client<'_>, target: &str) -> Response {
    tracing::warn!(
        target: "file-serving",
        targetPath = target,
        "Blocked absolute URL for status 200 rewrite"
    );
    let headers = fixed_headers([
        (header::CONTENT_TYPE, TEXT),
        (header::CACHE_CONTROL, NO_STORE),
    ]);
    let text = "Absolute URL rewrites are not supported";
    generated(client, StatusCode::BAD_REQUEST, headers, text)
}

/// A retryable 503: a page that refreshes itself for a visitor, plain text for anything else.
pub(crate) fn unavailable(client: &Client<'_>, cause: Cause, text: &'static str) -> Response {
    let status = StatusCode::SERVICE_UNAVAILABLE;
    let mut response = if wants_page(client.headers) {
        let page = site_updating_response();
        let headers = page
            .headers
            .map(|(name, value)| (name.parse().expect("static header name"), value));
        generated(client, status, fixed_headers(headers), page.body)
    } else {
        let headers = fixed_headers([
            (header::CONTENT_TYPE, TEXT),
            (header::CACHE_CONTROL, NO_STORE),
            (header::RETRY_AFTER, "5"),
        ]);
        generated(client, status, headers, text)
    };
    response.extensions_mut().insert(cause);
    response
}

pub(crate) fn redirect(status: StatusCode, location: &str) -> Response {
    // Latin-1 goes out as it is written; other text only fits a header percent-encoded.
    let encoded = || {
        let encode = |c: char| match c {
            c if c.is_ascii_graphic() => c.to_string(),
            c => wispplace_core::redirects::encode_component(c.encode_utf8(&mut [0; 4]), false),
        };
        location.chars().map(encode).collect::<String>()
    };
    let location = latin1(location)
        .or_else(|| latin1(&encoded()))
        .unwrap_or(HeaderValue::from_static("/"));
    let mut headers = fixed_headers([(header::CACHE_CONTROL, STANDARD_CACHE_CONTROL)]);
    headers.insert(header::LOCATION, location);
    empty(status, headers)
}

/// Refuse a gzip body nobody could use. Its error text is not logged: it can quote the object.
fn undecodable(client: &Client<'_>, path: &str, kind: &str, vary: bool) -> Response {
    tracing::warn!(
        target: "file-serving",
        filePath = path,
        failureKind = kind,
        "Refusing to serve a stored gzip file that could not be decoded safely"
    );
    let headers = fixed_headers([
        (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
        (header::CACHE_CONTROL, NO_STORE),
    ]);
    let text = "Stored file could not be decompressed safely";
    let mut response = generated(client, StatusCode::UNPROCESSABLE_ENTITY, headers, text);
    if vary {
        add_vary(response.headers_mut(), "Accept-Encoding");
    }
    response
}

/// The headers of a stored file before the site's own are applied.
fn file_headers(stored: &Stored, mime: &str) -> HeaderMap {
    // Room for the ones added on the way out, so the map does not grow for every response.
    let mut headers = HeaderMap::with_capacity(12);
    let mime = latin1(mime).unwrap_or(HeaderValue::from_static("application/octet-stream"));
    headers.insert(header::CONTENT_TYPE, mime);
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(STANDARD_CACHE_CONTROL),
    );
    headers.insert(
        HeaderName::from_static("x-cache-tier"),
        HeaderValue::from_static(stored.source.as_str()),
    );
    headers
}

/// Marks a body whose length is not announced: Bun sends a stream chunked unless all of it is
/// ready at once, whatever `Content-Length` says. In practice that is a body shorter than one
/// chunk that comes from memory or is part of a file.
#[derive(Clone, Copy)]
struct Chunked;

/// A stream ready in one piece must be shorter than this.
const STREAM_CHUNK: u64 = 64 * 1024;

/// Drop the announced length of a chunked body, as the last step before it is sent: until then
/// `Content-Length` is there for size checks.
pub(crate) fn frame(mut response: Response) -> Response {
    if response.extensions_mut().remove::<Chunked>().is_some() {
        response.headers_mut().remove(header::CONTENT_LENGTH);
        // The server would announce the length of a body it knows, so hide that too.
        if response.body().size_hint().exact().is_some() {
            response = response.map(|body| Body::from_stream(body.into_data_stream()));
        }
    }
    response
}

/// A whole or partial body, after the site's own headers.
async fn body(
    client: &Client<'_>,
    path: &str,
    mut headers: HeaderMap,
    vary: bool,
    content: Content,
    buffered: bool,
) -> Response {
    apply_headers(&mut headers, path, client.settings, client.shared_origin);
    if vary {
        add_vary(&mut headers, "Accept-Encoding");
    }
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    let size = content.len();
    let etag = headers
        .get(header::ETAG)
        .and_then(|etag| etag.to_str().ok());
    let requested = if client.is_404 {
        RangeRequest::Whole
    } else {
        requested_range(client.headers, etag, size)
    };
    let mut content_range = |range: String| {
        let range = HeaderValue::try_from(range).expect("digits are a valid header value");
        headers.insert(header::CONTENT_RANGE, range);
    };
    let (status, range) = match requested {
        RangeRequest::Whole => (StatusCode::OK, 0..size),
        RangeRequest::Part(range) => {
            content_range(format!("bytes {}-{}/{size}", range.start, range.end - 1));
            (StatusCode::PARTIAL_CONTENT, range)
        }
        RangeRequest::Unsatisfiable => {
            content_range(format!("bytes */{size}"));
            (StatusCode::RANGE_NOT_SATISFIABLE, 0..0)
        }
    };
    let length = range.end - range.start;
    headers.insert(header::CONTENT_LENGTH, length.into());
    let mut response = empty(status, headers);
    if !client.head && length > 0 {
        *response.body_mut() = content.into_body(range).await;
        let is_ready = buffered || response.status() == StatusCode::PARTIAL_CONTENT;
        if !is_ready || length >= STREAM_CHUNK {
            response.extensions_mut().insert(Chunked);
        }
    }
    response
}

impl<S: Storage, C: Sites> Engine<S, C> {
    /// Gzip work within the process-wide bound. Dropping the request stops it and frees its slot.
    async fn gunzip(
        &self,
        content: Content,
        keep_compressed: bool,
        size: Option<u64>,
    ) -> Result<Content, Undecodable> {
        let _permit = self.gzip.acquire().await;
        Ok(if keep_compressed {
            Box::pin(content.measured(&self.spool)).await?
        } else {
            Box::pin(content.gunzipped(&self.spool, size)).await?
        })
    }

    pub async fn stored_response(
        &self,
        client: &Client<'_>,
        path: &str,
        mut stored: Stored,
    ) -> Result<Response, Fail> {
        let mime = mime_type(&stored, path).to_owned();
        let encoding = Encoding::of(&mut stored, &mime, client).await?;
        let gzip = encoding.is_gzip();
        let vary = gzip && encoding.compressible;
        let send_gzip = gzip && encoding.client_accepts;
        let refuse = |Undecodable(kind)| Ok(undecodable(client, path, kind, vary));
        if encoding.is_mislabelled() {
            return refuse(Undecodable("invalid-gzip"));
        }
        let size = match decoded_size(&stored) {
            DecodedSize::TooLarge if gzip => return refuse(Undecodable("output-limit")),
            DecodedSize::Known(size) => Some(size),
            _ => None,
        };

        let mut headers = file_headers(&stored, &mime);
        // The checksum covers the stored bytes, so each negotiated form needs its own tag.
        let suffix = match (gzip, send_gzip) {
            (false, _) => "",
            (true, true) => "-gzip",
            (true, false) => "-identity",
        };
        let checksum = &stored.info.checksum;
        let etag = (!checksum.is_empty()).then(|| format!("\"{checksum}{suffix}\""));

        // A body nobody measured is checked before anything vouches for it, even a 304.
        let mut content = stored.content;
        let unmeasured = gzip && size.is_none();
        if unmeasured {
            content = match self.gunzip(content, send_gzip, None).await {
                Ok(content) => content,
                Err(error) => return refuse(error),
            };
        }
        if let Some(etag) = etag
            .as_deref()
            .filter(|etag| !client.is_404 && is_unmodified(client.headers, etag))
        {
            return Ok(not_modified(etag, vary));
        }
        if gzip && !unmeasured && !send_gzip {
            content = match self.gunzip(content, false, size).await {
                Ok(content) => content,
                Err(error) => return refuse(error),
            };
        }

        if let Some(etag) = etag.as_deref().and_then(latin1) {
            headers.insert(header::ETAG, etag);
        }
        if send_gzip {
            headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        }
        Ok(body(client, path, headers, vary, content, stored.buffered).await)
    }

    /// Serve HTML that has no pre-rewritten copy yet, with its root-relative URLs moved under
    /// `base`. A document that cannot be rewritten is served as it is stored.
    pub async fn rewritten_response(
        &self,
        client: &Client<'_>,
        path: &str,
        base: &str,
        mut stored: Stored,
    ) -> Result<Response, Fail> {
        let mime = mime_type(&stored, path).to_owned();
        let encoding = Encoding::of(&mut stored, &mime, client).await?;
        let (gzip, vary) = (encoding.is_gzip(), encoding.compressible);
        if encoding.is_mislabelled() {
            return Ok(undecodable(client, path, "invalid-gzip", vary));
        }
        if gzip && matches!(decoded_size(&stored), DecodedSize::TooLarge) {
            return Ok(undecodable(client, path, "output-limit", vary));
        }
        let mut headers = file_headers(&stored, &mime);
        let original = stored.content.into_bytes().await?;

        let permit = self.gzip.clone().acquire_owned().await;
        let (source, base) = (original.clone(), base.to_owned());
        let send_gzip = encoding.client_accepts;
        let rewritten = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            rewrite(&source, gzip, &base, send_gzip)
        });
        let rewritten = rewritten.await.map_err(anyhow::Error::from)?;
        let (kind, message) = match rewritten {
            Ok(Rewritten { html, gzipped }) => {
                if gzipped {
                    headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
                }
                let html = Content::Full(html.into());
                return Ok(body(client, path, headers, vary, html, true).await);
            }
            Err(NotRewritten::Undecodable(Undecodable(kind))) => {
                return Ok(undecodable(client, path, kind, vary));
            }
            Err(NotRewritten::TooLarge) => (
                "rewritten-output-limit",
                "Rewritten HTML exceeds the file limit, serving original",
            ),
            Err(NotRewritten::Malformed) => (
                "html-rewrite-failed",
                "Failed to rewrite HTML on demand, serving original",
            ),
        };
        tracing::warn!(
            target: "file-serving",
            filePath = path,
            failureKind = kind,
            "{message}"
        );
        stored.content = Content::Full(original);
        stored.buffered = true;
        self.stored_response(client, path, stored).await
    }
}

fn not_modified(etag: &str, vary: bool) -> Response {
    let mut headers = fixed_headers([(header::CACHE_CONTROL, STANDARD_CACHE_CONTROL)]);
    if let Some(etag) = latin1(etag) {
        headers.insert(header::ETAG, etag);
    }
    if vary {
        add_vary(&mut headers, "Accept-Encoding");
    }
    empty(StatusCode::NOT_MODIFIED, headers)
}

struct Rewritten {
    html: Vec<u8>,
    gzipped: bool,
}

enum NotRewritten {
    Undecodable(Undecodable),
    TooLarge,
    Malformed,
}

fn rewrite(
    source: &[u8],
    gzip: bool,
    base: &str,
    send_gzip: bool,
) -> Result<Rewritten, NotRewritten> {
    let decoded = gzip
        .then(|| gunzip(source, MAX_BLOB_SIZE as usize))
        .transpose()
        .map_err(|error| NotRewritten::Undecodable(error.into()))?;
    let html = decode_text(decoded.as_deref().unwrap_or(source));
    let html = rewrite_html_paths(&html, base).map_err(|_| NotRewritten::Malformed)?;
    if html.len() as u64 > MAX_BLOB_SIZE {
        return Err(NotRewritten::TooLarge);
    }
    let gzipped = send_gzip.then(|| compress(html.as_bytes()).ok()).flatten();
    Ok(Rewritten {
        gzipped: gzipped.is_some(),
        html: gzipped.unwrap_or_else(|| html.into_bytes()),
    })
}

/// Quick gzip for one response; stored bodies use `wispplace_gzip` at its highest level.
fn compress(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data)?;
    encoder.finish()
}

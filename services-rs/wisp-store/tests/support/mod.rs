//! An in-memory S3 on loopback, with the faults the real one can have.
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{Request, State},
    response::Response,
};
use futures_util::StreamExt;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};
use tokio::sync::RwLock;
use wisp_runtime::Env;
use wisp_store::Store;

pub const BUCKET: &str = "test-bucket";

#[derive(Clone, Default)]
pub struct Stored {
    pub body: Bytes,
    pub headers: HeaderMap,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Fault {
    /// Answer every request with this status and error code.
    Status(u16, &'static str),
    /// Announce the whole body and send half of it.
    Truncate,
    /// Leave the ETag out.
    NoEtag,
    /// Answer a range request with the whole object.
    IgnoreRange,
    /// Answer a range request as if the object had another length.
    WrongRange,
    /// Answer a range request correctly but for the status, which is 200.
    RangeAsOk,
    /// Say the listing continues, without a token.
    MissingToken,
    /// Hand out the same continuation token forever.
    RepeatedToken,
    /// Report one failed key in a batch delete.
    PartialDelete,
}

#[derive(Default)]
pub struct Inner {
    pub objects: BTreeMap<String, Stored>,
    pub fault: Option<Fault>,
    pub requests: Vec<String>,
    /// Body bytes handed to the connection by each object GET that found something.
    pub sent: Vec<usize>,
}

#[derive(Clone)]
pub struct FakeS3 {
    pub inner: Arc<Mutex<Inner>>,
    /// Object GETs wait while a test holds this for writing.
    pub gate: Arc<RwLock<()>>,
    pub endpoint: String,
}

fn unescape(raw: &str) -> String {
    wispplace_core::path::decode_uri_component(raw).unwrap()
}

fn error(status: u16, code: &str) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/xml")
        .body(Body::from(format!(
            "<?xml version=\"1.0\"?><Error><Code>{code}</Code><Message>http://secret.example/{BUCKET}</Message></Error>"
        )))
        .unwrap()
}

fn user_headers(headers: &HeaderMap) -> HeaderMap {
    headers
        .iter()
        .filter(|(name, _)| name.as_str().starts_with("x-amz-meta-") || *name == "content-type")
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

fn etag(stored: &Stored) -> String {
    format!("\"{:x}-{:?}\"", stored.body.len(), stored.body.first()).replace(['(', ')', ' '], "")
}

impl FakeS3 {
    pub async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake = Self {
            inner: Arc::default(),
            gate: Arc::default(),
            endpoint: format!("http://{}", listener.local_addr().unwrap()),
        };
        let app = Router::new().fallback(answer).with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        fake
    }

    pub fn env(&self, cache: &std::path::Path, extra: &[(&str, &str)]) -> Env {
        let mut env: Env = [
            ("NODE_ENV", "test"),
            ("S3_BUCKET", BUCKET),
            ("S3_ENDPOINT", &self.endpoint),
            ("AWS_ACCESS_KEY_ID", "id"),
            ("AWS_SECRET_ACCESS_KEY", "secret"),
            ("CACHE_DIR", cache.to_str().unwrap()),
        ]
        .into_iter()
        .chain(extra.iter().copied())
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        env.retain(|_, v| !v.is_empty());
        env
    }

    pub async fn firehose(&self) -> Store {
        Store::from_env(&self.env(std::path::Path::new("/unused"), &[]), false)
            .await
            .unwrap()
    }

    pub async fn hosting(&self, cache: &std::path::Path) -> Store {
        self.hosting_with(cache, &[]).await
    }

    /// A hosting store whose warm tier has finished starting.
    pub async fn hosting_with(&self, cache: &std::path::Path, extra: &[(&str, &str)]) -> Store {
        let store = Store::from_env(&self.env(cache, extra), true)
            .await
            .unwrap();
        store.evict("nothing").await.unwrap();
        store
    }

    pub fn fault(&self, fault: impl Into<Option<Fault>>) {
        self.inner.lock().unwrap().fault = fault.into();
    }

    pub fn seed(&self, key: &str, body: impl Into<Bytes>, headers: &[(&str, &str)]) {
        let mut stored = Stored {
            body: body.into(),
            ..Default::default()
        };
        for (name, value) in headers {
            let name: http::HeaderName = name.parse().unwrap();
            stored
                .headers
                .insert(name, HeaderValue::from_str(value).unwrap());
        }
        self.inner
            .lock()
            .unwrap()
            .objects
            .insert(key.to_owned(), stored);
    }

    pub fn object(&self, key: &str) -> Option<Stored> {
        self.inner.lock().unwrap().objects.get(key).cloned()
    }

    /// How many requests started with `prefix`, such as `GET sites/`.
    pub fn count(&self, prefix: &str) -> usize {
        self.inner
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r.starts_with(prefix))
            .count()
    }
}

async fn answer(State(fake): State<FakeS3>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let path = unescape(parts.uri.path());
    let key = path
        .trim_start_matches('/')
        .strip_prefix(BUCKET)
        .unwrap_or_default()
        .trim_start_matches('/')
        .to_owned();
    let query: HashMap<String, String> = parts
        .uri
        .query()
        .unwrap_or_default()
        .split('&')
        .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
        .map(|(k, v)| (unescape(k), unescape(v)))
        .collect();
    let body = to_bytes(body, usize::MAX).await.unwrap();
    fake.inner
        .lock()
        .unwrap()
        .requests
        .push(format!("{} {key}", parts.method));
    if parts.method == Method::GET && !key.is_empty() {
        drop(fake.gate.read().await);
    }

    let mut inner = fake.inner.lock().unwrap();
    let fault = inner.fault;
    if let Some(Fault::Status(status, code)) = fault {
        return if parts.method == Method::HEAD {
            Response::builder()
                .status(status)
                .body(Body::empty())
                .unwrap()
        } else {
            error(status, code)
        };
    }
    match (&parts.method, key.is_empty()) {
        (&Method::GET, true) => {
            let prefix = &query["prefix"];
            let after = query.get("continuation-token").cloned().unwrap_or_default();
            let matching: Vec<_> = inner
                .objects
                .iter()
                .filter(|(k, _)| {
                    k.starts_with(prefix) && (fault == Some(Fault::RepeatedToken) || **k > after)
                })
                .collect();
            let page = &matching[..matching.len().min(2)];
            let more = matching.len() > page.len()
                || matches!(fault, Some(Fault::MissingToken | Fault::RepeatedToken));
            let contents: String = page
                .iter()
                .map(|(k, v)| {
                    format!(
                        "<Contents><Key>{k}</Key><Size>{}</Size></Contents>",
                        v.body.len()
                    )
                })
                .collect();
            let token = match page.last() {
                Some((k, _)) if more && fault != Some(Fault::MissingToken) => {
                    format!("<NextContinuationToken>{k}</NextContinuationToken>")
                }
                _ => String::new(),
            };
            Response::new(Body::from(format!(
                "<?xml version=\"1.0\"?><ListBucketResult><IsTruncated>{more}</IsTruncated>{contents}{token}</ListBucketResult>"
            )))
        }
        (&Method::GET | &Method::HEAD, false) => {
            let Some(stored) = inner.objects.get(&key) else {
                return if parts.method == Method::HEAD {
                    Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(Body::empty())
                        .unwrap()
                } else {
                    error(404, "NoSuchKey")
                };
            };
            let tag = etag(stored);
            if parts.headers.get("if-match").is_some_and(|m| *m != tag) {
                return error(412, "PreconditionFailed");
            }
            let mut body = stored.body.clone();
            let mut response = Response::builder();
            if let Some(range) = parts.headers.get("range")
                && fault != Some(Fault::IgnoreRange)
            {
                let range = range.to_str().unwrap().strip_prefix("bytes=").unwrap();
                let (first, last) = range.split_once('-').unwrap();
                body = body.slice(first.parse::<usize>().unwrap()..=last.parse::<usize>().unwrap());
                let total = stored.body.len() + usize::from(fault == Some(Fault::WrongRange));
                let status = match fault {
                    Some(Fault::RangeAsOk) => StatusCode::OK,
                    _ => StatusCode::PARTIAL_CONTENT,
                };
                response = response
                    .status(status)
                    .header("content-range", format!("bytes {range}/{total}"));
            }
            response = response.header("content-length", body.len());
            if fault != Some(Fault::NoEtag) {
                response = response.header("etag", tag);
            }
            response
                .headers_mut()
                .unwrap()
                .extend(stored.headers.clone());
            let body = if parts.method == Method::HEAD {
                Body::empty()
            } else if fault == Some(Fault::Truncate) {
                let half = body.slice(..body.len() / 2);
                Body::from_stream(futures_util::stream::iter([
                    Ok(half),
                    Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
                ]))
            } else {
                // Chunked by hand, so a reader sees the body arrive in pieces.
                let chunks: Vec<_> = body.chunks(16 * 1024).map(Bytes::copy_from_slice).collect();
                let (counter, get) = (fake.inner.clone(), inner.sent.len());
                inner.sent.push(0);
                Body::from_stream(futures_util::stream::iter(chunks).map(move |chunk| {
                    counter.lock().unwrap().sent[get] += chunk.len();
                    Ok::<_, std::io::Error>(chunk)
                }))
            };
            response.body(body).unwrap()
        }
        (&Method::PUT, false) => {
            if let Some(source) = parts.headers.get("x-amz-copy-source") {
                let source = unescape(source.to_str().unwrap());
                let from = source.strip_prefix(&format!("{BUCKET}/")).unwrap();
                let Some(stored) = inner.objects.get(from).cloned() else {
                    return error(404, "NoSuchKey");
                };
                if parts.headers["x-amz-copy-source-if-match"] != etag(&stored).as_str() {
                    return error(412, "PreconditionFailed");
                }
                assert_eq!(parts.headers["x-amz-metadata-directive"], "REPLACE");
                let copy = Stored {
                    body: stored.body,
                    headers: user_headers(&parts.headers),
                };
                inner.objects.insert(key, copy);
                return Response::new(Body::from(
                    "<?xml version=\"1.0\"?><CopyObjectResult></CopyObjectResult>",
                ));
            }
            let headers = user_headers(&parts.headers);
            inner.objects.insert(key, Stored { body, headers });
            Response::new(Body::empty())
        }
        (&Method::DELETE, false) => {
            inner.objects.remove(&key);
            Response::builder()
                .status(StatusCode::NO_CONTENT)
                .body(Body::empty())
                .unwrap()
        }
        (&Method::POST, true) if query.contains_key("delete") => {
            let xml = String::from_utf8(body.to_vec()).unwrap();
            for part in xml.split("<Key>").skip(1) {
                inner.objects.remove(part.split("</Key>").next().unwrap());
            }
            let errors = match fault {
                Some(Fault::PartialDelete) => {
                    "<Error><Key>x</Key><Code>AccessDenied</Code></Error>"
                }
                _ => "",
            };
            Response::new(Body::from(format!(
                "<?xml version=\"1.0\"?><DeleteResult>{errors}</DeleteResult>"
            )))
        }
        _ => error(501, "NotImplemented"),
    }
}

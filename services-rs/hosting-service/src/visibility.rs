//! Where hosting time goes and what its 404s are.
//!
//! Metric labels come from closed sets: hosts reach the aggregated log, never a metric.
use http::{HeaderMap, Method, StatusCode, header};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const SERVICE: &str = "hosting-service";
/// nginx's "client closed request": nothing reaches the client, but the metrics need a status.
const CLIENT_CLOSED_REQUEST: u16 = 499;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NotFound {
    UnknownCustomDomain,
    UnregisteredSubdomain,
    UnmappedDomain,
    PreviewNotFound,
    PrivateNotFound,
    FileNotFound,
    /// Answered by a `_redirects` 404 rule rather than a missing file.
    Redirect404,
    Other,
}

impl NotFound {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownCustomDomain => "unknown-custom-domain",
            Self::UnregisteredSubdomain => "unregistered-subdomain",
            Self::UnmappedDomain => "unmapped-domain",
            Self::PreviewNotFound => "preview-not-found",
            Self::PrivateNotFound => "private-not-found",
            Self::FileNotFound => "file-not-found",
            Self::Redirect404 => "redirect-404",
            Self::Other => "other",
        }
    }
}

/// The labels of `hosting_response_time_ms`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResponseLabels {
    pub tier: &'static str,
    pub status_class: &'static str,
    pub kind: &'static str,
}

impl ResponseLabels {
    pub fn of(status: StatusCode, headers: &HeaderMap) -> Option<Self> {
        let status_class = match status {
            StatusCode::NOT_FOUND => "404",
            status => status_class(status.as_u16())?,
        };
        let tier = match headers.get("x-cache-tier").map(|tier| tier.as_bytes()) {
            Some(b"hot") => "hot",
            Some(b"warm") => "warm",
            Some(b"cold") => "cold",
            Some(b"coalesced") => "coalesced",
            _ => "none",
        };
        let kind = match (is_html(headers), tier) {
            (true, _) => "html",
            (false, "none") => "other",
            (false, _) => "asset",
        };
        Some(Self {
            tier,
            status_class,
            kind,
        })
    }
}

fn status_class(status: u16) -> Option<&'static str> {
    match status {
        200..=299 => Some("2xx"),
        300..=399 => Some("3xx"),
        400..=499 => Some("4xx"),
        500..=599 => Some("5xx"),
        _ => None,
    }
}

fn is_html(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.as_bytes().get(..b"text/html".len()))
        .is_some_and(|start| start.eq_ignore_ascii_case(b"text/html"))
}

/// Methods Bun parsed; a client can send any token, so others share one label.
fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::PATCH => "PATCH",
        Method::OPTIONS => "OPTIONS",
        Method::CONNECT => "CONNECT",
        Method::TRACE => "TRACE",
        _ => "OTHER",
    }
}

pub fn record_response(labels: ResponseLabels, elapsed: Duration) {
    metrics::histogram!(
        "hosting_response_time_ms",
        "tier" => labels.tier,
        "status_class" => labels.status_class,
        "kind" => labels.kind,
    )
    .record(elapsed.as_secs_f64() * 1000.0);
}

/// Common statuses without an allocation: this label is built and copied for every request.
fn status_label(status: u16) -> metrics::SharedString {
    match status {
        200 => "200".into(),
        206 => "206".into(),
        304 => "304".into(),
        404 => "404".into(),
        _ => status.to_string().into(),
    }
}

fn record_request(route: &'static str, method: &Method, status: u16, elapsed: Duration) {
    let labels = [
        metrics::Label::from_static_parts("method", method_label(method)),
        metrics::Label::from_static_parts("path", route),
        metrics::Label::new("status", status_label(status)),
        metrics::Label::from_static_parts("service", SERVICE),
    ];
    metrics::histogram!("http_request_duration_ms", labels.iter())
        .record(elapsed.as_secs_f64() * 1000.0);
    if status >= 400 {
        metrics::counter!("errors_total", labels.iter()).increment(1);
    }
    metrics::counter!("http_requests_total", labels.iter()).increment(1);
}

/// Records one request when it is answered, or as a 499 when its client goes away first: the
/// connection drops the handler, and this with it.
pub struct RequestTimer {
    route: &'static str,
    method: Method,
    started: std::time::Instant,
    answered: bool,
}

impl RequestTimer {
    pub fn start(route: &'static str, method: Method) -> Self {
        Self {
            route,
            method,
            started: std::time::Instant::now(),
            answered: false,
        }
    }

    pub fn finish(mut self, status: StatusCode) -> Duration {
        self.answered = true;
        let elapsed = self.started.elapsed();
        record_request(self.route, &self.method, status.as_u16(), elapsed);
        elapsed
    }
}

impl Drop for RequestTimer {
    fn drop(&mut self) {
        if !self.answered {
            let elapsed = self.started.elapsed();
            record_request(self.route, &self.method, CLIENT_CLOSED_REQUEST, elapsed);
        }
    }
}

/// Counts one GET of an identified public site under its response, or as closed by the client when
/// dropped unanswered.
pub struct SiteTraffic<'a> {
    did: &'a str,
    rkey: &'a str,
    counted: bool,
}

impl<'a> SiteTraffic<'a> {
    pub fn start(did: &'a str, rkey: &'a str, method: &Method) -> Self {
        Self {
            did,
            rkey,
            counted: *method == Method::GET && !did.is_empty() && !rkey.is_empty(),
        }
    }

    pub fn finish(mut self, status: StatusCode, headers: &HeaderMap) {
        self.record(status.as_u16(), is_html(headers));
    }

    fn record(&mut self, status: u16, html: bool) {
        let counted = std::mem::take(&mut self.counted);
        if let Some(status_class) = status_class(status).filter(|_| counted) {
            metrics::counter!(
                "site_requests_total",
                "did" => self.did.to_owned(),
                "site" => self.rkey.to_owned(),
                "status_class" => status_class,
                "html" => if html { "true" } else { "false" },
            )
            .increment(1);
        }
    }
}

impl Drop for SiteTraffic<'_> {
    fn drop(&mut self) {
        self.record(CLIENT_CLOSED_REQUEST, false);
    }
}

pub fn record_not_found(reason: NotFound) {
    metrics::counter!("hosting_not_found_total", "reason" => reason.as_str()).increment(1);
}

/// `hosting_not_found_total` carries the counts; a log line only names the busiest hosts.
const WINDOW: Duration = Duration::from_secs(5 * 60);
const MAX_HOSTS_PER_REASON: usize = 256;
const TOP_HOSTS: usize = 5;
const MAX_HOST_LENGTH: usize = 80;
const IP_LITERAL: &str = "ip-literal";

struct Bucket {
    count: u64,
    hosts: HashMap<String, u64>,
    untracked: u64,
    first_at: String,
    last_at: std::time::SystemTime,
}

/// Counts 404s by reason and host and logs one line per reason each window. Distinct hosts are
/// capped, so a scanner sending random Host headers cannot grow memory. Lines never carry paths,
/// query strings or client addresses.
#[derive(Default)]
pub struct NotFoundLog {
    reasons: Mutex<HashMap<NotFound, Bucket>>,
}

impl NotFoundLog {
    pub fn record(&self, reason: NotFound, host: &str) {
        let now = std::time::SystemTime::now();
        let mut reasons = self.reasons.lock().unwrap_or_else(PoisonError::into_inner);
        let bucket = reasons.entry(reason).or_insert_with(|| Bucket {
            count: 0,
            hosts: HashMap::new(),
            untracked: 0,
            first_at: iso(now),
            last_at: now,
        });
        bucket.count += 1;
        bucket.last_at = now;
        let key = host_key(host);
        if let Some(seen) = bucket.hosts.get_mut(&key) {
            *seen += 1;
        } else if bucket.hosts.len() < MAX_HOSTS_PER_REASON {
            bucket.hosts.insert(key, 1);
        } else {
            bucket.untracked += 1;
        }
    }

    /// One summary per reason seen since the last call.
    fn take(&self) -> Vec<serde_json::Value> {
        let finished =
            std::mem::take(&mut *self.reasons.lock().unwrap_or_else(PoisonError::into_inner));
        let mut finished: Vec<_> = finished.into_iter().collect();
        finished.sort_by_key(|(reason, _)| *reason);
        finished
            .into_iter()
            .map(|(reason, bucket)| {
                let hosts = bucket.hosts.len();
                let mut top: Vec<_> = bucket.hosts.into_iter().collect();
                top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                top.truncate(TOP_HOSTS);
                let top: Vec<_> = top
                    .into_iter()
                    .map(|(host, count)| json!({ "host": host, "count": count }))
                    .collect();
                json!({
                    "reason": reason.as_str(),
                    "count": bucket.count,
                    "hosts": hosts,
                    "untracked": bucket.untracked,
                    "top": top,
                    "firstAt": bucket.first_at,
                    "lastAt": iso(bucket.last_at),
                })
            })
            .collect()
    }

    pub fn flush(&self) {
        for summary in self.take() {
            tracing::info!(context = %summary, "[NotFound] 404 summary");
        }
    }

    /// Flush every window until `cancel`, then what is left of the last one.
    pub async fn keep_flushed(&self, cancel: &CancellationToken) {
        while cancel
            .run_until_cancelled(tokio::time::sleep(WINDOW))
            .await
            .is_some()
        {
            self.flush();
        }
        self.flush();
    }
}

fn iso(time: std::time::SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(time).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// A public host or `host/identifier/site` key, made safe and short enough to log.
fn host_key(host: &str) -> String {
    if host.starts_with('[') || starts_with_ipv4(host) {
        return IP_LITERAL.to_owned();
    }
    host.chars()
        .take(MAX_HOST_LENGTH)
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '.' | '_' | ':' | '~' | '/' | '-' => c,
            _ => '?',
        })
        .collect()
}

fn starts_with_ipv4(host: &str) -> bool {
    let address = host.split(['/', ':']).next().unwrap_or(host);
    address.parse::<std::net::Ipv4Addr>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| ((*name).parse().unwrap(), HeaderValue::from_static(value)))
            .collect()
    }

    #[test]
    fn labels_come_from_closed_sets() {
        let labels = |status, pairs: &[(&'static str, &'static str)]| {
            ResponseLabels::of(StatusCode::from_u16(status).unwrap(), &headers(pairs))
                .map(|l| (l.tier, l.status_class, l.kind))
        };
        let html = ("content-type", "Text/HTML; charset=utf-8");
        assert_eq!(
            labels(200, &[html, ("x-cache-tier", "hot")]),
            Some(("hot", "2xx", "html"))
        );
        assert_eq!(
            labels(206, &[("x-cache-tier", "cold")]),
            Some(("cold", "2xx", "asset"))
        );
        assert_eq!(
            labels(200, &[html, ("x-cache-tier", "coalesced")]),
            Some(("coalesced", "2xx", "html"))
        );
        assert_eq!(labels(404, &[html]), Some(("none", "404", "html")));
        assert_eq!(
            labels(301, &[("x-cache-tier", "made-up")]),
            Some(("none", "3xx", "other"))
        );
        assert_eq!(labels(451, &[]), Some(("none", "4xx", "other")));
        assert_eq!(labels(503, &[]), Some(("none", "5xx", "other")));
        assert_eq!(labels(101, &[]), None);
    }

    #[test]
    fn status_labels_are_the_status() {
        for status in 100..600 {
            assert_eq!(&*status_label(status), status.to_string());
        }
    }

    #[test]
    fn hosts_are_safe_to_log() {
        assert_eq!(
            host_key("sites.wisp.place/did:plc:x/a"),
            "sites.wisp.place/did:plc:x/a"
        );
        assert_eq!(host_key("a b\n%<é>"), "a?b?????");
        for ip in ["1.2.3.4", "1.2.3.4:80", "1.2.3.4/x", "[::1]"] {
            assert_eq!(host_key(ip), IP_LITERAL);
        }
        assert_eq!(host_key("1.2.3.4.example"), "1.2.3.4.example");
        assert_eq!(host_key(&"a".repeat(200)).len(), 80);
    }

    #[test]
    fn a_scanner_cannot_grow_the_window() {
        let log = NotFoundLog::default();
        for n in 0..10_000 {
            log.record(NotFound::UnknownCustomDomain, &format!("scan-{n}.example"));
        }
        for _ in 0..3 {
            log.record(NotFound::UnknownCustomDomain, "scan-7.example");
        }
        log.record(NotFound::FileNotFound, "a.example");

        let summaries = log.take();
        assert_eq!(summaries.len(), 2);
        let scan = &summaries[0];
        assert_eq!(scan["reason"], "unknown-custom-domain");
        assert_eq!(scan["count"], 10_003);
        assert_eq!(scan["hosts"], 256);
        assert_eq!(scan["untracked"], 10_000 - 256);
        assert_eq!(scan["top"].as_array().unwrap().len(), TOP_HOSTS);
        assert_eq!(
            scan["top"][0],
            json!({ "host": "scan-7.example", "count": 4 })
        );
        assert!(scan["firstAt"].as_str().unwrap().ends_with('Z'));
        assert!(log.take().is_empty());
    }
}

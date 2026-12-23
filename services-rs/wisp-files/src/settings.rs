//! The parts of a site's untrusted `place.wisp.settings` that reach storage keys and responses.
use http::{HeaderMap, HeaderName};
use serde_json::Value;
use wisp_cache::Settings;

use crate::request::latin1;

const DEFAULT_INDEX_FILES: [&str; 2] = ["index.html", "index.htm"];
const MAX_INDEX_FILES: usize = 10;
const MAX_INDEX_FILE_LENGTH: usize = 255;

const MAX_HEADERS: usize = 50;
const MAX_HEADER_NAME_LENGTH: usize = 100;
const MAX_HEADER_VALUE_LENGTH: usize = 1_000;

const MAX_GLOB_PATH_LENGTH: usize = 4_096;
const MAX_GLOB_PATTERN_LENGTH: usize = 500;
const MAX_GLOB_OPERATIONS: usize = 16_384;

/// Sites cannot override body framing, validators or the tier used for request accounting.
const UNSAFE_HEADERS: [&str; 15] = [
    "accept-ranges",
    "connection",
    "content-encoding",
    "content-length",
    "content-range",
    "etag",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "x-cache-tier",
];

/// These act on a whole host or origin, which sites under `sites.wisp.place` share.
const SHARED_ORIGIN_HEADERS: [&str; 16] = [
    "accept-ch",
    "accept-ch-lifetime",
    "alt-svc",
    "clear-site-data",
    "critical-ch",
    "expect-ct",
    "nel",
    "origin-agent-cluster",
    "public-key-pins",
    "public-key-pins-report-only",
    "report-to",
    "reporting-endpoints",
    "service-worker-allowed",
    "set-cookie",
    "set-cookie2",
    "strict-transport-security",
];

fn js_length(value: &str) -> usize {
    value.encode_utf16().count()
}

/// The names tried for a directory: the configured ones that are safe as storage lookups, or the
/// defaults when none are.
pub(crate) fn index_files(settings: Option<&Settings>) -> Vec<&str> {
    let configured = settings
        .and_then(|settings| settings.index_files.as_ref()?.as_array())
        .into_iter()
        .flatten()
        .take(MAX_INDEX_FILES)
        .filter_map(Value::as_str)
        .filter(|path| is_relative_site_path(path));
    let files: Vec<&str> = configured.collect();
    if files.is_empty() {
        DEFAULT_INDEX_FILES.to_vec()
    } else {
        files
    }
}

fn is_relative_site_path(path: &str) -> bool {
    let has_scheme = path.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
    });
    js_length(path) <= MAX_INDEX_FILE_LENGTH
        && !path.contains('\\')
        && !path.bytes().any(|b| b.is_ascii_control())
        && !has_scheme
        && path
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

/// Text that is safe as a header value: Latin-1 without controls other than tab.
fn is_header_text(value: &str) -> bool {
    value.chars().count() <= MAX_HEADER_VALUE_LENGTH
        && value
            .chars()
            .all(|c| c == '\t' || ((' '..='\u{ff}').contains(&c) && c != '\u{7f}'))
}

pub fn is_valid_mime_type(mime: &str) -> bool {
    !mime.is_empty() && is_header_text(mime)
}

/// Apply the site's own response headers for one file, replacing any already set.
pub(crate) fn apply_headers(
    headers: &mut HeaderMap,
    path: &str,
    settings: Option<&Settings>,
    shared_origin: bool,
) {
    let custom = settings
        .and_then(|settings| settings.headers.as_ref()?.as_array())
        .into_iter()
        .flatten()
        .take(MAX_HEADERS);
    for header in custom {
        let (Some(name), Some(value)) = (header["name"].as_str(), header["value"].as_str()) else {
            continue;
        };
        if name.len() > MAX_HEADER_NAME_LENGTH || !is_header_text(value) {
            continue;
        }
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        if is_blocked(name.as_str(), shared_origin) || !applies_to(header.get("path"), path) {
            continue;
        }
        if let Some(value) = latin1(value) {
            headers.insert(name, value);
        }
    }
}

fn is_blocked(name: &str, shared_origin: bool) -> bool {
    UNSAFE_HEADERS.contains(&name)
        || (shared_origin
            && (SHARED_ORIGIN_HEADERS.contains(&name) || name.starts_with("access-control-")))
}

fn applies_to(pattern: Option<&Value>, path: &str) -> bool {
    match pattern {
        None => true,
        Some(Value::String(pattern)) => pattern.is_empty() || matches_glob(path, pattern),
        Some(_) => false,
    }
}

/// `*` matches any run of characters, `?` exactly one, everything else itself. Both sides may
/// omit the leading slash. Lengths and work are bounded, so a hostile pattern just fails.
fn matches_glob(path: &str, pattern: &str) -> bool {
    const STAR: u16 = b'*' as u16;
    const ANY: u16 = b'?' as u16;
    fn units(text: &str) -> Vec<u16> {
        let slash = (!text.starts_with('/')).then_some(u16::from(b'/'));
        slash.into_iter().chain(text.encode_utf16()).collect()
    }
    if js_length(path) > MAX_GLOB_PATH_LENGTH || js_length(pattern) > MAX_GLOB_PATTERN_LENGTH {
        return false;
    }
    let (path, pattern) = (units(path), units(pattern));
    let (mut at, mut next, mut operations) = (0, 0, 0);
    // Where to resume after the last `*`: the pattern position past it and the path position.
    let mut retry = None;
    while at < path.len() {
        if operations >= MAX_GLOB_OPERATIONS {
            return false;
        }
        operations += 1;
        match pattern.get(next) {
            Some(&STAR) => {
                next += 1;
                retry = Some((next, at));
            }
            Some(&unit) if unit == ANY || unit == path[at] => {
                at += 1;
                next += 1;
            }
            _ => {
                let Some((after_star, from)) = &mut retry else {
                    return false;
                };
                *from += 1;
                (next, at) = (*after_star, *from);
            }
        }
    }
    let trailing = pattern[next..].iter().all(|&unit| unit == STAR);
    trailing && operations + (pattern.len() - next) <= MAX_GLOB_OPERATIONS
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(headers: Value, index_files: Value) -> Settings {
        Settings {
            directory_listing: false,
            spa_mode: None,
            custom_404: None,
            index_files: Some(index_files),
            clean_urls: false,
            headers: Some(headers),
        }
    }
    fn applied(custom: Value, path: &str, shared: bool) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "text/plain".parse().unwrap());
        headers.insert("etag", "\"stored\"".parse().unwrap());
        let settings = settings(custom, Value::Null);
        apply_headers(&mut headers, path, Some(&settings), shared);
        headers
    }

    #[test]
    fn globs() {
        let long_suffix = format!("{}.html", "a".repeat(4_091));
        for (path, pattern, expected) in [
            ("assets/app.js", "/assets/*.js", true),
            ("/assets/a.js", "assets/?.js", true),
            ("/assets/app.js", "/assets/?.js", false),
            ("/assets/[a-z]+.(js)$", "/assets/[a-z]+.(js)$", true),
            ("/assets/app.js", "/assets/[a-z]+.(js)$", false),
            ("/a/b/c", "*", true),
            ("/a/b/c", "/a/**/c", true),
            ("/a/b/c", "/a/*/d", false),
            ("/😀", "/??", true),
            ("/😀", "/?", false),
            ("", "/", true),
            ("/asset.js", &"*".repeat(501), false),
            (&"a".repeat(100_000), "*", false),
            (&long_suffix, "*.html", true),
            (&"a".repeat(4_096), &format!("*{}b", "a".repeat(498)), false),
        ] {
            assert_eq!(matches_glob(path, pattern), expected, "{pattern}");
        }
    }

    #[test]
    fn index_files_are_safe_relative_paths() {
        let configured = settings(
            Value::Null,
            json!([
                "nested/index.html",
                "../outside.html",
                "/absolute.html",
                "folder\\index.html",
                "bad\0name.html",
                "https://example.com/index.html",
                "./index.html",
                "folder//index.html",
                7,
                "a".repeat(256),
                "eleventh.html",
            ]),
        );
        assert_eq!(index_files(Some(&configured)), ["nested/index.html"]);
        for unusable in [json!(["../x"]), json!([]), json!("index.php"), Value::Null] {
            let configured = settings(Value::Null, unusable);
            assert_eq!(index_files(Some(&configured)), DEFAULT_INDEX_FILES);
        }
        assert_eq!(index_files(None), DEFAULT_INDEX_FILES);
    }

    #[test]
    fn a_dedicated_origin_keeps_everything_but_framing_headers() {
        let custom: Vec<_> = UNSAFE_HEADERS
            .iter()
            .chain(&SHARED_ORIGIN_HEADERS)
            .chain(&["access-control-allow-origin", "x-robots-tag"])
            .map(|name| json!({"name": name.to_uppercase(), "value": "custom"}))
            .collect();
        let headers = applied(json!(custom), "sw.js", false);
        assert_eq!(headers["etag"], "\"stored\"");
        for name in UNSAFE_HEADERS.iter().filter(|name| **name != "etag") {
            assert!(!headers.contains_key(*name), "{name}");
        }
        for name in SHARED_ORIGIN_HEADERS {
            assert_eq!(headers[name], "custom");
        }
        let headers = applied(json!(custom), "sw.js", true);
        assert_eq!(headers.len(), 3);
        assert_eq!(headers["x-robots-tag"], "custom");
    }

    #[test]
    fn headers_are_validated_replaced_and_scoped_by_path() {
        let headers = applied(
            json!([
                {"name": "Content-Type", "value": " text/html; charset=utf-8 "},
                {"name": "X-Guide", "value": "yes", "path": "/docs/*.html"},
                {"name": "X-Other", "value": "no", "path": "/assets/*"},
                {"name": "X-All", "value": "yes", "path": ""},
                {"name": "X-Bad-Path", "value": "no", "path": 7},
                {"name": "Bad Header", "value": "no"},
                {"name": "X-Injected\r\nSet-Cookie", "value": "no"},
                {"name": "X-CRLF", "value": "safe\r\nSet-Cookie: a=b"},
                {"name": "X-Nul", "value": "a\0b"},
                {"name": "X-Unicode", "value": "a\u{2028}b"},
                {"name": "X-Long", "value": "a".repeat(1_001)},
                {"name": "x".repeat(101), "value": "no"},
                {"name": "X-Number", "value": 1},
                "nope",
                null,
            ]),
            "docs/guide.html",
            false,
        );
        assert_eq!(headers["content-type"], "text/html; charset=utf-8");
        assert_eq!(headers["x-guide"], "yes");
        assert_eq!(headers["x-all"], "yes");
        assert_eq!(headers.len(), 4);
    }

    #[test]
    fn only_the_first_fifty_headers_count() {
        let custom: Vec<_> = (0..60)
            .map(|i| json!({"name": format!("x-{i}"), "value": "v"}))
            .collect();
        assert_eq!(applied(json!(custom), "a", false).len(), 2 + 50);
        assert_eq!(applied(json!({"name": "x"}), "a", false).len(), 2);
    }

    #[test]
    fn mime_types_that_fit_a_header() {
        for mime in ["text/plain", "text/html; charset=utf-8", "\u{e9}"] {
            assert!(is_valid_mime_type(mime));
        }
        for mime in [
            "",
            "text/plain\r\nX: y",
            "a\0",
            "\u{2603}",
            &"a".repeat(1_001),
        ] {
            assert!(!is_valid_mime_type(mime));
        }
    }
}

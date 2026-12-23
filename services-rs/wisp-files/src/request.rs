//! What a request asks of a representation: encodings, validators, ranges and vary.
use std::{borrow::Cow, ops::Range};

use http::{HeaderMap, HeaderValue, header};
use wisp_runtime::js_number;

/// `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// A request header as `fetch` exposes it: Latin-1 text, repeated fields joined with a comma.
pub(crate) fn header_text(headers: &HeaderMap, name: header::HeaderName) -> Option<Cow<'_, str>> {
    fn text(value: &HeaderValue) -> Cow<'_, str> {
        value.to_str().map_or_else(
            |_| value.as_bytes().iter().copied().map(char::from).collect(),
            Cow::Borrowed,
        )
    }
    let mut values = headers.get_all(name).iter();
    let first = text(values.next()?);
    Some(values.fold(first, |joined, value| {
        format!("{joined}, {}", text(value)).into()
    }))
}

pub(crate) fn accepts_gzip(headers: &HeaderMap) -> bool {
    let Some(accepted) = header_text(headers, header::ACCEPT_ENCODING) else {
        return false;
    };
    accepted.to_ascii_lowercase().split(',').any(|encoding| {
        let mut parts = encoding.split(';').map(str::trim);
        parts.next() == Some("gzip")
            && parts
                .find_map(|parameter| parameter.strip_prefix("q="))
                .is_none_or(|q| js_number(q).is_some_and(|q| q > 0.0 && q <= 1.0))
    })
}

/// Whether a failed page load should show the self-refreshing HTML page.
pub(crate) fn wants_page(headers: &HeaderMap) -> bool {
    let lower =
        |name| header_text(headers, name).map_or(String::new(), |value| value.to_ascii_lowercase());
    let accept = lower(header::ACCEPT);
    accept.contains("text/html")
        || accept.contains("application/xhtml+xml")
        || matches!(
            &*lower(header::HeaderName::from_static("sec-fetch-dest")),
            "document" | "iframe" | "frame"
        )
}

/// Only strong tags are ever issued, so this compares exactly; a weak tag does not match.
pub(crate) fn is_unmodified(headers: &HeaderMap, etag: &str) -> bool {
    header_text(headers, header::IF_NONE_MATCH)
        .is_some_and(|tags| tags == "*" || tags.split(',').any(|tag| tag.trim() == etag))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RangeRequest {
    Whole,
    Part(Range<u64>),
    Unsatisfiable,
}

/// The part of a `size`-byte body the request asks for. `If-Range` with another validator, several
/// ranges and unknown syntax all mean the whole body.
pub(crate) fn requested_range(headers: &HeaderMap, etag: Option<&str>, size: u64) -> RangeRequest {
    let condition =
        header_text(headers, header::IF_RANGE).filter(|condition| !condition.is_empty());
    if condition.is_some_and(|condition| Some(&*condition) != etag) {
        return RangeRequest::Whole;
    }
    header_text(headers, header::RANGE)
        .and_then(|range| parse_range(&range, size))
        .unwrap_or(RangeRequest::Whole)
}

/// One RFC 9110 byte range, or `None` for syntax that is ignored.
fn parse_range(value: &str, size: u64) -> Option<RangeRequest> {
    let (start, end) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
    let is_digits = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
    if !is_digits(start) || !is_digits(end) || (start.is_empty() && end.is_empty()) {
        return None;
    }
    let parse = |text: &str| text.parse().ok().filter(|n| *n <= MAX_SAFE_INTEGER);
    let range = if start.is_empty() {
        parse(end)
            .filter(|&suffix| suffix > 0 && size > 0)
            .map(|suffix| size.saturating_sub(suffix)..size)
    } else {
        parse(start)
            .filter(|&start| start < size)
            .and_then(|start| {
                if end.is_empty() {
                    return Some(start..size);
                }
                parse(end)
                    .filter(|&end| end >= start)
                    .map(|end| start..size.min(end + 1))
            })
    };
    Some(range.map_or(RangeRequest::Unsatisfiable, RangeRequest::Part))
}

pub(crate) fn add_vary(headers: &mut HeaderMap, field: &'static str) {
    let existing = header_text(headers, header::VARY).filter(|vary| !vary.is_empty());
    let value = match existing.as_deref() {
        None => HeaderValue::from_static(field),
        Some(vary)
            if vary == "*"
                || vary
                    .split(',')
                    .any(|f| f.trim().eq_ignore_ascii_case(field)) =>
        {
            return;
        }
        Some(vary) => match latin1(&format!("{vary}, {field}")) {
            Some(value) => value,
            None => return,
        },
    };
    headers.insert(header::VARY, value);
}

/// A header value as `Headers` writes it: surrounding whitespace dropped, one byte per character.
pub(crate) fn latin1(value: &str) -> Option<HeaderValue> {
    let value = value.trim_matches([' ', '\t', '\r', '\n']);
    if value.is_ascii() {
        return HeaderValue::from_str(value).ok();
    }
    let bytes: Option<Vec<u8>> = value.chars().map(|c| u8::try_from(c).ok()).collect();
    HeaderValue::from_bytes(&bytes?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, value.parse().unwrap());
        }
        headers
    }

    #[test]
    fn gzip_negotiation() {
        for (value, expected) in [
            ("gzip", true),
            ("br, GZip;q=0.5", true),
            ("gzip;q=1", true),
            ("gzip ; q=0.001", true),
            ("gzip;q=0", false),
            ("gzip;q=0.0, br", false),
            ("gzip;q=0, gzip", true),
            ("gzip;q=2", false),
            ("gzip;q=", false),
            ("gzip;q=nan", false),
            ("gzip;q=-1", false),
            ("x-gzip", false),
            ("*", false),
            ("", false),
        ] {
            let headers = headers(&[("accept-encoding", value)]);
            assert_eq!(accepts_gzip(&headers), expected, "{value}");
        }
        assert!(!accepts_gzip(&HeaderMap::new()));
        assert!(accepts_gzip(&headers(&[
            ("accept-encoding", "br"),
            ("accept-encoding", "gzip")
        ])));
    }

    #[test]
    fn byte_ranges() {
        use RangeRequest::{Part, Unsatisfiable, Whole};
        for (value, size, expected) in [
            ("bytes=3-7", 16, Part(3..8)),
            ("bytes=3-", 16, Part(3..16)),
            ("bytes=-4", 16, Part(12..16)),
            ("bytes=-99", 16, Part(0..16)),
            ("bytes=3-99", 16, Part(3..16)),
            ("bytes=0-9007199254740991", 16, Part(0..16)),
            ("bytes=0-0", 1, Part(0..1)),
            ("bytes=16-20", 16, Unsatisfiable),
            ("bytes=5-3", 16, Unsatisfiable),
            ("bytes=-0", 16, Unsatisfiable),
            ("bytes=0-", 0, Unsatisfiable),
            ("bytes=-1", 0, Unsatisfiable),
            ("bytes=99999999999999999999-", 16, Unsatisfiable),
            ("bytes=0-9007199254740992", 16, Unsatisfiable),
            ("bytes=-", 16, Whole),
            ("bytes=0-1,3-4", 16, Whole),
            ("Bytes=0-1", 16, Whole),
            ("bytes=a-1", 16, Whole),
            ("bytes=+1-2", 16, Whole),
            ("items=0-1", 16, Whole),
        ] {
            let headers = headers(&[("range", value)]);
            assert_eq!(requested_range(&headers, None, size), expected, "{value}");
        }
    }

    #[test]
    fn if_range_must_name_this_representation() {
        let part = RangeRequest::Part(0..2);
        for (condition, expected) in [("\"a\"", part), ("\"b\"", RangeRequest::Whole)] {
            let headers = headers(&[("range", "bytes=0-1"), ("if-range", condition)]);
            assert_eq!(requested_range(&headers, Some("\"a\""), 9), expected);
        }
    }

    #[test]
    fn validators_match_exactly() {
        for (tags, expected) in [
            ("\"a\"", true),
            ("*", true),
            ("\"x\" , \"a\"", true),
            ("W/\"a\"", false),
            ("\"a\", *", true),
            ("\"b\", *", false),
        ] {
            let headers = headers(&[("if-none-match", tags)]);
            assert_eq!(is_unmodified(&headers, "\"a\""), expected, "{tags}");
        }
    }

    #[test]
    fn vary_is_extended_once() {
        let mut out = headers(&[]);
        for field in ["Accept-Encoding", "Accept", "Accept"] {
            add_vary(&mut out, field);
        }
        assert_eq!(out["vary"], "Accept-Encoding, Accept");
        let mut out = headers(&[("vary", "*")]);
        add_vary(&mut out, "Accept");
        assert_eq!(out["vary"], "*");
        let mut out = headers(&[("vary", "origin,ACCEPT")]);
        add_vary(&mut out, "Accept");
        assert_eq!(out["vary"], "origin,ACCEPT");
    }

    #[test]
    fn page_requests() {
        for (name, value, expected) in [
            ("accept", "text/HTML,*/*", true),
            ("accept", "application/xhtml+xml", true),
            ("accept", "*/*", false),
            ("sec-fetch-dest", "Document", true),
            ("sec-fetch-dest", "script", false),
        ] {
            assert_eq!(wants_page(&headers(&[(name, value)])), expected, "{value}");
        }
    }

    #[test]
    fn header_values_are_latin1() {
        assert_eq!(latin1(" caf\u{e9}\t").unwrap().as_bytes(), b"caf\xe9");
        assert_eq!(latin1(" a\tb\r\n").unwrap().as_bytes(), b"a\tb");
        assert!(latin1("\u{2603}").is_none() && latin1("a\r\nb").is_none());
        let mut raw = HeaderMap::new();
        raw.insert("accept", HeaderValue::from_bytes(b"caf\xe9").unwrap());
        assert_eq!(header_text(&raw, header::ACCEPT).unwrap(), "caf\u{e9}");
    }
}

//! Pre-rewritten HTML: root-relative URLs prefixed so a site works under
//! `sites.wisp.place/{did}/{rkey}/` instead of at the root of a host.
//!
//! A tag scanner rather than a DOM parser: only the attributes that matter change, everything
//! else is copied through byte for byte, and `<script>` and `<style>` text is never touched.
//! The firehose stores this output and hosting produces it on demand, so both must agree.
use std::borrow::Cow;

use url::{ParseError, Url};

use crate::redirects::js_whitespace;

/// Where a site's pre-rewritten copies live, below its own prefix. They embed the site's base
/// path, so unlike other bodies they are never shared by content.
pub const REWRITTEN_PREFIX: &str = ".rewritten/";

/// The base path the shared host serves a site under, which its pre-rewritten copy embeds.
pub fn shared_base_path(did: &str, rkey: &str) -> String {
    format!("/{did}/{rkey}/")
}

/// Whether a site-relative path is a pre-rewritten copy rather than an original path.
pub fn is_rewritten_path(path: &str) -> bool {
    path.starts_with(REWRITTEN_PREFIX)
}

/// The original path a pre-rewritten copy was derived from; an original path is returned as is.
pub fn original_of_rewritten_path(path: &str) -> &str {
    path.strip_prefix(REWRITTEN_PREFIX).unwrap_or(path)
}

/// The storage key of one pre-rewritten copy, given the original path.
pub fn rewritten_storage_key(did: &str, rkey: &str, path: &str) -> String {
    let path = path.strip_prefix('/').unwrap_or(path);
    format!("{did}/{rkey}/{REWRITTEN_PREFIX}{path}")
}

/// Whether a file looks like HTML by content type or extension.
pub fn is_html_content(path: &str, content_type: Option<&str>) -> bool {
    content_type.is_some_and(|mime| mime.contains("text/html"))
        || path
            .rsplit('.')
            .next()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

/// Decode like `TextDecoder`: malformed UTF-8 is replaced and one leading BOM is dropped.
pub fn decode_text(bytes: &[u8]) -> Cow<'_, str> {
    String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
}

/// Rewrite root-relative URLs so the document serves correctly from `base`. Relative URLs are
/// left alone: browsers resolve them against the document, which already lives under `base`.
/// Fails when a URL cannot be parsed, in which case the original document should be served.
pub fn rewrite_html_paths(html: &str, base: &str) -> Result<String, ParseError> {
    let base: Cow<'_, str> = if base.ends_with('/') {
        base.into()
    } else {
        format!("{base}/").into()
    };
    let mut output = String::with_capacity(html.len() + html.len() / 16);
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        output.push_str(&rest[..start]);
        rest = &rest[start..];
        if rest.starts_with("<!--") {
            let Some(end) = rest[4..].find("-->") else {
                break;
            };
            let (comment, tail) = rest.split_at(4 + end + 3);
            output.push_str(comment);
            rest = tail;
            continue;
        }
        let Some(end) = rest.find('>') else {
            break;
        };
        let (tag, tail) = rest.split_at(end + 1);
        rewrite_tag(tag, &base, &mut output)?;
        rest = tail;
        let Some(name) = raw_text_tag(tag) else {
            continue;
        };
        let Some(end) = closing_tag_end(rest, name) else {
            break;
        };
        let (raw, tail) = rest.split_at(end);
        output.push_str(raw);
        rest = tail;
    }
    output.push_str(rest);
    Ok(output)
}

fn skip_whitespace(text: &str) -> &str {
    text.trim_start_matches(js_whitespace)
}

/// `script` or `style` when the tag opens raw text that must be copied through.
fn raw_text_tag(tag: &str) -> Option<&'static str> {
    let body = skip_whitespace(tag.strip_prefix('<')?);
    let end = body
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-')))
        .unwrap_or(body.len());
    let name = ["script", "style"]
        .into_iter()
        .find(|name| body[..end].eq_ignore_ascii_case(name))?;
    let self_closing = tag
        .strip_suffix('>')?
        .trim_end_matches(js_whitespace)
        .ends_with('/');
    (!self_closing).then_some(name)
}

/// The end of the first `</name>` in `text`, whitespace allowed around the name.
fn closing_tag_end(text: &str, name: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(found) = text[from..].find("</") {
        from += found + 2;
        let candidate = skip_whitespace(&text[from..]);
        let Some(tail) = strip_prefix_ignore_case(candidate, name) else {
            continue;
        };
        if let Some(tail) = skip_whitespace(tail).strip_prefix('>') {
            return Some(text.len() - tail.len());
        }
    }
    None
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

struct Attribute<'a> {
    name: &'a str,
    value: &'a str,
    quote: Option<char>,
    /// Bytes from the start of the name to the end of the value.
    len: usize,
}

/// A rewritable attribute at the start of `text`.
fn attribute(text: &str) -> Option<Attribute<'_>> {
    // `srcset` precedes `src` so the whole name is taken.
    let (name, tail) = ["srcset", "src", "href", "action", "data", "poster"]
        .into_iter()
        .find_map(|name| {
            let tail = strip_prefix_ignore_case(text, name)?;
            Some((&text[..name.len()], tail))
        })?;
    let tail = skip_whitespace(skip_whitespace(tail).strip_prefix('=')?);
    let quote = tail.chars().next().filter(|c| matches!(c, '"' | '\''));
    let (value, end) = if let Some(quote) = quote {
        let value = &tail[1..];
        let len = value.find(quote)?;
        (&value[..len], 1 + len + 1)
    } else {
        let len = tail
            .find(|c: char| js_whitespace(c) || matches!(c, '"' | '\'' | '=' | '<' | '>' | '`'))
            .unwrap_or(tail.len());
        if len == 0 {
            return None;
        }
        (&tail[..len], len)
    };
    Some(Attribute {
        name,
        value,
        quote,
        len: text.len() - tail.len() + end,
    })
}

fn rewrite_tag(tag: &str, base: &str, output: &mut String) -> Result<(), ParseError> {
    let bytes = tag.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut copied = 0;
    let mut at = 1;
    while at < bytes.len() {
        let starts_name = !is_word(bytes[at - 1])
            && matches!(
                bytes[at].to_ascii_lowercase(),
                b's' | b'h' | b'a' | b'd' | b'p'
            );
        let Some(found) = starts_name.then(|| attribute(&tag[at..])).flatten() else {
            at += 1;
            continue;
        };
        let rewritten = if found.name.eq_ignore_ascii_case("srcset") {
            rewrite_srcset(found.value, base)?
        } else {
            rewrite_url(found.value, base)?
        };
        if rewritten != found.value {
            output.push_str(&tag[copied..at]);
            output.push_str(found.name);
            output.push('=');
            output.extend(found.quote);
            output.push_str(&rewritten);
            output.extend(found.quote);
            copied = at + found.len;
        }
        at += found.len;
    }
    output.push_str(&tag[copied..]);
    Ok(())
}

/// Characters the URL parser leaves as they are in a path. Dot segments are checked apart.
fn is_plain(path: &str) -> bool {
    !path.contains("/.")
        && path.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'/' | b'.' | b'-' | b'_' | b'~' | b'+' | b',' | b':' | b'@' | b'!' | b'='
                )
        })
}

fn rewrite_url<'a>(url: &'a str, base: &str) -> Result<Cow<'a, str>, ParseError> {
    // `//cdn.example.com` is protocol-relative, not a local path.
    if !url.starts_with('/') || url.starts_with("//") || url.starts_with(base) {
        return Ok(url.into());
    }
    if is_plain(url) {
        return Ok(format!("{base}{}", &url[1..]).into());
    }
    let resolved = Url::parse("http://x")?.join(url)?;
    // The URL standard escapes `^` in paths since 2023; the `url` crate does not yet.
    let path = resolved.path().replace('^', "%5E");
    let mut rewritten = format!("{base}{}", path.get(1..).unwrap_or_default());
    for (separator, part) in [('?', resolved.query()), ('#', resolved.fragment())] {
        if let Some(part) = part.filter(|part| !part.is_empty()) {
            rewritten.push(separator);
            rewritten.push_str(part);
        }
    }
    Ok(rewritten.into())
}

fn rewrite_srcset<'a>(srcset: &'a str, base: &str) -> Result<Cow<'a, str>, ParseError> {
    let mut rewritten = String::with_capacity(srcset.len() + base.len());
    for (index, entry) in srcset.split(',').enumerate() {
        if index > 0 {
            rewritten.push_str(", ");
        }
        let entry = entry.trim_matches(js_whitespace);
        let end = entry.find(js_whitespace).unwrap_or(entry.len());
        let (url, descriptor) = entry.split_at(end);
        rewritten.push_str(&rewrite_url(url, base)?);
        rewritten.push_str(descriptor);
    }
    Ok(rewritten.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "/did:plc:abc123/mysite/";

    /// Inputs and the output `rewriteHtmlPaths` gives for them, `null` where it throws; written by
    /// `tests/fixtures/generate-html.ts`.
    #[test]
    fn typescript_fixtures() {
        let cases: Vec<(String, String, Option<String>)> =
            serde_json::from_str(include_str!("../tests/fixtures/html.json")).unwrap();
        assert!(cases.len() > 1000);
        for (html, base, expected) in &cases {
            assert_eq!(
                rewrite_html_paths(html, base).ok().as_ref(),
                expected.as_ref(),
                "{html:?} under {base}"
            );
        }
    }

    #[test]
    fn untouched_documents_come_back_byte_for_byte() {
        for html in [
            "",
            "plain text",
            "<",
            "<!-- <a href=\"/x\">",
            "<a href=\"/x\"",
            "<script>let a = '<a href=\"/x\">'",
            "<md-block># `<section>`</md-block>",
        ] {
            assert_eq!(rewrite_html_paths(html, BASE).unwrap(), html);
        }
    }

    #[test]
    fn base_is_normalized_and_prefixes_once() {
        let once = rewrite_html_paths("<a href=\"/x\">", BASE.trim_end_matches('/')).unwrap();
        assert_eq!(once, format!("<a href=\"{BASE}x\">"));
        assert_eq!(rewrite_html_paths(&once, BASE).unwrap(), once);
    }

    #[test]
    fn html_by_type_or_extension() {
        for (path, mime) in [
            ("file.txt", Some("text/html; charset=utf-8")),
            ("/path/to/FILE.HTML", None),
            ("page.htm", None),
            ("html", None),
        ] {
            assert!(is_html_content(path, mime), "{path}");
        }
        for path in ["script.js", "README", "page.html/style.css"] {
            assert!(!is_html_content(path, None), "{path}");
        }
    }

    #[test]
    fn rewritten_paths() {
        assert_eq!(shared_base_path("did:plc:a", "site"), "/did:plc:a/site/");
        let key = rewritten_storage_key("did:plc:a", "site", "/docs/a.html");
        assert_eq!(key, "did:plc:a/site/.rewritten/docs/a.html");
        assert!(is_rewritten_path(".rewritten/a.html"));
        assert_eq!(original_of_rewritten_path(".rewritten/a.html"), "a.html");
        assert_eq!(original_of_rewritten_path("a.html"), "a.html");
    }

    #[test]
    fn decodes_like_text_decoder() {
        assert_eq!(decode_text(b"\xef\xbb\xbfa\xff"), "a\u{fffd}");
        assert_eq!(decode_text(b"\xef\xbb\xbf\xef\xbb\xbfa"), "\u{feff}a");
    }
}

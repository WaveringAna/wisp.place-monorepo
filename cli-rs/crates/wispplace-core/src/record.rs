//! The rules the TypeScript services apply to `place.wisp.*` records:
//! `parseWispTreeJson` plus the generated `validateRecord` on top of
//! `@atproto/lexicon`. Everything works on the raw JSON, in one pass and
//! without copying it, because site trees are walked as JSON afterwards.
//!
//! The validator is deliberately as lenient as the original: unknown fields
//! are ignored, an entry's `node` is an open union (a foreign `$type` passes
//! unchecked), a blob's `maxSize` is not enforced and legacy `{cid, mimeType}`
//! blobs are accepted.
use crate::constants::FS_COLLECTION;
use jacquard_common::types::cid::IpldCid;
use serde_json::{Map, Value};

const MAX_LINK_LENGTH: usize = 2048;
const MAX_LEXICON_BLOB_SIZE: u64 = 1_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidRecord;

impl std::fmt::Display for InvalidRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Record does not match its lexicon")
    }
}

impl std::error::Error for InvalidRecord {}

type Check = Result<(), InvalidRecord>;

fn ensure(valid: bool) -> Check {
    valid.then_some(()).ok_or(InvalidRecord)
}

/// Validate a `place.wisp.fs` or `place.wisp.subfs` record that went through
/// [`normalize_tree`](crate::subfs::normalize_tree).
pub fn validate_tree(record: &Value, namespace: &str) -> Check {
    check_tree(record, namespace, is_blob_ref)
}

/// [`validate_tree`], but also refusing blobs whose declared size is not one
/// the lexicon allows, which the services only find out by downloading.
pub fn validate_tree_for_pull(record: &Value, namespace: &str) -> Check {
    check_tree(record, namespace, |blob| {
        is_blob_ref(blob)
            && blob["size"]
                .as_u64()
                .is_some_and(|size| size <= MAX_LEXICON_BLOB_SIZE)
    })
}

fn check_tree(record: &Value, namespace: &str, valid_blob: impl Fn(&Value) -> bool) -> Check {
    let record = typed_record(record, namespace)?;
    if namespace == FS_COLLECTION {
        ensure(record.get("site").is_some_and(Value::is_string))?;
    }
    optional(record, "fileCount", |count| integer_within(count, 1000))?;
    let created_at = record.get("createdAt").and_then(Value::as_str);
    ensure(created_at.is_some_and(is_datetime_lenient))?;

    let mut pending = vec![record.get("root").ok_or(InvalidRecord)?];
    while let Some(directory) = pending.pop() {
        let directory = directory.as_object().ok_or(InvalidRecord)?;
        ensure(has_text(directory, "type", "directory"))?;
        let entries = directory.get("entries").and_then(Value::as_array);
        let entries = entries.ok_or(InvalidRecord)?;
        ensure(entries.len() <= 500)?;
        for entry in entries {
            ensure(entry.get("name").is_some_and(|name| text_within(name, 255)))?;
            let node = entry.get("node").and_then(Value::as_object);
            let node = node.ok_or(InvalidRecord)?;
            match node_kind(node, namespace)? {
                Some("directory") => pending.push(&entry["node"]),
                Some("file") => {
                    ensure(node.get("blob").is_some_and(&valid_blob))?;
                    validate_file(node)?;
                }
                Some("subfs") => validate_mount(node, namespace)?,
                _ => {}
            }
        }
    }
    Ok(())
}

/// Validate a `place.wisp.settings` record.
pub fn validate_settings(record: &Value) -> Check {
    let record = typed_record(record, "place.wisp.settings")?;
    optional(record, "directoryListing", Value::is_boolean)?;
    optional(record, "cleanUrls", Value::is_boolean)?;
    optional(record, "spaMode", |value| text_within(value, 500))?;
    optional(record, "custom404", |value| text_within(value, 500))?;
    optional(record, "indexFiles", |files| {
        list_within(files, 10, |file| text_within(file, 255))
    })?;
    optional(record, "headers", |headers| {
        list_within(headers, 50, |header| {
            header.get("name").is_some_and(|v| text_within(v, 100))
                && header.get("value").is_some_and(|v| text_within(v, 1000))
                && header.get("path").is_none_or(|v| text_within(v, 500))
        })
    })
}

/// Records are the one place `$type` has to be the record's own.
fn typed_record<'a>(
    record: &'a Value,
    collection: &str,
) -> Result<&'a Map<String, Value>, InvalidRecord> {
    ensure(!is_unreadable(record))?;
    let record = record.as_object().ok_or(InvalidRecord)?;
    ensure(has_text(record, "$type", collection))?;
    Ok(record)
}

/// What makes the TypeScript parser throw at any depth, unknown fields
/// included: a `__proto__` key, or a legacy blob whose CID is not one.
fn is_unreadable(value: &Value) -> bool {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        let nested = |value: &&Value| value.is_array() || value.is_object();
        match value {
            Value::Array(items) => pending.extend(items.iter().filter(nested)),
            Value::Object(map) => {
                let cid = legacy_blob_cid(map);
                if map.contains_key("__proto__") || cid.is_some_and(|cid| parse_cid(cid).is_none())
                {
                    return true;
                }
                pending.extend(map.values().filter(nested));
            }
            _ => {}
        }
    }
    false
}

/// The CID of `{cid, mimeType}`, which old records have instead of a blob ref.
fn legacy_blob_cid(blob: &Map<String, Value>) -> Option<&str> {
    let legacy = blob.len() == 2 && blob.get("mimeType").is_some_and(Value::is_string);
    blob.get("cid").and_then(Value::as_str).filter(|_| legacy)
}

/// The union member a node claims to be, or `None` for a foreign `$type`.
fn node_kind<'a>(
    node: &'a Map<String, Value>,
    namespace: &str,
) -> Result<Option<&'a str>, InvalidRecord> {
    let tag = node.get("$type").and_then(Value::as_str);
    let tag = tag.ok_or(InvalidRecord)?;
    ensure(!tag.starts_with('#') && tag.matches('#').count() < 2)?;
    let kind = tag
        .strip_prefix("lex:")
        .unwrap_or(tag)
        .strip_prefix(namespace)
        .and_then(|rest| rest.strip_prefix('#'));
    Ok(kind.filter(|kind| matches!(*kind, "file" | "directory" | "subfs")))
}

fn validate_file(node: &Map<String, Value>) -> Check {
    ensure(has_text(node, "type", "file"))?;
    optional(node, "encoding", |encoding| encoding == "gzip")?;
    optional(node, "mimeType", Value::is_string)?;
    optional(node, "base64", Value::is_boolean)
}

fn validate_mount(node: &Map<String, Value>, namespace: &str) -> Check {
    ensure(has_text(node, "type", "subfs"))?;
    let subject = node.get("subject").and_then(Value::as_str);
    ensure(subject.is_some_and(is_at_uri))?;
    // place.wisp.subfs#subfs has no `flat`; there it is just an unknown field.
    optional(node, "flat", |flat| {
        flat.is_boolean() || namespace != FS_COLLECTION
    })
}

fn is_blob_ref(blob: &Value) -> bool {
    let Some(blob) = blob.as_object() else {
        return false;
    };
    if !has_text(blob, "$type", "blob") {
        return legacy_blob_cid(blob).is_some_and(|cid| parse_cid(cid).is_some());
    }
    let link = blob.get("ref").and_then(Value::as_object);
    let link = link.filter(|link| link.len() == 1);
    let link = link
        .and_then(|link| link.get("$link"))
        .and_then(Value::as_str);
    blob.len() == 4
        && blob.get("mimeType").is_some_and(Value::is_string)
        && blob.get("size").is_some_and(Value::is_number)
        && link.is_some_and(|link| link.len() <= MAX_LINK_LENGTH && parse_cid(link).is_some())
}

/// Parse a CID the way `multiformats` does: CIDv0, or CIDv1 in base32, base36
/// or base58btc, with nothing trailing.
pub fn parse_cid(text: &str) -> Option<IpldCid> {
    let cid = IpldCid::try_from(text).ok()?;
    match text.as_bytes().first()? {
        // `to_string` is the canonical spelling in these two.
        b'Q' | b'b' => (cid.to_string() == text).then_some(cid),
        b'k' | b'z' => Some(cid),
        _ => None,
    }
}

fn optional(object: &Map<String, Value>, key: &str, valid: impl Fn(&Value) -> bool) -> Check {
    ensure(object.get(key).is_none_or(valid))
}

fn has_text(object: &Map<String, Value>, key: &str, expected: &str) -> bool {
    object.get(key).and_then(Value::as_str) == Some(expected)
}

fn text_within(value: &Value, max_bytes: usize) -> bool {
    value.as_str().is_some_and(|text| text.len() <= max_bytes)
}

fn list_within(value: &Value, max_items: usize, valid: impl Fn(&Value) -> bool) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.len() <= max_items && items.iter().all(valid))
}

/// `Number.isInteger`: `5.0` counts.
fn integer_within(value: &Value, max: u64) -> bool {
    value.as_u64().is_some_and(|n| n <= max)
        || value
            .as_f64()
            .is_some_and(|n| n.fract() == 0.0 && (0.0..=max as f64).contains(&n))
}

/// `isAtUriString` in its strict form: no query or trailing slash.
pub fn is_at_uri(uri: &str) -> bool {
    const PUNCTUATION: &[u8] = b"._~:@!$&'()*+,;=%/\\[]#?-";
    if uri.len() > 8192
        || !uri
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || PUNCTUATION.contains(&b))
    {
        return false;
    }
    let Some(rest) = uri.strip_prefix("at://") else {
        return false;
    };
    let (path, fragment) = match rest.split_once('#') {
        Some((path, fragment)) => (path, Some(fragment)),
        None => (rest, None),
    };
    if path.contains('?') || !fragment.is_none_or(is_json_pointer) {
        return false;
    }
    let mut parts = path.split('/');
    parts.next().is_some_and(is_at_identifier)
        && parts.next().is_none_or(is_nsid)
        && parts.next().is_none_or(is_record_key)
        && parts.next().is_none()
}

fn is_json_pointer(fragment: &str) -> bool {
    const PUNCTUATION: &[u8] = b"._~:@!$&')(*+,;=%[]/-";
    fragment.starts_with('/')
        && fragment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || PUNCTUATION.contains(&b))
        && crate::path::decode_uri_component(fragment).is_some()
}

fn is_at_identifier(text: &str) -> bool {
    if text.starts_with("did:") {
        is_did(text)
    } else {
        is_handle(text)
    }
}

/// Lexicon-level DID syntax; which methods are supported is the resolver's call.
pub fn is_did(text: &str) -> bool {
    let Some((method, id)) = text
        .strip_prefix("did:")
        .and_then(|rest| rest.split_once(':'))
    else {
        return false;
    };
    text.len() <= 2048
        && !method.is_empty()
        && method.bytes().all(|b| b.is_ascii_lowercase())
        && !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:%-".contains(&b))
        && !id.ends_with([':', '%'])
}

fn is_handle(text: &str) -> bool {
    let Some((_, top_level)) = text.rsplit_once('.') else {
        return false;
    };
    crate::identity::is_dns_name(text) && top_level.starts_with(|c: char| c.is_ascii_alphabetic())
}

fn is_nsid(text: &str) -> bool {
    let Some((authority, name)) = text.rsplit_once('.') else {
        return false;
    };
    text.len() <= 253 + 1 + 63
        && authority.contains('.')
        && authority.split('.').all(crate::identity::is_hostname_label)
        && authority.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub fn is_record_key(text: &str) -> bool {
    (1..=512).contains(&text.len())
        && !matches!(text, "." | "..")
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_~.:-".contains(&b))
}

/// `isDatetimeStringLenient`: what `iso-datestring-validator` accepts (no
/// offset, basic format, odd separators), or a strict AT Protocol datetime.
pub fn is_datetime_lenient(text: &str) -> bool {
    iso_datetime(text) || strict_datetime(text)
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Only ever given a handful of digits, so it cannot overflow.
fn number(text: &[char]) -> Option<u32> {
    text.iter()
        .try_fold(0, |value, c| Some(value * 10 + c.to_digit(10)?))
}

/// The separator `iso-datestring-validator` found, spliced into its patterns:
/// `.` therefore matches anything, and pattern syntax never matches.
fn separated(text: &[char], separator: Option<char>) -> Option<&[char]> {
    let Some(separator) = separator else {
        return Some(text);
    };
    let (first, rest) = text.split_first()?;
    let matches = match separator {
        '.' => !matches!(first, '\n' | '\r' | '\u{2028}' | '\u{2029}'),
        '\\' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' => false,
        _ => *first == separator,
    };
    matches.then_some(rest)
}

fn non_digit(text: &[char]) -> Option<char> {
    text.iter().copied().find(|c| !c.is_ascii_digit())
}

fn iso_datetime(text: &str) -> bool {
    let mut parts = text.split('T');
    let date: Vec<char> = parts.next().unwrap_or_default().chars().collect();
    let time: Vec<char> = parts.next().unwrap_or_default().chars().collect();
    iso_date(&date).unwrap_or(false) && !time.is_empty() && iso_time_with_offset(&time)
}

fn iso_date(date: &[char]) -> Option<bool> {
    let separator = non_digit(date);
    let year = number(date.get(..4)?)?;
    let rest = separated(&date[4..], separator)?;
    let month = number(rest.get(..2)?)?;
    let rest = separated(&rest[2..], separator)?;
    let day = number(rest.get(..2)?)?;
    // Year 0 is not a leap year to these patterns.
    let days = if (year, month) == (0, 2) {
        28
    } else {
        days_in_month(year, month)
    };
    Some(rest.len() == 2 && (1..=12).contains(&month) && (1..=days).contains(&day))
}

fn iso_time_with_offset(time: &[char]) -> bool {
    let separator = time.iter().enumerate().find_map(|(at, c)| {
        let rest = &time[at + 1..];
        let digits = rest.iter().take_while(|c| c.is_ascii_digit()).count();
        let repeated = digits > 0 && rest.get(digits) == Some(c);
        (repeated && !matches!(c, 'Z' | '+' | '-') && !c.is_ascii_digit()).then_some(*c)
    });
    if !time.iter().any(|c| matches!(c, 'Z' | '+' | '-')) {
        return iso_time(time, separator);
    }
    if time.last() == Some(&'Z') {
        let mut local = time.to_vec();
        local.remove(time.iter().position(|c| *c == 'Z').unwrap_or_default());
        return iso_time(&local, separator);
    }
    let mut parts = time.split(|c| matches!(c, '+' | '-'));
    let (Some(local), Some(offset)) = (parts.next(), parts.next()) else {
        return false;
    };
    iso_time(local, separator) && iso_offset(offset, time.contains(&'+')).unwrap_or(false)
}

fn iso_time(time: &[char], separator: Option<char>) -> bool {
    let parse = || {
        let hour = number(time.get(..2)?)?;
        let rest = separated(&time[2..], separator)?;
        let minute = number(rest.get(..2)?)?;
        ((hour < 24 && minute < 60) || (hour, minute) == (24, 0)).then_some(&rest[2..])
    };
    // The original pattern ends in `.` for the fraction's point: any character.
    let fraction = |rest: &[char]| {
        rest.is_empty()
            || ((2..=10).contains(&rest.len())
                && !matches!(rest[0], '\n' | '\r' | '\u{2028}' | '\u{2029}')
                && rest[1..].iter().all(char::is_ascii_digit))
    };
    let seconds = |rest: &[char]| {
        let rest = separated(rest, separator)?;
        let second = number(rest.get(..2)?)?;
        Some(second <= 60 && fraction(&rest[2..]))
    };
    parse().is_some_and(|rest| fraction(rest) || seconds(rest).unwrap_or(false))
}

/// Offsets in use when the pattern was written, by hour.
fn iso_offset(offset: &[char], positive: bool) -> Option<bool> {
    let separator = non_digit(offset);
    let hour = number(offset.get(..2)?)?;
    let rest = separated(&offset[2..], separator)?;
    let minute = number(rest.get(..2)?)?;
    let minutes: &[u32] = match (positive, hour) {
        (true, 3 | 4 | 6 | 9 | 10) => &[0, 30],
        (true, 5) => &[0, 30, 45],
        (true, 8 | 12) => &[0, 45],
        (true, 0..=14) => &[0],
        (false, 3 | 9) => &[0, 30],
        (false, 1..=12) => &[0],
        _ => &[],
    };
    Some(rest.len() == 2 && minutes.contains(&minute))
}

fn strict_datetime(text: &str) -> bool {
    if text.len() > 64 || !text.is_ascii() || text.ends_with("-00:00") {
        return false;
    }
    let text: Vec<char> = text.chars().collect();
    let parse = || {
        let field = |at: usize, length: usize| number(text.get(at..at + length)?);
        let (year, month, day) = (field(0, 4)?, field(5, 2)?, field(8, 2)?);
        let (hour, minute, second) = (field(11, 2)?, field(14, 2)?, field(17, 2)?);
        let punctuated = [(4, '-'), (7, '-'), (10, 'T'), (13, ':'), (16, ':')]
            .iter()
            .all(|(at, c)| text[*at] == *c);
        let mut rest = &text[19..];
        if rest.first() == Some(&'.') {
            let digits = rest[1..].iter().take_while(|c| c.is_ascii_digit()).count();
            (digits > 0).then_some(())?;
            rest = &rest[1 + digits..];
        }
        let offset = match rest {
            ['Z'] => 0,
            [sign @ ('+' | '-'), a, b, ':', c, d] => {
                let (hours, minutes) = (number(&[*a, *b])?, number(&[*c, *d])?);
                (hours < 24 && minutes < 60).then_some(())?;
                let offset = (hours * 60 + minutes) as i64;
                if *sign == '+' { offset } else { -offset }
            }
            _ => return None,
        };
        // The UTC instant must stay within years 0000 to 9999.
        let utc = (hour * 60 + minute) as i64 - offset;
        let in_range = !((year, month, day) == (0, 1, 1) && utc < 0
            || (year, month, day) == (9999, 12, 31) && utc >= 24 * 60);
        Some(
            punctuated
                && in_range
                && (1..=12).contains(&month)
                // JavaScriptCore's `Date` takes February 29 in any year.
                && (1..=days_in_month(4, month)).contains(&day)
                && hour < 24
                && minute < 60
                && second < 60,
        )
    };
    parse().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::SUBFS_COLLECTION;
    use crate::subfs::normalize_tree;
    use serde_json::json;

    /// Verdicts recorded from `@atproto/lexicon` 0.7.7 and the generated
    /// `validateRecord` functions; see `tests/fixtures/generate-records.ts`.
    #[test]
    fn agrees_with_the_typescript_validators() {
        let vectors: Value =
            serde_json::from_str(include_str!("../tests/fixtures/records.json")).expect("vectors");
        let verdicts = |kind: &str, check: &dyn Fn(&Value) -> bool| {
            let vectors = vectors[kind].as_array().expect("vector list");
            assert!(!vectors.is_empty(), "{kind}");
            let wrong: Vec<_> = vectors
                .iter()
                .filter(|vector| check(&vector[0]) != (vector[1] == true))
                .map(ToString::to_string)
                .collect();
            assert!(wrong.is_empty(), "{kind}:\n{}", wrong.join("\n"));
        };
        let tree = |record: &Value, namespace: &str| {
            let mut record = record.clone();
            normalize_tree(&mut record, namespace);
            validate_tree(&record, namespace).is_ok()
        };
        verdicts("datetime", &|v| v.as_str().is_some_and(is_datetime_lenient));
        verdicts("atUri", &|v| v.as_str().is_some_and(is_at_uri));
        verdicts("cid", &|v| {
            v.as_str().is_some_and(|v| parse_cid(v).is_some())
        });
        verdicts("fs", &|v| tree(v, FS_COLLECTION));
        verdicts("subfs", &|v| tree(v, SUBFS_COLLECTION));
        verdicts("settings", &|v| validate_settings(v).is_ok());
    }

    #[test]
    fn pulls_also_bound_the_declared_blob_size() {
        const CID: &str = "bafkreie56uer6qjm7mqckb52xtd3mecy77t5axnumzdcnhjzpcwiin6zue";
        let verdicts = |blob: Value| {
            let record = json!({
                "$type": FS_COLLECTION, "site": "s", "createdAt": "2026-01-01T00:00:00Z",
                "root": {"type": "directory", "entries": [{"name": "a", "node": {
                    "$type": "place.wisp.fs#file", "type": "file", "blob": blob
                }}]}
            });
            (
                validate_tree(&record, FS_COLLECTION).is_ok(),
                validate_tree_for_pull(&record, FS_COLLECTION).is_ok(),
            )
        };
        let blob = |size: Value| json!({"$type": "blob", "ref": {"$link": CID}, "mimeType": "a/b", "size": size});
        assert_eq!(verdicts(blob(json!(1_000_000_000))), (true, true));
        assert_eq!(verdicts(blob(json!(1_000_000_001))), (true, false));
        assert_eq!(verdicts(blob(json!(-1))), (true, false));
        assert_eq!(
            verdicts(json!({"cid": CID, "mimeType": "a/b"})),
            (true, false)
        );
        assert_eq!(
            verdicts(json!({"cid": "nope", "mimeType": "a/b"})),
            (false, false)
        );
    }
}

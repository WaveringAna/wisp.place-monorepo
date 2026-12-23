//! Content-addressed names for stored site file bodies, and the manifest maps that use them.
//!
//! The stored body is not a function of the blob CID alone: the writer derives it from the blob
//! bytes plus the manifest's `mimeType`, `encoding` and `base64`. The key therefore pairs the
//! source CID with a `variant` over those flags, so two manifests that interpret one blob
//! differently never share an object. Hosting and firehose must agree on every byte of this.
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde_json::Value;
use sha2::{Digest, Sha256};

pub const PREFIX: &str = "cas/";
const VARIANT_VERSION: &str = "v1";
const MAX_CID_LENGTH: usize = 512;
const MAX_EXTENSION_LENGTH: usize = 16;

/// Manifest path to CID or CAS key.
pub type FileMap = BTreeMap<String, String>;

/// A CID that could alter a key's structure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidCid {
    pub length: usize,
}
impl fmt::Display for InvalidCid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Invalid CID for content-addressed key (length {})",
            self.length
        )
    }
}
impl std::error::Error for InvalidCid {}

/// Hash of the manifest flags that decide the stored bytes and their metadata.
pub fn cas_variant(mime_type: Option<&str>, encoding: Option<&str>, base64: bool) -> String {
    // NUL separators make field boundaries unambiguous; the version prefix lets a future
    // derivation coexist with objects already stored under this one.
    let digest = Sha256::new()
        .chain_update(VARIANT_VERSION)
        .chain_update([0])
        .chain_update(mime_type.unwrap_or_default())
        .chain_update([0])
        .chain_update(encoding.unwrap_or_default())
        .chain_update([0])
        .chain_update(if base64 { "1" } else { "0" })
        .finalize();
    data_encoding::HEXLOWER.encode(&digest[..4])
}

fn is_cid(cid: &str) -> bool {
    (1..=MAX_CID_LENGTH).contains(&cid.len()) && cid.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn is_extension(ext: &str) -> bool {
    (1..=MAX_EXTENSION_LENGTH).contains(&ext.len())
        && ext
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// The lowercased extension of a path; a leading dot is a dotfile, a trailing one has none.
fn path_extension(path: &str) -> Option<String> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let (stem, ext) = name.rsplit_once('.')?;
    let ext = ext.to_lowercase();
    (!stem.is_empty() && is_extension(&ext)).then_some(ext)
}

/// `cas/{cid}.{variant}[.{ext}]`. Only the path's extension is used, so tier placement rules
/// keep matching.
pub fn cas_key(
    cid: &str,
    path: &str,
    mime_type: Option<&str>,
    encoding: Option<&str>,
    base64: bool,
) -> Result<String, InvalidCid> {
    if !is_cid(cid) {
        return Err(InvalidCid { length: cid.len() });
    }
    let variant = cas_variant(mime_type, encoding, base64);
    Ok(match path_extension(path) {
        Some(ext) => format!("{PREFIX}{cid}.{variant}.{ext}"),
        None => format!("{PREFIX}{cid}.{variant}"),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CasKey<'a> {
    pub cid: &'a str,
    pub variant: &'a str,
    pub ext: Option<&'a str>,
}

/// Inverse of [`cas_key`]; `None` for anything that is not exactly one of its outputs.
pub fn parse_cas_key(key: &str) -> Option<CasKey<'_>> {
    let (cid, rest) = key.strip_prefix(PREFIX)?.split_once('.')?;
    let (variant, ext) = match rest.split_once('.') {
        Some((variant, ext)) => (variant, Some(ext)),
        None => (rest, None),
    };
    let is_variant = variant.len() == 8
        && variant
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    (is_cid(cid) && is_variant && ext.is_none_or(is_extension)).then_some(CasKey {
        cid,
        variant,
        ext,
    })
}

pub fn is_cas_key(key: &str) -> bool {
    parse_cas_key(key).is_some()
}

/// A jsonb column may hold its value as a JSON string.
fn unwrap_json_string(value: &Value) -> Option<Cow<'_, Value>> {
    match value {
        Value::String(text) => serde_json::from_str(text).ok().map(Cow::Owned),
        other => Some(Cow::Borrowed(other)),
    }
}

/// Read `site_cache.file_objects`. `None` (nothing mapped) unless every value is a well-formed
/// CAS key: a read must never be steered at an arbitrary storage key, and a half-trusted mapping
/// would serve some paths and silently drop others.
pub fn normalize_file_objects(value: &Value) -> Option<FileMap> {
    unwrap_json_string(value)?
        .as_object()?
        .iter()
        .map(|(path, key)| {
            let key = key.as_str().filter(|key| is_cas_key(key))?;
            Some((path.clone(), key.to_owned()))
        })
        .collect()
}

/// Read `site_cache.file_cids`: an object, `[[path, cid]]`, `[{path, cid}]`, or any of those as a
/// JSON string. Anything else is an empty manifest, and entries that are not strings are dropped.
pub fn normalize_file_cids(value: &Value) -> FileMap {
    fn pair(path: &Value, cid: &Value) -> Option<(String, String)> {
        Some((path.as_str()?.to_owned(), cid.as_str()?.to_owned()))
    }
    let Some(value) = unwrap_json_string(value) else {
        return FileMap::new();
    };
    match value.as_ref() {
        Value::Object(entries) => entries
            .iter()
            .filter_map(|(path, cid)| Some((path.clone(), cid.as_str()?.to_owned())))
            .collect(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::Array(entry) => pair(entry.first()?, entry.get(1)?),
                Value::Object(entry) => pair(entry.get("path")?, entry.get("cid")?),
                _ => None,
            })
            .collect(),
        _ => FileMap::new(),
    }
}

/// Keys referenced by one site. A site holds one reference per distinct key, however many paths
/// use it.
pub fn distinct_cas_keys(objects: Option<&FileMap>) -> BTreeSet<&str> {
    objects
        .into_iter()
        .flat_map(FileMap::values)
        .map(String::as_str)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CID: &str = "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku";

    fn css(cid: &str, path: &str) -> String {
        cas_key(cid, path, Some("text/css"), None, false).unwrap()
    }
    fn map(entries: &[(&str, &str)]) -> FileMap {
        entries
            .iter()
            .map(|(path, cid)| (path.to_string(), css(cid, path)))
            .collect()
    }

    #[test]
    fn variant_golden_values() {
        // Independent golden values: changing any of them re-keys every stored object.
        for (mime, encoding, base64, expected) in [
            (Some("text/html"), None, false, "ebb2ee7b"),
            (Some("text/css"), Some("gzip"), false, "629c66c8"),
            (None, None, false, "51cab812"),
            (Some(""), Some(""), false, "51cab812"),
            (Some("text/plain"), None, true, "0d834fbc"),
        ] {
            assert_eq!(cas_variant(mime, encoding, base64), expected);
        }
        assert_ne!(
            cas_variant(Some("ab"), Some("c"), false),
            cas_variant(Some("a"), Some("bc"), false)
        );
        assert_ne!(
            cas_variant(Some("Text/HTML"), None, false),
            cas_variant(Some("text/html"), None, false)
        );
    }

    #[test]
    fn keys_use_only_a_safe_last_extension() {
        let bare = format!("cas/{CID}.{}", cas_variant(Some("text/css"), None, false));
        for (path, ext) in [
            ("assets/app.css", ".css"),
            ("dist/bundle.TAR.GZ", ".gz"),
            ("../../etc/passwd.css", ".css"),
            ("LICENSE", ""),
            (".gitignore", ""),
            ("conf/.htaccess", ""),
            ("file.", ""),
            ("v1.2/readme", ""),
            ("file.c++", ""),
            ("file.aaaaaaaaaaaaaaaaa", ""),
        ] {
            assert_eq!(css(CID, path), format!("{bare}{ext}"), "{path}");
        }
    }

    #[test]
    fn rejects_unsafe_cids() {
        let long = "a".repeat(513);
        for cid in [
            "",
            "has space",
            "a/b",
            "a\\b",
            "a.b",
            "../x",
            "a\0b",
            "é",
            &long,
        ] {
            assert_eq!(
                cas_key(cid, "a.css", None, None, false),
                Err(InvalidCid { length: cid.len() })
            );
        }
    }

    #[test]
    fn parses_only_generated_keys() {
        let key = cas_key(CID, "x/y.min.js", Some("text/plain"), Some("gzip"), false).unwrap();
        let parsed = parse_cas_key(&key).unwrap();
        assert_eq!((parsed.cid, parsed.ext), (CID, Some("js")));
        assert_eq!(parse_cas_key(&css(CID, "LICENSE")).unwrap().ext, None);
        for key in [
            String::new(),
            "did:plc:x/site/index.html".into(),
            format!("cas/{CID}"),
            format!("cas/{CID}.ZZZZZZZZ"),
            format!("cas/{CID}.ebb2ee7b."),
            format!("cas/{CID}.ebb2ee7b.css/extra"),
            format!("cas/{CID}.ebb2ee7b.css.gz"),
            format!("cas/../{CID}.ebb2ee7b"),
            format!("cas/{CID}.ebb2ee7B"),
            format!("cas/{CID}.ebb2ee7b.CSS"),
            format!("xcas/{CID}.ebb2ee7b"),
            "cas/a/b.ebb2ee7b".into(),
        ] {
            assert!(!is_cas_key(&key), "{key}");
        }
    }

    #[test]
    fn file_objects_are_all_or_nothing() {
        let objects = map(&[("a.css", "bafa"), ("__proto__", "bafb")]);
        let value = json!(objects);
        assert_eq!(normalize_file_objects(&value), Some(objects.clone()));
        assert_eq!(
            normalize_file_objects(&json!(value.to_string())),
            Some(objects)
        );
        assert_eq!(normalize_file_objects(&json!({})), Some(FileMap::new()));
        for value in [
            json!(null),
            json!("{not json"),
            json!([["a.css", "x"]]),
            json!(7),
            json!("\"x\""),
            json!({"a.css": css("bafa", "a.css"), "b.css": "did:plc:x/site/index.html"}),
            json!({"a.css": css("bafa", "a.css"), "b.css": 42}),
        ] {
            assert_eq!(normalize_file_objects(&value), None, "{value}");
        }
    }

    #[test]
    fn file_cids_accept_every_stored_shape() {
        let expected = FileMap::from([("a".into(), "1".into()), ("b".into(), "2".into())]);
        for value in [
            json!({"a": "1", "b": "2", "c": 3}),
            json!([["a", "1"], ["b", "2"], ["c", 3], ["d"]]),
            json!([{"path": "a", "cid": "0"}, {"path": "a", "cid": "1"}, {"path": "b", "cid": "2"}, null]),
        ] {
            assert_eq!(normalize_file_cids(&value), expected);
            assert_eq!(normalize_file_cids(&json!(value.to_string())), expected);
        }
        for value in [json!(null), json!("nope"), json!("\"x\""), json!(4)] {
            assert!(normalize_file_cids(&value).is_empty());
        }
    }

    #[test]
    fn distinct_keys_count_a_shared_body_once() {
        let both = map(&[("a.css", "bafa"), ("copy.css", "bafa"), ("b.css", "bafb")]);
        let keys = distinct_cas_keys(Some(&both));
        assert_eq!(keys.len(), 2);
        assert!(keys.contains(both["a.css"].as_str()));
        assert!(keys.contains(both["b.css"].as_str()));
    }
}

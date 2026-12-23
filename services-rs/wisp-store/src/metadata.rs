//! Object metadata in both persisted forms: the disk tier's `.meta` JSON and S3 user metadata.
//! TypeScript services read and write the same objects, so names and spellings are fixed.
use bytes::Bytes;
use chrono::{DateTime, SecondsFormat, Utc};
use data_encoding::HEXLOWER;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};
use wispplace_core::{path::decode_uri_component, redirects::encode_component};

/// Everything stored beside a body. Times are Unix milliseconds.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Metadata {
    pub key: String,
    /// Stored byte length, before any decompression.
    pub size: u64,
    pub created_at: i64,
    pub last_accessed: i64,
    pub access_count: u64,
    /// Compressed by the storage layer itself. Wisp never does; gzip bodies say so in `custom`.
    pub compressed: bool,
    /// SHA-256 of the stored bytes, in hex.
    pub checksum: String,
    pub ttl: Option<i64>,
    pub mime_type: Option<String>,
    pub encoding: Option<String>,
    /// TypeScript's `customMetadata`: `encoding`, `mimeType`, `sourceCid` and friends.
    pub custom: Arc<HashMap<String, String>>,
}

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

pub fn sha256_hex(data: &[u8]) -> String {
    HEXLOWER.encode(&Sha256::digest(data))
}

/// Enough of a hash to tell log lines apart without repeating what they are about.
pub fn short_digest(text: &str) -> String {
    let mut digest = sha256_hex(text.as_bytes());
    digest.truncate(16);
    digest
}

fn iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_iso(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp_millis())
}

/// The `.meta` file, in the field order TypeScript writes.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MetaFile<'a> {
    key: &'a str,
    size: u64,
    created_at: String,
    last_accessed: String,
    access_count: u64,
    compressed: bool,
    checksum: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime_type: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding: Option<&'a str>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    custom_metadata: BTreeMap<&'a str, &'a str>,
}

/// Lenient: TypeScript writes an invalid date or number as `null`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMetaFile {
    key: String,
    #[serde(default)]
    size: Option<f64>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    last_accessed: Option<String>,
    #[serde(default)]
    access_count: Option<f64>,
    #[serde(default)]
    compressed: Option<bool>,
    #[serde(default)]
    checksum: Option<String>,
    #[serde(default)]
    ttl: Option<String>,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    encoding: Option<String>,
    #[serde(default)]
    custom_metadata: Option<HashMap<String, serde_json::Value>>,
}

/// The leading digits of a number, as `parseInt` reads them.
fn parse_int(value: &str) -> u64 {
    let value = value.trim_start();
    let end = value
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(value.len());
    value[..end].parse().unwrap_or(0)
}

impl Metadata {
    /// Metadata for a body about to be stored.
    pub fn for_body(key: &str, data: &[u8], custom: HashMap<String, String>) -> Self {
        let now = now_ms();
        Self {
            key: key.to_owned(),
            size: data.len() as u64,
            created_at: now,
            last_accessed: now,
            checksum: sha256_hex(data),
            custom: Arc::new(custom),
            ..Self::default()
        }
    }

    pub fn is_expired(&self) -> bool {
        self.ttl.is_some_and(|ttl| now_ms() > ttl)
    }

    fn sorted_custom(&self) -> BTreeMap<&str, &str> {
        self.custom
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }

    pub(crate) fn to_file(&self) -> Vec<u8> {
        serde_json::to_vec_pretty(&MetaFile {
            key: &self.key,
            size: self.size,
            created_at: iso(self.created_at),
            last_accessed: iso(self.last_accessed),
            access_count: self.access_count,
            compressed: self.compressed,
            checksum: &self.checksum,
            ttl: self.ttl.map(iso),
            mime_type: self.mime_type.as_deref(),
            encoding: self.encoding.as_deref(),
            custom_metadata: self.sorted_custom(),
        })
        .expect("metadata always serializes")
    }

    /// `None` for an empty, partial or foreign file, which reads as a missing object.
    pub(crate) fn from_file(bytes: &[u8]) -> Option<Self> {
        let raw: RawMetaFile = serde_json::from_slice(bytes).ok()?;
        let date = |value: Option<String>| value.as_deref().and_then(parse_iso);
        Some(Self {
            key: raw.key,
            size: raw.size.unwrap_or(0.0) as u64,
            created_at: date(raw.created_at).unwrap_or(0),
            last_accessed: date(raw.last_accessed).unwrap_or(0),
            access_count: raw.access_count.unwrap_or(0.0) as u64,
            compressed: raw.compressed.unwrap_or(false),
            checksum: raw.checksum.unwrap_or_default(),
            ttl: date(raw.ttl),
            mime_type: raw.mime_type,
            encoding: raw.encoding,
            custom: Arc::new(
                raw.custom_metadata
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|(k, v)| match v {
                        serde_json::Value::String(v) => Some((k, v)),
                        _ => None,
                    })
                    .collect(),
            ),
        })
    }

    /// `metadataToS3`. Header values must be ASCII, so other characters in the custom JSON are
    /// written as `\u` escapes, which every JSON reader undoes.
    pub(crate) fn to_s3(&self) -> HashMap<String, String> {
        let mut out: HashMap<String, String> = [
            ("key", encode_component(&self.key, false)),
            ("size", self.size.to_string()),
            ("createdat", iso(self.created_at)),
            ("lastaccessed", iso(self.last_accessed)),
            ("accesscount", self.access_count.to_string()),
            ("compressed", self.compressed.to_string()),
            ("checksum", self.checksum.clone()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let optional = [
            ("ttl", self.ttl.map(iso)),
            ("mimetype", self.mime_type.clone()),
            ("encoding", self.encoding.clone()),
        ];
        out.extend(
            optional
                .into_iter()
                .filter_map(|(k, v)| Some((k.to_owned(), v?))),
        );
        if !self.custom.is_empty() {
            let json =
                serde_json::to_string(&self.sorted_custom()).expect("strings always serialize");
            out.insert("custom".into(), escape_non_ascii(&json));
        }
        out
    }

    /// `s3ToMetadata`
    pub(crate) fn from_s3(raw: &HashMap<String, String>) -> Self {
        let text = |name: &str| raw.get(name).filter(|v| !v.is_empty()).cloned();
        let date = |name: &str| text(name).map_or_else(now_ms, |v| parse_iso(&v).unwrap_or(0));
        let key = text("key").unwrap_or_default();
        Self {
            key: decode_uri_component(&key).unwrap_or(key),
            size: raw.get("size").map_or(0, |v| parse_int(v)),
            created_at: date("createdat"),
            last_accessed: date("lastaccessed"),
            access_count: raw.get("accesscount").map_or(0, |v| parse_int(v)),
            compressed: raw.get("compressed").is_some_and(|v| v == "true"),
            checksum: text("checksum").unwrap_or_default(),
            ttl: text("ttl").and_then(|v| parse_iso(&v)),
            mime_type: text("mimetype"),
            encoding: text("encoding"),
            // All or nothing: a value that is not a string discards the map, as in TypeScript.
            custom: Arc::new(
                text("custom")
                    .and_then(|v| serde_json::from_str(&v).ok())
                    .unwrap_or_default(),
            ),
        }
    }
}

fn escape_non_ascii(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        // DEL is ASCII but not allowed in a header value.
        if c.is_ascii() && c != '\u{7f}' {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// Which tier answered a read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Hot,
    Warm,
    Cold,
    /// Another foreground reader claimed the same cold S3 result first.
    Coalesced,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hot => "hot",
            Self::Warm => "warm",
            Self::Cold => "cold",
            Self::Coalesced => "coalesced",
        }
    }
}

/// A buffered object. Cloning shares the body and the metadata.
#[derive(Clone, Debug)]
pub struct Object {
    pub data: Bytes,
    /// The custom metadata, `info.custom`.
    pub metadata: Arc<HashMap<String, String>>,
    pub info: Arc<Metadata>,
    pub source: Source,
}

impl Object {
    /// An object as storage would return it, for callers' tests.
    pub fn new(data: impl Into<Bytes>, metadata: HashMap<String, String>) -> Self {
        let data = data.into();
        let info = Arc::new(Metadata::for_body("", &data, metadata));
        Self::from_parts(data, info, Source::Cold)
    }

    pub(crate) fn from_parts(data: Bytes, info: Arc<Metadata>, source: Source) -> Self {
        Self {
            data,
            metadata: info.custom.clone(),
            info,
            source,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Metadata {
        Metadata {
            key: "did:plc:x/site/.rewritten/a b (1)é.html".into(),
            size: 3,
            created_at: 1_700_000_000_123,
            last_accessed: 0,
            access_count: 7,
            checksum: "abc".into(),
            ttl: Some(1_800_000_000_000),
            custom: Arc::new(HashMap::from([
                ("mimeType".into(), "text/html; name=\"é😀\"".into()),
                ("encoding".into(), "gzip".into()),
            ])),
            ..Default::default()
        }
    }

    #[test]
    fn s3_form_matches_typescript_and_round_trips() {
        let raw = sample().to_s3();
        assert_eq!(
            raw["key"],
            "did%3Aplc%3Ax%2Fsite%2F.rewritten%2Fa%20b%20(1)%C3%A9.html"
        );
        assert_eq!(raw["createdat"], "2023-11-14T22:13:20.123Z");
        assert_eq!(raw["lastaccessed"], "1970-01-01T00:00:00.000Z");
        assert_eq!(raw["compressed"], "false");
        assert_eq!(
            raw["custom"],
            r#"{"encoding":"gzip","mimeType":"text/html; name=\"\u00e9\ud83d\ude00\""}"#
        );
        assert!(
            raw.values()
                .all(|v| v.bytes().all(|b| (0x20..0x7f).contains(&b)))
        );
        assert_eq!(Metadata::from_s3(&raw), sample());
    }

    /// What the TypeScript `DiskStorageTier` wrote for this object, byte for byte.
    const TYPESCRIPT_FILE: &str = r#"{
  "key": "did:plc:abc/site/a%b*c?\"<>|\\d é😀.html",
  "size": 3,
  "createdAt": "2023-11-14T22:13:20.123Z",
  "lastAccessed": "1970-01-01T00:00:00.000Z",
  "accessCount": 7,
  "compressed": false,
  "checksum": "abc",
  "ttl": "2027-01-15T08:00:00.000Z",
  "mimeType": "text/html",
  "customMetadata": {
    "encoding": "gzip",
    "mimeType": "text/html; x=\"é\""
  }
}"#;

    #[test]
    fn file_form_is_typescripts() {
        let info = Metadata::from_file(TYPESCRIPT_FILE.as_bytes()).unwrap();
        assert_eq!(info.key, r#"did:plc:abc/site/a%b*c?"<>|\d é😀.html"#);
        assert_eq!(
            (info.created_at, info.ttl),
            (1_700_000_000_123, Some(1_800_000_000_000))
        );
        assert_eq!(String::from_utf8(info.to_file()).unwrap(), TYPESCRIPT_FILE);
    }

    #[test]
    fn file_form_round_trips_and_tolerates_nulls() {
        assert_eq!(Metadata::from_file(&sample().to_file()), Some(sample()));
        let nulls = br#"{"key":"k","size":null,"createdAt":null,"lastAccessed":"nope","customMetadata":{"a":1,"b":"c"}}"#;
        let parsed = Metadata::from_file(nulls).unwrap();
        assert_eq!(
            (parsed.size, parsed.created_at, parsed.last_accessed),
            (0, 0, 0)
        );
        assert_eq!(*parsed.custom, HashMap::from([("b".into(), "c".into())]));
        for bad in [&b""[..], b" \n", b"{\"key\":", b"[]", b"null"] {
            assert_eq!(Metadata::from_file(bad), None);
        }
    }

    #[test]
    fn foreign_s3_values_do_not_fail() {
        let raw = HashMap::from([
            ("size".to_owned(), "12abc".to_owned()),
            ("key".into(), "%zz".into()),
            ("custom".into(), r#"{"a":1}"#.into()),
        ]);
        let parsed = Metadata::from_s3(&raw);
        assert_eq!(
            (parsed.size, parsed.key.as_str(), parsed.custom.len()),
            (12, "%zz", 0)
        );
    }
}

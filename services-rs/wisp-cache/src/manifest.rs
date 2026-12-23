//! What hosting knows about a site's files, in one compact allocation.

use std::fmt;

use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use wispplace_core::cas::{PREFIX as CAS_PREFIX, is_cas_key};

/// A path that only `file_objects` names; the manifest itself does not list it.
const NOT_LISTED: u32 = u32::MAX;

/// Offsets into [`Manifest::text`], where each file is `path key [cid]`. A stored body's key contains its
/// source CID, so the CID is usually read out of the key instead of being held twice.
struct File {
    path: u32,
    key: u32,
    key_end: u32,
    cid: u32,
    cid_len: u32,
}

/// A site's manifest: each path's source CID and where its body lives in storage. Paths are ordered
/// bytewise, and lookups take them exactly as the manifest spells them.
#[derive(Default)]
pub struct Manifest {
    text: Box<str>,
    files: Box<[File]>,
    /// Identifies the database row version this was read from.
    pub(crate) version: Box<str>,
}

impl Manifest {
    /// Build from the `file_cids` and `file_objects` columns.
    pub(crate) fn new(cids: FileCids, objects: Option<FileObjects>, version: String) -> Self {
        let mut cids = cids.0;
        // The array form may repeat a path; its last CID wins. The sort is stable, so that is the last of
        // each run.
        cids.sort_by(|a, b| a.0.cmp(&b.0));
        cids.reverse();
        cids.dedup_by(|a, b| a.0 == b.0);
        let mut objects = objects.and_then(|objects| objects.0).unwrap_or_default();
        objects.sort_unstable();
        objects.reverse();

        let mut text = String::new();
        let mut files = Vec::with_capacity(cids.len().max(objects.len()));
        // Both lists are descending, so popping merges them in ascending order.
        loop {
            let from_cids = match (cids.last(), objects.last()) {
                (None, None) => break,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some((path, _)), Some((other, _))) => path <= other,
            };
            let (path, cid) = if from_cids {
                let (path, cid) = cids.pop().expect("checked above");
                (path, Some(cid.unwrap_or_default()))
            } else {
                (objects.last().expect("checked above").0.clone(), None)
            };
            let key = objects
                .pop_if(|(mapped, _)| *mapped == path)
                .map(|(_, key)| key);
            push_file(&mut text, &mut files, &path, cid.as_deref(), key.as_deref());
        }
        Self {
            text: text.into_boxed_str(),
            files: files.into_boxed_slice(),
            version: version.into_boxed_str(),
        }
    }

    /// A manifest read from JSON shaped like the `site_cache` columns.
    pub fn from_json(file_cids: &Value, file_objects: &Value) -> Self {
        let cids = FileCids::deserialize(file_cids).unwrap_or_default();
        let objects = FileObjects::deserialize(file_objects).unwrap_or_default();
        Self::new(cids, Some(objects), String::new())
    }

    fn slice(&self, start: u32, end: u32) -> &str {
        &self.text[start as usize..end as usize]
    }

    fn path_of(&self, file: &File) -> &str {
        self.slice(file.path, file.key)
    }

    fn find(&self, path: &str) -> Option<&File> {
        let index = self
            .files
            .binary_search_by(|file| self.path_of(file).cmp(path))
            .ok()?;
        Some(&self.files[index])
    }

    fn cid_of(&self, file: &File) -> Option<&str> {
        (file.cid != NOT_LISTED && file.cid_len > 0)
            .then(|| self.slice(file.cid, file.cid + file.cid_len))
    }

    fn object_of(&self, file: &File) -> Option<&str> {
        (file.key < file.key_end).then(|| self.slice(file.key, file.key_end))
    }

    /// The source CID of a path, when the manifest gives it a usable one.
    pub fn cid(&self, path: &str) -> Option<&str> {
        self.cid_of(self.find(path)?)
    }

    /// Whether the manifest lists the path at all, even with an unusable CID.
    pub fn has(&self, path: &str) -> bool {
        self.find(path).is_some_and(|file| file.cid != NOT_LISTED)
    }

    /// The content-addressed key of the path's stored body, or None when it has none yet.
    pub fn object(&self, path: &str) -> Option<&str> {
        self.object_of(self.find(path)?)
    }

    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.listed(&self.files)
    }

    /// The listed paths that start with `prefix`.
    pub fn under(&self, prefix: &str) -> impl Iterator<Item = &str> {
        let start = self
            .files
            .partition_point(|file| self.path_of(file) < prefix);
        let len = self.files[start..].partition_point(|f| self.path_of(f).starts_with(prefix));
        self.listed(&self.files[start..start + len])
    }

    fn listed<'a>(&'a self, files: &'a [File]) -> impl Iterator<Item = &'a str> {
        files
            .iter()
            .filter(|file| file.cid != NOT_LISTED)
            .map(|file| self.path_of(file))
    }

    /// How many paths the manifest lists.
    pub fn len(&self) -> usize {
        self.files.iter().filter(|f| f.cid != NOT_LISTED).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The stored bodies serving can read: those of paths with a usable CID.
    pub(crate) fn served_objects(&self) -> impl Iterator<Item = &str> {
        self.files
            .iter()
            .filter(|file| self.cid_of(file).is_some())
            .filter_map(|file| self.object_of(file))
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        size_of::<Self>() + self.text.len() + self.version.len() + size_of_val(&*self.files)
    }
}

fn push_file(
    text: &mut String,
    files: &mut Vec<File>,
    path: &str,
    cid: Option<&str>,
    key: Option<&str>,
) {
    // Postgres caps a row at 1 GiB, so offsets fit; one past the end fits too.
    let offset = |text: &String| u32::try_from(text.len()).expect("manifest exceeds 4 GiB");
    let path_start = offset(text);
    text.push_str(path);
    let key_start = offset(text);
    text.push_str(key.unwrap_or_default());
    let key_end = offset(text);
    let (cid_start, cid_len) = match cid {
        None => (NOT_LISTED, 0),
        Some(cid) => {
            let in_key = key
                .and_then(|key| key.strip_prefix(CAS_PREFIX))
                .is_some_and(|rest| rest.starts_with(cid));
            let start = if in_key {
                key_start + CAS_PREFIX.len() as u32
            } else {
                text.push_str(cid);
                key_end
            };
            (start, cid.len() as u32)
        }
    };
    files.push(File {
        path: path_start,
        key: key_start,
        key_end,
        cid: cid_start,
        cid_len,
    });
}

impl fmt::Debug for Manifest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.paths().map(|p| (p, (self.cid(p), self.object(p)))))
            .finish()
    }
}

/// `site_cache.file_cids`: path to CID, None for a value that is not a string. Rows written over the
/// years hold an object, an array of pairs or `{path, cid}` objects, or either of those as a JSON string.
/// Anything else is an empty manifest.
#[derive(Default)]
pub(crate) struct FileCids(Vec<(String, Option<String>)>);

/// `site_cache.file_objects`: path to CAS key. None (nothing is mapped) unless every value is a
/// well-formed CAS key: a read must never be steered at an arbitrary storage key.
#[derive(Default)]
pub(crate) struct FileObjects(Option<Vec<(String, String)>>);

/// Parsed straight from the column's JSON, without building a `Value` tree for a large manifest.
struct Entries<const NESTED: bool>;

enum Shape {
    Object(Vec<(String, Option<String>)>),
    Array(Vec<Value>),
    Other,
}

macro_rules! other_scalars {
    ($value:expr) => {
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok($value)
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok($value)
        }
    };
}

impl<'de, const NESTED: bool> Visitor<'de> for Entries<NESTED> {
    type Value = Shape;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }

    other_scalars!(Shape::Other);

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Shape, E> {
        // One level of JSON-in-a-string is accepted, never two.
        if NESTED {
            return Ok(Shape::Other);
        }
        let mut json = serde_json::Deserializer::from_str(value);
        Ok(json
            .deserialize_any(Entries::<true>)
            .and_then(|shape| json.end().map(|()| shape))
            .unwrap_or(Shape::Other))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Shape, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Shape::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Shape, A::Error> {
        let mut entries = Vec::with_capacity(map.size_hint().unwrap_or(0));
        while let Some((path, MaybeText(value))) = map.next_entry()? {
            entries.push((path, value));
        }
        Ok(Shape::Object(entries))
    }
}

impl<'de> Deserialize<'de> for FileCids {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(
            match deserializer.deserialize_any(Entries::<false>)? {
                Shape::Object(entries) => entries,
                Shape::Array(items) => items.iter().filter_map(listed_file).collect(),
                Shape::Other => Vec::new(),
            },
        ))
    }
}

/// `[path, cid, ..]` or `{path, cid}`; anything else in the array is skipped.
fn listed_file(item: &Value) -> Option<(String, Option<String>)> {
    let (path, cid) = match item {
        Value::Array(pair) => (pair.first()?, pair.get(1)?),
        _ => (item.get("path")?, item.get("cid")?),
    };
    Some((path.as_str()?.to_owned(), Some(cid.as_str()?.to_owned())))
}

impl<'de> Deserialize<'de> for FileObjects {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let Shape::Object(entries) = deserializer.deserialize_any(Entries::<false>)? else {
            return Ok(Self(None));
        };
        Ok(Self(
            entries
                .into_iter()
                .map(|(path, key)| Some((path, key.filter(|key| is_cas_key(key))?)))
                .collect(),
        ))
    }
}

/// A string, or None for any other JSON value.
struct MaybeText(Option<String>);

impl<'de> Deserialize<'de> for MaybeText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Text;
        impl<'de> Visitor<'de> for Text {
            type Value = MaybeText;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any JSON value")
            }

            other_scalars!(MaybeText(None));

            fn visit_str<E: de::Error>(self, value: &str) -> Result<MaybeText, E> {
                Ok(MaybeText(Some(value.to_owned())))
            }
            fn visit_string<E: de::Error>(self, value: String) -> Result<MaybeText, E> {
                Ok(MaybeText(Some(value)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<MaybeText, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MaybeText(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<MaybeText, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(MaybeText(None))
            }
        }
        deserializer.deserialize_any(Text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CID_A: &str = "bafkreiaaaa";
    const KEY_A: &str = "cas/bafkreiaaaa.0123abcd.html";
    const KEY_B: &str = "cas/bafkreibbbb.0123abcd";

    fn manifest(cids: Value, objects: Value) -> Manifest {
        Manifest::from_json(&cids, &objects)
    }

    #[test]
    fn answers_lookups_from_the_arena() {
        let m = manifest(
            json!({"index.html": CID_A, "a/b.css": "bafkreibbbb", "a/c.js": "other", "z": "zz"}),
            json!({"index.html": KEY_A, "a/b.css": KEY_B, "a/c.js": KEY_A}),
        );
        assert_eq!(
            m.paths().collect::<Vec<_>>(),
            ["a/b.css", "a/c.js", "index.html", "z"]
        );
        assert_eq!(
            (m.cid("index.html"), m.object("index.html")),
            (Some(CID_A), Some(KEY_A))
        );
        assert_eq!(
            (m.cid("a/b.css"), m.object("a/b.css")),
            (Some("bafkreibbbb"), Some(KEY_B))
        );
        // A key that does not carry the source CID keeps both.
        assert_eq!(
            (m.cid("a/c.js"), m.object("a/c.js")),
            (Some("other"), Some(KEY_A))
        );
        assert_eq!((m.cid("z"), m.object("z")), (Some("zz"), None));
        assert_eq!(m.under("a/").collect::<Vec<_>>(), ["a/b.css", "a/c.js"]);
        assert_eq!(m.under("nope").count(), 0);
        assert!(!m.has("a") && !m.has("/index.html") && m.cid("constructor").is_none());
        assert_eq!(m.len(), 4);
    }

    #[test]
    fn a_path_without_a_usable_cid_is_listed_but_never_served() {
        let m = manifest(
            json!({"n": null, "e": "", "o": {"x": [1]}, "ok": CID_A}),
            json!({"n": KEY_A, "ok": KEY_A, "only-object": KEY_B}),
        );
        assert!(m.has("n") && m.has("e") && m.has("o"));
        assert_eq!((m.cid("n"), m.cid("e"), m.cid("o")), (None, None, None));
        assert!(!m.has("only-object"));
        assert_eq!(m.object("only-object"), Some(KEY_B));
        assert_eq!(m.paths().collect::<Vec<_>>(), ["e", "n", "o", "ok"]);
        assert_eq!(m.served_objects().collect::<Vec<_>>(), [KEY_A]);
    }

    #[test]
    fn reads_every_historical_shape_of_file_cids() {
        let list =
            json!([["a", "1"], {"path": "b", "cid": "2"}, ["c"], ["d", 4], 5, null, ["a", "3"]]);
        for cids in [list.clone(), Value::String(list.to_string())] {
            let m = manifest(cids, Value::Null);
            assert_eq!(m.paths().collect::<Vec<_>>(), ["a", "b"]);
            assert_eq!(m.cid("a"), Some("3"));
        }
        let m = manifest(json!(r#"{"a":"1"}"#), Value::Null);
        assert_eq!(m.cid("a"), Some("1"));
        let twice = Value::String(json!(r#"{"a":"1"}"#).to_string());
        for empty in [
            json!(null),
            json!(3),
            json!(1.5),
            json!(true),
            json!("{"),
            json!("{} x"),
            twice,
        ] {
            assert!(manifest(empty, Value::Null).is_empty());
        }
    }

    #[test]
    fn one_malformed_key_unmaps_every_path() {
        let cids = json!({"a": CID_A, "b": CID_A});
        for bad in [
            json!("../private/x"),
            json!("cas/x"),
            json!(null),
            json!([KEY_A]),
        ] {
            let m = manifest(cids.clone(), json!({"a": KEY_A, "b": bad}));
            assert_eq!((m.object("a"), m.object("b")), (None, None));
        }
        assert_eq!(
            manifest(cids.clone(), json!([["a", KEY_A]])).object("a"),
            None
        );
        let text = Value::String(json!({"a": KEY_A}).to_string());
        assert_eq!(manifest(cids, text).object("a"), Some(KEY_A));
    }

    #[test]
    fn agrees_with_the_shared_normalizers() {
        use wispplace_core::cas::{normalize_file_cids, normalize_file_objects};
        for value in [
            json!({"b": "2", "a": "1", "n": null}),
            json!([["a", "1"], ["a", "2"], {"path": "b", "cid": "3"}, 4]),
            json!(r#"[["a","1"]]"#),
            json!("nope"),
            json!({"a": KEY_A, "b": KEY_B}),
            json!(format!(r#"{{"a":"{KEY_A}"}}"#)),
        ] {
            let m = manifest(value.clone(), Value::Null);
            let cids: Vec<_> = m.paths().filter_map(|p| Some((p, m.cid(p)?))).collect();
            let shared = normalize_file_cids(&value);
            assert_eq!(
                cids,
                shared.iter().map(|(p, c)| (&**p, &**c)).collect::<Vec<_>>()
            );

            let m = manifest(Value::Null, value.clone());
            for (path, key) in normalize_file_objects(&value).unwrap_or_default() {
                assert_eq!(m.object(&path), Some(&*key));
            }
            assert_eq!(
                m.object("a").is_some(),
                normalize_file_objects(&value).is_some()
            );
        }
    }

    #[test]
    fn a_large_manifest_stays_compact() {
        let cid = "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku";
        let files: Vec<_> = (0..1000)
            .map(|i| (format!("assets/chunk-{i:04}.js"), cid))
            .collect();
        let cids: serde_json::Map<_, _> =
            files.iter().map(|(p, c)| (p.clone(), json!(c))).collect();
        let objects: serde_json::Map<_, _> = files
            .iter()
            .map(|(p, c)| (p.clone(), json!(format!("cas/{c}.0123abcd.js"))))
            .collect();
        let m = manifest(cids.into(), objects.into());
        assert_eq!(m.cid("assets/chunk-0999.js"), Some(cid));
        // path + key + offsets: the CID is not stored a second time.
        assert!(
            m.heap_bytes() < 1000 * (20 + 75 + 20) + 200,
            "{}",
            m.heap_bytes()
        );
    }
}

//! What an expanded `place.wisp.fs` tree says about a site: its files, its
//! fingerprint, and what changed against the stored ledger.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wisp_at::record::parse_cid;
use wispplace_core::{
    cas::{self, FileMap},
    constants::MAX_FILE_COUNT,
    html,
};

/// These bounds keep untrusted record values from becoming oversized object
/// metadata or request URLs. A CIDv1 SHA-256 is 59 characters.
const MAX_SOURCE_CID_LENGTH: usize = 512;
const MAX_SOURCE_DID_LENGTH: usize = 2048;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileInfo {
    pub path: String,
    pub cid: String,
    /// The repository that holds the blob, which SubFS can make another account.
    pub owner: String,
    pub size: i64,
    pub encoding: Option<String>,
    pub mime: Option<String>,
    pub base64: bool,
    /// Content-addressed key of the stored body: a function of the manifest
    /// alone, never of the site.
    pub key: String,
}

impl FileInfo {
    pub fn is_html(&self) -> bool {
        html::is_html_content(&self.path, None)
    }

    pub fn is_gzip(&self) -> bool {
        self.encoding.as_deref() == Some("gzip")
    }
}

/// `node` is an open union: a node whose `$type` this lexicon does not know is
/// still a file or directory when its `type` and contents say so.
enum Node<'a> {
    Directory(&'a [Value]),
    File(&'a Value),
    Other,
}

fn classify(node: &Value) -> Node<'_> {
    match node["type"].as_str() {
        Some("directory") => node["entries"]
            .as_array()
            .map_or(Node::Other, |entries| Node::Directory(entries)),
        Some("file") => node.get("blob").map_or(Node::Other, Node::File),
        _ => Node::Other,
    }
}

fn entries(root: &Value) -> &[Value] {
    root["entries"].as_array().map_or(&[], Vec::as_slice)
}

fn name(entry: &Value) -> &str {
    entry["name"].as_str().unwrap_or_default()
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.into()
    } else {
        format!("{prefix}/{name}")
    }
}

/// The CID of a blob ref in its typed or its legacy `{cid, mimeType}` form,
/// spelled the way `CID.toString()` spells it.
fn blob_cid(blob: &Value) -> Option<String> {
    let raw = blob["ref"]["$link"]
        .as_str()
        .or_else(|| blob["cid"].as_str())?;
    let canonical = raw.starts_with("baf")
        && raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    Some(if canonical {
        raw.into()
    } else {
        parse_cid(raw).map_or_else(|| raw.into(), |cid| cid.to_string())
    })
}

fn blob_size(blob: &Value) -> i64 {
    let size = &blob["size"];
    let whole = |size: &f64| size.fract() == 0.0;
    size.as_i64()
        .or_else(|| size.as_f64().filter(whole).map(|size| size as i64))
        .unwrap_or(-1)
}

fn is_unsafe_identifier(value: &str) -> bool {
    value.chars().any(|c| c <= ' ' || c == '\x7f')
}

fn check_source(cid: &str, owner: &str) -> Result<()> {
    ensure!(
        !cid.is_empty()
            && cid.len() <= MAX_SOURCE_CID_LENGTH
            && !cid.contains(['/', '\\'])
            && !is_unsafe_identifier(cid),
        "Invalid source CID for cached file (length {})",
        cid.len()
    );
    ensure!(
        owner.starts_with("did:")
            && owner.len() <= MAX_SOURCE_DID_LENGTH
            && !owner.contains(['/', '?', '#'])
            && !is_unsafe_identifier(owner),
        "Invalid source DID for cached file"
    );
    Ok(())
}

/// Every file of an expanded tree, in record order.
pub fn collect_files(root: &Value, owners: &BTreeMap<String, String>) -> Result<Vec<FileInfo>> {
    fn walk(
        children: &[Value],
        prefix: &str,
        owners: &BTreeMap<String, String>,
        files: &mut Vec<FileInfo>,
    ) -> Result<()> {
        for entry in children {
            let name = name(entry);
            let path = join(prefix, name);
            ensure!(
                !matches!(name, "" | "." | "..") && !name.contains(['/', '\\', '\0']),
                "Unsafe filesystem entry name: {path}"
            );
            let node = &entry["node"];
            match classify(node) {
                Node::Directory(children) => walk(children, &path, owners, files)?,
                Node::File(blob) => {
                    let Some(cid) = blob_cid(blob) else { continue };
                    let owner = owners
                        .get(&path)
                        .ok_or_else(|| anyhow!("Expanded file is missing its source repository"))?;
                    check_source(&cid, owner)?;
                    let text = |key: &str| node[key].as_str().map(str::to_owned);
                    let (encoding, mime) = (text("encoding"), text("mimeType"));
                    let base64 = node["base64"] == true;
                    let key =
                        cas::cas_key(&cid, &path, mime.as_deref(), encoding.as_deref(), base64)?;
                    files.push(FileInfo {
                        owner: owner.clone(),
                        size: blob_size(blob),
                        path,
                        cid,
                        encoding,
                        mime,
                        base64,
                        key,
                    });
                }
                Node::Other => {}
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(entries(root), "", owners, &mut files)?;
    Ok(files)
}

/// Whether the manifest's own claims fit the plan. The logged reason is all a
/// site owner gets: an oversized site is acknowledged, not retried.
pub fn within_limits(root: &Value, size_limit: u64) -> bool {
    fn measure(children: &[Value], count: &mut usize, size: &mut i128) {
        for entry in children {
            let node = &entry["node"];
            *count += usize::from(node["type"] == "file");
            match classify(node) {
                Node::Directory(children) => measure(children, count, size),
                Node::File(blob) => *size += i128::from(blob_size(blob)),
                Node::Other => {}
            }
        }
    }
    let (mut count, mut size) = (0, 0);
    measure(entries(root), &mut count, &mut size);
    if count > MAX_FILE_COUNT {
        tracing::error!("Site exceeds file limit: {count} > {MAX_FILE_COUNT}");
        return false;
    }
    if size > i128::from(size_limit) {
        tracing::error!("Site exceeds size limit: {size} > {size_limit}");
        return false;
    }
    true
}

/// Binds the expanded file interpretation and owners, not merely the root
/// record CID. The digest is part of the verified-repair wire format.
pub fn fingerprint_site_manifest(
    record_cid: &str,
    root: &Value,
    owners: &BTreeMap<String, String>,
) -> Result<String> {
    fn walk(
        children: &[Value],
        prefix: &str,
        owners: &BTreeMap<String, String>,
        output: &mut Vec<Value>,
    ) -> Result<()> {
        for entry in children {
            let path = join(prefix, name(entry));
            let node = &entry["node"];
            match classify(node) {
                Node::Directory(children) => {
                    output.push(json!([path, "directory"]));
                    walk(children, &path, owners, output)?;
                }
                Node::File(blob) => {
                    let (Some(cid), Some(owner)) = (blob_cid(blob), owners.get(&path)) else {
                        bail!("Expanded manifest has an unbound file");
                    };
                    let base64 = node["base64"].as_bool().unwrap_or(false);
                    output.push(json!([
                        path,
                        "file",
                        owner,
                        cid,
                        blob_size(blob),
                        node["encoding"],
                        node["mimeType"],
                        base64
                    ]));
                }
                Node::Other => bail!("Expanded manifest contains an unsupported node"),
            }
        }
        Ok(())
    }
    let mut output = Vec::new();
    walk(entries(root), "", owners, &mut output)?;
    let digest = Sha256::digest(serde_json::to_vec(&json!([record_cid, output]))?);
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// A verified repair reports success for exact paths, so an original must not
/// share a name with the rewritten copy of another file.
pub fn check_repair_paths(files: &[FileInfo]) -> Result<()> {
    let originals: BTreeSet<_> = files.iter().map(|file| file.path.as_str()).collect();
    ensure!(
        !files.iter().any(|file| {
            originals.contains(format!("{}{}", html::REWRITTEN_PREFIX, file.path).as_str())
        }),
        "Verified repair has overlapping original and derived paths"
    );
    Ok(())
}

/// Paths whose per-site outputs must be rebuilt, and paths that are gone.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub changed: BTreeSet<String>,
    pub removed: Vec<String>,
}

pub fn plan_changes(
    files: &[FileInfo],
    old_cids: &FileMap,
    old_objects: Option<&FileMap>,
    force_download: bool,
    force_rewrite_html: bool,
) -> Changes {
    let current: BTreeSet<_> = files.iter().map(|file| file.path.as_str()).collect();
    let changed = |file: &&FileInfo| {
        force_download
            || old_cids.get(&file.path) != Some(&file.cid)
            || old_objects.and_then(|objects| objects.get(&file.path)) != Some(&file.key)
            || (force_rewrite_html && file.is_html())
    };
    Changes {
        changed: files
            .iter()
            .filter(changed)
            .map(|file| file.path.clone())
            .collect(),
        removed: old_cids
            .keys()
            .filter(|path| !current.contains(path.as_str()))
            .cloned()
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CID: &str = "bafkreigh2akiscaildcqabsyg3dfr6chu3fgpregiymsck7e7aqa4s52zy";

    fn file(name: &str, size: i64, extra: Value) -> Value {
        let mut node = json!({"type": "file", "blob": {"ref": {"$link": CID}, "size": size}});
        for (key, value) in extra.as_object().unwrap() {
            node[key] = value.clone();
        }
        json!({"name": name, "node": node})
    }

    fn directory(entries: Vec<Value>) -> Value {
        json!({"type": "directory", "entries": entries})
    }

    fn owners(paths: &[&str]) -> BTreeMap<String, String> {
        let owner = |path: &&str| (path.to_string(), "did:plc:owner".to_string());
        paths.iter().map(owner).collect()
    }

    /// Computed by `fingerprintSiteManifest` in site-repair-protocol.ts.
    #[test]
    fn fingerprint_matches_typescript() {
        let odd = "\u{2028}é\u{7f}\u{1}.txt";
        let root = directory(vec![
            file(
                "index.html",
                12,
                json!({"encoding": "gzip", "mimeType": "text/html", "base64": true}),
            ),
            json!({"name": "sub \"dir\"", "node": directory(vec![
                file(odd, 0, json!({})),
                file("b", -1, json!({"base64": false, "mimeType": ""})),
            ])}),
            json!({"name": "empty", "node": directory(vec![])}),
        ]);
        let owners = BTreeMap::from([
            ("index.html".to_string(), "did:plc:a".to_string()),
            (format!("sub \"dir\"/{odd}"), "did:plc:b".to_string()),
            ("sub \"dir\"/b".to_string(), "did:web:x".to_string()),
        ]);
        assert_eq!(
            fingerprint_site_manifest("bafyrecord", &root, &owners).unwrap(),
            "555050923ed0af5788bbfa33c5e7ad753fe28d495dcda0e55c084af79bb3d069"
        );
    }

    #[test]
    fn fingerprint_refuses_what_it_cannot_bind() {
        let root = directory(vec![file("a", 1, json!({}))]);
        assert!(fingerprint_site_manifest("c", &root, &BTreeMap::new()).is_err());
        let root = directory(vec![json!({"name": "a", "node": {"$type": "x.y.z"}})]);
        assert!(fingerprint_site_manifest("c", &root, &BTreeMap::new()).is_err());
    }

    #[test]
    fn foreign_nodes_count_by_their_shape() {
        let mut foreign = file("a.css", 5, json!({"mimeType": "text/css"}));
        foreign["node"]["$type"] = "place.wisp.other#file".into();
        let unknown = json!({"name": "x", "node": {"$type": "place.wisp.other#link"}});
        let root = directory(vec![foreign, unknown]);
        let files = collect_files(&root, &owners(&["a.css"])).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!((files[0].path.as_str(), files[0].size), ("a.css", 5));
    }

    #[test]
    fn legacy_blob_refs_keep_their_cid_and_have_no_size() {
        let node = json!({"type": "file", "blob": {"cid": CID, "mimeType": "text/css"}});
        let root = directory(vec![json!({"name": "a.css", "node": node})]);
        let files = collect_files(&root, &owners(&["a.css"])).unwrap();
        assert_eq!((files[0].cid.as_str(), files[0].size), (CID, -1));
    }

    #[test]
    fn sources_are_bounded() {
        assert!(check_source(CID, "did:plc:a").is_ok());
        for (cid, owner) in [
            ("", "did:plc:a"),
            ("a/b", "did:plc:a"),
            ("a b", "did:plc:a"),
            (CID, "https://pds.example"),
            (CID, "did:plc:a?x"),
        ] {
            assert!(check_source(cid, owner).is_err(), "{cid} {owner}");
        }
        assert!(check_source(&"a".repeat(513), "did:plc:a").is_err());
        assert!(check_source(CID, &format!("did:{}", "a".repeat(2045))).is_err());
    }

    fn planned(path: &str, cid: &str, key: &str) -> FileInfo {
        FileInfo {
            path: path.into(),
            cid: cid.into(),
            owner: "did:plc:a".into(),
            size: 1,
            encoding: None,
            mime: None,
            base64: false,
            key: key.into(),
        }
    }

    #[test]
    fn changes_follow_cid_key_and_force() {
        let files = [
            planned("page.html", "page", "k-page"),
            planned("same.css", "same", "k-same"),
            planned("cid.js", "new", "k-cid"),
            planned("key.txt", "key", "k-new"),
        ];
        let cids = FileMap::from(
            [
                ("page.html", "page"),
                ("same.css", "same"),
                ("cid.js", "old"),
                ("key.txt", "key"),
                ("gone.txt", "gone"),
            ]
            .map(|(path, cid)| (path.to_string(), cid.to_string())),
        );
        let objects = FileMap::from(
            [
                ("page.html", "k-page"),
                ("same.css", "k-same"),
                ("cid.js", "k-cid"),
                ("key.txt", "k-old"),
            ]
            .map(|(path, key)| (path.to_string(), key.to_string())),
        );
        let plan = |objects, download, html| {
            let changes = plan_changes(&files, &cids, objects, download, html);
            assert_eq!(changes.removed, ["gone.txt"]);
            Vec::from_iter(changes.changed)
        };
        assert_eq!(plan(Some(&objects), false, false), ["cid.js", "key.txt"]);
        assert_eq!(
            plan(Some(&objects), false, true),
            ["cid.js", "key.txt", "page.html"]
        );
        assert_eq!(plan(Some(&objects), true, false).len(), 4);
        // An unconverted site has bodies to share but no outputs of its own.
        assert_eq!(plan(None, false, false).len(), 4);
    }
}

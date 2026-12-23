//! Which stored file answers a request path.

use std::collections::HashMap;
use wispplace_core::path::normalize_site_path;

const INDEX_FILES: [&str; 2] = ["index.html", "index.htm"];

/// A file as the database lists it. The MIME type is one safe in a header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredFile {
    pub path: String,
    pub mime_type: Option<String>,
}

/// One site's files by path, with the version they were read at.
pub struct Manifest {
    pub version: String,
    files: HashMap<String, Option<String>>,
    /// Sites uploaded as a folder keep that folder in every path.
    legacy_root: Option<String>,
}

impl Manifest {
    /// `None` when any path is not canonical: nothing of such a site is served.
    pub fn new(version: String, files: Vec<StoredFile>) -> Option<Self> {
        let canonical =
            |path: &str| !path.is_empty() && normalize_site_path(path, false) == Some(path);
        if !files.iter().all(|file| canonical(&file.path)) {
            return None;
        }
        Some(Self {
            version,
            legacy_root: common_folder(&files),
            files: files
                .into_iter()
                .map(|file| (file.path, file.mime_type))
                .collect(),
        })
    }

    /// The stored path and MIME type for a request, trying the legacy folder second.
    pub fn resolve(&self, requested: &str) -> Option<(&str, Option<&str>)> {
        self.resolve_under("", requested)
            .or_else(|| self.resolve_under(self.legacy_root.as_deref()?, requested))
    }

    fn resolve_under(&self, root: &str, requested: &str) -> Option<(&str, Option<&str>)> {
        let find = |path: &str| {
            let (path, mime_type) = self.files.get_key_value(path)?;
            Some((path.as_str(), mime_type.as_deref()))
        };
        let path = format!("{root}{requested}");
        let folder = if requested.is_empty() {
            path
        } else if let Some(file) = find(&path) {
            return Some(file);
        } else {
            path + "/"
        };
        INDEX_FILES
            .iter()
            .find_map(|index| find(&format!("{folder}{index}")))
    }

    /// Roughly how many bytes this holds, for the cache's limit.
    pub fn weight(&self) -> u32 {
        const ENTRY: usize = 64;
        let files: usize = self
            .files
            .iter()
            .map(|(path, mime_type)| ENTRY + path.len() + mime_type.as_ref().map_or(0, String::len))
            .sum();
        u32::try_from(ENTRY + self.version.len() + files).unwrap_or(u32::MAX)
    }
}

/// The first segment with its slash, when every file lies under the same one.
fn common_folder(files: &[StoredFile]) -> Option<String> {
    let (folder, _) = files.first()?.path.split_once('/')?;
    files
        .iter()
        .all(|file| {
            file.path
                .split_once('/')
                .is_some_and(|(first, _)| first == folder)
        })
        .then(|| format!("{folder}/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(paths: &[&str]) -> Option<Manifest> {
        let files = paths
            .iter()
            .map(|path| StoredFile {
                path: (*path).into(),
                mime_type: Some("text/plain".into()),
            })
            .collect();
        Manifest::new("1".into(), files)
    }

    fn resolve(paths: &[&str], requested: &str) -> Option<String> {
        let manifest = manifest(paths).unwrap();
        manifest.resolve(requested).map(|(path, _)| path.to_owned())
    }

    #[test]
    fn resolves_files_indexes_and_legacy_roots() {
        for (paths, requested, target) in [
            (&["docs", "docs/index.html"][..], "docs", Some("docs")),
            (&["index.htm", "index.html"], "", Some("index.html")),
            (&["index.htm"], "", Some("index.htm")),
            (&["docs/index.htm"], "docs", Some("docs/index.htm")),
            (&["dist/guide.txt"], "guide.txt", Some("dist/guide.txt")),
            (
                &["dist/docs/index.html"],
                "docs",
                Some("dist/docs/index.html"),
            ),
            (
                &["dist/index.html", "dist/a.js"],
                "",
                Some("dist/index.html"),
            ),
            (
                &["dist/index.html"],
                "dist/index.html",
                Some("dist/index.html"),
            ),
            // The site's own paths win over the ones below its folder.
            (&["a/a/b", "a/b"], "a/b", Some("a/b")),
            // Two folders, or one file outside, and there is no legacy root.
            (&["dist/a.txt", "src/b.txt"], "a.txt", None),
            (&["dist/a.txt", "b.txt"], "a.txt", None),
            (&["dist/a.txt", "distant/b.txt"], "a.txt", None),
            (&["index.html"], "missing", None),
            (&["index.html"], "index.html/", None),
            (&[], "", None),
        ] {
            assert_eq!(
                resolve(paths, requested).as_deref(),
                target,
                "{requested} in {paths:?}"
            );
        }
    }

    #[test]
    fn one_bad_path_closes_the_whole_site() {
        for path in [
            "",
            "../secret.txt",
            "assets/",
            "/etc/passwd",
            "a//b",
            "assets\\secret.txt",
            "%2e%2e/x",
            "a\0b",
        ] {
            assert!(manifest(&["index.html", path]).is_none(), "{path:?}");
        }
    }

    #[test]
    fn weight_follows_the_file_list() {
        let small = manifest(&["a"]).unwrap().weight();
        assert!(manifest(&["a", "a/longer/path.txt"]).unwrap().weight() > small);
    }
}

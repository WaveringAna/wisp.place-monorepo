//! Directory listings, built from the manifest alone: storage keys carry no path structure.
use std::{cmp::Ordering, collections::BTreeMap, sync::LazyLock};

use icu_collator::{CollatorBorrowed, options::CollatorOptions};
use wisp_cache::Manifest;
use wispplace_core::{
    html::is_rewritten_path,
    pages::{DirectoryEntry, render_directory_listing},
};

/// `String.prototype.localeCompare` with the default locale.
fn locale_compare(a: &str, b: &str) -> Ordering {
    static COLLATOR: LazyLock<CollatorBorrowed<'static>> = LazyLock::new(|| {
        CollatorBorrowed::try_new(Default::default(), CollatorOptions::default())
            .expect("root collation data is compiled in")
    });
    COLLATOR.compare(a, b)
}

/// The listing page of one directory, or `None` when it has no visible entries.
pub(crate) fn directory_listing(manifest: &Manifest, directory: &str) -> Option<String> {
    let prefix = if directory.is_empty() {
        String::new()
    } else {
        format!("{directory}/")
    };
    // A name that is both a file and a directory is listed as the directory.
    let mut entries: BTreeMap<&str, bool> = BTreeMap::new();
    for path in manifest.under(&prefix) {
        let relative = &path[prefix.len()..];
        if is_rewritten_path(relative) {
            continue;
        }
        let (name, is_directory) = match relative.split_once('/') {
            Some((name, _)) => (name, true),
            None => (relative, false),
        };
        if !name.is_empty() && name != ".metadata.json" && !name.ends_with(".meta") {
            *entries.entry(name).or_default() |= is_directory;
        }
    }
    if entries.is_empty() {
        return None;
    }
    let entries: Vec<DirectoryEntry> = entries
        .into_iter()
        .map(|(name, is_directory)| DirectoryEntry {
            name: name.to_owned(),
            is_directory,
        })
        .collect();
    let mut sorted: Vec<&DirectoryEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| {
        let directories_first = b.is_directory.cmp(&a.is_directory);
        directories_first.then_with(|| locale_compare(&a.name, &b.name))
    });
    Some(render_directory_listing(directory, &sorted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, Value, json};

    fn listed(paths: &[&str], directory: &str) -> Option<Vec<String>> {
        let cids: Map<_, _> = paths
            .iter()
            .map(|path| (path.to_string(), json!("cid")))
            .collect();
        let page = directory_listing(&Manifest::from_json(&cids.into(), &Value::Null), directory)?;
        let names = page
            .lines()
            .filter(|line| line.contains("class=\"file\"") || line.contains("class=\"folder\""))
            .map(|line| {
                let text = &line[line.find("\">").unwrap() + 2..];
                text[..text.find('<').unwrap()].to_owned()
            });
        Some(names.collect())
    }

    #[test]
    fn hides_internal_files_and_merges_directories() {
        let paths = [
            "guides/intro.txt",
            "guides/.rewritten/hidden.html",
            "guides/.metadata.json",
            "guides/x.meta",
            "guides/deep/er/file",
            "guides/both",
            "guides/both/file",
            "guidesother/file",
        ];
        assert_eq!(
            listed(&paths, "guides").unwrap(),
            ["both/", "deep/", "intro.txt"]
        );
        assert_eq!(listed(&paths, "").unwrap(), ["guides/", "guidesother/"]);
        assert!(listed(&paths, "missing").is_none());
        assert!(listed(&[".rewritten/a.html"], "").is_none());
    }

    #[test]
    fn sorts_like_locale_compare() {
        // The order Bun gives these names; see tests/fixtures/generate.ts.
        let golden: Value =
            serde_json::from_str(include_str!("../tests/fixtures/golden.json")).unwrap();
        let expected: Vec<String> = serde_json::from_value(golden["localeOrder"].clone()).unwrap();
        let names: Vec<&str> = expected.iter().rev().map(String::as_str).collect();
        assert_eq!(listed(&names, "").unwrap(), expected);
    }
}

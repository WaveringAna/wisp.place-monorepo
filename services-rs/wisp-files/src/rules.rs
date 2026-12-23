//! A site's `_redirects`, parsed once per invalidation window.
use std::sync::Arc;

use wisp_cache::Manifest;
use wisp_store::unavailable;
use wispplace_core::{
    html::original_of_rewritten_path,
    path::decode_uri_component,
    redirects::{MAX_REDIRECT_FILE_BYTES, RedirectRule, parse_redirects_file_bytes},
};

use crate::backend::Storage;

pub(crate) const REDIRECTS_FILE: &str = "_redirects";

pub(crate) type Rules = Arc<[RedirectRule]>;

/// Approximate heap use of a parsed file, for the cache's byte budget.
pub(crate) fn weigh(rules: &Rules) -> usize {
    rules
        .iter()
        .map(|rule| size_of::<RedirectRule>() + 2 * rule.from.len() + rule.to.len())
        .sum()
}

/// A file that is missing, too large or unreadable has no rules. Only an outage is an error: it
/// must not turn redirects into cacheable 404s.
pub(crate) async fn load(storage: &impl Storage, key: Option<&str>) -> anyhow::Result<Rules> {
    let Some(key) = key else {
        return Ok(Rules::default());
    };
    let object = match storage.get(key).await {
        Ok(object) => object,
        Err(error) if unavailable(&error).is_some() => return Err(error),
        Err(_) => {
            tracing::warn!(
                target: "redirects",
                errorKind = "redirect_file_load_failed",
                "Failed to load _redirects file"
            );
            None
        }
    };
    let Some(object) = object else {
        return Ok(Rules::default());
    };
    let rules = parse_redirects_file_bytes(&object.data);
    if rules.is_none() {
        tracing::warn!(
            target: "redirects",
            errorKind = "redirect_file_too_large",
            maxBytes = MAX_REDIRECT_FILE_BYTES,
            byteLength = object.data.len(),
            "Rejected oversized _redirects file"
        );
    }
    Ok(rules.unwrap_or_default().into())
}

pub(crate) fn is_absolute_url(target: &str) -> bool {
    target.starts_with("http://") || target.starts_with("https://")
}

/// The site path an internal target names, without its query.
pub(crate) fn internal_path(target: &str) -> &str {
    let path = target.split('?').next().unwrap_or_default();
    path.strip_prefix('/').unwrap_or(path)
}

/// Whether a rewrite target names a file in the manifest, or a directory with an index file.
pub(crate) fn has_page(manifest: &Manifest, target: &str, index_files: &[&str]) -> bool {
    let Some(path) = decode_uri_component(internal_path(target)) else {
        return false;
    };
    let has = |path: &str| {
        let path = path.strip_prefix('/').unwrap_or(path);
        manifest.cid(original_of_rewritten_path(path)).is_some()
    };
    let is_directory = path.is_empty() || path.ends_with('/');
    let separator = if is_directory { "" } else { "/" };
    (!is_directory && has(&path))
        || index_files
            .iter()
            .any(|index| has(&format!("{path}{separator}{index}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn rewrite_targets_name_files_or_directories_with_an_index() {
        let cids = json!({"a b.html": "1", "docs/index.md": "2", "index.md": "3", "bad": ""});
        let manifest = Manifest::from_json(&cids, &Value::Null);
        for (target, expected) in [
            ("/a%20b.html?x=1", true),
            ("/docs", true),
            ("/docs/", true),
            ("/", true),
            ("/docs/index.md", true),
            ("/bad", false),
            ("/missing", false),
            ("/%zz", false),
        ] {
            assert_eq!(
                has_page(&manifest, target, &["index.md"]),
                expected,
                "{target}"
            );
        }
    }
}

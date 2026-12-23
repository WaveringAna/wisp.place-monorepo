//! Which file, listing, redirect or error answers a request.
use std::{borrow::Cow, pin::pin, sync::Arc};

use axum::response::Response;
use http::{HeaderMap, StatusCode, header};
use wisp_cache::Manifest;
use wispplace_core::{
    html::{
        REWRITTEN_PREFIX, is_html_content, is_rewritten_path, original_of_rewritten_path,
        rewritten_storage_key,
    },
    path::has_empty_path_segment,
    redirects::{
        MatchHooks, MatchRedirectContext, match_redirect_rule_with_hooks, parse_cookies,
        parse_query_string,
    },
};

use crate::{
    Origin, RedirectNotFound,
    backend::{Sites, Storage},
    engine::{Engine, Fail, Read, Stored, Wanted},
    listing::directory_listing,
    request::{add_vary, header_text},
    respond::{self, Client, mime_type},
    rules::{REDIRECTS_FILE, has_page, internal_path, is_absolute_url},
    settings::index_files,
    trace::Trace,
    unavailable::{Cause, Reason},
};

const STORAGE_UNAVAILABLE: Cause = Cause {
    reason: Reason::StorageUnavailable,
    revalidate: "none",
};
const UNAVAILABLE_TEXT: &str = "Storage temporarily unavailable";

/// One request to one site, with everything about it already loaded.
pub(crate) struct Visit<'a, S, C> {
    pub engine: &'a Arc<Engine<S, C>>,
    pub did: &'a str,
    pub rkey: &'a str,
    pub manifest: &'a Manifest,
    pub origin: Origin<'a>,
    pub client: Client<'a>,
    pub trace: &'a Trace,
}

/// What the lookups for one path have ruled out so far.
#[derive(Default)]
struct Search {
    tried: Vec<String>,
    /// The first file the manifest names but storage does not have.
    missing: Option<String>,
}

struct Found<'a> {
    stored: Stored,
    path: &'a str,
    /// A pre-rewritten copy, whose URLs already carry the shared host's base path.
    rewritten: bool,
}

fn without_slash(path: &str) -> &str {
    path.strip_prefix('/').unwrap_or(path)
}

/// `style.css` has an extension; `about`, `dir.name/file` and `name-x86_64` do not.
fn has_file_extension(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').is_some_and(|(_, extension)| {
        !extension.is_empty() && extension.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

pub(crate) fn unknown_site(client: &Client<'_>, revalidate: &'static str) -> Response {
    let cause = Cause {
        reason: Reason::ManifestMiss,
        revalidate,
    };
    respond::unavailable(client, cause, UNAVAILABLE_TEXT)
}

pub(crate) fn updating_site(client: &Client<'_>) -> Response {
    let cause = Cause {
        reason: Reason::Updating,
        revalidate: "none",
    };
    respond::unavailable(client, cause, "Site is updating")
}

impl<S: Storage, C: Sites> Visit<'_, S, C> {
    /// The same visit, looking for the body of a 404.
    fn for_404(&self) -> Self {
        Self {
            client: Client {
                is_404: true,
                ..self.client
            },
            ..*self
        }
    }

    /// Answer from the site's redirect rules, or with the file at `path`.
    pub async fn respond(&self, path: &str, query: Option<&str>) -> anyhow::Result<Response> {
        let index_files = index_files(self.client.settings);
        let mut vary = Vec::new();
        let redirected = self.redirected(path, query, &index_files, &mut vary).await;
        let mut response = match redirected {
            Ok(Some(response)) => response,
            Ok(None) => self.file(path, &index_files).await?,
            Err(fail) => self.failed(fail).await?,
        };
        for field in vary {
            add_vary(response.headers_mut(), field);
        }
        Ok(response)
    }

    async fn redirected(
        &self,
        path: &str,
        query: Option<&str>,
        index_files: &[&str],
        vary: &mut Vec<&'static str>,
    ) -> Result<Option<Response>, Fail> {
        if !self.manifest.has(REDIRECTS_FILE) {
            return Ok(None);
        }
        let key = self.manifest.object(REDIRECTS_FILE);
        let rules = self.engine.rules(self.did, self.rkey, key);
        let rules = self
            .trace
            .span(|| "storage:redirectRules".into(), rules)
            .await?;
        if rules.is_empty() {
            return Ok(None);
        }

        let context = redirect_context(self.client.headers, query);
        let page_exists = |target: &str| has_page(self.manifest, target, index_files);
        let hooks = MatchHooks {
            vary: Some(vary),
            rewrite_target_exists: Some(&page_exists),
        };
        let request = format!("/{path}");
        let Some(matched) = match_redirect_rule_with_hooks(&request, &rules, &context, hooks)
        else {
            return Ok(None);
        };
        if !matched.rule.force && self.has_file(path, index_files[0]) {
            return Ok(None);
        }
        let target = matched.target_path;
        Ok(match matched.status {
            200 if is_absolute_url(&target) => {
                Some(respond::external_rewrite(&self.client, &target))
            }
            // Boxed, so this future does not hold a second copy of the one for the plain path.
            200 => Some(Box::pin(self.file(internal_path(&target), index_files)).await?),
            301 => Some(self.redirect(StatusCode::MOVED_PERMANENTLY, &target)),
            302 => Some(self.redirect(StatusCode::FOUND, &target)),
            404 => {
                let visit = self.for_404();
                let file = visit.file(internal_path(&target), index_files);
                let mut response = Box::pin(file).await?;
                // An outage must not be disguised as a cacheable 404.
                if response.status() != StatusCode::SERVICE_UNAVAILABLE {
                    *response.status_mut() = StatusCode::NOT_FOUND;
                    response.extensions_mut().insert(RedirectNotFound);
                }
                Some(response)
            }
            _ => None,
        })
    }

    /// Whether a rule without `!` yields to a file at the requested path.
    fn has_file(&self, path: &str, index_file: &str) -> bool {
        if path.is_empty() || path.ends_with('/') {
            self.manifest
                .has(without_slash(&format!("{path}{index_file}")))
        } else {
            self.manifest.has(without_slash(path))
        }
    }

    fn redirect(&self, status: StatusCode, target: &str) -> Response {
        match self.origin {
            Origin::Shared { base_path } if !is_absolute_url(target) => {
                respond::redirect(status, &format!("{base_path}{}", without_slash(target)))
            }
            _ => respond::redirect(status, target),
        }
    }

    /// The answer for one path, without consulting redirect rules.
    pub async fn file(&self, path: &str, index_files: &[&str]) -> anyhow::Result<Response> {
        match self.resolve(path, index_files).await {
            Ok(response) => Ok(response),
            Err(fail) => self.failed(fail).await,
        }
    }

    async fn failed(&self, fail: Fail) -> anyhow::Result<Response> {
        match fail {
            Fail::Unavailable => Ok(self.unavailable(STORAGE_UNAVAILABLE)),
            Fail::Mismatch(path) => Ok(self.repair(Reason::CidMismatch, &path).await),
            Fail::Other(error) => Err(error),
        }
    }

    fn unavailable(&self, cause: Cause) -> Response {
        respond::unavailable(&self.client, cause, UNAVAILABLE_TEXT)
    }

    /// Ask for a repair of a file storage should have, and tell the client to come back.
    async fn repair(&self, reason: Reason, path: &str) -> Response {
        let request = format!("storage-miss:{path}");
        let revalidate = self.engine.sites.enqueue(self.did, self.rkey, &request);
        self.unavailable(Cause {
            reason,
            revalidate: revalidate.await,
        })
    }

    async fn resolve(&self, path: &str, index_files: &[&str]) -> Result<Response, Fail> {
        let mut search = Search::default();
        if let Some(response) = self.requested(path, index_files, &mut search).await? {
            return Ok(response);
        }

        let settings = self.client.settings;
        if let Some(page) = settings
            .and_then(|s| s.spa_mode.as_deref())
            .filter(|p| !p.is_empty())
            && let Some(response) = self.fallback(page, &mut search).await?
        {
            return Ok(response);
        }
        let custom_404 = settings
            .and_then(|s| s.custom_404.as_deref())
            .filter(|p| !p.is_empty());
        let visit = self.for_404();
        for page in custom_404.into_iter().chain(["404.html", "not_found.html"]) {
            if let Some(mut response) = visit.fallback(page, &mut search).await? {
                *response.status_mut() = StatusCode::NOT_FOUND;
                return Ok(response);
            }
        }
        if let Some(response) = self.listing("", StatusCode::NOT_FOUND, &search).await {
            return Ok(response);
        }
        Ok(match search.missing {
            Some(path) => self.repair(Reason::CidMiss, &path).await,
            None => respond::not_found(&self.client),
        })
    }

    /// The file or directory a request names, before any fallback.
    async fn requested(
        &self,
        path: &str,
        index_files: &[&str],
        search: &mut Search,
    ) -> Result<Option<Response>, Fail> {
        let is_directory = path.ends_with('/');
        let name = if path.len() > 1 {
            path.strip_suffix('/').unwrap_or(path)
        } else {
            path
        };
        // Files never have empty segments, so `at://` links are left to the fallbacks.
        if has_empty_path_segment(name) {
            return Ok(None);
        }
        let indexes_of = |directory: &str| {
            let prefix = if directory.is_empty() {
                String::new()
            } else {
                format!("{directory}/")
            };
            index_files
                .iter()
                .map(move |index| format!("{prefix}{index}"))
        };

        if !has_file_extension(name) {
            let itself = (!name.is_empty() && !is_directory).then(|| name.to_owned());
            let candidates = itself.into_iter().chain(indexes_of(name));
            if let Some(response) = self.first(candidates, search).await? {
                return Ok(Some(response));
            }
            if let Some(response) = self.listing(name, StatusCode::OK, search).await {
                return Ok(Some(response));
            }
        }
        let name = if name.is_empty() {
            index_files[0]
        } else {
            name
        };
        let candidates = std::iter::once(name.to_owned()).chain(indexes_of(name));
        if let Some(response) = self.first(candidates, search).await? {
            return Ok(Some(response));
        }
        let clean_urls = self.client.settings.is_some_and(|s| s.clean_urls);
        if clean_urls && !has_file_extension(name) {
            let page = std::iter::once(format!("{name}.html"));
            return self.first(page.chain(indexes_of(name)), search).await;
        }
        Ok(None)
    }

    /// The first candidate that can be served. The manifest decides what is worth reading.
    async fn first(
        &self,
        candidates: impl Iterator<Item = String>,
        search: &mut Search,
    ) -> Result<Option<Response>, Fail> {
        for path in candidates {
            if !self.is_listed(&path) || search.tried.contains(&path) {
                continue;
            }
            if let Some(found) = self.find(&path, false).await? {
                return self.serve(found).await.map(Some);
            }
            search.missed(&path);
            search.tried.push(path);
        }
        Ok(None)
    }

    /// A page served in place of a missing file. Storage is not asked again right away for one
    /// it lacks, since every 404 of the site would do so.
    async fn fallback(&self, page: &str, search: &mut Search) -> Result<Option<Response>, Fail> {
        let page = without_slash(page);
        if let Some(found) = self.find(page, true).await? {
            return self.serve(found).await.map(Some);
        }
        if self.is_listed(page) {
            search.missed(page);
        }
        Ok(None)
    }

    async fn listing(
        &self,
        directory: &str,
        status: StatusCode,
        search: &Search,
    ) -> Option<Response> {
        if !self.client.settings?.directory_listing {
            return None;
        }
        let page = directory_listing(self.manifest, directory)?;
        Some(match &search.missing {
            Some(path) => self.repair(Reason::CidMiss, path).await,
            None => respond::page(&self.client, status, page),
        })
    }

    fn is_shared(&self) -> bool {
        matches!(self.origin, Origin::Shared { .. })
    }

    fn is_listed(&self, path: &str) -> bool {
        self.manifest.has(path)
            || (self.is_shared() && self.manifest.has(&format!("{REWRITTEN_PREFIX}{path}")))
    }

    /// Open the best stored form of a path: on the shared host HTML prefers its rewritten copy.
    async fn find<'p>(&self, path: &'p str, remember: bool) -> Result<Option<Found<'p>>, Fail> {
        let original = original_of_rewritten_path(path);
        let Some(cid) = self.manifest.cid(original) else {
            return Ok(None);
        };
        let mut mismatched = false;
        let mut forms = [None, None];
        if self.is_shared() && is_html_content(path, wispplace_core::blob::mime_lookup(path)) {
            let key = rewritten_storage_key(self.did, self.rkey, path);
            forms[0] = Some((Cow::Owned(key), true));
        }
        forms[1] = if is_rewritten_path(path) {
            let key = rewritten_storage_key(self.did, self.rkey, original);
            Some((Cow::Owned(key), false))
        } else {
            let key = self.manifest.object(path);
            key.map(|key| (Cow::Borrowed(key), false))
        };
        for (key, rewritten) in forms.into_iter().flatten() {
            let wanted = Wanted {
                did: self.did,
                rkey: self.rkey,
                path,
                key: &key,
                cid,
            };
            // Pinned here: a future passed by value is copied at every level it goes through.
            let read = pin!(async {
                if remember {
                    self.engine.read_remembered(wanted).await
                } else {
                    self.engine.read(wanted).await
                }
            });
            match self.trace.span(|| format!("storage:{path}"), read).await? {
                Read::Found(stored) => {
                    return Ok(Some(Found {
                        stored,
                        path,
                        rewritten,
                    }));
                }
                Read::Missing => {}
                Read::Mismatch => mismatched = true,
            }
        }
        if mismatched {
            return Err(Fail::Mismatch(original.to_owned()));
        }
        Ok(None)
    }

    async fn serve(&self, found: Found<'_>) -> Result<Response, Fail> {
        let Found {
            stored,
            path,
            rewritten,
        } = found;
        if let Origin::Shared { base_path } = self.origin
            && !rewritten
            && is_html_content(path, Some(mime_type(&stored, path)))
        {
            let sites = self.engine.sites.clone();
            let (did, rkey) = (self.did.to_owned(), self.rkey.to_owned());
            let reason = format!("rewrite-miss:{path}");
            tokio::spawn(async move { sites.enqueue(&did, &rkey, &reason).await });
            let rewritten = self
                .engine
                .rewritten_response(&self.client, path, base_path, stored);
            return Box::pin(rewritten).await;
        }
        self.engine
            .stored_response(&self.client, path, stored)
            .await
    }
}

impl Search {
    /// Note a file that should exist: unless something else answers, it needs repair, not a 404.
    fn missed(&mut self, path: &str) {
        self.missing
            .get_or_insert_with(|| original_of_rewritten_path(path).to_owned());
    }
}

/// The parts of a request that redirect conditions read.
fn redirect_context(headers: &HeaderMap, query: Option<&str>) -> MatchRedirectContext {
    let conditions = ["cf-ipcountry", "x-country", "accept-language", "accept"];
    let cookies: Vec<_> = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|cookie| cookie.to_str().ok())
        .collect();
    MatchRedirectContext {
        query_params: query.map_or_else(Vec::new, |query| parse_query_string(&format!("?{query}"))),
        headers: conditions
            .into_iter()
            .filter_map(|name| {
                let value = header_text(headers, header::HeaderName::from_static(name))?;
                Some((name.to_owned(), value.into_owned()))
            })
            .collect(),
        cookies: parse_cookies(Some(&cookies.join("; "))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_extensions() {
        for path in ["style.css", "dir/file.tar.gz", ".env", "a/b.md"] {
            assert!(has_file_extension(path), "{path}");
        }
        for path in [
            "",
            "about",
            "dir.name/file",
            "wisp-cli-x86_64-linux",
            "a.",
            "a.b-c",
            "v1.é",
        ] {
            assert!(!has_file_extension(path), "{path}");
        }
    }
}

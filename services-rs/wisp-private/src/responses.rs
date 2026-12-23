//! Response headers and the two sign-in pages.

use axum::body::Body;
use http::{HeaderValue, Response, StatusCode, header};
use wisp_runtime::Env;
use wispplace_core::pages::escape_html;

const STYLES: &str = include_str!("access-page.css");
const HTML: HeaderValue = HeaderValue::from_static("text/html; charset=utf-8");
const TEXT: HeaderValue = HeaderValue::from_static("text/plain; charset=utf-8");

/// A response nothing may cache, index or learn a referrer from.
pub fn private(status: StatusCode, body: Body) -> Response<Body> {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let headers = response.headers_mut();
    for (name, value) in [
        (
            header::CACHE_CONTROL,
            "no-store, no-cache, must-revalidate, private",
        ),
        (header::PRAGMA, "no-cache"),
        (header::REFERRER_POLICY, "no-referrer"),
        (
            header::HeaderName::from_static("x-robots-tag"),
            "noindex, nofollow, noarchive, nosnippet",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

fn text(status: StatusCode, message: &'static str) -> Response<Body> {
    let mut response = private(status, Body::from(message));
    response.headers_mut().insert(header::CONTENT_TYPE, TEXT);
    response
}

/// The answer for everything that must not be told apart: unknown sites, spent
/// credentials, missing files and failed lookups.
pub fn not_found() -> Response<Body> {
    text(StatusCode::NOT_FOUND, "Not found")
}

pub fn invalid_path() -> Response<Body> {
    text(StatusCode::BAD_REQUEST, "Invalid path")
}

/// The pages that send a visitor to the main app to sign in.
pub struct SignIn {
    main_app: String,
}

impl SignIn {
    pub fn new(env: &Env) -> Self {
        let set = |name: &str| env.get(name).filter(|value| !value.is_empty());
        let main_app = match set("MAIN_APP_URL").or_else(|| set("DOMAIN")) {
            Some(url) => url.trim_end_matches('/').to_owned(),
            None => {
                let host = set("BASE_HOST").map_or("wisp.place", String::as_str);
                format!("https://{}", host.split(':').next().unwrap_or(host))
            }
        };
        Self {
            main_app: escape_html(&main_app),
        }
    }

    /// Shown to every visitor without a live session, whether or not the site
    /// exists, so hostnames cannot be probed.
    pub fn anonymous(&self, site_id: &str) -> Response<Body> {
        page(
            "sign in",
            &format!(
                r#"<div class="private-brand"><strong>wisp.place</strong></div>
<p class="private-kicker">access required</p>
<h1>private site</h1>
<p>this address needs a share link, or an account with access to it.</p>
<form class="private-form" method="GET" action="{}/private/open">
 <input type="hidden" name="siteId" value="{}">
"#,
                self.main_app,
                escape_html(site_id)
            ),
        )
    }

    /// Shown for a live share token that belongs to one account.
    pub fn scoped(&self, site_id: &str, token: &str, audience_did: &str) -> Response<Body> {
        let mut response = page(
            "sign in required",
            &format!(
                r#"<script>history.replaceState(null, '', location.pathname)</script>
<div class="private-brand"><strong>wisp.place</strong></div>
<h1>this link is for a specific account</h1>
<p>it was shared with <code>{}</code>. sign in with that account to open it.</p>
<form class="private-form" method="POST" action="{}/private/redeem">
 <input type="hidden" name="siteId" value="{}">
 <input type="hidden" name="token" value="{}">
"#,
                escape_html(audience_did),
                self.main_app,
                escape_html(site_id),
                escape_html(token)
            ),
        );
        // A `no-referrer` page POSTs with `Origin: null`, which the main app's
        // CSRF check rejects. This still withholds the path and its token.
        response.headers_mut().insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("strict-origin"),
        );
        response
    }
}

/// `content` ends inside a form, which the sign-in button closes.
fn page(title: &str, content: &str) -> Response<Body> {
    let body = format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex, nofollow">
<title>{title} — wisp.place</title>
<style>{STYLES}</style></head>
<body><main class="private-page private-shell">
{content} <button class="private-action" type="submit">sign in with atproto <span aria-hidden="true">→</span></button>
</form>
</main></body></html>"#
    );
    let mut response = private(StatusCode::OK, Body::from(body));
    response.headers_mut().insert(header::CONTENT_TYPE, HTML);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    fn sign_in(vars: &[(&str, &str)]) -> SignIn {
        SignIn::new(
            &vars
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        )
    }

    async fn assert_golden(response: Response<Body>, name: &str) {
        let golden: serde_json::Value =
            serde_json::from_str(include_str!("../tests/golden/typescript.json")).unwrap();
        let expected = &golden[name];
        assert_eq!(response.status().as_u16(), expected["status"]);
        let expected_headers = expected["headers"].as_array().unwrap();
        assert_eq!(response.headers().len(), expected_headers.len());
        for header in expected_headers {
            let name = header[0].as_str().unwrap();
            assert_eq!(response.headers()[name], header[1].as_str().unwrap());
        }
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(std::str::from_utf8(&body).unwrap(), expected["body"]);
    }

    #[tokio::test]
    async fn pages_are_byte_identical_to_typescript() {
        let pages = sign_in(&[]);
        assert_golden(pages.anonymous("bright-brook-fox-1234"), "anonymous").await;
        assert_golden(
            pages.scoped(
                "bright-brook-fox-1234",
                "tok<&\"'>é",
                "did:web:\"a\"&'b'<c>",
            ),
            "scoped",
        )
        .await;
    }

    #[test]
    fn the_main_app_comes_from_the_environment() {
        for (vars, expected) in [
            (&[][..], "https://wisp.place"),
            (
                &[("BASE_HOST", "wisp.localhost:3001")],
                "https://wisp.localhost",
            ),
            (&[("DOMAIN", "https://a.test//")], "https://a.test"),
            (
                &[
                    ("MAIN_APP_URL", "http://b.test:8000/"),
                    ("DOMAIN", "https://a.test"),
                ],
                "http://b.test:8000",
            ),
            (
                &[("MAIN_APP_URL", ""), ("BASE_HOST", "")],
                "https://wisp.place",
            ),
        ] {
            assert_eq!(sign_in(vars).main_app, expected);
        }
    }
}

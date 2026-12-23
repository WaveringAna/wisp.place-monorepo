//! Share tokens, handoffs and session cookies. Only SHA-256 hashes of them are
//! ever sent to the database.

use anyhow::Context;
use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use http::{HeaderMap, HeaderName, header};
use sha2::{Digest, Sha256};
use url::{Url, form_urlencoded};
use wispplace_core::path::decode_uri_component;

pub const SESSION_MINUTES: u32 = 60;

const HANDOFF_PARAM: &str = "g";
const SHARE_PARAM: &str = "k";
const COOKIE: &str = "wsps";
const SECURE_COOKIE: &str = "__Host-wsps";

/// A credential presented in the query string.
#[derive(Debug, PartialEq, Eq)]
pub enum Credential {
    Handoff(String),
    Share(String),
}

impl Credential {
    /// A handoff wins over a share token; an empty parameter presents nothing.
    pub fn from_url(url: &Url) -> Option<Self> {
        let param = |name: &str| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
                .filter(|value| !value.is_empty())
        };
        param(HANDOFF_PARAM)
            .map(Self::Handoff)
            .or_else(|| param(SHARE_PARAM).map(Self::Share))
    }
}

/// The same address without its credentials, relative to the site's own host.
pub fn location_without_credentials(url: &Url) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    query.extend_pairs(
        url.query_pairs()
            .filter(|(key, _)| key != HANDOFF_PARAM && key != SHARE_PARAM),
    );
    match query.finish() {
        query if query.is_empty() => url.path().to_owned(),
        query => format!("{}?{query}", url.path()),
    }
}

/// A session about to be created. The secret itself only ever goes into the cookie.
pub struct NewSession {
    pub id: String,
    pub secret_hash: String,
    secret: String,
}

impl NewSession {
    pub fn generate() -> anyhow::Result<Self> {
        let secret = format!("wsx_{}", BASE64URL_NOPAD.encode(&random::<32>()?));
        Ok(Self {
            id: HEXLOWER.encode(&random::<8>()?),
            secret_hash: hash(&secret),
            secret,
        })
    }

    pub fn cookie(&self, secure: bool) -> String {
        format!(
            "{}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}{}",
            cookie_name(secure),
            self.secret,
            SESSION_MINUTES * 60,
            if secure { "; Secure" } else { "" }
        )
    }
}

fn random<const N: usize>() -> anyhow::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).context("no system randomness")?;
    Ok(bytes)
}

pub fn hash(secret: &str) -> String {
    HEXLOWER.encode(&Sha256::digest(secret.as_bytes()))
}

/// Whether the visitor's connection is https. TLS ends at the proxy, so its header counts.
pub fn is_secure(url: &Url, headers: &HeaderMap) -> bool {
    url.scheme() == "https"
        || joined(headers, HeaderName::from_static("x-forwarded-proto"), ", ")
            .is_some_and(|proto| proto == "https")
}

fn cookie_name(secure: bool) -> &'static str {
    if secure { SECURE_COOKIE } else { COOKIE }
}

/// The presented session secret's hash. A cookie sent twice is refused rather
/// than resolved: one of the two was planted by someone else.
pub fn session_hash(headers: &HeaderMap, secure: bool) -> Option<String> {
    let cookies = joined(headers, header::COOKIE, "; ")?;
    let mut values = cookies
        .split(';')
        .filter_map(|part| part.split_once('='))
        .filter(|(name, _)| js_trim(name) == cookie_name(secure))
        .map(|(_, value)| js_trim(value));
    let raw = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let secret = decode_uri_component(raw).unwrap_or_else(|| raw.to_owned());
    (!secret.is_empty()).then(|| hash(&secret))
}

/// Repeated header lines as one value, read as Latin-1.
fn joined(headers: &HeaderMap, name: HeaderName, separator: &str) -> Option<String> {
    let lines: Vec<String> = headers
        .get_all(name)
        .iter()
        .map(|value| value.as_bytes().iter().copied().map(char::from).collect())
        .collect();
    (!lines.is_empty()).then(|| lines.join(separator))
}

/// `String.prototype.trim` for Latin-1 text, where U+0085 is not white space.
fn js_trim(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_whitespace() && c != '\u{85}')
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;
    use std::collections::HashSet;

    fn headers(name: &'static str, values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            let latin1: Vec<u8> = value.chars().map(|c| c as u8).collect();
            headers.append(name, HeaderValue::from_bytes(&latin1).unwrap());
        }
        headers
    }

    fn golden() -> serde_json::Value {
        serde_json::from_str(include_str!("../tests/golden/typescript.json")).unwrap()
    }

    #[test]
    fn cookies_resolve_as_in_typescript() {
        for case in golden()["cookies"].as_array().unwrap() {
            let header = case[0].as_str().unwrap();
            assert_eq!(
                session_hash(&headers("cookie", &[header]), true).as_deref(),
                case[1].as_str(),
                "{header}"
            );
        }
    }

    #[test]
    fn a_cookie_planted_in_another_header_line_is_refused() {
        let split = headers("cookie", &["__Host-wsps=real", "__Host-wsps=planted"]);
        assert_eq!(session_hash(&split, true), None);
        let other = headers("cookie", &["a=1", "__Host-wsps=real"]);
        assert_eq!(session_hash(&other, true), Some(hash("real")));
        assert_eq!(session_hash(&HeaderMap::new(), true), None);
    }

    #[test]
    fn only_the_cookie_of_the_current_scheme_counts() {
        let both = headers("cookie", &["wsps=plain; __Host-wsps=secure"]);
        assert_eq!(session_hash(&both, true), Some(hash("secure")));
        assert_eq!(session_hash(&both, false), Some(hash("plain")));
    }

    #[test]
    fn redirects_drop_credentials_as_in_typescript() {
        let base = Url::parse("https://bright-brook-fox-1234.priv.wisp.place").unwrap();
        for case in golden()["locations"].as_array().unwrap() {
            let url = base.join(case[0].as_str().unwrap()).unwrap();
            assert_eq!(location_without_credentials(&url), case[1], "{url}");
        }
    }

    #[test]
    fn handoffs_win_and_empty_parameters_present_nothing() {
        let credential = |query: &str| {
            Credential::from_url(&Url::parse(&format!("https://x.test/?{query}")).unwrap())
        };
        assert_eq!(credential("k=s&g=h"), Some(Credential::Handoff("h".into())));
        assert_eq!(credential("k=s&g="), Some(Credential::Share("s".into())));
        assert_eq!(credential("g=&g=second"), None);
        assert_eq!(credential("K=s&G=h&k&a=1"), None);
        assert_eq!(
            credential("k=a%26+b"),
            Some(Credential::Share("a& b".into()))
        );
    }

    #[test]
    fn secure_means_https_here_or_at_the_proxy() {
        let http = Url::parse("http://x.test/").unwrap();
        let https = Url::parse("https://x.test/").unwrap();
        let proto = |values: &[&str]| headers("x-forwarded-proto", values);
        assert!(is_secure(&https, &HeaderMap::new()));
        assert!(is_secure(&http, &proto(&["https"])));
        for values in [
            &["http"][..],
            &["HTTPS"],
            &["https, http"],
            &["https", "https"],
        ] {
            assert!(!is_secure(&http, &proto(values)), "{values:?}");
        }
        assert!(!is_secure(&http, &HeaderMap::new()));
    }

    #[test]
    fn sessions_are_unique_and_store_only_a_hash() {
        let sessions: Vec<_> = (0..200).map(|_| NewSession::generate().unwrap()).collect();
        let secrets: HashSet<_> = sessions.iter().map(|session| &session.secret).collect();
        assert_eq!(secrets.len(), sessions.len());
        for session in &sessions {
            assert_eq!(session.secret.len(), "wsx_".len() + 43);
            assert_eq!(session.secret_hash, hash(&session.secret));
            assert_eq!(session.id.len(), 16);
        }
        let secure = sessions[0].cookie(true);
        assert_eq!(
            secure,
            format!(
                "__Host-wsps={}; Path=/; HttpOnly; SameSite=Lax; Max-Age=3600; Secure",
                sessions[0].secret
            )
        );
        assert_eq!(
            sessions[0].cookie(false),
            secure
                .replace("__Host-", "")
                .strip_suffix("; Secure")
                .unwrap()
        );
    }

    #[test]
    fn hashes_match_the_stored_format() {
        assert_eq!(
            hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}

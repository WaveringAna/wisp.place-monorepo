//! Handles, DIDs and DID documents.
//!
//! The hosting service and the firehose service never agreed on every corner
//! of did:web: hosting refuses escapes in the path and an unusual resolver
//! URL, the firehose decodes and re-encodes them. Both rules are kept, next to
//! each other: `hosted_*` is the hosting service's.
use crate::{
    At,
    fetch::{FetchError, Incoming, Opts},
    res::{Aborted, Resources},
};
use anyhow::{Context, bail, ensure};
use jacquard_common::types::crypto::{KeyCodec, PublicKey};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use reqwest::header::{self, HeaderMap, HeaderValue};
use serde::Deserialize;
use serde_json::Value;
use std::{net::Ipv4Addr, time::Duration};
use url::{Host, Url};
use wisp_runtime::Env;
use wispplace_core::identity::{is_dns_name, is_loopback_host, validate_pds_endpoint};

const DEFAULT_HANDLE_RESOLVER: &str =
    "https://slingshot.microcosm.blue/xrpc/com.atproto.identity.resolveHandle";
const DEFAULT_PLC_DIRECTORY: &str = "https://plc.directory";
const MAX_DID_LENGTH: usize = 2048;
const MAX_DOCUMENT_SIZE: usize = 1024 * 1024;
const KEY_TIMEOUT: Duration = Duration::from_secs(3);

/// What JavaScript's `encodeURIComponent` leaves alone.
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// Where to look identities up, from the environment.
pub(crate) struct Directories {
    plc: Option<Url>,
    /// `None` when the hosting service would refuse to use the configured URL.
    hosted_plc: Option<Url>,
    hosted_handles: Option<Url>,
}

impl Directories {
    pub(crate) fn from_env(env: &Env, allow_loopback: bool) -> Self {
        let configured = |name: &str, fallback: &str| {
            let url = env.get(name).filter(|url| !url.is_empty());
            Url::parse(url.map_or(fallback, String::as_str)).ok()
        };
        let plc = configured("WISP_PLC_DIRECTORY_URL", DEFAULT_PLC_DIRECTORY);
        let handles = configured("WISP_HANDLE_RESOLVER_URL", DEFAULT_HANDLE_RESOLVER);
        let hosted = |url: &Option<Url>| {
            let mut url = url
                .clone()
                .filter(|url| trusted_endpoint(url, allow_loopback))?;
            let path = url.path().trim_end_matches('/').to_owned();
            url.set_path(&path);
            Some(url)
        };
        Self {
            hosted_plc: hosted(&plc),
            hosted_handles: hosted(&handles),
            plc,
        }
    }
}

fn trusted_endpoint(url: &Url, allow_loopback: bool) -> bool {
    let path = url.path().to_ascii_lowercase();
    let secure = url.scheme() == "https"
        || (url.scheme() == "http" && allow_loopback && is_loopback_host(url));
    secure
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none_or(str::is_empty)
        && url.fragment().is_none_or(str::is_empty)
        && !["%2f", "%5c", "%00"]
            .iter()
            .any(|escape| path.contains(escape))
        && match url.host() {
            Some(Host::Domain(name)) => is_dns_name(name.strip_suffix('.').unwrap_or(name)),
            host => host.is_some(),
        }
}

fn is_plc(did: &str) -> bool {
    did.strip_prefix("did:plc:").is_some_and(|id| {
        id.len() == 24
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
    })
}

fn is_hosted_handle(handle: &str) -> bool {
    (3..=253).contains(&handle.len())
        && handle.contains('.')
        && !handle.bytes().any(|b| b.is_ascii_uppercase())
        && is_dns_name(handle)
        && handle.parse::<Ipv4Addr>().is_err()
}

fn is_hosted_did(did: &str) -> bool {
    is_plc(did) || hosted_web_document(did).is_some()
}

/// A DID this service can resolve, or a canonical handle.
pub fn is_valid_identifier(identifier: &str) -> bool {
    is_hosted_did(identifier) || is_hosted_handle(identifier)
}

fn https_origin(authority: &str) -> Option<Url> {
    let url = Url::parse(&format!("https://{authority}")).ok()?;
    let bare = url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none_or(str::is_empty)
        && url.fragment().is_none_or(str::is_empty);
    let Some(Host::Domain(name)) = url.host() else {
        return None;
    };
    (bare && is_dns_name(name.strip_suffix('.').unwrap_or(name))).then_some(url)
}

fn document_url(mut origin: Url, path: &[String]) -> Url {
    origin.set_query(None);
    origin.set_fragment(None);
    if path.is_empty() {
        origin.set_path("/.well-known/did.json");
    } else {
        origin.set_path(&format!("/{}/did.json", path.join("/")));
    }
    origin
}

fn web_parts(did: &str) -> Option<std::str::Split<'_, char>> {
    let id = did.strip_prefix("did:web:")?;
    (did.len() <= MAX_DID_LENGTH).then(|| id.split(':'))
}

/// The hosting service's did:web: a port is the only escape there may be.
fn hosted_web_document(did: &str) -> Option<Url> {
    let mut parts = web_parts(did)?;
    let authority = parts.next()?.replace("%3a", ":").replace("%3A", ":");
    if authority.contains('%') {
        return None;
    }
    let path: Vec<String> = parts.map(str::to_owned).collect();
    let plain = path.iter().all(|part| {
        !matches!(part.as_str(), "" | "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b))
    });
    plain.then_some(())?;
    Some(document_url(https_origin(&authority)?, &path))
}

fn decode_part(part: &str) -> Option<String> {
    let escapes_complete = part.split('%').skip(1).all(|rest| {
        rest.as_bytes()
            .get(..2)
            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
    });
    if part.is_empty() || part.len() > 1024 || !escapes_complete {
        return None;
    }
    Some(percent_decode_str(part).decode_utf8().ok()?.into_owned())
}

/// The firehose's did:web: escapes are decoded, checked and written back.
fn web_document(did: &str) -> Option<Url> {
    let mut parts = web_parts(did)?;
    let host = decode_part(parts.next()?)?;
    if host.contains(['\\', '/', '?', '#', '@', '\0']) {
        return None;
    }
    let origin = https_origin(&host).filter(|origin| !is_loopback_host(origin))?;
    let path: Option<Vec<String>> = parts
        .map(|part| {
            let part = decode_part(part)?;
            let unsafe_part =
                matches!(part.as_str(), "." | "..") || part.contains(['\\', '/', '?', '#', '\0']);
            (!unsafe_part).then(|| utf8_percent_encode(&part, COMPONENT).to_string())
        })
        .collect();
    Some(document_url(origin, &path?))
}

fn plc_document(directory: &Url, did: &str) -> Url {
    let mut url = directory.clone();
    let path = url.path().trim_end_matches('/');
    url.set_path(&format!("{path}/{}", utf8_percent_encode(did, COMPONENT)));
    url.set_query(None);
    url.set_fragment(None);
    url
}

/// A PDS endpoint that passed [`validate_pds_endpoint`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pds {
    /// Where to send requests: `advertised`, unless `PDS_FETCH_REWRITE_*`
    /// maps it elsewhere in development.
    pub endpoint: String,
    /// What the DID document says.
    pub advertised: String,
}

/// The identity's own authority says that no key signs for this DID: it is
/// unknown, tombstoned, or its document lists no `#atproto` key. Every other
/// failure to resolve a key leaves that open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("DID has no atproto key")]
pub struct NoSigningKey;

/// A PDS lookup and the last status the identity server answered with, which
/// tells an unknown DID (404) and a tombstoned one (410) from an outage.
pub(crate) struct PdsLookup {
    pub pds: Option<String>,
    pub status: u16,
}

impl At {
    fn document_opts(&self) -> Opts {
        Opts {
            max_size: Some(MAX_DOCUMENT_SIZE),
            allow_localhost: true,
            ..Opts::default()
        }
    }

    /// Resolve an identifier for the hosting service. A supported DID is
    /// returned as is. A handle needs its DID document to claim it back.
    /// Every failure is `None`. Not cached.
    pub async fn resolve_did(&self, identifier: &str) -> Option<String> {
        if is_hosted_did(identifier) {
            return Some(identifier.to_owned());
        }
        if !is_hosted_handle(identifier) {
            return None;
        }
        let mut url = self.inner.directories.hosted_handles.clone()?;
        url.query_pairs_mut().append_pair("handle", identifier);
        let answer: Value = self.identity_json(url).await?;
        let did = answer
            .get("did")?
            .as_str()
            .filter(|did| is_hosted_did(did))?;

        let url = if is_plc(did) {
            plc_document(self.inner.directories.hosted_plc.as_ref()?, did)
        } else {
            hosted_web_document(did)?
        };
        let document: Value = self.identity_json(url).await?;
        let expected = format!("at://{identifier}");
        let aliases = document.get("alsoKnownAs")?.as_array()?;
        aliases
            .iter()
            .filter_map(Value::as_str)
            .any(|alias| alias.to_lowercase() == expected)
            .then(|| did.to_owned())
    }

    async fn identity_json(&self, url: Url) -> Option<Value> {
        let opts = self.document_opts();
        self.client.json(url.as_str(), &opts, None).await.ok()
    }

    /// The PDS that hosts an account, from its DID document. Not cached: the
    /// firehose asks to find out what is true now.
    pub async fn pds(&self, did: &str, res: Option<&Resources>) -> Result<Option<Pds>, Aborted> {
        let advertised = self.find_pds(did, res).await?.pds;
        Ok(advertised.map(|advertised| self.reachable(advertised)))
    }

    pub(crate) fn reachable(&self, advertised: String) -> Pds {
        Pds {
            endpoint: match &self.inner.rewrite {
                Some(rewrite) => rewrite.apply(&advertised),
                None => advertised.clone(),
            },
            advertised,
        }
    }

    pub(crate) async fn find_pds(
        &self,
        did: &str,
        res: Option<&Resources>,
    ) -> Result<PdsLookup, Aborted> {
        let mut lookup = PdsLookup {
            pds: None,
            status: 0,
        };
        let url = if is_plc(did) {
            let plc = self.inner.directories.plc.as_ref();
            plc.map(|plc| plc_document(plc, did))
        } else {
            web_document(did)
        };
        let Some(url) = url else {
            return Ok(lookup);
        };
        let document = async {
            let opts = self.document_opts();
            let response = self.client.open(url.as_str(), &opts, res).await?;
            lookup.status = response.status();
            response.success()?.json::<Value>().await
        };
        match document.await {
            Ok(document) => {
                lookup.pds = advertised_pds(&document)
                    .and_then(|endpoint| validate_pds_endpoint(endpoint, self.inner.local));
            }
            Err(FetchError::Aborted(reason)) => return Err(reason),
            Err(_) => {}
        }
        Ok(lookup)
    }

    /// The key an account signs its commits with (`resolveAtprotoKey`).
    ///
    /// Found keys are remembered briefly; `force_refresh` looks past that, for
    /// when a signature did not verify and the key may have been rotated.
    ///
    /// The error is a [`NoSigningKey`] (`error.is::<NoSigningKey>()`) when there
    /// is definitely no key. Any other leaves that open. Neither is cached.
    pub async fn resolve_atproto_key(
        &self,
        did: &str,
        force_refresh: bool,
    ) -> anyhow::Result<PublicKey<'static>> {
        if !force_refresh && let Some(key) = self.inner.keys.get(did) {
            return Ok(key);
        }
        let key = self.fetch_atproto_key(did).await;
        match &key {
            Ok(key) => self.inner.keys.insert(did.to_owned(), key.clone()),
            Err(_) => self.inner.keys.invalidate(did),
        }
        key
    }

    async fn fetch_atproto_key(&self, did: &str) -> anyhow::Result<PublicKey<'static>> {
        let url = key_document(did, self.inner.directories.plc.as_ref())?;
        let accept = HeaderValue::from_static("application/did+ld+json,application/json");
        let opts = Opts {
            timeout: KEY_TIMEOUT,
            headers: HeaderMap::from_iter([(header::ACCEPT, accept)]),
            follow_redirects: false,
            ..self.document_opts()
        };
        let response = self.client.open(url.as_str(), &opts, None).await?;
        if matches!(response.status(), 404 | 410) {
            let error = FetchError::from(response.http_error());
            // A did:web host answers for itself, a PLC directory for everybody.
            if did.starts_with("did:web:") || plc_denies(response, did).await {
                return Err(NoSigningKey.into());
            }
            return Err(error.into());
        }
        let document: KeyDocument = response.success()?.json().await?;
        ensure!(document.id == did, "DID document is for another DID");
        document.atproto_key()
    }
}

/// Whether a 404 or 410 is the PLC directory's own word on this DID, never
/// registered or tombstoned. A bare one may come from a gateway in front of it
/// or a wrong directory URL.
async fn plc_denies(response: Incoming, did: &str) -> bool {
    let Ok(answer) = response.json::<Value>().await else {
        return false;
    };
    let message = answer.get("message").and_then(Value::as_str);
    ["DID not registered: ", "DID not available: "]
        .iter()
        .any(|reason| message.and_then(|message| message.strip_prefix(reason)) == Some(did))
}

fn advertised_pds(document: &Value) -> Option<&str> {
    document
        .get("service")?
        .as_array()?
        .iter()
        .filter_map(|service| {
            let id = service.get("id")?.as_str()?;
            Some((id, service.get("serviceEndpoint")?.as_str()?))
        })
        .find(|(id, _)| *id == "#atproto_pds")
        .map(|(_, endpoint)| endpoint)
}

/// `@atproto/identity` puts did:plc at the directory's root and only knows
/// did:web without a path.
fn key_document(did: &str, plc: Option<&Url>) -> anyhow::Result<Url> {
    if did.starts_with("did:plc:") {
        let plc = plc.context("PLC directory URL is invalid")?;
        return Ok(plc.join(&format!("/{}", utf8_percent_encode(did, COMPONENT)))?);
    }
    let Some(id) = did.strip_prefix("did:web:") else {
        bail!("Unsupported DID method");
    };
    ensure!(!id.contains(':'), "Unsupported did:web path");
    let host = decode_part(id).context("Poorly formatted DID")?;
    let mut url = https_origin(&host).context("Poorly formatted DID")?;
    if url.host_str() == Some("localhost") {
        // An https URL can always become http.
        let _ = url.set_scheme("http");
    }
    Ok(document_url(url, &[]))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeyDocument {
    id: String,
    #[serde(default)]
    verification_method: Vec<VerificationMethod>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VerificationMethod {
    id: String,
    r#type: String,
    public_key_multibase: Option<String>,
}

impl KeyDocument {
    fn atproto_key(&self) -> anyhow::Result<PublicKey<'static>> {
        let method = self
            .verification_method
            .iter()
            .find(|method| method.id.strip_prefix(&self.id).unwrap_or(&method.id) == "#atproto");
        let method = method.ok_or(NoSigningKey)?;
        let key = method
            .public_key_multibase
            .as_deref()
            .context("atproto key has no publicKeyMultibase")?;
        let codec = match method.r#type.as_str() {
            "Multikey" => return Ok(PublicKey::decode(key)?),
            "EcdsaSecp256k1VerificationKey2019" => KeyCodec::Secp256k1,
            "EcdsaSecp256r1VerificationKey2019" => KeyCodec::P256,
            _ => bail!("Unsupported atproto key type"),
        };
        // The older types name the curve and encode the bare point.
        let (_, bytes) = multibase::decode(key)?;
        Ok(PublicKey {
            codec,
            bytes: bytes.into(),
        })
    }
}

#[cfg(test)]
mod tests;

//! The hostnames the router branches on, and the grammars of hosts beneath them.
use crate::env;
use url::Url;
use wisp_runtime::Env;
use wispplace_core::address::{MAX_LABEL_LENGTH, is_dns_label};

const DEFAULT_BASE_HOST: &str = "wisp.place";
const PREVIEW_RKEY_LENGTH: usize = "pr-".len() + 7;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostConfig {
    /// Apex the wisp subdomains are handed out under.
    pub base: String,
    /// `sites.{base}`: every site at `/{did}/{site}`, and `{rkey}--{label}` addresses beneath it.
    pub shared_sites: String,
    /// Apex private sites live on. A separate origin keeps tenant JS and ambient cookies isolated.
    pub private: String,
    /// Apex previews live on; they need a registrable domain of their own, so unset disables them.
    pub preview: Option<String>,
}

impl HostConfig {
    pub fn from_env(env: &Env) -> Self {
        let host = |name| env::value(env, name).and_then(configured_hostname);
        let base = host("BASE_HOST").unwrap_or_else(|| DEFAULT_BASE_HOST.to_owned());
        Self {
            shared_sites: format!("sites.{base}"),
            private: host("PRIVATE_HOST").unwrap_or_else(|| format!("priv.{base}")),
            preview: host("PREVIEW_HOST"),
            base,
        }
    }

    /// Whether previews would share the base host's cookie scope.
    pub fn preview_shares_base(&self) -> bool {
        self.preview
            .as_deref()
            .is_some_and(|preview| preview == self.base || is_under(preview, &self.base))
    }
}

/// A configured `host[:port]`, lowercased and without the port; `None` when it is not a plain host.
pub fn configured_hostname(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.contains(['/', '?', '#', '@']) {
        return None;
    }
    let url = Url::parse(&format!("http://{value}")).ok()?;
    let host = trim_root(url.host_str()?);
    let valid = host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        });
    valid.then(|| host.to_owned())
}

/// A hostname without the root dot, as `wisp.place.` names the same host.
pub fn trim_root(host: &str) -> &str {
    host.strip_suffix('.').unwrap_or(host)
}

/// What precedes `.{parent}` in `host`.
pub fn below<'a>(host: &'a str, parent: &str) -> Option<&'a str> {
    host.strip_suffix(parent)?.strip_suffix('.')
}

pub fn is_under(host: &str, parent: &str) -> bool {
    below(host, parent).is_some()
}

/// `bunny.wisp.place` under `wisp.place` is `bunny`; `None` unless it is one label below it.
pub fn claim_label<'a>(claim: &'a str, base: &str) -> Option<&'a str> {
    below(claim, base).filter(|label| is_dns_label(label))
}

/// The rkey and claim label of `my-blog--bunny.sites.wisp.place`. The `--` cannot occur in a claim
/// label or a tid, which keeps the split unambiguous.
pub fn parse_site_address<'a>(host: &'a str, shared_sites: &str) -> Option<(&'a str, &'a str)> {
    let joined = below(host, shared_sites)?;
    let (rkey, label) = joined.split_once("--")?;
    (joined.len() <= MAX_LABEL_LENGTH && is_dns_label(rkey) && is_dns_label(label))
        .then_some((rkey, label))
}

/// `my-blog--bunny.sites.wisp.place` for the claim `bunny.wisp.place`. `None` when the claim is not
/// under the base host or both names do not fit one DNS label: the site stays on the shared path.
pub fn site_address(claim: &str, rkey: &str, hosts: &HostConfig) -> Option<String> {
    let claim = claim.to_ascii_lowercase();
    let label = claim_label(&claim, &hosts.base)?;
    (is_dns_label(rkey) && rkey.len() + 2 + label.len() <= MAX_LABEL_LENGTH)
        .then(|| format!("{rkey}--{label}.{}", hosts.shared_sites))
}

/// The rkey and owner claim of `pr-<sha7>-<claim>.<preview host>`. The claim names the owner, so
/// nobody else can answer for a commit by writing the same rkey into their own repo.
pub fn parse_preview<'a>(host: &'a str, preview: &str) -> Option<(&'a str, &'a str)> {
    let label = below(host, preview).filter(|label| label.len() <= MAX_LABEL_LENGTH)?;
    let (rkey, claim) = label.split_at_checked(PREVIEW_RKEY_LENGTH)?;
    let claim = claim.strip_prefix('-')?;
    let sha = rkey.strip_prefix("pr-")?;
    (sha.bytes().all(is_lower_hex) && is_dns_label(claim)).then_some((rkey, claim))
}

/// The hash and base of `<16 hex>.dns.<base>`, the CNAME target of a custom domain.
pub fn parse_dns_hash(host: &str) -> Option<(&str, &str)> {
    let (hash, rest) = host.split_once('.')?;
    let base = rest.strip_prefix("dns.").filter(|base| !base.is_empty())?;
    (hash.len() == 16 && hash.bytes().all(is_lower_hex)).then_some((hash, base))
}

fn is_lower_hex(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'f')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(pairs: &[(&str, &str)]) -> HostConfig {
        HostConfig::from_env(
            &pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        )
    }

    #[test]
    fn derives_every_host_from_the_base() {
        let hosts = config(&[]);
        assert_eq!(hosts.base, "wisp.place");
        assert_eq!(hosts.shared_sites, "sites.wisp.place");
        assert_eq!(hosts.private, "priv.wisp.place");
        assert_eq!(hosts.preview, None);

        let local = config(&[("BASE_HOST", "wisp.localhost:3001")]);
        assert_eq!(local.shared_sites, "sites.wisp.localhost");
        assert_eq!(local.private, "priv.wisp.localhost");
    }

    #[test]
    fn overrides_hosts_independently() {
        let hosts = config(&[
            ("PRIVATE_HOST", "PRIVATE.EXAMPLE"),
            ("PREVIEW_HOST", "try.place"),
        ]);
        assert_eq!(hosts.private, "private.example");
        assert_eq!(hosts.preview.as_deref(), Some("try.place"));
        assert!(!hosts.preview_shares_base());
        assert!(config(&[("PREVIEW_HOST", "preview.wisp.place")]).preview_shares_base());
    }

    #[test]
    fn refuses_hosts_that_are_not_plain() {
        assert_eq!(
            configured_hostname("WISP.PLACE:443").as_deref(),
            Some("wisp.place")
        );
        assert_eq!(
            configured_hostname(" wisp.place. ").as_deref(),
            Some("wisp.place")
        );
        for bad in [
            "user:secret@wisp.place",
            "wisp.place/x",
            "a_b.example",
            "-a.example",
            "[::1]",
            "",
        ] {
            assert_eq!(configured_hostname(bad), None, "{bad}");
        }
    }

    #[test]
    fn parses_site_addresses() {
        let parse = |host| parse_site_address(host, "sites.wisp.place");
        assert_eq!(
            parse("my-blog--bunny.sites.wisp.place"),
            Some(("my-blog", "bunny"))
        );
        for bad in [
            "bunny.sites.wisp.place",
            "sites.wisp.place",
            "-bad--bunny.sites.wisp.place",
            "a.blog--bunny.sites.wisp.place",
            "a--b--c.sites.wisp.place",
            "a---b.sites.wisp.place",
            "a--b.evilsites.wisp.place",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
        let fits = format!("{}--b.sites.wisp.place", "a".repeat(60));
        assert!(parse(&fits).is_some());
        let long = format!("{}--b.sites.wisp.place", "a".repeat(61));
        assert_eq!(parse(&long), None);
    }

    #[test]
    fn builds_site_addresses() {
        let hosts = config(&[]);
        assert_eq!(
            site_address("Bunny.wisp.place", "blog", &hosts).as_deref(),
            Some("blog--bunny.sites.wisp.place")
        );
        assert_eq!(site_address("bunny.other.place", "blog", &hosts), None);
        assert_eq!(site_address("bunny.wisp.place", "Blog", &hosts), None);
        assert_eq!(
            site_address("bunny.wisp.place", &"a".repeat(57), &hosts),
            None
        );
    }

    #[test]
    fn parses_previews() {
        let parse = |host| parse_preview(host, "preview.wisp.place");
        assert_eq!(
            parse("pr-ab12cd3-al-ice.preview.wisp.place"),
            Some(("pr-ab12cd3", "al-ice"))
        );
        for bad in [
            "preview.wisp.place",
            "main-alice.preview.wisp.place",
            "pr-ab12cd-alice.preview.wisp.place",
            "pr-ab12cdg-alice.preview.wisp.place",
            "pr-ab12cd3-.preview.wisp.place",
            "pr-ab12cd3--a.preview.wisp.place",
            "x.pr-ab12cd3-alice.preview.wisp.place",
            "pr-ab12c\u{e9}-alice.preview.wisp.place",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn parses_dns_hashes() {
        assert_eq!(
            parse_dns_hash("0123456789abcdef.dns.wisp.place"),
            Some(("0123456789abcdef", "wisp.place"))
        );
        assert_eq!(parse_dns_hash("0123456789abcde.dns.wisp.place"), None);
        assert_eq!(parse_dns_hash("0123456789abcdeg.dns.wisp.place"), None);
        assert_eq!(parse_dns_hash("0123456789abcdef.dns."), None);
    }
}

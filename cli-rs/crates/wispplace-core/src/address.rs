//! Site addresses: every wisp subdomain claim (`bunny.wisp.place`) names a sites
//! origin (`bunny.sites.wisp.place`) where each of the account's sites answers
//! under its rkey. The server decides where a site lives
//! (`packages/@wispplace/constants/src/site-address.ts`); these are the few
//! decisions the CLI makes from what the server reports.

use serde_json::Value;

/// A wisp subdomain the account holds, as `domain.getList` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressClaim {
    pub domain: String,
    /// `sites.wisp.place`; absent from servers without subdomain sites.
    pub sites_host: Option<String>,
    /// The account's default for sites that have not chosen a subdomain.
    pub sites_default: bool,
}

/// The wisp claims in a `domain.getList` response.
pub fn address_claims(domains: &[Value]) -> Vec<AddressClaim> {
    domains
        .iter()
        .filter(|item| item["kind"].as_str() == Some("wisp"))
        .filter_map(|item| {
            Some(AddressClaim {
                domain: item["domain"].as_str()?.to_ascii_lowercase(),
                sites_host: item["sitesHost"]
                    .as_str()
                    .filter(|host| !host.is_empty())
                    .map(str::to_owned),
                sites_default: item["sitesDefault"] == true,
            })
        })
        .collect()
}

/// `bunny` for `bunny.wisp.place`.
pub fn claim_label(domain: &str) -> &str {
    domain.split_once('.').map_or(domain, |(label, _)| label)
}

/// The claim unpinned sites live under. The server marks exactly one when any
/// exist; the first claim stands in should an older server mark none.
pub fn default_claim(claims: &[AddressClaim]) -> Option<&AddressClaim> {
    claims
        .iter()
        .find(|claim| claim.sites_default)
        .or(claims.first())
}

/// `--subdomain` named a claim the account does not hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaimError {
    NoClaims {
        label: String,
    },
    NotHeld {
        domain: String,
        label: String,
        held: Vec<String>,
    },
}

impl std::fmt::Display for ClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoClaims { label } => write!(
                f,
                "this account has no wisp subdomain.\nClaim one first: wispctl domain claim-subdomain -n {label}"
            ),
            Self::NotHeld {
                domain,
                label,
                held,
            } => write!(
                f,
                "{domain} is not one of your subdomains ({}).\nClaim it first: wispctl domain claim-subdomain -n {label}",
                held.join(", ")
            ),
        }
    }
}

impl std::error::Error for ClaimError {}

/// The held claim `requested` names, given as a label (`bunny`) or a full
/// domain (`bunny.wisp.place`).
pub fn find_claim<'a>(
    claims: &'a [AddressClaim],
    requested: &str,
) -> Result<&'a AddressClaim, ClaimError> {
    let wanted = requested.trim().trim_end_matches('.').to_ascii_lowercase();
    if let Some(claim) = claims
        .iter()
        .find(|claim| claim.domain == wanted || claim_label(&claim.domain) == wanted)
    {
        return Ok(claim);
    }
    let label = claim_label(&wanted).to_owned();
    let Some(first) = claims.first() else {
        return Err(ClaimError::NoClaims { label });
    };
    let domain = if wanted.contains('.') {
        wanted
    } else {
        let base = first.domain.split_once('.').map_or("", |(_, base)| base);
        format!("{wanted}.{base}")
    };
    Err(ClaimError::NotHeld {
        domain,
        label,
        held: claims
            .iter()
            .map(|claim| claim_label(&claim.domain).to_owned())
            .collect(),
    })
}

/// `--bunny.sites.wisp.place`: what a site's address adds after its rkey under a claim.
pub fn site_suffix(claim: &AddressClaim) -> Option<String> {
    Some(format!(
        "--{}.{}",
        claim_label(&claim.domain),
        claim.sites_host.as_deref()?
    ))
}

/// `my-blog--bunny.sites.wisp.place`: where a site answers under a claim.
pub fn site_host(claim: &AddressClaim, rkey: &str) -> Option<String> {
    Some(format!("{rkey}{}", site_suffix(claim)?))
}

/// `https://my-blog--bunny.sites.wisp.place/`, the form the server reports.
pub fn address_url(claim: &AddressClaim, rkey: &str) -> Option<String> {
    Some(format!("https://{}/", site_host(claim, rkey)?))
}

/// `my-blog--bunny.sites.wisp.place`: an address URL as a visitor types it.
pub fn display_address(url: &str) -> &str {
    let bare = url.strip_prefix("https://").unwrap_or(url);
    bare.strip_suffix('/').unwrap_or(bare)
}

/// The shared-host URL sites keep while their owner holds no claim.
pub fn shared_site_url(identifier: &str, rkey: &str) -> String {
    format!("https://sites.wisp.place/{identifier}/{rkey}")
}

/// The URL a deploy reports: what the server last said the site's address is,
/// else where the account default puts it; `None` leaves the shared host.
pub fn deploy_url(reported: Option<&str>, claims: &[AddressClaim], rkey: &str) -> Option<String> {
    reported
        .map(str::to_owned)
        .or_else(|| address_url(default_claim(claims)?, rkey))
}

/// Whether a `#siteAddress` the service listed already pins the site to `domain`,
/// so choosing that claim again changes nothing.
pub fn pinned_to(listed: Option<&Value>, domain: &str) -> bool {
    listed.is_some_and(|address| {
        address["pinned"] == true && address["domain"].as_str() == Some(domain)
    })
}

/// Interactive deploys of a new site ask which subdomain it lives under when
/// there is a choice to make (and `--subdomain` has not made it).
pub fn should_prompt_for_address(
    existing: bool,
    interactive: bool,
    claims: &[AddressClaim],
) -> bool {
    !existing
        && interactive
        && claims
            .iter()
            .filter(|claim| claim.sites_host.is_some())
            .count()
            > 1
}

/// One row of the address prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressChoice {
    /// The claim to pin; `None` for the default, which a site follows unpinned.
    pub pin: Option<String>,
    /// `my-blog--bunny.sites.wisp.place`
    pub address: String,
    pub default: bool,
}

/// The prompt's rows, default first.
pub fn address_choices(claims: &[AddressClaim], rkey: &str) -> Vec<AddressChoice> {
    let default = default_claim(claims).map(|claim| claim.domain.as_str());
    let mut choices: Vec<_> = claims
        .iter()
        .filter_map(|claim| {
            let is_default = Some(claim.domain.as_str()) == default;
            Some(AddressChoice {
                pin: (!is_default).then(|| claim.domain.clone()),
                address: site_host(claim, rkey)?,
                default: is_default,
            })
        })
        .collect();
    choices.sort_by_key(|choice| !choice.default);
    choices
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn claim(label: &str, default: bool) -> AddressClaim {
        AddressClaim {
            domain: format!("{label}.wisp.place"),
            sites_host: Some("sites.wisp.place".into()),
            sites_default: default,
        }
    }

    #[test]
    fn reads_wisp_claims_from_the_domain_list() {
        let domains = [
            json!({"domain": "Bunny.wisp.place", "kind": "wisp", "sitesDefault": true, "sitesHost": "sites.wisp.place"}),
            json!({"domain": "bunny.garden", "kind": "custom"}),
            json!({"domain": "old.wisp.place", "kind": "wisp"}),
        ];
        assert_eq!(
            address_claims(&domains),
            vec![
                claim("bunny", true),
                AddressClaim {
                    domain: "old.wisp.place".into(),
                    sites_host: None,
                    sites_default: false
                }
            ]
        );
    }

    #[test]
    fn claims_resolve_by_label_or_domain() {
        let claims = [claim("bunny", true), claim("zines", false)];
        for requested in ["zines", "zines.wisp.place", " ZINES ", "zines.wisp.place."] {
            assert_eq!(
                find_claim(&claims, requested).unwrap().domain,
                "zines.wisp.place"
            );
        }
        assert_eq!(
            find_claim(&claims, "hopper").unwrap_err().to_string(),
            "hopper.wisp.place is not one of your subdomains (bunny, zines).\nClaim it first: wispctl domain claim-subdomain -n hopper"
        );
        assert_eq!(
            find_claim(&claims, "hopper.wisp.place").unwrap_err(),
            ClaimError::NotHeld {
                domain: "hopper.wisp.place".into(),
                label: "hopper".into(),
                held: vec!["bunny".into(), "zines".into()],
            }
        );
        // A label of another claim's domain is not a claim.
        assert!(find_claim(&claims, "wisp").is_err());
        assert_eq!(
            find_claim(&[], "bunny").unwrap_err(),
            ClaimError::NoClaims {
                label: "bunny".into()
            }
        );
    }

    #[test]
    fn default_is_the_marked_claim_else_the_first() {
        assert_eq!(
            default_claim(&[claim("bunny", false), claim("zines", true)])
                .unwrap()
                .domain,
            "zines.wisp.place"
        );
        assert_eq!(
            default_claim(&[claim("bunny", false), claim("zines", false)])
                .unwrap()
                .domain,
            "bunny.wisp.place"
        );
        assert_eq!(default_claim(&[]), None);
    }

    #[test]
    fn deploy_url_prefers_what_the_server_reported() {
        let claims = [claim("bunny", true), claim("zines", false)];
        assert_eq!(
            deploy_url(
                Some("https://docs--zines.sites.wisp.place/"),
                &claims,
                "docs"
            )
            .as_deref(),
            Some("https://docs--zines.sites.wisp.place/")
        );
        assert_eq!(
            deploy_url(None, &claims, "docs").as_deref(),
            Some("https://docs--bunny.sites.wisp.place/")
        );
        assert_eq!(deploy_url(None, &[], "docs"), None);
        let legacy = AddressClaim {
            sites_host: None,
            ..claim("bunny", true)
        };
        assert_eq!(deploy_url(None, &[legacy], "docs"), None);
        assert_eq!(
            display_address("https://docs--zines.sites.wisp.place/"),
            "docs--zines.sites.wisp.place"
        );
        assert_eq!(
            shared_site_url("bunny.bsky.social", "docs"),
            "https://sites.wisp.place/bunny.bsky.social/docs"
        );
    }

    #[test]
    fn only_an_explicit_pin_to_the_same_claim_is_already_done() {
        let listed = |domain: &str, pinned: bool| json!({"siteRkey": "docs", "domain": domain, "url": "https://x/docs/", "pinned": pinned});
        assert!(pinned_to(
            Some(&listed("zines.wisp.place", true)),
            "zines.wisp.place"
        ));
        // Following the default there is not the same as choosing it.
        assert!(!pinned_to(
            Some(&listed("zines.wisp.place", false)),
            "zines.wisp.place"
        ));
        assert!(!pinned_to(
            Some(&listed("bunny.wisp.place", true)),
            "zines.wisp.place"
        ));
        assert!(!pinned_to(None, "zines.wisp.place"));
    }

    #[test]
    fn prompts_only_for_new_interactive_sites_with_a_choice() {
        let two = [claim("bunny", true), claim("zines", false)];
        let one = [claim("bunny", true)];
        assert!(should_prompt_for_address(false, true, &two));
        assert!(!should_prompt_for_address(true, true, &two));
        assert!(!should_prompt_for_address(false, false, &two));
        assert!(!should_prompt_for_address(false, true, &one));
        assert!(!should_prompt_for_address(false, true, &[]));
    }

    #[test]
    fn choosing_the_default_does_not_pin() {
        let claims = [claim("bunny", false), claim("zines", true)];
        assert_eq!(
            address_choices(&claims, "garden-notes"),
            vec![
                AddressChoice {
                    pin: None,
                    address: "garden-notes--zines.sites.wisp.place".into(),
                    default: true,
                },
                AddressChoice {
                    pin: Some("bunny.wisp.place".into()),
                    address: "garden-notes--bunny.sites.wisp.place".into(),
                    default: false,
                },
            ]
        );
    }
}

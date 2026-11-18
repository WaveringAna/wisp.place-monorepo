//! XRPC steps shared by everything that reads or chooses where sites live.

use crate::{
    auth::WispAgent,
    xrpc::{self, items, text},
};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use wispplace_core::address::{AddressClaim, ClaimError, address_claims, claim_label};
use wispplace_lexicons::place_wisp::v2::{domain, site};

/// The wisp subdomains the account holds.
pub async fn claims(agent: &WispAgent, service: &str) -> Result<Vec<AddressClaim>> {
    let _fetching = wispplace_ui::spinner("Fetching subdomains...");
    let data = xrpc::send(agent, service, domain::get_list::GetList, None).await?;
    Ok(address_claims(items(&data, "domains")))
}

/// The account's claims, for commands that have nothing to do without one.
/// `requested` is the claim the user named, for the hint.
pub async fn held_claims(
    agent: &WispAgent,
    service: &str,
    requested: Option<&str>,
) -> Result<Vec<AddressClaim>> {
    let claims = claims(agent, service).await?;
    if claims.is_empty() {
        bail!(ClaimError::NoClaims {
            label: requested.map_or("<name>", claim_label).to_owned()
        });
    }
    Ok(claims)
}

/// The `#siteAddress` the service lists for `rkey`, if it lists one.
pub async fn listed(agent: &WispAgent, service: &str, rkey: &str) -> Result<Option<Value>> {
    let data = xrpc::send(agent, service, site::get_list::GetList, None).await?;
    Ok(items(&data, "sites")
        .iter()
        .find(|site| text(site, "siteRkey") == rkey)
        .map(|site| site["address"].clone())
        .filter(|address| address.is_object()))
}

/// Pin `rkey` to `domain`, or let it follow the account default with `None`.
pub async fn set(
    agent: &WispAgent,
    service: &str,
    rkey: &str,
    domain: Option<&str>,
) -> Result<Value> {
    let mut input = json!({"siteRkey": rkey});
    if let Some(domain) = domain {
        input["domain"] = json!(domain);
    }
    xrpc::call::<site::set_address::SetAddress>(agent, service, input)
        .await
        .map_err(|error| relogin(error, "Changing the site address"))
}

/// Make `domain` the account default.
pub async fn set_default(agent: &WispAgent, service: &str, domain: &str) -> Result<Value> {
    xrpc::call::<domain::set_default::SetDefault>(agent, service, json!({"domain": domain}))
        .await
        .map_err(|error| relogin(error, "Changing the default address"))
}

/// Sessions minted before the address methods existed were never granted them.
fn relogin(error: anyhow::Error, action: &str) -> anyhow::Error {
    if xrpc::is_permission_error(&error) {
        anyhow::anyhow!(
            "{action} was refused, likely because this login predates it; run `wispctl login <handle>` again, or use an app password"
        )
    } else {
        error
    }
}

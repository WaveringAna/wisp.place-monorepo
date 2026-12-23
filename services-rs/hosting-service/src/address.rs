//! Which of an account's wisp subdomains each of its sites answers at.
//!
//! A site has one canonical claim: the one its owner pinned while they still hold it, else the
//! account's default, else its oldest. Every other claim and the shared path redirect there.
use std::collections::HashMap;

/// One row of the account's address query: a claim, joined to each site pinned to it.
#[derive(Clone, Debug, Default, sqlx::FromRow)]
pub struct AddressRow {
    pub domain: String,
    pub sites_default: Option<bool>,
    /// Unix seconds; orders the fallback when no claim is the default.
    pub created_at: Option<f64>,
    pub pinned_rkey: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountAddresses {
    default: Option<String>,
    /// Site rkey to the claim it is pinned to, for claims the account holds.
    pins: HashMap<String, String>,
}

impl AccountAddresses {
    pub fn from_rows(rows: Vec<AddressRow>) -> Self {
        let age = |row: &AddressRow| row.created_at.unwrap_or(0.0);
        let default = rows
            .iter()
            .find(|row| row.sites_default == Some(true))
            .or_else(|| {
                rows.iter().min_by(|a, b| {
                    age(a)
                        .total_cmp(&age(b))
                        .then_with(|| a.domain.cmp(&b.domain))
                })
            })
            .map(|row| row.domain.clone());
        let pins = rows
            .into_iter()
            .filter_map(|row| Some((row.pinned_rkey.filter(|rkey| !rkey.is_empty())?, row.domain)))
            .collect();
        Self { default, pins }
    }

    /// The claim domain a site answers at; `None` when the account holds no claim.
    pub fn canonical_claim(&self, rkey: &str) -> Option<&str> {
        self.pins
            .get(rkey)
            .or(self.default.as_ref())
            .map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(domain: &str, default: bool, created_at: f64, pin: Option<&str>) -> AddressRow {
        AddressRow {
            domain: domain.into(),
            sites_default: Some(default),
            created_at: Some(created_at),
            pinned_rkey: pin.map(Into::into),
        }
    }

    #[test]
    fn picks_the_pin_then_the_default_then_the_oldest() {
        let account = AccountAddresses::from_rows(vec![
            row("other.wisp.place", false, 1.0, Some("notes")),
            row("other.wisp.place", false, 1.0, Some("diary")),
            row("bunny.wisp.place", true, 2.0, None),
        ]);
        assert_eq!(account.canonical_claim("notes"), Some("other.wisp.place"));
        assert_eq!(account.canonical_claim("diary"), Some("other.wisp.place"));
        assert_eq!(account.canonical_claim("blog"), Some("bunny.wisp.place"));

        let undecided = AccountAddresses::from_rows(vec![
            row("b.wisp.place", false, 1.0, None),
            row("a.wisp.place", false, 1.0, None),
            row("c.wisp.place", false, 2.0, None),
        ]);
        assert_eq!(undecided.canonical_claim("blog"), Some("a.wisp.place"));
        assert_eq!(AccountAddresses::default().canonical_claim("blog"), None);
    }

    #[test]
    fn a_claim_of_unknown_age_counts_as_the_oldest() {
        let mut unknown = row("new.wisp.place", false, 0.0, None);
        unknown.created_at = None;
        let account =
            AccountAddresses::from_rows(vec![row("old.wisp.place", false, 5.0, None), unknown]);
        assert_eq!(account.canonical_claim("x"), Some("new.wisp.place"));
    }
}

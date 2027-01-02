//! Which accounts and sites the moderation labeler has taken down, as every service reads it.
use crate::Env;

/// moderation.wisp.place, the labeler whose `!takedown` labels are obeyed.
const DEFAULT_LABELER_DID: &str = "did:plc:25fzqofm2xkx27bcaicxbyxk";

/// Subjects whose newest `!takedown` label is neither negated nor expired. A label on one record
/// version (a cid) takes down the whole site. `$1` is the labeler.
pub const ACTIVE_TAKEDOWNS: &str = "SELECT uri FROM (
        SELECT DISTINCT ON (uri) uri, neg, exp FROM labeler_labels
        WHERE val = '!takedown' AND src = $1
        ORDER BY uri, seq DESC
    ) latest
    WHERE NOT neg AND (exp IS NULL OR exp::timestamptz > now())";

/// The labeler to obey: `WISP_LABELER_DID`, or moderation.wisp.place; `off` disables takedowns.
pub fn labeler_did(env: &Env) -> Option<&str> {
    match env.get("WISP_LABELER_DID").map(|value| value.trim()) {
        Some("off") => None,
        None | Some("") => Some(DEFAULT_LABELER_DID),
        value => value,
    }
}

/// The subject a label names one site by. Any other subject is a whole account.
pub fn site_subject(did: &str, rkey: &str) -> String {
    format!("at://{did}/place.wisp.fs/{rkey}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_the_labeler() {
        let labeler = |value: Option<&str>| {
            let env: Env = value
                .map(|value| ("WISP_LABELER_DID".to_owned(), value.to_owned()))
                .into_iter()
                .collect();
            labeler_did(&env).map(str::to_owned)
        };
        assert_eq!(labeler(None).as_deref(), Some(DEFAULT_LABELER_DID));
        assert_eq!(labeler(Some(" ")).as_deref(), Some(DEFAULT_LABELER_DID));
        assert_eq!(labeler(Some("did:plc:x")).as_deref(), Some("did:plc:x"));
        assert_eq!(labeler(Some(" off ")), None);
    }
}

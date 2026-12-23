//! Invalidation messages as main-app and the firehose service publish them.

use std::fmt;
use std::str::FromStr;

use serde_json::{Map, Value};

pub const CHANNEL: &str = "wisp:cache-invalidate";
pub const DEFAULT_STREAM: &str = "wisp:cache-invalidate-stream";

/// A Redis stream entry ID; ordered like the stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct StreamId(pub u64, pub u64);

impl FromStr for StreamId {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, ()> {
        let number = |text: &str| match text.bytes().all(|b| b.is_ascii_digit()) {
            true => text.parse().map_err(|_| ()),
            false => Err(()),
        };
        let (ms, seq) = value.trim().split_once('-').ok_or(())?;
        Ok(Self(number(ms)?, number(seq)?))
    }
}

impl fmt::Display for StreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.0, self.1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// The firehose service started downloading a new version of the site.
    Updating,
    Update,
    Delete,
    Settings,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Updating => "updating",
            Self::Update => "update",
            Self::Delete => "delete",
            Self::Settings => "settings",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Site {
        action: Action,
        did: String,
        rkey: String,
        token: Option<String>,
    },
    /// A domain's mapping changed. No kind means it could be either.
    Domain {
        domain: String,
        kind: Option<String>,
        custom_domain_id: Option<String>,
    },
    /// A DID's claims, default claim or site pins changed.
    Addresses { did: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub event: Event,
    pub stream_id: Option<StreamId>,
}

impl Message {
    /// Decode a pub/sub payload; None when it is not one of ours. Unknown keys are ignored.
    pub fn decode(payload: &str) -> Option<Self> {
        match serde_json::from_str(payload).ok()? {
            Value::Object(fields) => Self::from_fields(fields),
            _ => None,
        }
    }

    /// Decode a stream entry's fields.
    pub fn from_entry(
        id: &str,
        fields: impl IntoIterator<Item = (String, String)>,
    ) -> Option<Self> {
        let mut fields: Map<_, _> = fields
            .into_iter()
            .map(|(key, value)| (key, Value::String(value)))
            .collect();
        fields.insert("streamId".into(), id.into());
        Self::from_fields(fields)
    }

    fn from_fields(mut fields: Map<String, Value>) -> Option<Self> {
        let mut text = |key: &str| match fields.remove(key) {
            Some(Value::String(value)) => Some(value),
            _ => None,
        };
        let stream_id = text("streamId").and_then(|id| id.parse().ok());
        let action = match text("action")?.as_str() {
            "updating" => Action::Updating,
            "update" => Action::Update,
            "delete" => Action::Delete,
            "settings" => Action::Settings,
            "addresses" => {
                let event = Event::Addresses { did: text("did")? };
                return Some(Self { event, stream_id });
            }
            "domain" => {
                let domain = text("domain")?;
                let custom_domain_id = text("customDomainId");
                let kind = match fields.remove("domainKind") {
                    None => None,
                    Some(Value::String(kind)) if kind == "wisp" || kind == "custom" => Some(kind),
                    Some(_) => return None,
                };
                let event = Event::Domain {
                    domain,
                    kind,
                    custom_domain_id,
                };
                return Some(Self { event, stream_id });
            }
            _ => return None,
        };
        let event = Event::Site {
            action,
            did: text("did")?,
            rkey: text("rkey")?,
            token: text("token"),
        };
        Some(Self { event, stream_id })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(fields: &[(&str, &str)]) -> Option<Message> {
        let fields = fields.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        Message::from_entry("12-3", fields)
    }

    #[test]
    fn decodes_site_messages_with_token_and_stream_id() {
        let expected = Message {
            event: Event::Site {
                action: Action::Update,
                did: "did:plc:a".into(),
                rkey: "site".into(),
                token: Some("t".into()),
            },
            stream_id: Some(StreamId(12, 3)),
        };
        let json = r#"{"did":"did:plc:a","rkey":"site","action":"update","token":"t","streamId":" 12-3 ","extra":1}"#;
        assert_eq!(Message::decode(json).as_ref(), Some(&expected));
        let fields = [
            ("did", "did:plc:a"),
            ("rkey", "site"),
            ("action", "update"),
            ("token", "t"),
            ("ts", "1"),
        ];
        assert_eq!(entry(&fields), Some(expected));
    }

    #[test]
    fn decodes_domain_and_address_messages() {
        let domain = |kind: Option<&str>, id: Option<&str>| {
            Some(Event::Domain {
                domain: "Ex.com".into(),
                kind: kind.map(Into::into),
                custom_domain_id: id.map(Into::into),
            })
        };
        let event = |json: &str| Message::decode(json).map(|m| m.event);
        assert_eq!(
            event(r#"{"action":"domain","domain":"Ex.com"}"#),
            domain(None, None)
        );
        assert_eq!(
            event(
                r#"{"action":"domain","domain":"Ex.com","domainKind":"custom","customDomainId":"h"}"#
            ),
            domain(Some("custom"), Some("h"))
        );
        assert_eq!(
            event(r#"{"action":"addresses","did":"did:plc:a"}"#),
            Some(Event::Addresses {
                did: "did:plc:a".into()
            })
        );
    }

    #[test]
    fn rejects_what_it_does_not_understand() {
        for json in [
            "",
            "[]",
            "null",
            r#"{"action":"nope","did":"d","rkey":"r"}"#,
            r#"{"action":1,"did":"d","rkey":"r"}"#,
            r#"{"action":"update","did":"d"}"#,
            r#"{"action":"update","did":1,"rkey":"r"}"#,
            r#"{"action":"domain"}"#,
            r#"{"action":"domain","domain":"a","domainKind":"x"}"#,
            r#"{"action":"domain","domain":"a","domainKind":null}"#,
            r#"{"action":"addresses"}"#,
        ] {
            assert_eq!(Message::decode(json), None, "{json}");
        }
        // Optional fields of the wrong type are dropped, not fatal.
        let ok = Message::decode(
            r#"{"action":"update","did":"d","rkey":"r","token":5,"domainKind":7,"streamId":9}"#,
        )
        .unwrap();
        assert_eq!(ok.stream_id, None);
        assert!(matches!(ok.event, Event::Site { token: None, .. }));
    }

    #[test]
    fn stream_ids_sort_by_time_then_sequence() {
        let id = |s: &str| s.parse::<StreamId>();
        assert!(id("9-9") < id("10-0") && id("10-2") < id("10-10"));
        assert_eq!(id("5-1").unwrap().to_string(), "5-1");
        for bad in ["", "5", "5-", "-5", "a-1", "5-1-2", "+5-1", "5 -1"] {
            assert!(id(bad).is_err(), "{bad:?}");
        }
    }
}

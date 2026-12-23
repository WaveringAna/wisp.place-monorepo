//! `com.atproto.sync.subscribeRepos` frames.
//!
//! Most of the network's commits are about other collections, so a frame is
//! decoded once, borrowing from its bytes and keeping only the fields ingest
//! uses. Fields are loosely typed on purpose: a PDS can put anything in a
//! frame, and one odd value must not stop the stream for everybody.
//! Jacquard's generated types would reject the whole frame for it.

use anyhow::{Context, Result, bail};
use cid::{Cid, serde::BytesToCidVisitor};
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_ipld_dagcbor::de::Deserializer as CborDeserializer;
use wispplace_core::constants::{FS_COLLECTION, SETTINGS_COLLECTION};

const NAMESPACE: &str = "com.atproto.sync.subscribeRepos";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Commit,
    /// `#identity` or `#account`: carries a sequence and no repository work.
    Notice,
    /// Types ingest does not follow, such as `#sync` and `#info`.
    Other,
}

#[derive(Debug)]
pub struct Frame<'a> {
    pub kind: Kind,
    pub body: Body<'a>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Header<'a> {
    op: i64,
    #[serde(borrow)]
    t: Loose<'a>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Body<'a> {
    #[serde(borrow)]
    seq: Loose<'a>,
    time: Loose<'a>,
    repo: Loose<'a>,
    rev: Loose<'a>,
    blocks: Loose<'a>,
    ops: Option<WispOps<'a>>,
}

/// What is read of any message but a commit, whose `ops` could be anything.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Plain<'a> {
    #[serde(borrow)]
    seq: Loose<'a>,
    time: Loose<'a>,
    error: Loose<'a>,
    message: Loose<'a>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Op<'a> {
    #[serde(borrow)]
    action: Loose<'a>,
    path: Loose<'a>,
    cid: Loose<'a>,
}

impl<'a> Body<'a> {
    pub fn seq(&self) -> Option<u64> {
        match self.seq {
            Loose::Integer(seq) => Some(seq),
            _ => None,
        }
    }

    pub fn time(&self) -> Option<&'a str> {
        self.time.text()
    }

    pub fn repo(&self) -> Result<&'a str> {
        self.repo.text().context("Commit has no repo")
    }

    pub fn rev(&self) -> &'a str {
        self.rev.text().unwrap_or_default()
    }

    pub fn blocks(&self) -> Result<&'a [u8]> {
        match self.blocks {
            Loose::Bytes(blocks) => Ok(blocks),
            _ => bail!("Commit has no blocks"),
        }
    }

    /// The operations at `place.wisp.fs` and `place.wisp.settings` paths.
    pub fn wisp_ops(&self) -> Result<&[Op<'a>]> {
        let ops = self.ops.as_ref().context("Commit has no ops")?;
        Ok(&ops.0)
    }
}

impl<'a> Op<'a> {
    pub fn action(&self) -> Option<&'a str> {
        self.action.text()
    }

    pub fn path(&self) -> &'a str {
        self.path.text().unwrap_or_default()
    }

    fn is_wisp(&self) -> bool {
        self.path().split_once('/').is_some_and(|(collection, _)| {
            [FS_COLLECTION, SETTINGS_COLLECTION].contains(&collection)
        })
    }

    pub fn cid(&self) -> Option<&Cid> {
        match &self.cid {
            Loose::Cid(cid) => Some(cid),
            _ => None,
        }
    }
}

/// Filter while decoding so unrelated commits need no operation buffer.
#[derive(Debug)]
struct WispOps<'a>(Vec<Op<'a>>);

impl<'de: 'a, 'a> Deserialize<'de> for WispOps<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OpsVisitor;

        impl<'de> Visitor<'de> for OpsVisitor {
            type Value = WispOps<'de>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a list of operations")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Self::Value, A::Error> {
                let mut ops = Vec::new();
                while let Some(op) = items.next_element::<Op>()? {
                    if op.is_wisp() {
                        ops.push(op);
                    }
                }
                Ok(WispOps(ops))
            }
        }

        deserializer.deserialize_seq(OpsVisitor)
    }
}

/// Decode one binary message. An error frame is an error, like a malformed one.
pub fn decode(bytes: &[u8]) -> Result<Frame<'_>> {
    let mut items = CborDeserializer::from_slice(bytes);
    let header = Header::deserialize(&mut items).context("Invalid frame header")?;
    let kind = match header.op {
        1 => kind_of(header.t.text().unwrap_or_default()),
        _ => Kind::Other,
    };
    let body = if kind == Kind::Commit {
        Body::deserialize(&mut items).context("Invalid frame body")?
    } else {
        let plain = Plain::deserialize(&mut items).context("Invalid frame body")?;
        if header.op == -1 {
            bail!(
                "Subscription error: {} - {}",
                plain.error.text().unwrap_or("undefined"),
                plain.message.text().unwrap_or_default()
            );
        }
        Body {
            seq: plain.seq,
            time: plain.time,
            ..Body::default()
        }
    };
    while items.end().is_err() {
        IgnoredAny::deserialize(&mut items).context("Invalid data after the frame body")?;
    }
    Ok(Frame { kind, body })
}

fn kind_of(tag: &str) -> Kind {
    match tag.strip_prefix(NAMESPACE).unwrap_or(tag) {
        "#commit" => Kind::Commit,
        "#identity" | "#account" => Kind::Notice,
        _ => Kind::Other,
    }
}

/// A value of any type, keeping the ones frames are read for.
#[derive(Debug, Default)]
enum Loose<'a> {
    #[default]
    Other,
    Integer(u64),
    Text(&'a str),
    Bytes(&'a [u8]),
    Cid(Cid),
}

impl<'a> Loose<'a> {
    fn text(&self) -> Option<&'a str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }
}

impl<'de: 'a, 'a> Deserialize<'de> for Loose<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(LooseVisitor)
    }
}

struct LooseVisitor;

impl<'de> Visitor<'de> for LooseVisitor {
    type Value = Loose<'de>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("any DAG-CBOR value")
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Loose::Integer(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(u64::try_from(value).map_or(Loose::Other, Loose::Integer))
    }

    fn visit_i128<E>(self, _: i128) -> Result<Self::Value, E> {
        Ok(Loose::Other)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(Loose::Other)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(Loose::Other)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(Loose::Other)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Loose::Other)
    }

    fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Self::Value, E> {
        Ok(Loose::Text(value))
    }

    fn visit_borrowed_bytes<E>(self, value: &'de [u8]) -> Result<Self::Value, E> {
        Ok(Loose::Bytes(value))
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(self, link: D) -> Result<Self::Value, D::Error> {
        link.deserialize_bytes(BytesToCidVisitor).map(Loose::Cid)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Self::Value, A::Error> {
        while items.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Loose::Other)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Self::Value, A::Error> {
        while entries.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Loose::Other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{self, encode, frame};
    use serde_json::json;

    #[test]
    fn decodes_a_commit_without_copying() {
        let bytes = fixture::commit(11);
        let frame = decode(&bytes).unwrap();
        assert_eq!(frame.kind, Kind::Commit);
        assert_eq!(frame.body.seq(), Some(11));
        assert_eq!(frame.body.repo().unwrap(), fixture::DID);
        assert_eq!(frame.body.rev(), fixture::REV);
        assert_eq!(frame.body.time(), Some("1970-01-01T00:00:00.000Z"));
        let blocks = frame.body.blocks().unwrap();
        assert!(bytes.as_ptr_range().contains(&blocks.as_ptr()));
        let ops = frame.body.wisp_ops().unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].action(), Some("create"));
        assert_eq!(ops[0].path(), "place.wisp.settings/one");
        assert_eq!(ops[0].cid().unwrap().to_string(), fixture::RECORD_CID);
    }

    #[test]
    fn reads_every_message_type() {
        for (tag, kind) in [
            ("#identity", Kind::Notice),
            ("#account", Kind::Notice),
            ("com.atproto.sync.subscribeRepos#account", Kind::Notice),
            ("#sync", Kind::Other),
            ("#info", Kind::Other),
            ("#future", Kind::Other),
        ] {
            let extra = json!({"a": [1, null, -2, true]});
            let bytes = frame(tag, json!({"seq": 5, "nested": extra, "ops": extra}));
            let frame = decode(&bytes).unwrap();
            assert_eq!((frame.kind, frame.body.seq()), (kind, Some(5)), "{tag}");
        }
    }

    #[test]
    fn tolerates_values_of_the_wrong_type() {
        let bytes = frame(
            "#commit",
            json!({"seq": "11", "time": 7, "repo": null, "blocks": {}, "ops": [{"path": "place.wisp.fs/a", "cid": "x"}]}),
        );
        let frame = decode(&bytes).unwrap();
        assert_eq!((frame.body.seq(), frame.body.time()), (None, None));
        assert!(frame.body.repo().is_err() && frame.body.blocks().is_err());
        let ops = frame.body.wisp_ops().unwrap();
        assert!(ops[0].action().is_none() && ops[0].cid().is_none());
        let bytes = fixture::frame("#identity", json!({"seq": -1}));
        assert_eq!(decode(&bytes).unwrap().body.seq(), None);
    }

    #[test]
    fn rejects_malformed_and_error_frames() {
        assert!(decode(&[0xff]).is_err());
        assert!(decode(&[]).is_err());
        assert!(decode(&encode(json!({"op": 1, "t": "#commit"}))).is_err());
        let mut truncated = fixture::commit(11);
        truncated.pop();
        assert!(decode(&truncated).is_err());

        let mut trailing = frame("#identity", json!({"seq": 1}));
        trailing.extend(encode(json!([1, 2])));
        assert!(decode(&trailing).is_ok());
        trailing.push(0xff);
        assert!(decode(&trailing).is_err());

        let mut error = encode(json!({"op": -1}));
        error.extend(encode(json!({"error": "FutureCursor", "message": "later"})));
        assert_eq!(
            decode(&error).unwrap_err().to_string(),
            "Subscription error: FutureCursor - later"
        );
    }

    #[test]
    fn nesting_is_refused_before_it_exhausts_the_stack() {
        // One-item arrays all the way down, as a value of an unread field, as
        // a whole header and after the body.
        let nested = [vec![0x81; 1_000_000], vec![0x01]].concat();
        let field = [b"\xa1\x65extra".to_vec(), nested.clone()].concat();
        let header = encode(json!({"op": 1, "t": "#identity"}));
        for frame in [
            nested.clone(),
            [header.clone(), field].concat(),
            [header, encode(json!({"seq": 1})), nested].concat(),
        ] {
            assert!(decode(&frame).is_err());
        }
    }

    #[test]
    fn claimed_lengths_allocate_nothing() {
        let header = encode(json!({"op": 1, "t": "#commit"}));
        for claim in [
            // {"ops": [2^63 items…]} and {"blocks": 2^63 bytes…}
            b"\xa1\x63ops\x9b\x7f\xff\xff\xff\xff\xff\xff\xff".as_slice(),
            b"\xa1\x66blocks\x5b\x7f\xff\xff\xff\xff\xff\xff\xff",
        ] {
            assert!(decode(&[header.as_slice(), claim].concat()).is_err());
        }
        let empty = json!({"ops": vec![json!({"path": "a/b"}); 100_000]});
        let bytes = frame("#commit", empty);
        assert!(decode(&bytes).unwrap().body.wisp_ops().unwrap().is_empty());
    }
}

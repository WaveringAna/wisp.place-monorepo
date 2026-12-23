//! The at-sdp event log a static site publishes as its own PDS: `head.json` and `<seq>.cbor` frames.
use serde_json::Value;

pub const CHECKPOINT: &str = "checkpoint.cbor";
const MAX_EVENTS: usize = 1000;
const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

/// A validated `head.json`: every seq is in `(replayable_from, head]`, ascending, and stored as
/// `<seq>.cbor`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventLog {
    pub head: i64,
    pub replayable_from: i64,
    pub seqs: Vec<i64>,
}

/// One frame to send: a numbered event, or the checkpoint that stands in for everything up to head.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Frame {
    Event(i64),
    /// Rewritten by every deploy, so named by the head it belongs to.
    Checkpoint(i64),
}

impl Frame {
    pub fn seq(self) -> i64 {
        match self {
            Self::Event(seq) | Self::Checkpoint(seq) => seq,
        }
    }

    pub fn file(self) -> String {
        match self {
            Self::Event(seq) => format!("{seq}.cbor"),
            Self::Checkpoint(_) => CHECKPOINT.to_owned(),
        }
    }
}

impl EventLog {
    /// Validates as at-sdp's `Index.Validate` does, with wisp's caps; `None` when it is unusable.
    pub fn parse(json: &[u8]) -> Option<Self> {
        let json = json.strip_prefix(b"\xef\xbb\xbf").unwrap_or(json);
        let index: Value = serde_json::from_slice(json).ok()?;
        if seq(&index["version"]) != Some(1) || index["checkpoint"] != CHECKPOINT {
            return None;
        }
        let (head, replayable_from) = (seq(&index["head"])?, seq(&index["replayable_from"])?);
        let events = index["events"].as_array()?;
        if replayable_from > head || events.len() > MAX_EVENTS {
            return None;
        }
        let mut seqs = Vec::with_capacity(events.len());
        let mut previous = replayable_from;
        for event in events {
            let next = seq(&event["seq"])?;
            if next <= previous || next > head || event["file"] != Frame::Event(next).file() {
                return None;
            }
            seqs.push(next);
            previous = next;
        }
        Some(Self {
            head,
            replayable_from,
            seqs,
        })
    }

    /// What to send after `last`, by at-sdp's cursor table. A cursor past head tails.
    pub fn after(&self, last: i64) -> Vec<Frame> {
        if last >= self.head {
            Vec::new()
        } else if last >= self.replayable_from {
            let sent = self.seqs.partition_point(|seq| *seq <= last);
            self.seqs[sent..]
                .iter()
                .copied()
                .map(Frame::Event)
                .collect()
        } else {
            vec![Frame::Checkpoint(self.head)]
        }
    }
}

/// An integer JavaScript holds exactly; at-sdp seqs are 16-digit microsecond values.
fn seq(value: &Value) -> Option<i64> {
    let exact = value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|n| n.fract() == 0.0 && n.abs() <= MAX_SAFE_INTEGER as f64)
            .map(|n| n as i64)
    })?;
    (exact.abs() <= MAX_SAFE_INTEGER).then_some(exact)
}

/// A relay's cursor: absent counts as 0, `None` when it is not a non-negative safe integer.
pub fn parse_cursor(value: Option<&str>) -> Option<i64> {
    let Some(value) = value else { return Some(0) };
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits = value.trim_start_matches('0');
    if digits.is_empty() {
        return Some(0);
    }
    digits.parse().ok().filter(|n| *n <= MAX_SAFE_INTEGER)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(seq: i64) -> Value {
        json!({ "seq": seq, "type": "#commit", "file": format!("{seq}.cbor") })
    }

    fn index(head: i64, replayable_from: i64, seqs: &[i64]) -> Value {
        json!({
            "version": 1,
            "did": "did:web:feed.example.com",
            "head": head,
            "replayable_from": replayable_from,
            "checkpoint": CHECKPOINT,
            "events": seqs.iter().copied().map(entry).collect::<Vec<_>>(),
        })
    }

    fn parse(value: &Value) -> Option<EventLog> {
        EventLog::parse(value.to_string().as_bytes())
    }

    #[test]
    fn accepts_sixteen_digit_seqs() {
        let seq = 1_761_900_000_000_000;
        assert_eq!(
            parse(&index(seq + 1, seq - 1, &[seq, seq + 1])),
            Some(EventLog {
                head: seq + 1,
                replayable_from: seq - 1,
                seqs: vec![seq, seq + 1]
            })
        );
        assert!(EventLog::parse(b"\xef\xbb\xbf{}").is_none());
    }

    #[test]
    fn rejects_unusable_logs() {
        assert_eq!(EventLog::parse(b"{"), None);
        assert_eq!(EventLog::parse(b"null"), None);
        let with = |name: &str, value: Value| {
            let mut log = index(5, 2, &[3, 4, 5]);
            log[name] = value;
            log
        };
        assert!(parse(&with("did", Value::Null)).is_some());
        let mut foreign_file = entry(3);
        foreign_file["file"] = json!("../../_redirects");
        let many: Vec<i64> = (3..1004).collect();
        for bad in [
            with("version", json!(2)),
            with("head", json!(1_i64 << 53)),
            with("replayable_from", json!("2")),
            with("replayable_from", json!(6)),
            index(2000, 2, &many),
            with("events", json!([{ "seq": 3.5, "file": "3.5.cbor" }])),
            with("events", json!([entry(4), entry(3)])),
            with("events", json!([entry(2)])),
            with("events", json!([entry(6)])),
            with("events", json!([foreign_file])),
            with("events", json!([null])),
            with("events", json!({})),
            with("checkpoint", json!("../../index.html")),
        ] {
            assert_eq!(parse(&bad), None, "{bad}");
        }
    }

    #[test]
    fn follows_the_cursor_table() {
        let log = parse(&index(5, 2, &[3, 4, 5])).unwrap();
        assert_eq!(log.after(0), [Frame::Checkpoint(5)]);
        assert_eq!(log.after(1), [Frame::Checkpoint(5)]);
        assert_eq!(log.after(2), [3, 4, 5].map(Frame::Event));
        assert_eq!(log.after(4), [Frame::Event(5)]);
        assert_eq!(log.after(5), []);
        assert_eq!(log.after(6), []);
    }

    #[test]
    fn reads_cursors() {
        assert_eq!(parse_cursor(None), Some(0));
        assert_eq!(parse_cursor(Some("007")), Some(7));
        assert_eq!(
            parse_cursor(Some("9007199254740991")),
            Some(MAX_SAFE_INTEGER)
        );
        for bad in ["x", "-1", "", "1.5", "9007199254740992", "+1", " 1"] {
            assert_eq!(parse_cursor(Some(bad)), None, "{bad:?}");
        }
        assert_eq!(parse_cursor(Some(&"9".repeat(40))), None);
    }
}

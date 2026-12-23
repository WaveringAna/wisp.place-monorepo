//! Wire format of a verified repair, shared with every other version of the worker and the operator
//! tool that may be running: queue fields, durable receipts and the capability lease.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use wisp_writer::VerifiedRepairRequest;

use crate::conn::Fields;

pub(crate) const PROTOCOL: &str = "1";
pub(crate) const REPAIR_REASON: &str = "storage-miss:verified-repair";
pub(crate) const CAPABILITY_TTL_SECONDS: u64 = 30;
pub(crate) const RECEIPT_TTL_SECONDS: u64 = 86_400;

/// Proof that one requested repair was materialized and published.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    pub token: String,
    pub record_cid: String,
    pub manifest_fingerprint: String,
    pub invalidation_stream_id: String,
    pub did: String,
    pub rkey: String,
}

pub fn parse_receipt(
    raw: &str,
    request: &VerifiedRepairRequest,
    did: &str,
    rkey: &str,
) -> Result<Receipt> {
    let receipt: Receipt = serde_json::from_str(raw).context("Invalid repair completion proof")?;
    let matches = receipt.token == request.token
        && receipt.did == did
        && receipt.rkey == rkey
        && receipt.record_cid == request.record_cid
        && receipt.manifest_fingerprint == request.manifest_fingerprint
        && is_stream_id(&receipt.invalidation_stream_id);
    ensure!(
        matches,
        "Repair completion proof does not match the verified site"
    );
    Ok(receipt)
}

pub(crate) fn is_stream_id(id: &str) -> bool {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    id.split_once('-')
        .is_some_and(|(ms, sequence)| digits(ms) && digits(sequence))
}

fn digest_pair(left: &str, right: &str) -> String {
    let pair = serde_json::json!([left, right]).to_string();
    hex(&Sha256::digest(pair.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn receipt_key(stream: &str, token: &str) -> String {
    format!(
        "revalidate:verified-repair:receipt:{}",
        digest_pair(stream, token)
    )
}

pub fn quarantine_generation_key(did: &str, rkey: &str) -> String {
    format!(
        "revalidate:quarantine-generation:{}",
        digest_pair(did, rkey)
    )
}

pub fn capability_key(stream: &str, group: &str) -> String {
    format!(
        "revalidate:verified-repair:capability:{}",
        digest_pair(stream, group)
    )
}

/// The repair a queue entry asks for, `None` for ordinary work. A malformed or unknown protocol
/// version is an error, never an ordinary repair.
pub fn parse_request(fields: &Fields) -> Result<Option<VerifiedRepairRequest>> {
    let field = |name: &str| fields.get(name).map(String::as_str).unwrap_or_default();
    if field("reason") != REPAIR_REASON {
        return Ok(None);
    }
    let token = field("repairToken");
    let record_cid = field("repairRecordCid");
    let fingerprint = field("repairManifestFingerprint");
    let is_lower_hex = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
    let valid = field("repairProtocol") == PROTOCOL
        && token.len() == 36
        && token.bytes().all(|byte| byte == b'-' || is_lower_hex(byte))
        && (1..=256).contains(&record_cid.len())
        && fingerprint.len() == 64
        && fingerprint.bytes().all(is_lower_hex);
    if !valid {
        bail!("Invalid verified repair request");
    }
    Ok(Some(VerifiedRepairRequest {
        token: token.into(),
        record_cid: record_cid.into(),
        manifest_fingerprint: fingerprint.into(),
    }))
}

pub(crate) fn new_token() -> String {
    Uuid::new_v4().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> VerifiedRepairRequest {
        VerifiedRepairRequest {
            token: "12345678-1234-1234-1234-123456789abc".into(),
            record_cid: "record-cid".into(),
            manifest_fingerprint: "a".repeat(64),
        }
    }

    fn fields() -> Fields {
        let request = request();
        [
            ("reason", REPAIR_REASON.to_string()),
            ("repairProtocol", PROTOCOL.into()),
            ("repairToken", request.token),
            ("repairRecordCid", request.record_cid),
            ("repairManifestFingerprint", request.manifest_fingerprint),
        ]
        .map(|(name, value)| (name.to_string(), value))
        .into()
    }

    #[test]
    fn keys_match_the_typescript_service() {
        // createHash('sha256').update(JSON.stringify([a, b])).digest('hex')
        assert_eq!(
            receipt_key("live", "token"),
            "revalidate:verified-repair:receipt:a79c4c9c05400ef85db0d44d161474dd4eb30195d644c9366580c67bcacad7b0"
        );
        assert_eq!(
            quarantine_generation_key("did:plc:x", "a\"b/\u{e9}\u{1}"),
            "revalidate:quarantine-generation:f9ff3adf1ea6f45ea132debb9606266e6181733ec4b90696f2f67dbb53c17d00"
        );
        assert_eq!(
            capability_key("wisp:revalidate", "firehose-service"),
            "revalidate:verified-repair:capability:eeb8141029466438977ced14e783f184957b12555ad92dd7e5ba2b0ba5f1f081"
        );
    }

    #[test]
    fn a_request_must_be_complete_and_of_a_known_protocol() {
        let parsed = parse_request(&fields()).unwrap().unwrap();
        assert_eq!(parsed.token, request().token);
        for (name, value) in [
            ("repairProtocol", "2"),
            ("repairToken", "nope"),
            ("repairToken", "12345678-1234-1234-1234-123456789ABC"),
            ("repairRecordCid", ""),
            ("repairManifestFingerprint", "abc"),
        ] {
            let mut fields = fields();
            fields.insert(name.into(), value.into());
            assert!(parse_request(&fields).is_err(), "{name}={value}");
        }
        let mut long = fields();
        long.insert("repairRecordCid".into(), "c".repeat(257));
        assert!(parse_request(&long).is_err());
        let ordinary = Fields::from([("reason".to_string(), "storage-miss".to_string())]);
        assert!(parse_request(&ordinary).unwrap().is_none());
    }

    #[test]
    fn a_receipt_must_match_the_whole_request() {
        let receipt = serde_json::json!({
            "token": request().token, "did": "did:plc:test", "rkey": "site",
            "recordCid": "record-cid", "manifestFingerprint": "a".repeat(64),
            "invalidationStreamId": "123-0",
        });
        parse_receipt(&receipt.to_string(), &request(), "did:plc:test", "site").unwrap();
        for name in receipt.as_object().unwrap().keys() {
            let mut changed = receipt.clone();
            changed[name] = "mismatch".into();
            assert!(
                parse_receipt(&changed.to_string(), &request(), "did:plc:test", "site").is_err()
            );
            changed.as_object_mut().unwrap().remove(name);
            assert!(
                parse_receipt(&changed.to_string(), &request(), "did:plc:test", "site").is_err()
            );
        }
    }

    #[test]
    fn stream_ids_are_two_decimal_numbers() {
        assert!(is_stream_id("123-0"));
        for id in ["", "123", "-", "123-", "-0", "1-2-3", "a-1", "1-0 "] {
            assert!(!is_stream_id(id), "{id}");
        }
    }
}

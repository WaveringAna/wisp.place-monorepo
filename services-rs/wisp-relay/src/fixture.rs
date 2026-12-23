//! A signed two-record repository and the frames a relay sends about it, from
//! the TypeScript service's own test (`Repo.formatInitCommit`).

use base64::{Engine, engine::general_purpose::STANDARD};
use cid::Cid;
use jacquard_common::types::crypto::PublicKey;
use serde::Serialize;
use serde_ipld_dagcbor::to_vec;

pub const DID: &str = "did:key:zQ3shnQxWd3WH45whNUzJCAQkSTAf1wtGSZQ1SEYEMKgNu4d9";
pub const COMMIT: &str = "bafyreib5qusmitlmqh4dkopj4jackiug4dj5djawygy63trkgoym7f76um";
pub const REV: &str = "3mygpn6tcjk2d";
pub const RECORD_CID: &str = "bafyreicafg4sqyuy3q5xzu6ibxugc3ydjjzkx7d4vpjf7e3nm3ixkzxuoi";
const CAR: &str = "OqJlcm9vdHOB2CpYJQABcRIgPYUkxE1sgfg1OeniQCUihuDT0aQWwbHtziozsM+X/qNndmVyc2lvbgFcAXESIEApuShimNw7fNPIDehhbwNKcqv8fKvSX5NtZtF1ZvRyo2UkdHlwZXNwbGFjZS53aXNwLnNldHRpbmdzaWNsZWFuVXJsc/VwZGlyZWN0b3J5TGlzdGluZ/WfAQFxEiBbhArn9cwwnThWp7WIbs+V8Di0YQw/df9HbDw2HjhABqJhZYGkYWtXcGxhY2Uud2lzcC5zZXR0aW5ncy9vbmVhcABhdNgqWCUAAXESIEQo16zEy7OJDZ88IcU5cRwvMLZXD/rQJDI7jAMHjU45YXbYKlglAAFxEiBAKbkoYpjcO3zTyA3oYW8DSnKr/Hyr0l+TbWbRdWb0cmFs9ncBcRIgRCjXrMTLs4kNnzwhxTlxHC8wtlcP+tAkMjuMAweNTjmiYWWBpGFrV3BsYWNlLndpc3Auc2V0dGluZ3MvdHdvYXAAYXT2YXbYKlglAAFxEiBAKbkoYpjcO3zTyA3oYW8DSnKr/Hyr0l+TbWbRdWb0cmFs9vkBAXESID2FJMRNbIH4NTnp4kAlIobg09GkFsGx7c4qM7DPl/6jpmNkaWR4OWRpZDprZXk6elEzc2huUXhXZDNXSDQ1d2hOVXpKQ0FRa1NUQWYxd3RHU1pRMVNFWUVNS2dOdTRkOWNyZXZtM215Z3BuNnRjamsyZGNzaWdYQEqrwrArlTdbEUQr13INDCMMIx1+gE9++HhK7jp9dFfdSp1Wg/eWKbc/TXwBQBQXVllMNYkHsYe9kax1TvBlR3dkZGF0YdgqWCUAAXESIFuECuf1zDCdOFantYhuz5XwOLRhDD91/0dsPDYeOEAGZHByZXb2Z3ZlcnNpb24D";

pub fn car() -> Vec<u8> {
    STANDARD.decode(CAR).unwrap()
}

pub fn key() -> PublicKey<'static> {
    PublicKey::decode_owned(DID.strip_prefix("did:key:").unwrap()).unwrap()
}

pub fn encode(value: impl Serialize) -> Vec<u8> {
    to_vec(&value).unwrap()
}

pub fn frame(tag: &str, body: impl Serialize) -> Vec<u8> {
    #[derive(Serialize)]
    struct Header<'a> {
        op: i64,
        t: &'a str,
    }
    [encode(Header { op: 1, t: tag }), encode(body)].concat()
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Commit {
    pub seq: u64,
    pub repo: String,
    pub commit: Cid,
    pub rev: String,
    pub rebase: bool,
    pub too_big: bool,
    pub since: Option<String>,
    pub blobs: Vec<Cid>,
    pub time: String,
    #[serde(with = "serde_bytes")]
    pub blocks: Vec<u8>,
    pub ops: Vec<Op>,
}

#[derive(Clone, Serialize)]
pub struct Op {
    pub action: String,
    pub path: String,
    pub cid: Option<Cid>,
}

impl Commit {
    pub fn genuine(seq: u64) -> Self {
        Self {
            seq,
            repo: DID.into(),
            commit: COMMIT.parse().unwrap(),
            rev: REV.into(),
            rebase: false,
            too_big: false,
            since: None,
            blobs: vec![],
            time: "1970-01-01T00:00:00.000Z".into(),
            blocks: car(),
            ops: ["one", "two"].map(Op::create).into(),
        }
    }

    pub fn frame(&self) -> Vec<u8> {
        frame("#commit", self)
    }
}

impl Op {
    pub fn create(rkey: &str) -> Self {
        Self::at(&format!("place.wisp.settings/{rkey}"))
    }

    pub fn at(path: &str) -> Self {
        Self {
            action: "create".into(),
            path: path.into(),
            cid: Some(RECORD_CID.parse().unwrap()),
        }
    }

    pub fn delete(rkey: &str) -> Self {
        Self {
            action: "delete".into(),
            cid: None,
            ..Self::create(rkey)
        }
    }
}

pub fn commit(seq: u64) -> Vec<u8> {
    Commit::genuine(seq).frame()
}

pub fn identity(seq: u64) -> Vec<u8> {
    identity_at(seq, "1970-01-01T00:00:00.000Z")
}

pub fn identity_at(seq: u64, time: &str) -> Vec<u8> {
    frame(
        "#identity",
        serde_json::json!({"seq": seq, "did": DID, "time": time}),
    )
}

pub async fn live_client() -> wisp_at::At {
    let rt = wisp_runtime::Runtime::new(Default::default(), false)
        .await
        .unwrap();
    wisp_at::At::firehose(&rt).unwrap()
}

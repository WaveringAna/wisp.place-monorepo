//! Proving a commit's operations against its signed repository tree.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use cid::Cid;
use jacquard_common::{
    deps::smol_str::SmolStr,
    types::{
        crypto::{DAG_CBOR, PublicKey, SHA2_256},
        value::Data,
    },
};
use jacquard_repo::{car::parse_car_bytes, commit::Commit, mst::NodeData};
use serde_json::Value;
use sha2::{Digest, Sha256};

const RAW: u64 = 0x55;

/// The blocks of one commit, each checked against its CID, under a commit
/// block signed by the repository's key.
pub struct Proof {
    blocks: BTreeMap<Cid, Bytes>,
    tree: Cid,
}

impl Proof {
    pub async fn open(car: &[u8], did: &str, key: &PublicKey<'_>) -> Result<Self> {
        let car = parse_car_bytes(car).await?;
        for (cid, block) in &car.blocks {
            ensure!(is_content_of(cid, block), "Block does not match {cid}");
        }
        let block = car.blocks.get(&car.root).context("Commit block missing")?;
        let commit = Commit::<SmolStr>::from_cbor(block)?;
        ensure!(commit.did().as_str() == did, "Commit of another repo");
        commit.verify(key)?;
        Ok(Self {
            tree: *commit.data(),
            blocks: car.blocks,
        })
    }

    /// The record at `path`, which must be the one `cid` names.
    pub fn record(&self, path: &str, cid: &Cid) -> Result<Value> {
        ensure!(self.find(path)? == Some(*cid), "Record is not in the tree");
        let block = self.block(cid)?;
        let record: Data<SmolStr> = serde_ipld_dagcbor::from_slice(block)?;
        ensure!(record.as_object().is_some(), "Record is not an object");
        Ok(serde_json::to_value(record)?)
    }

    pub fn is_absent(&self, path: &str) -> Result<bool> {
        Ok(self.find(path)?.is_none())
    }

    /// Walk the tree to `path`. A missing node is an error, never an absence.
    /// This is a loop over checked slices, not Jacquard's `Mst::get`, because
    /// the nodes come from strangers: that one recurses per level and panics
    /// on a bad key prefix.
    fn find(&self, path: &str) -> Result<Option<Cid>> {
        let mut next = Some(self.tree);
        while let Some(cid) = next {
            let node: NodeData = serde_ipld_dagcbor::from_slice(self.block(&cid)?)?;
            let mut key = Vec::new();
            next = node.left;
            for entry in node.entries {
                let shared = usize::from(entry.prefix_len);
                if shared > key.len() {
                    bail!("Tree key prefix is out of range");
                }
                key.truncate(shared);
                key.extend_from_slice(&entry.key_suffix);
                match key.as_slice().cmp(path.as_bytes()) {
                    std::cmp::Ordering::Less => next = entry.tree,
                    std::cmp::Ordering::Equal => return Ok(Some(entry.value)),
                    std::cmp::Ordering::Greater => break,
                }
            }
        }
        Ok(None)
    }

    fn block(&self, cid: &Cid) -> Result<&Bytes> {
        self.blocks
            .get(cid)
            .with_context(|| format!("Block {cid} missing"))
    }
}

fn is_content_of(cid: &Cid, block: &[u8]) -> bool {
    matches!(cid.codec(), DAG_CBOR | RAW)
        && cid.hash().code() == SHA2_256
        && cid.hash().digest() == Sha256::digest(block).as_slice()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture;
    use jacquard_repo::{car::write_car_bytes, mst::TreeEntry};
    use k256::ecdsa::SigningKey;
    use serde::Serialize;
    use serde_json::json;

    const PATH: &str = "place.wisp.settings/one";

    async fn genuine() -> Proof {
        Proof::open(&fixture::car(), fixture::DID, &fixture::key())
            .await
            .unwrap()
    }

    /// Repositories signed by a key of our own, for trees no PDS would write.
    struct Forge {
        blocks: BTreeMap<Cid, Bytes>,
    }

    impl Forge {
        const DID: &str = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa";

        fn new() -> Self {
            Self {
                blocks: BTreeMap::new(),
            }
        }

        fn put(&mut self, block: &impl Serialize) -> Cid {
            let bytes = serde_ipld_dagcbor::to_vec(block).unwrap();
            let cid = jacquard_repo::mst::util::compute_cid(&bytes).unwrap();
            self.blocks.insert(cid, bytes.into());
            cid
        }

        fn node(&mut self, left: Option<Cid>, entries: Vec<TreeEntry>) -> Cid {
            self.put(&NodeData { left, entries })
        }

        async fn proof(mut self, tree: Cid) -> Result<Proof> {
            let secret = SigningKey::from_slice(&[7; 32]).unwrap();
            let commit = Commit::new_unsigned(
                jacquard_common::types::string::Did::new(SmolStr::new(Self::DID)).unwrap(),
                tree,
                fixture::REV.parse().unwrap(),
                None,
            )
            .sign(&secret)
            .unwrap();
            let root = self.put(&commit);
            let car = write_car_bytes(root, self.blocks).await.unwrap();
            let key = PublicKey {
                codec: jacquard_common::types::crypto::KeyCodec::Secp256k1,
                bytes: secret
                    .verifying_key()
                    .to_encoded_point(true)
                    .as_bytes()
                    .to_vec()
                    .into(),
            };
            Proof::open(&car, Self::DID, &key).await
        }
    }

    fn entry(prefix_len: u8, suffix: &str, value: Cid, tree: Option<Cid>) -> TreeEntry {
        TreeEntry {
            key_suffix: Bytes::copy_from_slice(suffix.as_bytes()),
            prefix_len,
            tree,
            value,
        }
    }

    #[tokio::test]
    async fn proves_the_records_of_a_genuine_commit() {
        let proof = genuine().await;
        let cid = fixture::RECORD_CID.parse().unwrap();
        for path in [PATH, "place.wisp.settings/two"] {
            assert_eq!(
                proof.record(path, &cid).unwrap(),
                json!({"$type": "place.wisp.settings", "cleanUrls": true, "directoryListing": true})
            );
            assert!(!proof.is_absent(path).unwrap());
        }
        assert!(proof.is_absent("place.wisp.settings/zzz").unwrap());
        assert!(proof.record("place.wisp.settings/zzz", &cid).is_err());
        assert!(
            proof
                .record(PATH, &fixture::COMMIT.parse().unwrap())
                .is_err()
        );
    }

    #[tokio::test]
    async fn rejects_another_repo_a_wrong_key_and_tampering() {
        let (car, key) = (fixture::car(), fixture::key());
        assert!(Proof::open(&car, Forge::DID, &key).await.is_err());
        let stranger = SigningKey::from_slice(&[7; 32]).unwrap();
        let mut wrong = key.clone();
        wrong.bytes = stranger
            .verifying_key()
            .to_encoded_point(true)
            .as_bytes()
            .to_vec()
            .into();
        assert!(Proof::open(&car, fixture::DID, &wrong).await.is_err());

        let record = car.windows(9).position(|w| w == b"cleanUrls").unwrap();
        let mut tampered = car.clone();
        tampered[record] ^= 1;
        assert!(Proof::open(&tampered, fixture::DID, &key).await.is_err());
        assert!(Proof::open(&[], fixture::DID, &key).await.is_err());
        let claims_gigabytes = [0xff, 0xff, 0xff, 0xff, 0x7f];
        assert!(
            Proof::open(&claims_gigabytes, fixture::DID, &key)
                .await
                .is_err()
        );
        assert!(Proof::open(&car[..90], fixture::DID, &key).await.is_err());
    }

    #[tokio::test]
    async fn descends_into_subtrees() {
        let mut forge = Forge::new();
        let record = forge.put(&json!({"$type": "place.wisp.fs", "n": 1}));
        let right = forge.node(None, vec![entry(0, "place.wisp.fs/z", record, None)]);
        let left = forge.node(None, vec![entry(0, "place.wisp.fs/a", record, None)]);
        let tree = forge.node(
            Some(left),
            vec![
                entry(0, "place.wisp.fs/m", record, None),
                entry(14, "n", record, Some(right)),
            ],
        );
        let proof = forge.proof(tree).await.unwrap();
        for rkey in ["a", "m", "n", "z"] {
            let path = format!("place.wisp.fs/{rkey}");
            assert_eq!(proof.record(&path, &record).unwrap()["n"], 1, "{path}");
        }
        for rkey in ["0", "b", "mm", "x", "zz"] {
            assert!(proof.is_absent(&format!("place.wisp.fs/{rkey}")).unwrap());
        }
    }

    #[tokio::test]
    async fn a_missing_node_is_not_an_absent_record() {
        let mut forge = Forge::new();
        let record = forge.put(&json!({"a": 1}));
        let missing = fixture::RECORD_CID.parse().unwrap();
        let tree = forge.node(
            Some(missing),
            vec![entry(0, "place.wisp.fs/m", record, None)],
        );
        let proof = forge.proof(tree).await.unwrap();
        assert!(proof.is_absent("place.wisp.fs/a").is_err());
        assert!(proof.is_absent("place.wisp.fs/n").unwrap());
    }

    #[tokio::test]
    async fn survives_hostile_trees() {
        let mut forge = Forge::new();
        let record = forge.put(&json!({"a": 1}));
        let tree = forge.node(None, vec![entry(200, "x", record, None)]);
        let proof = forge.proof(tree).await.unwrap();
        assert!(proof.is_absent("place.wisp.fs/a").is_err());

        // A chain as long as a commit's size limit allows.
        let mut forge = Forge::new();
        let mut tree = forge.node(None, vec![]);
        for _ in 0..30_000 {
            tree = forge.node(Some(tree), vec![]);
        }
        let proof = forge.proof(tree).await.unwrap();
        assert!(proof.is_absent("place.wisp.fs/a").unwrap());

        // Records nested deeper than any stack.
        let mut nested = vec![0x81; 500_000];
        nested.push(0x01);
        let mut block = b"\xa1\x61a".to_vec();
        block.extend(nested);
        let mut forge = Forge::new();
        let cid = jacquard_repo::mst::util::compute_cid(&block).unwrap();
        forge.blocks.insert(cid, block.into());
        let tree = forge.node(None, vec![entry(0, "place.wisp.fs/a", cid, None)]);
        let proof = forge.proof(tree).await.unwrap();
        assert!(proof.record("place.wisp.fs/a", &cid).is_err());
    }

    #[tokio::test]
    async fn records_that_are_not_objects_are_refused() {
        let mut forge = Forge::new();
        let list = forge.put(&json!([1, 2]));
        let tree = forge.node(None, vec![entry(0, "place.wisp.fs/a", list, None)]);
        let proof = forge.proof(tree).await.unwrap();
        assert!(proof.record("place.wisp.fs/a", &list).is_err());
    }

    /// Proves up to 200 public records of a real repository and compares each
    /// with the JSON its PDS serves: `WISP_TEST_REPO=did:plc:…` and
    /// `WISP_TEST_REPO_PDS=https://…`.
    #[tokio::test]
    async fn proves_the_records_of_a_live_repo() {
        let var = |name| std::env::var(name).ok();
        let (Some(did), Some(pds)) = (var("WISP_TEST_REPO"), var("WISP_TEST_REPO_PDS")) else {
            return;
        };
        wisp_runtime::init();
        let http = reqwest::Client::new();
        let key = fixture::live_client()
            .await
            .resolve_atproto_key(&did, false)
            .await
            .unwrap();
        let get = async |query: String| {
            let response = http.get(format!("{pds}/xrpc/com.atproto.{query}"));
            let response = response.send().await.unwrap().error_for_status().unwrap();
            response.bytes().await.unwrap()
        };
        let mut proven = 0;
        for collection in ["place.wisp.fs", "place.wisp.settings"] {
            let list = format!("repo.listRecords?repo={did}&collection={collection}&limit=100");
            let list: Value = serde_json::from_slice(&get(list).await).unwrap();
            for listed in list["records"].as_array().unwrap() {
                let rkey = listed["uri"].as_str().unwrap().rsplit('/').next().unwrap();
                let car = format!("sync.getRecord?did={did}&collection={collection}&rkey={rkey}");
                let proof = Proof::open(&get(car).await, &did, &key).await.unwrap();
                let cid = listed["cid"].as_str().unwrap().parse().unwrap();
                let record = proof.record(&format!("{collection}/{rkey}"), &cid).unwrap();
                assert_eq!(record, listed["value"], "{rkey}");
                proven += 1;
            }
        }
        println!("{proven} genuine records proven");
        assert!(proven > 0);
    }
}

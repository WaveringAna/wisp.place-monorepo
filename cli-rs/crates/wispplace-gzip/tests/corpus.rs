//! The crate against the shared corpus: see `fixtures/generate.ts`.
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs, path::PathBuf};

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn every_corpus_file_gzips_to_the_pinned_bytes() {
    let expected: serde_json::Value =
        serde_json::from_slice(&fs::read(fixtures().join("corpus.json")).unwrap()).unwrap();
    let expected = expected.as_array().unwrap();
    assert!(!expected.is_empty());

    for entry in expected {
        let file = entry["file"].as_str().unwrap();
        let bytes = fs::read(fixtures().join("corpus").join(file)).unwrap();
        assert_eq!(
            bytes.len() as u64,
            entry["size"].as_u64().unwrap(),
            "{file}: the corpus file changed"
        );

        let gzipped = wispplace_gzip::gzip(&bytes).unwrap();
        assert_eq!(gzipped[9], wispplace_gzip::OS_BYTE, "{file}");
        assert_eq!(
            gzipped.len() as u64,
            entry["gzipSize"].as_u64().unwrap(),
            "{file}"
        );
        assert_eq!(
            hex(&Sha256::digest(&gzipped)),
            entry["gzipSha256"].as_str().unwrap(),
            "{file}"
        );
    }
}

/// A file added to the corpus without regenerating the hashes would otherwise go untested.
#[test]
fn the_pinned_list_covers_the_whole_corpus() {
    let listed: serde_json::Value =
        serde_json::from_slice(&fs::read(fixtures().join("corpus.json")).unwrap()).unwrap();
    let listed: BTreeSet<String> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["file"].as_str().unwrap().to_owned())
        .collect();
    let present: BTreeSet<String> = fs::read_dir(fixtures().join("corpus"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(listed, present);
}

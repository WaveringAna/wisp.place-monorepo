use super::*;
use crate::{
    res::Aborted,
    test_server::{Body, DID, Reply, Server},
};
use wispplace_core::blob::compute_cid;

fn source(pds: &str, content: &[u8]) -> BlobSource {
    BlobSource {
        pds: pds.into(),
        record_cid: "record".into(),
        path: "index.html".into(),
        blob_cid: compute_cid(content),
        owner_did: DID.into(),
        expected_size: content.len() as i64,
    }
}

fn integrity(error: BlobError) -> BlobIntegrityError {
    match error {
        BlobError::Integrity(error) => error,
        BlobError::Fetch(error) => panic!("{error:?}"),
    }
}

#[tokio::test]
async fn returns_exactly_the_named_bytes() {
    for content in [vec![], b"hello".to_vec(), vec![7; 300 * 1024]] {
        for chunked in [false, true] {
            let body = content.clone();
            let server = Server::start(move |_| {
                Reply::with_body(
                    200,
                    match chunked {
                        true => Body::Chunked(body.clone()),
                        false => Body::Sized(body.clone()),
                    },
                )
                // Never decoded, whatever the server claims.
                .header("Content-Encoding", "gzip")
            })
            .await;
            let source = source(&server.origin, &content);
            let res = Resources::new(None, Some(content.len() as u64), None);
            let blob = server.at().blob(&source, Some(&res)).await.unwrap();
            assert_eq!(blob, content);
            assert_eq!(res.consumed(), content.len() as u64);
            let head = server.requests.lock().unwrap()[0].to_lowercase();
            assert!(head.starts_with("get /xrpc/com.atproto.sync.getblob?"));
            assert!(head.contains(&format!("cid={}", source.blob_cid)));
            assert!(head.contains("accept-encoding: identity"));
        }
    }
}

#[tokio::test]
async fn reports_the_real_size_of_a_mismatch() {
    let server = Server::start(|_| Reply::with_body(200, Body::Chunked(vec![1; 50_000]))).await;
    for expected_size in [49_999, 50_001, 0, -1] {
        let source = BlobSource {
            expected_size,
            ..source(&server.origin, &[1; 50_000])
        };
        let error = integrity(server.at().blob(&source, None).await.unwrap_err());
        assert_eq!(error.code, BlobIntegrityCode::SizeMismatch);
        assert_eq!(error.details.expected_size, expected_size);
        assert_eq!(error.details.actual_size, Some(50_000));
    }
}

#[tokio::test]
async fn missing_blobs_differ_from_failing_servers() {
    for (status, missing) in [(404, true), (410, true), (400, false), (503, false)] {
        let server = Server::start(move |_| Reply::new(status, "no")).await;
        let source = source(&server.origin, b"hello");
        match server.at().blob(&source, None).await.unwrap_err() {
            BlobError::Integrity(error) => {
                assert!(missing);
                assert_eq!(error.code, BlobIntegrityCode::Missing);
                assert_eq!(error.details.status, Some(status));
                assert_eq!(error.details.actual_size, None);
            }
            BlobError::Fetch(error) => {
                assert!(!missing);
                assert_eq!(error.status(), Some(status));
            }
        }
    }
    let server = Server::start(|_| Reply::with_body(200, Body::Truncated(b"hel".to_vec()))).await;
    let source = source(&server.origin, b"hello");
    let error = server.at().blob(&source, None).await;
    assert!(matches!(
        error,
        Err(BlobError::Fetch(FetchError::Transport(_)))
    ));
}

#[tokio::test]
async fn an_exceeded_budget_stops_the_download() {
    let content = vec![1; 100_000];
    let body = content.clone();
    let server = Server::start(move |_| Reply::with_body(200, Body::Chunked(body.clone()))).await;
    let res = Resources::new(None, Some(99_999), None);
    let error = server
        .at()
        .blob(&source(&server.origin, &content), Some(&res))
        .await;
    assert!(matches!(
        error,
        Err(BlobError::Fetch(FetchError::Aborted(
            Aborted::TransferBudget { .. }
        )))
    ));
}

#[test]
fn only_accepts_raw_sha256_cids() {
    let check = |cid: &str, content: &[u8]| {
        let source = BlobSource {
            blob_cid: cid.into(),
            ..source("https://pds.example", b"hello")
        };
        verify_blob(&source, content).map_err(|error| error.code)
    };
    let cid = compute_cid(b"hello");
    assert_eq!(check(&cid, b"hello"), Ok(()));
    assert_eq!(check(&cid, b"jello"), Err(BlobIntegrityCode::CidMismatch));
    for (cid, code) in [
        ("nonsense", BlobIntegrityCode::InvalidCid),
        ("", BlobIntegrityCode::InvalidCid),
        (
            "QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWWjwfv",
            BlobIntegrityCode::UnsupportedCid,
        ),
        // dag-cbor
        (
            "bafyreie5cvv4h45feadgeuwhbcutmh6t2ceseocckahdoe6uat64zmz454",
            BlobIntegrityCode::UnsupportedCid,
        ),
    ] {
        assert_eq!(check(cid, b"hello"), Err(code), "{cid}");
    }
    // Size first, as persisted reports always had it.
    assert_eq!(check("nonsense", b""), Err(BlobIntegrityCode::SizeMismatch));
}

#[test]
fn details_are_bounded_and_carry_no_secrets() {
    let source = BlobSource {
        pds: "https://user:secret@pds.example:8443/path?token=secret".into(),
        path: format!("a\nb\u{7f}{}", "😀".repeat(2000)),
        blob_cid: "c".repeat(600),
        ..source("", b"hello")
    };
    let error = BlobIntegrityError::new(BlobIntegrityCode::CidMismatch, &source, Some(5), None);
    assert_eq!(
        error.to_string(),
        "Blob integrity failed: BLOB_CID_MISMATCH"
    );
    let details = error.details;
    assert_eq!(details.pds, "https://pds.example:8443");
    assert!(details.path.starts_with("a b 😀"));
    assert_eq!(details.path.encode_utf16().count(), 2048);
    assert_eq!(details.blob_cid.len(), 512);

    let missing = BlobIntegrityError::new(
        BlobIntegrityCode::Missing,
        &BlobSource {
            pds: "nonsense".into(),
            ..self::source("", b"hello")
        },
        None,
        Some(404),
    );
    let expected = format!(
        r#"{{"pds":"","recordCid":"record","path":"index.html","blobCid":"{}","ownerDid":"{DID}","expectedSize":5,"actualSize":null,"status":404}}"#,
        compute_cid(b"hello")
    );
    assert_eq!(serde_json::to_string(&missing.details).unwrap(), expected);
}

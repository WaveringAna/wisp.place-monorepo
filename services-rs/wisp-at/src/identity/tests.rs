use super::*;
use crate::test_server::{Body, DID, Reply, Server};
use serde_json::json;
use std::sync::{Arc, Mutex};

#[test]
fn accepts_supported_dids_and_canonical_handles() {
    for identifier in [
        DID,
        "did:web:example.com",
        "did:web:example.com:users:alice",
        "did:web:example.com%3A8443",
        "alice.example",
        "a.b",
    ] {
        assert!(is_valid_identifier(identifier), "{identifier}");
    }
    for identifier in [
        "",
        "localhost",
        "http://127.0.0.1",
        "1.2.3.4",
        "did:evil:target",
        "did:plc:abc123",
        "did:plc:abcdefghijklmnopqrstuvwxy",
        "did:plc:abcdefghijklmnopqrstuvw1",
        "did:web:",
        "did:web:1.2.3.4",
        "did:web:user%40example.com",
        "did:web:user@example.com",
        "did:web:example.com/../../admin",
        "did:web:example.com%2f.evil",
        "did:web:example.com:.",
        "did:web:example.com:..",
        "did:web:example.com:a%20b",
        "did:web:example.com::a",
        "alice..example",
        "alice.example.",
        "-alice.example",
        "Alice.example",
        "älice.example",
    ] {
        assert!(!is_valid_identifier(identifier), "{identifier}");
    }
    assert!(!is_valid_identifier(&format!(
        "did:web:{}.a",
        "a".repeat(2048)
    )));
}

#[test]
fn finds_did_web_documents() {
    let hosted = |did| hosted_web_document(did).map(String::from);
    let firehose = |did| web_document(did).map(String::from);
    for (did, url) in [
        (
            "did:web:example.com",
            "https://example.com/.well-known/did.json",
        ),
        (
            "did:web:example.com:users:alice",
            "https://example.com/users/alice/did.json",
        ),
        (
            "did:web:example.com%3A8443:users",
            "https://example.com:8443/users/did.json",
        ),
    ] {
        assert_eq!(hosted(did).as_deref(), Some(url));
        assert_eq!(firehose(did).as_deref(), Some(url));
    }
    // Only the firehose accepts escapes in the path.
    assert_eq!(hosted("did:web:example.com:a%20b"), None);
    assert_eq!(
        firehose("did:web:example.com:a%20b").as_deref(),
        Some("https://example.com/a%20b/did.json")
    );
    for did in [
        "did:web:trusted.example%40127.0.0.1",
        "did:web:trusted.example%2F%2E%2E%2Fprivate",
        "did:web:trusted.example:%2E%2E",
        "did:web:trusted.example:a%2Fb",
        "did:web:trusted.example:%zz",
        "did:web:trusted.example%3Ftarget%3D127.0.0.1",
        "did:web:trusted.example%3Aport",
        "did:web:127.0.0.1",
        "did:web:localhost",
        "did:web:",
    ] {
        assert_eq!(firehose(did), None, "{did}");
    }
}

#[test]
fn keys_have_their_own_document_rules() {
    let plc = Url::parse("https://plc.example/base/").unwrap();
    let url = |did| key_document(did, Some(&plc)).map(String::from).ok();
    let encoded = "https://plc.example/did%3Aplc%3Aabcdefghijklmnopqrstuvwx";
    assert_eq!(url(DID).as_deref(), Some(encoded));
    assert_eq!(
        url("did:web:localhost%3A3000").as_deref(),
        Some("http://localhost:3000/.well-known/did.json")
    );
    assert_eq!(url("did:web:example.com:path"), None);
    assert_eq!(url("did:web:a%2Fb"), None);
    assert_eq!(url("did:key:zabc"), None);
}

#[test]
fn hosting_checks_the_configured_directories() {
    let usable = |url: &str, local| {
        let env = Env::from([("WISP_HANDLE_RESOLVER_URL".into(), url.into())]);
        Directories::from_env(&env, local).hosted_handles.is_some()
    };
    for (url, production, development) in [
        ("https://resolver.example/xrpc", true, true),
        ("", true, true),
        ("http://127.0.0.1/xrpc", false, true),
        ("http://resolver.localhost:3000/xrpc", false, true),
        ("http://resolver.example/xrpc", false, false),
        ("https://user@resolver.example/xrpc", false, false),
        ("https://resolver.example/xrpc?x=1", false, false),
        ("https://resolver.example/a%2Fb", false, false),
        ("nonsense", false, false),
    ] {
        assert_eq!(usable(url, false), production, "{url}");
        assert_eq!(usable(url, true), development, "{url}");
    }
}

#[tokio::test]
async fn a_handle_has_to_be_claimed_by_its_did() {
    let server = Server::start(|target| {
        if let Some(handle) = target.strip_prefix("/resolve?handle=") {
            return match handle {
                "down.example" => Reply::new(502, ""),
                "odd.example" => Reply::json(200, json!({"did": "did:key:zabc"})),
                _ => Reply::json(200, json!({"did": DID})),
            };
        }
        assert_eq!(target, "/plc/did%3Aplc%3Aabcdefghijklmnopqrstuvwx");
        Reply::json(200, json!({"alsoKnownAs": [5, "at://Alice.example"]}))
    })
    .await;
    let at = server.at();
    assert_eq!(at.resolve_did("alice.example").await.as_deref(), Some(DID));
    for handle in ["bob.example", "down.example", "odd.example"] {
        assert_eq!(at.resolve_did(handle).await, None, "{handle}");
    }
    let requests = server.targets().len();
    // A DID is the answer already, and an invalid identifier has none.
    assert_eq!(at.resolve_did(DID).await.as_deref(), Some(DID));
    assert_eq!(at.resolve_did("Alice.example").await, None);
    assert_eq!(server.targets().len(), requests);
}

#[tokio::test]
async fn finds_a_usable_pds_or_none() {
    let endpoint = Arc::new(Mutex::new(json!(null)));
    let advertised = endpoint.clone();
    let server = Server::start(move |_| {
        let endpoint = advertised.lock().unwrap().clone();
        Reply::json(
            200,
            json!({"service": [
                {"id": "#other", "serviceEndpoint": "https://other.example"},
                null,
                {"id": "#atproto_pds", "serviceEndpoint": {"uri": "https://object.example"}},
                {"id": "#atproto_pds", "serviceEndpoint": endpoint},
            ]}),
        )
    })
    .await;
    let at = server.at();
    let pds = async |url: &str| {
        *endpoint.lock().unwrap() = json!(url);
        at.pds(DID, None).await.unwrap().map(|pds| pds.endpoint)
    };
    for (url, expected) in [
        ("https://pds.example/", Some("https://pds.example")),
        ("https://pds.example/base", Some("https://pds.example/base")),
        ("http://localhost:3300", Some("http://localhost:3300")),
        ("https://user:password@pds.example", None),
        ("http://pds.example", None),
        ("https://10.0.0.1", None),
        ("ftp://pds.example", None),
        ("nonsense", None),
    ] {
        assert_eq!(pds(url).await.as_deref(), expected, "{url}");
    }
    let requests = server.targets().len();
    for did in ["did:key:zabc", "did:plc:short", "alice.example"] {
        assert_eq!(at.pds(did, None).await, Ok(None));
    }
    assert_eq!(server.targets().len(), requests);
}

#[tokio::test]
async fn an_aborted_lookup_is_not_an_unknown_pds() {
    let server = Server::start(|_| Reply::json(200, json!({}))).await;
    let at = server.at();
    let res = Resources::new(None, Some(1), None);
    assert!(matches!(
        at.pds(DID, Some(&res)).await,
        Err(Aborted::TransferBudget { .. })
    ));
}

#[tokio::test]
async fn reads_rotates_and_refuses_signing_keys() {
    let point = |tag: u8| [vec![2], vec![tag; 32]].concat();
    let base58 = |bytes: Vec<u8>| multibase::encode(multibase::Base::Base58Btc, bytes);
    let document = |id: &str, kind: &str, key: String| {
        json!({"id": id, "verificationMethod": [
            {"id": "#other", "type": "Multikey", "publicKeyMultibase": "zzz"},
            {"id": format!("{id}#atproto"), "type": kind, "publicKeyMultibase": key},
        ]})
    };
    let multikey = |tag| base58([vec![0xe7, 0x01], point(tag)].concat());
    let current = Arc::new(Mutex::new(document(DID, "Multikey", multikey(1))));
    let served = current.clone();
    let server = Server::start(move |_| Reply::json(200, served.lock().unwrap().clone())).await;
    let at = server.at();
    let key = async |refresh| at.resolve_atproto_key(DID, refresh).await;

    let first = key(false).await.unwrap();
    assert_eq!(first.codec, KeyCodec::Secp256k1);
    assert_eq!(first.bytes, point(1));
    *current.lock().unwrap() = document(DID, "Multikey", multikey(2));
    assert_eq!(key(false).await.unwrap().bytes, point(1));
    assert_eq!(server.targets().len(), 1);
    assert_eq!(key(true).await.unwrap().bytes, point(2));
    assert_eq!(key(false).await.unwrap().bytes, point(2));
    assert_eq!(server.targets().len(), 2);

    for (kind, codec) in [
        ("EcdsaSecp256k1VerificationKey2019", KeyCodec::Secp256k1),
        ("EcdsaSecp256r1VerificationKey2019", KeyCodec::P256),
    ] {
        *current.lock().unwrap() = document(DID, kind, base58(point(3)));
        let key = key(true).await.unwrap();
        assert_eq!((key.codec, key.bytes.to_vec()), (codec, point(3)));
    }

    for bad in [
        document("did:plc:zzzzzzzzzzzzzzzzzzzzzzzz", "Multikey", multikey(1)),
        document(DID, "Ed25519VerificationKey2020", multikey(1)),
        document(DID, "Multikey", "zzz".into()),
        json!({"id": DID}),
        json!([]),
    ] {
        *current.lock().unwrap() = bad.clone();
        assert!(key(true).await.is_err(), "{bad}");
        // A refused refresh does not leave the old key behind.
        assert!(key(false).await.is_err(), "{bad}");
    }
}

/// Whether resolving the key of a DID failed for good.
async fn is_absent(at: &At, did: &str) -> bool {
    let error = at.resolve_atproto_key(did, false).await.unwrap_err();
    error.is::<NoSigningKey>()
}

#[tokio::test]
async fn only_the_plc_directory_itself_denies_a_key() {
    let denial = |reason: &str, did: &str| json!({"message": format!("{reason}: {did}")});
    let unknown = denial("DID not registered", DID);
    let tombstoned = denial("DID not available", DID);
    let other = denial("DID not registered", "did:plc:zzzzzzzzzzzzzzzzzzzzzzzz");
    let sized = |body: &Value| Body::Sized(body.to_string().into());
    let method =
        |id: &str| json!({"id": DID, "verificationMethod": [{"id": id, "type": "Multikey"}]});
    for (status, body, absent) in [
        (404, sized(&unknown), true),
        (404, sized(&tombstoned), true),
        (410, sized(&tombstoned), true),
        (200, sized(&json!({"id": DID})), true),
        (200, sized(&method("#other")), true),
        // Somebody else's 404, or not all of it.
        (404, sized(&other), false),
        (404, sized(&json!({"message": "Not Found"})), false),
        (404, sized(&json!([])), false),
        (404, Body::Sized("<h1>404</h1>".into()), false),
        (404, Body::Sized(vec![]), false),
        (404, Body::Truncated(unknown.to_string().into()), false),
        (404, Body::Stalled(unknown.to_string().into()), false),
        // The words do not count with another status.
        (200, sized(&unknown), false),
        (400, sized(&unknown), false),
        (403, sized(&unknown), false),
        (429, sized(&unknown), false),
        (500, sized(&unknown), false),
        (503, sized(&unknown), false),
        // A document that is wrong rather than without a key.
        (
            200,
            sized(&json!({"id": "did:plc:zzzzzzzzzzzzzzzzzzzzzzzz"})),
            false,
        ),
        (
            200,
            sized(&json!({"id": DID, "verificationMethod": null})),
            false,
        ),
        (200, sized(&method("#atproto")), false),
        (200, Body::Sized("{".into()), false),
    ] {
        let case = match &body {
            Body::Sized(body) => format!("{status} {}", String::from_utf8_lossy(body)),
            _ => format!("{status}, incomplete"),
        };
        let reply = Mutex::new(Some(Reply::with_body(status, body)));
        let server = Server::start(move |_| reply.lock().unwrap().take().unwrap()).await;
        assert_eq!(is_absent(&server.at(), DID).await, absent, "{case}");
    }
}

#[tokio::test]
async fn a_did_web_host_denies_its_own_key() {
    let status = Arc::new(Mutex::new(404));
    let current = status.clone();
    let server = Server::start(move |target| {
        assert_eq!(target, "/.well-known/did.json");
        match *current.lock().unwrap() {
            302 => Reply::redirect("/missing"),
            status => Reply::new(status, ""),
        }
    })
    .await;
    let at = server.at();
    let did = format!("did:web:localhost%3A{}", server.port);
    for (answer, absent) in [
        (404, true),
        (410, true),
        (302, false),
        (403, false),
        (429, false),
        (502, false),
    ] {
        *status.lock().unwrap() = answer;
        assert_eq!(is_absent(&at, &did).await, absent, "{answer}");
    }
    // Nobody was asked, or nobody answered.
    for did in [
        "did:web:localhost%3A1",
        "did:web:a.example:path",
        "did:key:zabc",
    ] {
        assert!(!is_absent(&at, did).await, "{did}");
    }
}

#[tokio::test]
async fn a_denied_key_is_forgotten_and_can_come_back() {
    let key = multibase::encode(
        multibase::Base::Base58Btc,
        [vec![0xe7, 0x01, 2], vec![1; 32]].concat(),
    );
    let document = json!({"id": DID, "verificationMethod": [
        {"id": "#atproto", "type": "Multikey", "publicKeyMultibase": key},
    ]});
    let registered = Arc::new(Mutex::new(true));
    let current = registered.clone();
    let server = Server::start(move |_| {
        if *current.lock().unwrap() {
            return Reply::json(200, document.clone());
        }
        Reply::json(
            404,
            json!({"message": format!("DID not registered: {DID}")}),
        )
    })
    .await;
    let at = server.at();
    at.resolve_atproto_key(DID, false).await.unwrap();
    *registered.lock().unwrap() = false;
    let error = at.resolve_atproto_key(DID, true).await.unwrap_err();
    assert!(error.context("while verifying").is::<NoSigningKey>());
    assert!(is_absent(&at, DID).await);
    *registered.lock().unwrap() = true;
    at.resolve_atproto_key(DID, false).await.unwrap();
}

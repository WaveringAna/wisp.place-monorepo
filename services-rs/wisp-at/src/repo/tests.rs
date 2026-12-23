use super::*;
use crate::test_server::{DID, Reply, Server};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const CID: &str = "bafkreie56uer6qjm7mqckb52xtd3mecy77t5axnumzdcnhjzpcwiin6zue";

fn site() -> Value {
    json!({
        "$type": "place.wisp.fs", "site": "blog", "createdAt": "2026-01-01T00:00:00.000Z",
        "fileCount": 1.0,
        "root": {"type": "directory", "entries": [{"name": "index.html", "node": {
            "type": "file",
            "blob": {"$type": "blob", "ref": {"$link": CID}, "mimeType": "text/html", "size": 3}
        }}]}
    })
}

fn found(value: Value) -> Reply {
    Reply::json(
        200,
        json!({"uri": "at://x", "cid": "bafyrei-record", "value": value}),
    )
}

fn refused(status: u16, error: &str) -> Reply {
    Reply::json(status, json!({"error": error, "message": "no"}))
}

/// Serves a DID document naming itself as PDS, and `respond` for the rest.
async fn pds(respond: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Server {
    Server::start(move |target| match target.strip_prefix("/pds/") {
        Some(request) => respond(request),
        None => Reply::redirect("/pds/did.json"),
    })
    .await
}

/// The document needs the server's own port, so it is built from the request.
async fn account(respond: impl Fn(&str) -> Reply + Send + Sync + 'static) -> (Server, At) {
    let port = Arc::new(AtomicUsize::new(0));
    let bound = port.clone();
    let server = pds(move |request| {
        if request != "did.json" {
            return respond(request);
        }
        let endpoint = format!("http://127.0.0.1:{}/pds", bound.load(Ordering::SeqCst));
        let service = json!({"id": "#atproto_pds", "serviceEndpoint": endpoint});
        Reply::json(200, json!({"service": [service]}))
    })
    .await;
    port.store(server.port.into(), Ordering::SeqCst);
    let at = server.at();
    (server, at)
}

/// Runs `check` against an account whose PDS always gives the same answer.
async fn answering<T>(
    reply: impl Fn() -> Reply + Send + Sync + 'static,
    check: impl AsyncFnOnce(&At) -> T,
) -> T {
    let (_server, at) = account(move |_| reply()).await;
    check(&at).await
}

#[tokio::test]
async fn reads_a_site_record() {
    let (server, at) = account(|_| found(site())).await;
    let lookup = at.site_record(DID, "blog", None).await.unwrap();
    let Lookup::Present { record, cid, pds } = lookup else {
        panic!("{lookup:?}");
    };
    assert_eq!(cid, "bafyrei-record");
    assert_eq!(pds.endpoint, format!("{}/pds", server.origin));
    assert_eq!((record.site.as_str(), record.file_count), ("blog", Some(1)));
    assert_eq!(record.created_at, "2026-01-01T00:00:00.000Z");
    let node = &record.root["entries"][0]["node"];
    assert_eq!(node["$type"], "place.wisp.fs#file");
    let target = server.targets().pop().unwrap();
    let (path, query) = target.split_once('?').unwrap();
    assert_eq!(path, "/pds/xrpc/com.atproto.repo.getRecord");
    let mut query: Vec<_> = url::form_urlencoded::parse(query.as_bytes()).collect();
    query.sort();
    let expected = [
        ("collection", FS_COLLECTION),
        ("repo", DID),
        ("rkey", "blog"),
    ];
    assert_eq!(query, expected.map(|(k, v)| (k.into(), v.into())));
}

#[tokio::test]
async fn tells_absence_from_failure() {
    type Case = (fn() -> Reply, Result<bool, &'static str>);
    let cases: [Case; 13] = [
        (|| refused(400, "RecordNotFound"), Ok(true)),
        (|| refused(404, "RecordNotFound"), Ok(true)),
        (|| Reply::new(404, "gone"), Ok(false)),
        (|| refused(404, "Other"), Ok(false)),
        (|| refused(400, "RepoDeactivated"), Err("FETCH_FAILED")),
        (|| Reply::new(400, "<html>"), Err("FETCH_FAILED")),
        (|| Reply::new(500, "oops"), Err("FETCH_FAILED")),
        (|| Reply::new(200, "<html>"), Err("FETCH_FAILED")),
        (|| Reply::json(200, json!([])), Err("FETCH_FAILED")),
        (|| found(json!({"site": 1})), Err("INVALID_RECORD")),
        (
            || Reply::json(200, json!({"value": site()})),
            Err("MISSING_CID"),
        ),
        (
            || Reply::json(200, json!({"value": site(), "cid": ""})),
            Err("MISSING_CID"),
        ),
        (
            || Reply::json(200, json!({"value": site(), "cid": "x".repeat(257)})),
            Err("MISSING_CID"),
        ),
    ];
    for (index, (reply, expected)) in cases.into_iter().enumerate() {
        let lookup = answering(reply, async |at| at.site_record(DID, "blog", None).await).await;
        let outcome = match &lookup {
            Ok(Lookup::Absent { confirmed }) => Ok(*confirmed),
            Ok(Lookup::Present { .. }) => panic!("case {index}"),
            Err(error) => Err(error.code()),
        };
        assert_eq!(outcome, expected, "case {index}: {lookup:?}");
    }
}

#[tokio::test]
async fn an_unresolved_pds_is_neither() {
    let server = Server::start(|_| Reply::new(404, "")).await;
    let error = server.at().site_record(DID, "blog", None).await;
    assert_eq!(error.unwrap_err().code(), "PDS_UNRESOLVED");
}

#[tokio::test]
async fn a_record_may_be_large_but_not_too_large() {
    let padded = |padding: usize| {
        let mut record = site();
        record["padding"] = "x".repeat(padding).into();
        move || found(record.clone())
    };
    let read = async |at: &At| at.site_record(DID, "blog", None).await;
    let large = answering(padded(900 * 1024), read).await;
    assert!(matches!(large, Ok(Lookup::Present { .. })));
    let error = answering(padded(MAX_RECORD_RESPONSE_SIZE), read).await;
    assert!(matches!(
        error,
        Err(LookupError::Fetch(FetchError::TooLarge { .. }))
    ));
}

#[tokio::test]
async fn the_budget_covers_document_and_record() {
    let (_server, at) = account(|_| found(site())).await;
    let res = Resources::new(None, Some(300), None);
    let error = at.site_record(DID, "blog", Some(&res)).await.unwrap_err();
    assert_eq!(error.code(), "FETCH_FAILED");
    assert!(matches!(
        error,
        LookupError::Fetch(FetchError::Aborted(Aborted::TransferBudget { .. }))
    ));
}

#[tokio::test]
async fn settings_keep_what_is_missing_missing() {
    let settings = json!({
        "$type": "place.wisp.settings", "cleanUrls": false, "spaMode": "index.html",
        "headers": [{"$type": "x", "name": "X-A", "value": "b", "note": 1.5}], "unknown": 1.5
    });
    let (server, at) = account(move |_| found(settings.clone())).await;
    let pds = at.pds(DID, None).await.unwrap().unwrap();
    let before = server.targets().len();
    let lookup = at.settings_record(DID, "blog", Some(&pds), None).await;
    let Ok(Lookup::Present { record, .. }) = lookup else {
        panic!("{lookup:?}");
    };
    // A known PDS is not looked up again.
    assert_eq!(server.targets().len(), before + 1);
    let expected = Settings {
        clean_urls: Some(false),
        spa_mode: Some("index.html".into()),
        headers: Some(vec![CustomHeader {
            name: "X-A".into(),
            value: "b".into(),
            path: None,
            extra: Map::from_iter([("$type".into(), json!("x")), ("note".into(), json!(1.5))]),
        }]),
        ..Settings::default()
    };
    assert_eq!(record, expected);
}

#[tokio::test]
async fn subfs_records_come_back_raw() {
    let subject = parse_subfs_subject(&format!("at://{DID}/place.wisp.subfs/abc")).unwrap();
    let read = async |at: &At| {
        let pds = at.pds(DID, None).await.unwrap().unwrap();
        at.subfs_record(&pds, &subject, None).await
    };
    let raw = answering(|| found(json!({"anything": 1})), read).await;
    assert_eq!(raw.unwrap(), Some(json!({"anything": 1})));
    let none = answering(|| Reply::json(200, json!({})), read).await;
    assert_eq!(none.unwrap(), None);
    let missing = answering(|| refused(400, "RecordNotFound"), read).await;
    assert_eq!(missing.unwrap_err().status(), Some(400));
}

#[tokio::test]
async fn the_edge_only_trusts_final_answers() {
    type Case = (fn() -> Reply, SiteState);
    let cases: [Case; 13] = [
        (|| found(site()), SiteState::Present),
        (|| refused(400, "RecordNotFound"), SiteState::Absent),
        (|| refused(400, "RepoTakendown"), SiteState::Absent),
        (|| Reply::new(404, "gone"), SiteState::Absent),
        (|| found(json!({"site": 1})), SiteState::Absent),
        (
            || Reply::json(200, json!({"value": site()})),
            SiteState::Absent,
        ),
        (|| Reply::json(200, json!([])), SiteState::Absent),
        (|| Reply::json(200, json!(null)), SiteState::Absent),
        (|| Reply::new(500, "oops"), SiteState::Unknown),
        (|| Reply::new(429, "slow down"), SiteState::Unknown),
        (|| Reply::new(408, ""), SiteState::Unknown),
        (|| Reply::new(425, ""), SiteState::Unknown),
        (|| Reply::new(200, "<html>"), SiteState::Unknown),
    ];
    for (index, (reply, expected)) in cases.into_iter().enumerate() {
        let state = answering(reply, async |at| at.lookup_site(DID, "blog").await).await;
        assert_eq!(state, expected, "case {index}");
    }
    for (status, expected) in [
        (404, SiteState::Absent),
        (410, SiteState::Absent),
        (500, SiteState::Unknown),
        (200, SiteState::Unknown),
    ] {
        let server = Server::start(move |_| Reply::new(status, "{}")).await;
        let at = server.at();
        assert_eq!(at.lookup_site(DID, "blog").await, expected, "PLC {status}");
        assert_eq!(server.targets().len(), 1);
    }
}

#[tokio::test]
async fn a_repo_is_only_gone_when_its_pds_says_so() {
    type Case = (fn() -> Reply, Result<&'static str, &'static str>);
    let cases: [Case; 11] = [
        (|| Reply::json(200, json!({"value": {}})), Ok("present")),
        (|| refused(400, "RecordNotFound"), Ok("record")),
        (|| refused(400, "RepoNotFound"), Ok("repo")),
        (
            || {
                let message = "Could not find repo: did:plc:x";
                Reply::json(400, json!({"error": "InvalidRequest", "message": message}))
            },
            Ok("repo"),
        ),
        (|| refused(400, "InvalidRequest"), Err("HTTP_400")),
        (|| refused(400, "RepoDeactivated"), Err("RepoDeactivated")),
        (|| refused(400, "RepoTakendown"), Err("RepoTakendown")),
        (|| refused(400, "RepoSuspended"), Err("RepoSuspended")),
        (|| Reply::new(400, "<html>"), Err("HTTP_400")),
        (|| refused(404, "RepoNotFound"), Err("HTTP_404")),
        (|| refused(502, "RepoNotFound"), Err("HTTP_502")),
    ];
    for (index, (reply, expected)) in cases.into_iter().enumerate() {
        let probe = answering(reply, async |at| at.probe_repo(DID, "blog", None).await).await;
        let outcome = match &probe {
            RepoProbe::Present => Ok("present"),
            RepoProbe::RecordAbsent { pds } if pds.ends_with("/pds") => Ok("record"),
            RepoProbe::RepoAbsent { pds } if pds.ends_with("/pds") => Ok("repo"),
            RepoProbe::Unavailable { reason } => Err(reason.as_str()),
            _ => panic!("case {index}: {probe:?}"),
        };
        assert_eq!(outcome, expected, "case {index}");
    }
    for (status, expected) in [
        (410, RepoProbe::DidTombstoned),
        (404, RepoProbe::unavailable("PDS_UNRESOLVED")),
    ] {
        let server = Server::start(move |_| Reply::new(status, "")).await;
        assert_eq!(server.at().probe_repo(DID, "blog", None).await, expected);
    }
    let (_server, at) = account(|_| Reply::new(200, "x".repeat(100))).await;
    let res = Resources::new(None, Some(1), None);
    assert_eq!(
        at.probe_repo(DID, "blog", Some(&res)).await,
        RepoProbe::unavailable("FETCH_FAILED")
    );
}

fn row(rkey: &str) -> Value {
    json!({"uri": format!("at://{DID}/place.wisp.fs/{rkey}"), "cid": CID, "value": site()})
}

/// Lists from a PDS whose pages depend on the cursor in the request.
async fn list(
    page: impl Fn(Option<&str>) -> Value + Send + Sync + 'static,
) -> (Result<Vec<Listed>, ListError>, usize) {
    let (server, at) = account(move |request| {
        assert!(request.contains("collection=place.wisp.fs") && request.contains("limit=100"));
        let cursor = request.split('&').find_map(|p| p.strip_prefix("cursor="));
        Reply::json(200, page(cursor))
    })
    .await;
    let sites = at.list_sites(DID, None).await;
    let pages = server
        .targets()
        .iter()
        .filter(|t| t.contains("xrpc"))
        .count();
    (sites, pages)
}

#[tokio::test]
async fn lists_every_page() {
    let (sites, pages) = list(|cursor| match cursor {
        None => json!({"records": [row("a"), row("b")], "cursor": "next"}),
        Some("next") => json!({"records": [row("c")]}),
        Some(other) => panic!("{other}"),
    })
    .await;
    let keys: Vec<_> = sites.unwrap().into_iter().map(|site| site.rkey).collect();
    assert_eq!((keys, pages), (vec!["a".into(), "b".into(), "c".into()], 2));
}

#[tokio::test]
async fn a_listing_is_complete_or_refused() {
    type Page = Box<dyn Fn(Option<&str>) -> Value + Send + Sync>;
    let changed = |key: &'static str, value: Value| -> Page {
        Box::new(move |_| {
            let mut row = row("a");
            row[key] = value.clone();
            json!({"records": [row]})
        })
    };
    let cases: Vec<(&str, usize, Page)> = vec![
        ("MALFORMED_PAGE", 1, Box::new(|_| json!([]))),
        ("MALFORMED_PAGE", 1, Box::new(|_| json!({"records": {}}))),
        (
            "MALFORMED_PAGE",
            1,
            Box::new(|_| json!({"records": [], "cursor": null})),
        ),
        (
            "MALFORMED_PAGE",
            1,
            Box::new(|_| json!({"records": vec![row("a"); 101]})),
        ),
        (
            "CURSOR_LIMIT",
            1,
            Box::new(|_| json!({"records": [], "cursor": ""})),
        ),
        (
            "CURSOR_LIMIT",
            1,
            Box::new(|_| json!({"records": [], "cursor": "x".repeat(4097)})),
        ),
        (
            "REPEATED_CURSOR",
            2,
            Box::new(|_| json!({"records": [], "cursor": "same"})),
        ),
        (
            "PAGE_LIMIT",
            20,
            Box::new(
                |cursor| json!({"records": [], "cursor": format!("{}x", cursor.unwrap_or(""))}),
            ),
        ),
        (
            "LOGICAL_SIZE_LIMIT",
            11,
            Box::new(|cursor| {
                let cursor = format!("{}x", cursor.unwrap_or(""));
                json!({"records": [], "cursor": cursor, "padding": "x".repeat(1_000_000)})
            }),
        ),
        ("INVALID_RECORD", 1, Box::new(|_| json!({"records": [5]}))),
        ("INVALID_RECORD", 1, changed("cid", json!("a b"))),
        ("INVALID_RECORD", 1, changed("cid", json!("x".repeat(513)))),
        ("INVALID_RECORD", 1, changed("value", json!({}))),
        (
            "INVALID_URI",
            1,
            changed("uri", json!("at://did:plc:other/place.wisp.fs/a")),
        ),
        (
            "INVALID_URI",
            1,
            changed("uri", json!(format!("at://{DID}/place.wisp.settings/a"))),
        ),
        (
            "INVALID_URI",
            1,
            changed("uri", json!(format!("at://{DID}/place.wisp.fs/.."))),
        ),
        (
            "INVALID_URI",
            1,
            changed("uri", json!(format!("at://{DID}/place.wisp.fs/a/b"))),
        ),
    ];
    for (index, (code, expected_pages, page)) in cases.into_iter().enumerate() {
        let (sites, pages) = list(page).await;
        let error = sites.unwrap_err();
        assert_eq!(
            (error.code(), pages),
            (code, expected_pages),
            "case {index}"
        );
    }
}

#[tokio::test]
async fn a_failing_page_fails_the_listing() {
    let (_server, at) = account(|request| {
        if request.contains("cursor=") {
            Reply::new(503, "")
        } else {
            Reply::json(200, json!({"records": [row("a")], "cursor": "next"}))
        }
    })
    .await;
    let error = at.list_sites(DID, None).await.unwrap_err();
    assert!(matches!(&error, ListError::Fetch(error) if error.status() == Some(503)));
    let error = at.list_sites("alice.example", None).await.unwrap_err();
    assert_eq!(error.code(), "INVALID_DID");
}

use super::*;
use crate::database::Authorized;
use crate::manifest::StoredFile;
use futures_util::future::join_all;
use http::HeaderMap;
use http_body_util::BodyExt;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use url::Url;

const SITE_ID: &str = "bright-brook-fox-1234";

/// How the stand-in database and store behave, and what they were asked.
#[derive(Default)]
struct World {
    site: Mutex<Option<(String, Vec<StoredFile>)>>,
    handoff: Mutex<Option<HandoffGrant>>,
    share: Mutex<Option<ShareGrant>>,
    object: Mutex<Option<&'static str>>,
    database_down: AtomicBool,
    touch_fails: AtomicBool,
    store_down: AtomicBool,
    calls: Mutex<Vec<String>>,
}

#[derive(Clone, Default)]
struct Fake(Arc<World>);

impl Fake {
    fn call(&self, call: String) -> sqlx::Result<()> {
        self.0.calls.lock().unwrap().push(call);
        if self.0.database_down.load(Ordering::SeqCst) {
            return Err(sqlx::Error::Protocol("secret connection details".into()));
        }
        Ok(())
    }

    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.0.calls.lock().unwrap())
    }

    fn with_files(self, paths: &[&str]) -> Self {
        let files = paths.iter().map(|path| file(path, Some("text/plain")));
        *self.0.site.lock().unwrap() = Some(("v1".into(), files.collect()));
        *self.0.object.lock().unwrap() = Some("hello");
        self
    }
}

fn file(path: &str, mime_type: Option<&str>) -> StoredFile {
    StoredFile {
        path: path.into(),
        mime_type: mime_type.map(Into::into),
    }
}

impl Repository for Fake {
    async fn authorize(
        &self,
        site_id: &str,
        session_hash: &str,
        known_version: Option<&str>,
    ) -> sqlx::Result<Option<Authorized>> {
        let known = known_version.unwrap_or("-");
        self.call(format!("authorize {site_id} {session_hash} {known}"))?;
        let site = self.0.site.lock().unwrap().clone();
        Ok(site.map(|(version, files)| Authorized {
            files: (known_version != Some(&version)).then_some(files),
            version,
        }))
    }

    async fn exchange_handoff(
        &self,
        site_id: &str,
        handoff_hash: &str,
        _: &NewSession,
    ) -> sqlx::Result<Option<HandoffGrant>> {
        self.call(format!("handoff {site_id} {handoff_hash}"))?;
        Ok(self.0.handoff.lock().unwrap().take())
    }

    async fn exchange_share(
        &self,
        site_id: &str,
        token_hash: &str,
        _: &NewSession,
    ) -> sqlx::Result<Option<ShareGrant>> {
        self.call(format!("share {site_id} {token_hash}"))?;
        Ok(self.0.share.lock().unwrap().take())
    }

    async fn touch_share(&self, share_id: &str) -> sqlx::Result<()> {
        // Late enough that only a caller who waits for it sees it.
        tokio::time::sleep(Duration::from_millis(20)).await;
        self.call(format!("touch {share_id}"))?;
        if self.0.touch_fails.load(Ordering::SeqCst) {
            return Err(sqlx::Error::PoolTimedOut);
        }
        Ok(())
    }

    async fn close(&self) {
        self.call("close".into()).unwrap();
    }
}

impl Files for Fake {
    async fn open(&self, key: &str) -> anyhow::Result<Option<(Body, u64)>> {
        self.0.calls.lock().unwrap().push(format!("open {key}"));
        if self.0.store_down.load(Ordering::SeqCst) {
            anyhow::bail!("secret bucket name");
        }
        let object = *self.0.object.lock().unwrap();
        Ok(object.map(|text| (Body::from(text), text.len() as u64)))
    }
}

fn serving(fake: &Fake) -> Serving<Fake, Fake> {
    Serving::new(&Env::new(), fake.clone(), fake.clone())
}

struct Answer {
    status: u16,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|value| value.to_str().unwrap())
    }

    #[track_caller]
    fn assert_private(&self) {
        assert_eq!(
            self.header("cache-control"),
            Some("no-store, no-cache, must-revalidate, private")
        );
        assert_eq!(self.header("pragma"), Some("no-cache"));
        assert_eq!(
            self.header("x-robots-tag"),
            Some("noindex, nofollow, noarchive, nosnippet")
        );
    }

    #[track_caller]
    fn assert_not_found(&self) {
        self.assert_private();
        assert_eq!((self.status, self.body.as_str()), (404, "Not found"));
        assert_eq!(
            self.header("content-type"),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(self.header("referrer-policy"), Some("no-referrer"));
        assert_eq!(self.header("set-cookie"), None);
    }

    #[track_caller]
    fn assert_anonymous(&self) {
        self.assert_private();
        assert_eq!(self.status, 200);
        assert!(self.body.contains("this address needs a share link"));
        assert_eq!(self.header("referrer-policy"), Some("no-referrer"));
    }
}

async fn send(
    serving: &Serving<Fake, Fake>,
    site_id: &str,
    path: &str,
    target: &str,
    cookie: Option<&str>,
) -> Answer {
    let url = Url::parse(&format!("https://{SITE_ID}.priv.wisp.place{target}")).unwrap();
    let mut headers = HeaderMap::new();
    if let Some(cookie) = cookie {
        headers.insert("cookie", cookie.parse().unwrap());
    }
    let response = serving
        .serve(PrivateRequest {
            site_id,
            path,
            url: &url,
            headers: &headers,
        })
        .await;
    let (parts, body) = response.into_parts();
    Answer {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body: String::from_utf8(body.collect().await.unwrap().to_bytes().into()).unwrap(),
    }
}

const COOKIE: Option<&str> = Some("__Host-wsps=session-secret");

fn authorized(known: &str) -> String {
    format!("authorize {SITE_ID} {} {known}", hash("session-secret"))
}

#[test]
fn site_ids_are_three_words_and_a_number() {
    for id in [SITE_ID, "aa-bb-cc-0000", "abcdefghijkl-bb-cc-9999"] {
        assert!(is_valid_site_id(id), "{id}");
    }
    for id in [
        "",
        "..",
        "../../etc/passwd",
        "abc/def",
        "UPPER-WORDS-DOG-1234",
        "word-word-word",
        "word-word-word-123",
        "word-word-word-12345",
        "word-word-word-12a4",
        "a-word-word-1234",
        "abcdefghijklm-word-word-1234",
        "word-word-word-word-1234",
        "word-word-word-1234\n",
        "wörd-word-word-1234",
        "word-word-word-١٢٣٤",
        "0123456789abcdef",
    ] {
        assert!(!is_valid_site_id(id), "{id:?}");
    }
}

#[tokio::test]
async fn bad_paths_and_ids_are_refused_before_any_lookup() {
    let fake = Fake::default().with_files(&["index.html"]);
    let serving = serving(&fake);
    for path in [
        "..\\secret.txt",
        "../secret.txt",
        "/secret.txt",
        "assets//secret.txt",
        "%2e%2e/secret.txt",
        "assets/",
        "a\0b",
    ] {
        // Even with credentials in hand.
        let answer = send(&serving, SITE_ID, path, "/?g=handoff&k=token", COOKIE).await;
        assert_eq!((answer.status, answer.body.as_str()), (400, "Invalid path"));
        answer.assert_private();
    }
    let answer = send(&serving, SITE_ID, "evil.com", "//evil.com?g=handoff", None).await;
    assert_eq!(answer.status, 400);
    send(
        &serving,
        "not-a-private-site",
        "index.html",
        "/?g=handoff",
        COOKIE,
    )
    .await
    .assert_not_found();
    assert_eq!(fake.calls(), [""; 0]);
}

#[tokio::test]
async fn visitors_without_one_clear_cookie_never_reach_the_database() {
    let fake = Fake::default().with_files(&["index.html"]);
    let serving = serving(&fake);
    for (target, cookie) in [
        ("/", None),
        ("/", Some("wsps=not-secure")),
        ("/", Some("__Host-wsps=")),
        ("/", Some("__Host-wsps=first; __Host-wsps=second")),
        ("/?k=", None),
        ("/?g=", None),
    ] {
        send(&serving, SITE_ID, "", target, cookie)
            .await
            .assert_anonymous();
    }
    assert_eq!(fake.calls(), [""; 0]);
}

#[tokio::test]
async fn a_share_token_becomes_a_session_cookie() {
    let fake = Fake::default();
    *fake.0.share.lock().unwrap() = Some(ShareGrant::Session {
        share_id: "share-1".into(),
    });
    let serving = serving(&fake);
    let answer = send(&serving, SITE_ID, "docs", "/docs?keep=1&k=token&g=", COOKIE).await;
    assert_eq!((answer.status, answer.body.as_str()), (302, ""));
    answer.assert_private();
    assert_eq!(answer.header("location"), Some("/docs?keep=1"));
    let cookie = answer.header("set-cookie").unwrap();
    assert!(cookie.starts_with("__Host-wsps=wsx_"));
    assert!(cookie.ends_with("; Path=/; HttpOnly; SameSite=Lax; Max-Age=3600; Secure"));

    serving.close().await;
    assert_eq!(
        fake.calls(),
        [
            format!("share {SITE_ID} {}", hash("token")),
            "touch share-1".into(),
            "close".into()
        ],
        "closing waits for the share use to be written"
    );
}

#[tokio::test]
async fn failing_to_record_a_share_use_does_not_matter() {
    let fake = Fake::default();
    *fake.0.share.lock().unwrap() = Some(ShareGrant::Session {
        share_id: "share-1".into(),
    });
    fake.0.touch_fails.store(true, Ordering::SeqCst);
    let serving = serving(&fake);
    assert_eq!(send(&serving, SITE_ID, "", "/?k=t", None).await.status, 302);
    serving.close().await;
}

#[tokio::test]
async fn a_scoped_token_asks_for_its_account() {
    for audience_did in ["did:plc:only-this-account", ""] {
        let fake = Fake::default();
        *fake.0.share.lock().unwrap() = Some(ShareGrant::AudienceMismatch {
            audience_did: audience_did.into(),
        });
        let answer = send(&serving(&fake), SITE_ID, "", "/?k=%3Cb%3E", COOKIE).await;
        answer.assert_private();
        assert_eq!(answer.status, 200);
        assert_eq!(answer.header("referrer-policy"), Some("strict-origin"));
        assert_eq!(answer.header("set-cookie"), None);
        assert!(answer.body.contains("this link is for a specific account"));
        assert!(
            answer
                .body
                .contains(&format!("<code>{audience_did}</code>"))
        );
        assert!(answer.body.contains(r#"name="token" value="&lt;b&gt;""#));
        assert_eq!(fake.calls().len(), 1);
    }
}

#[tokio::test]
async fn handoffs_come_before_every_other_credential() {
    for (grant, touched) in [
        (HandoffGrant::Owner, None),
        (HandoffGrant::Share("share-2".into()), Some("touch share-2")),
    ] {
        let fake = Fake::default();
        *fake.0.handoff.lock().unwrap() = Some(grant);
        let serving = serving(&fake);
        let answer = send(&serving, SITE_ID, "", "/?k=token&g=once", COOKIE).await;
        assert_eq!(answer.status, 302);
        assert_eq!(answer.header("location"), Some("/"));
        serving.close().await;
        let mut expected = vec![format!("handoff {SITE_ID} {}", hash("once"))];
        expected.extend(touched.map(Into::into));
        expected.push("close".into());
        assert_eq!(fake.calls(), expected);
    }
}

#[tokio::test]
async fn refused_and_failed_exchanges_look_the_same() {
    for down in [false, true] {
        for target in ["/?k=token", "/?g=handoff", "/?g=handoff&k=token"] {
            let fake = Fake::default().with_files(&["index.html"]);
            fake.0.database_down.store(down, Ordering::SeqCst);
            // The valid cookie must not rescue a bad credential.
            let answer = send(&serving(&fake), SITE_ID, "", target, COOKIE).await;
            answer.assert_not_found();
            assert_eq!(fake.calls().len(), 1);
        }
    }
}

#[tokio::test]
async fn a_live_session_reads_one_file() {
    let fake = Fake::default().with_files(&["index.html"]);
    let answer = send(&serving(&fake), SITE_ID, "", "/", COOKIE).await;
    answer.assert_private();
    assert_eq!((answer.status, answer.body.as_str()), (200, "hello"));
    assert_eq!(answer.header("content-type"), Some("text/plain"));
    assert_eq!(answer.header("content-length"), Some("5"));
    assert_eq!(
        fake.calls(),
        [
            authorized("-"),
            format!("open private/{SITE_ID}/index.html")
        ]
    );
}

#[tokio::test]
async fn a_missing_mime_type_comes_from_the_extension() {
    for (path, expected) in [
        ("a.css", "text/css"),
        ("a.HTML", "text/html"),
        ("a.unknown", "application/octet-stream"),
        ("LICENSE", "application/octet-stream"),
    ] {
        let fake = Fake::default().with_files(&[]);
        *fake.0.site.lock().unwrap() = Some(("v1".into(), vec![file(path, None)]));
        let answer = send(&serving(&fake), SITE_ID, path, "/", COOKIE).await;
        assert_eq!(answer.header("content-type"), Some(expected), "{path}");
    }
}

#[tokio::test]
async fn every_request_is_authorized_even_with_a_known_file_list() {
    let fake = Fake::default().with_files(&["index.html"]);
    let serving = serving(&fake);
    let status = async |path| send(&serving, SITE_ID, path, "/", COOKIE).await.status;
    assert_eq!(status("").await, 200);
    assert_eq!(status("").await, 200);
    let opened = format!("open private/{SITE_ID}/index.html");
    assert_eq!(
        fake.calls(),
        [authorized("-"), opened.clone(), authorized("v1"), opened]
    );

    // A new version replaces the list it replaced.
    *fake.0.site.lock().unwrap() = Some(("v2".into(), vec![file("new.html", None)]));
    assert_eq!(status("new.html").await, 200);
    assert_eq!(status("").await, 404);
    fake.calls();

    // Revocation and an outage both close the site at once.
    fake.0.database_down.store(true, Ordering::SeqCst);
    send(&serving, SITE_ID, "new.html", "/", COOKIE)
        .await
        .assert_not_found();
    fake.0.database_down.store(false, Ordering::SeqCst);
    *fake.0.site.lock().unwrap() = None;
    send(&serving, SITE_ID, "new.html", "/", COOKIE)
        .await
        .assert_anonymous();
    assert_eq!(fake.calls(), [authorized("v2"), authorized("v2")]);
}

#[tokio::test]
async fn unusable_file_lists_and_unknown_paths_read_nothing() {
    for (paths, path) in [
        (&["index.html"][..], "missing"),
        (&["index.html", "../secret.txt"], ""),
        (&["index.html", "assets/"], ""),
        (&["index.html", ""], ""),
        (&["index.html", "a\\b"], ""),
        (&[], ""),
    ] {
        let fake = Fake::default().with_files(paths);
        send(&serving(&fake), SITE_ID, path, "/", COOKIE)
            .await
            .assert_not_found();
        assert_eq!(fake.calls().len(), 1, "{paths:?}");
    }
}

#[tokio::test]
async fn storage_misses_and_outages_are_plain_not_found() {
    for down in [false, true] {
        let fake = Fake::default().with_files(&["index.html"]);
        *fake.0.object.lock().unwrap() = None;
        fake.0.store_down.store(down, Ordering::SeqCst);
        send(&serving(&fake), SITE_ID, "", "/", COOKIE)
            .await
            .assert_not_found();
    }
}

#[tokio::test]
async fn an_outage_is_not_mistaken_for_a_signed_out_visitor() {
    let fake = Fake::default().with_files(&["index.html"]);
    fake.0.database_down.store(true, Ordering::SeqCst);
    send(&serving(&fake), SITE_ID, "", "/", COOKIE)
        .await
        .assert_not_found();
    assert_eq!(fake.calls().len(), 1);
}

#[tokio::test]
async fn one_handoff_opens_one_session() {
    let fake = Fake::default();
    *fake.0.handoff.lock().unwrap() = Some(HandoffGrant::Owner);
    let serving = serving(&fake);
    let answers = join_all((0..8).map(|_| send(&serving, SITE_ID, "", "/?g=once", None))).await;
    let mut statuses: Vec<_> = answers.iter().map(|answer| answer.status).collect();
    statuses.sort();
    assert_eq!(statuses, [302, 404, 404, 404, 404, 404, 404, 404]);
}

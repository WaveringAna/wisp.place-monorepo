//! Sites and accounts the moderation labeler has taken down, and the page they answer with.
use crate::directory::{active_takedowns, active_takedowns_on, error_code, standby_replay};
use crate::env;
use axum::body::Body;
use http::{Method, Response, StatusCode, header};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;
use wisp_runtime::Env;

/// moderation.wisp.place, the labeler whose `!takedown` labels hosting obeys.
const DEFAULT_LABELER_DID: &str = "did:plc:25fzqofm2xkx27bcaicxbyxk";
const REFRESH_INTERVAL: Duration = Duration::from_secs(10);
/// Retry sooner until the first successful read.
const FIRST_LOAD_RETRY: Duration = Duration::from_secs(1);
/// Longer than the pool waits for a connection; ends a query whose connection died silently.
const LOAD_TIMEOUT: Duration = Duration::from_secs(15);
/// The labeler to obey: `WISP_LABELER_DID`, or moderation.wisp.place; `off` disables takedowns.
pub fn labeler_did(env: &Env) -> Option<&str> {
    match env::value(env, "WISP_LABELER_DID").map(str::trim) {
        Some("off") => None,
        None | Some("") => Some(DEFAULT_LABELER_DID),
        value => value,
    }
}

/// Subjects of active labels: whole accounts, and sites by `at://{did}/place.wisp.fs/{rkey}`.
#[derive(Debug, Default)]
struct Active {
    accounts: HashSet<String>,
    sites: HashMap<String, HashSet<String>>,
    count: usize,
    /// A replica must not replace this list with an earlier version, even after a reconnect.
    replay: Option<i64>,
    loaded_at: Option<Instant>,
}

impl Active {
    fn from_subjects(subjects: Vec<String>) -> Self {
        let mut active = Self {
            count: subjects.len(),
            loaded_at: Some(Instant::now()),
            ..Self::default()
        };
        for subject in subjects {
            let site = subject
                .strip_prefix("at://")
                .and_then(|rest| rest.split_once("/place.wisp.fs/"));
            if let Some((did, rkey)) = site {
                active
                    .sites
                    .entry(did.to_owned())
                    .or_default()
                    .insert(rkey.to_owned());
            } else {
                active.accounts.insert(subject);
            }
        }
        active
    }

    fn contains(&self, did: &str, rkey: &str) -> bool {
        self.accounts.contains(did) || self.sites.get(did).is_some_and(|site| site.contains(rkey))
    }
}

/// Active takedowns, held in memory so a request never waits on the database for them. A failed
/// reload keeps the last good set: a database blip must not restore taken-down sites. Until the
/// primary has answered once, a replica proven fresh can stand in for it while it is unreachable.
#[derive(Default)]
pub struct Takedowns {
    /// `None` until a list has loaded.
    active: watch::Sender<Option<Active>>,
    failing: AtomicBool,
}

impl Takedowns {
    /// Not loaded yet, unless takedowns are off: then there is nothing to load or obey.
    pub fn from_env(env: &Env) -> Self {
        let off = labeler_did(env).is_none();
        Self {
            active: watch::Sender::new(off.then(Active::default)),
            failing: AtomicBool::default(),
        }
    }

    /// Whether the site is taken down; `None` before the first successful load.
    pub fn contains(&self, did: &str, rkey: &str) -> Option<bool> {
        let active = self.active.borrow();
        active.as_ref().map(|active| active.contains(did, rkey))
    }

    pub fn is_loaded(&self) -> bool {
        self.active.borrow().is_some()
    }

    fn age(&self) -> Option<Duration> {
        self.active
            .borrow()
            .as_ref()?
            .loaded_at
            .map(|at| at.elapsed())
    }

    fn has_primary_list(&self) -> bool {
        self.active
            .borrow()
            .as_ref()
            .is_some_and(|active| active.replay.is_none())
    }

    /// Wait until a list has loaded.
    pub async fn loaded(&self) {
        let mut active = self.active.subscribe();
        // Fails only once the sender is dropped, and `self` holds it.
        let _ = active.wait_for(Option::is_some).await;
    }

    pub async fn refresh(&self, db: &PgPool, labeler: &str) {
        self.refresh_or_fall_back(db, None, labeler).await;
    }

    async fn refresh_or_fall_back(&self, db: &PgPool, replica: Option<&PgPool>, labeler: &str) {
        let loaded = timeout(LOAD_TIMEOUT, active_takedowns(db, labeler)).await;
        // A deadline alone does not prove a lost connection. Only a classified outage
        // before the first primary load can authorize a read from the standby.
        let (replica, primary_error) = match (replica, loaded) {
            (Some(replica), Ok(Err(error)))
                if !self.has_primary_list() && is_unreachable(&error) =>
            {
                (replica, error)
            }
            (_, result) => return self.apply(result.unwrap_or(Err(sqlx::Error::PoolTimedOut))),
        };
        let stood_in = match timeout(LOAD_TIMEOUT, load_from_replica(replica, labeler)).await {
            Ok(Ok(Some(active))) => self.stand_in(active, &primary_error),
            Ok(Err(error)) => return self.apply(Err(error)),
            _ => false,
        };
        if !stood_in {
            self.apply(Err(primary_error));
        }
    }

    /// Load the list, then reload it every interval, until `cancel`. `replica` is the read endpoint
    /// when it is not `db`.
    pub async fn keep_fresh(
        &self,
        db: &PgPool,
        replica: Option<&PgPool>,
        labeler: &str,
        cancel: &CancellationToken,
    ) {
        let reload = async {
            loop {
                self.refresh_or_fall_back(db, replica, labeler).await;
                let delay = if self.is_loaded() {
                    REFRESH_INTERVAL
                } else {
                    FIRST_LOAD_RETRY
                };
                sleep(delay).await;
            }
        };
        // Sample independently of the query so the reported age keeps rising during a stall.
        let report = async {
            loop {
                if let Some(age) = self.age() {
                    metrics::gauge!("hosting_takedown_list_age_seconds").set(age.as_secs_f64());
                }
                sleep(REFRESH_INTERVAL).await;
            }
        };
        tokio::select! {
            () = cancel.cancelled() => {},
            () = reload => {},
            () = report => {},
        }
    }

    /// Once the primary answers, only it can refresh the list.
    fn stand_in(&self, active: Active, primary_error: &sqlx::Error) -> bool {
        let Some(position) = active.replay else {
            return false;
        };
        let superseded = self
            .active
            .borrow()
            .as_ref()
            .is_some_and(|held| held.replay.is_none_or(|previous| previous > position));
        if superseded {
            return false;
        }
        let was_loaded = self.is_loaded();
        if self.failing.swap(false, Ordering::Relaxed) || !was_loaded {
            tracing::warn!(
                target: "moderation",
                count = active.count,
                errorKind = error_kind(primary_error),
                code = error_code(primary_error),
                "Primary database unreachable; using a caught-up replica's takedown list"
            );
        }
        drop(self.active.send_replace(Some(active)));
        true
    }

    fn apply(&self, loaded: Result<Vec<String>, sqlx::Error>) {
        match loaded {
            Ok(subjects) => {
                let active = Active::from_subjects(subjects);
                let stood_in = self.active.borrow().is_some() && !self.has_primary_list();
                if self.failing.swap(false, Ordering::Relaxed) || stood_in {
                    tracing::info!(target: "moderation", count = active.count, "Takedown list reloaded");
                }
                // The previous list is freed once the lock is released, so requests do not wait for it.
                drop(self.active.send_replace(Some(active)));
            }
            Err(error) => {
                if !self.failing.swap(true, Ordering::Relaxed) {
                    let count = self.active.borrow().as_ref().map(|active| active.count);
                    let message = if count.is_some() {
                        "Takedown list reload failed; keeping the last one"
                    } else {
                        "Takedown list failed to load; public sites are unavailable until it does"
                    };
                    // Driver messages can include credentials or server-supplied text.
                    tracing::warn!(
                        target: "moderation",
                        count,
                        ageSeconds = self.age().map(|age| age.as_secs()),
                        errorKind = error_kind(&error),
                        code = error_code(&error),
                        "{message}"
                    );
                }
            }
        }
    }
}

/// One transaction pins the freshness check and subsequent label read to the same standby.
async fn load_from_replica(db: &PgPool, labeler: &str) -> Result<Option<Active>, sqlx::Error> {
    let mut transaction = db.begin().await?;
    let Some(replay) = standby_replay(&mut transaction).await? else {
        return Ok(None);
    };
    let subjects = active_takedowns_on(&mut transaction, labeler).await?;
    Ok(Some(Active {
        replay: Some(replay),
        ..Active::from_subjects(subjects)
    }))
}

// sqlx-postgres 0.8.6 reads the SSLRequest reply into a zeroed byte and ignores the
// read count. EOF before the proxy connects upstream looks like a zero reply, not
// UnexpectedEof. err_protocol! appends a source location to the message.
fn empty_ssl_reply(message: &str) -> bool {
    message.split(" (").next() == Some("unexpected response from SSLRequest: 0x00")
}

fn error_kind(error: &sqlx::Error) -> &'static str {
    match error {
        sqlx::Error::Protocol(message) if empty_ssl_reply(message) => "empty-ssl-reply",
        sqlx::Error::Protocol(_) => "protocol",
        sqlx::Error::Database(_) => "database",
        sqlx::Error::Io(_) => "io",
        sqlx::Error::Tls(_) => "tls",
        sqlx::Error::PoolTimedOut => "pool-timeout",
        sqlx::Error::PoolClosed => "pool-closed",
        _ => "other",
    }
}

/// Whether the primary could not be asked. An answer that it cannot serve the list, such as a missing
/// table or a refused login, is not an outage.
fn is_unreachable(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::PoolTimedOut => true,
        sqlx::Error::Protocol(message) => empty_ssl_reply(message),
        // The excluded kinds are how bad certificates and bad settings surface.
        sqlx::Error::Io(error) => !matches!(
            error.kind(),
            ErrorKind::InvalidData
                | ErrorKind::InvalidInput
                | ErrorKind::NotFound
                | ErrorKind::PermissionDenied
        ),
        _ => error_code(error).is_some_and(|code| is_outage(&code)),
    }
}

/// Connection failures, and a server that is shutting down, crashed or starting.
fn is_outage(code: &str) -> bool {
    code.starts_with("08") || matches!(code, "57P01" | "57P02" | "57P03")
}

const TAKEDOWN_PAGE: &str = include_str!("takedown.html");

/// 451 Unavailable For Legal Reasons, uncached so a restored site comes back at once.
pub fn takedown_response(method: &Method) -> Response<Body> {
    let page = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(TAKEDOWN_PAGE)
    };
    let mut response = Response::new(page);
    *response.status_mut() = StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        http::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        http::HeaderValue::from_static("no-store"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    #[test]
    fn chooses_the_labeler() {
        let labeler = |value: Option<&str>| {
            let env: Env = value
                .map(|value| ("WISP_LABELER_DID".to_owned(), value.to_owned()))
                .into_iter()
                .collect();
            labeler_did(&env).map(str::to_owned)
        };
        assert_eq!(labeler(None).as_deref(), Some(DEFAULT_LABELER_DID));
        assert_eq!(labeler(Some(" ")).as_deref(), Some(DEFAULT_LABELER_DID));
        assert_eq!(labeler(Some("did:plc:x")).as_deref(), Some("did:plc:x"));
        assert_eq!(labeler(Some(" off ")), None);
    }

    #[test]
    fn nothing_is_known_until_a_list_loads() {
        let takedowns = Takedowns::from_env(&Env::new());
        for _ in 0..2 {
            takedowns.apply(Err(sqlx::Error::PoolTimedOut));
            assert_eq!(takedowns.contains("did:plc:bob", "home"), None);
            assert!(takedowns.loaded().now_or_never().is_none());
        }
        takedowns.apply(Ok(vec!["did:plc:bob".into()]));
        assert!(takedowns.loaded().now_or_never().is_some());
        assert_eq!(takedowns.contains("did:plc:bob", "home"), Some(true));
        assert_eq!(takedowns.contains("did:plc:alice", "home"), Some(false));
    }

    #[test]
    fn off_needs_no_list() {
        let env = Env::from([("WISP_LABELER_DID".to_owned(), "off".to_owned())]);
        let takedowns = Takedowns::from_env(&env);
        assert!(takedowns.is_loaded());
        assert_eq!(takedowns.contains("did:plc:bob", "home"), Some(false));
    }

    #[test]
    fn a_failed_reload_keeps_the_last_list() {
        let takedowns = Takedowns::default();
        takedowns.apply(Ok(vec![
            "did:plc:bob".into(),
            "at://did:plc:alice/place.wisp.fs/shop".into(),
        ]));
        for _ in 0..2 {
            assert_eq!(takedowns.contains("did:plc:bob", "anything"), Some(true));
            assert_eq!(takedowns.contains("did:plc:alice", "shop"), Some(true));
            assert_eq!(takedowns.contains("did:plc:alice", "blog"), Some(false));
            takedowns.apply(Err(sqlx::Error::PoolTimedOut));
        }
        takedowns.apply(Ok(Vec::new()));
        assert_eq!(takedowns.contains("did:plc:bob", "anything"), Some(false));
    }

    fn from_replica(subject: &str, position: i64) -> Active {
        Active {
            replay: Some(position),
            ..Active::from_subjects(vec![subject.into()])
        }
    }

    #[tokio::test]
    async fn a_proxy_closing_during_ssl_negotiation_is_unreachable() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 8];
            socket.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [0, 0, 0, 8, 4, 210, 22, 47]);
        };
        let url = format!("postgres://test@{address}/test?sslmode=prefer");
        let ((), result) = tokio::join!(proxy, PgPool::connect(&url));
        let error = result.unwrap_err();
        assert!(is_unreachable(&error), "{error:?}");
        assert!(matches!(error_kind(&error), "empty-ssl-reply" | "io"));
    }

    #[test]
    fn only_an_outage_is_unreachable() {
        let bad = sqlx::Error::Protocol("unexpected response from SSLRequest: 0x45".into());
        assert!(!is_unreachable(&bad));
        assert_eq!(error_kind(&bad), "protocol");
        assert!(!is_unreachable(&sqlx::Error::Tls("bad certificate".into())));
        assert!(is_unreachable(&sqlx::Error::PoolTimedOut));
        for (kind, unreachable) in [
            (ErrorKind::ConnectionRefused, true),
            (ErrorKind::HostUnreachable, true),
            (ErrorKind::InvalidData, false),
        ] {
            assert_eq!(is_unreachable(&sqlx::Error::Io(kind.into())), unreachable);
        }
        assert!(!is_unreachable(&sqlx::Error::RowNotFound));
        assert!(["08006", "57P01", "57P03"].into_iter().all(is_outage));
        // A missing table, a denied permission, a refused login, a cancelled query.
        let answers = ["42P01", "42501", "28P01", "57014"];
        assert!(!answers.into_iter().any(is_outage));
    }

    #[tokio::test(start_paused = true)]
    async fn a_replica_list_survives_an_outage_but_ages_until_a_valid_refresh() {
        let takedowns = Takedowns::default();
        assert_eq!(takedowns.age(), None);
        assert!(takedowns.stand_in(from_replica("did:plc:bob", 100), &sqlx::Error::PoolTimedOut));
        let outage = Duration::from_secs(3600);
        tokio::time::advance(outage).await;
        takedowns.apply(Err(sqlx::Error::PoolTimedOut));
        assert!(!takedowns.stand_in(from_replica("did:plc:old", 99), &sqlx::Error::PoolTimedOut));
        assert_eq!(takedowns.age(), Some(outage));
        assert!(takedowns.loaded().now_or_never().is_some());
        assert_eq!(takedowns.contains("did:plc:bob", "home"), Some(true));
        assert_eq!(takedowns.contains("did:plc:alice", "home"), Some(false));

        // A quiet but caught-up standby can confirm the same list again.
        assert!(takedowns.stand_in(from_replica("did:plc:bob", 100), &sqlx::Error::PoolTimedOut));
        assert_eq!(takedowns.age(), Some(Duration::ZERO));
    }

    #[tokio::test(start_paused = true)]
    async fn the_primary_list_replaces_a_replica_list_for_good() {
        let takedowns = Takedowns::default();
        assert!(takedowns.stand_in(from_replica("did:plc:bob", 100), &sqlx::Error::PoolTimedOut));
        takedowns.apply(Ok(vec!["did:plc:alice".into()]));
        assert!(!takedowns.stand_in(from_replica("did:plc:bob", 200), &sqlx::Error::PoolTimedOut));
        takedowns.apply(Err(sqlx::Error::PoolTimedOut));
        tokio::time::advance(Duration::from_secs(3600)).await;
        assert_eq!(takedowns.contains("did:plc:bob", "home"), Some(false));
        assert_eq!(takedowns.contains("did:plc:alice", "home"), Some(true));
    }
}

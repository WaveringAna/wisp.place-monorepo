//! Requests for sites with no cached row: never published, or published where the firehose did not see it.
//!
//! A relay can stop forwarding one PDS's commits, so waiting may never help. The edge asks the owner's PDS
//! instead of queueing a repair blind: a record that exists gets the normal repair, one that does not is a
//! real 404, remembered for a while. Every probe is bounded, and when a bound refuses one the answer is
//! `Unknown` and the repair goes out blind.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lru::LruCache;
use tokio::time::Instant;
use wisp_at::SiteState;
use wisp_runtime::Env;

use crate::env::bounded;
use crate::lookup::{Keep, LookupCache};
use crate::updating::site_key;

/// Token buckets, one per client, forgetting the least recently seen client past `max_clients`.
pub(crate) struct Allowance {
    burst: f64,
    per_second: f64,
    max_clients: usize,
    buckets: Mutex<LruCache<String, (f64, Instant)>>,
}

impl Allowance {
    pub fn new(burst: u32, refill_per_minute: u32, max_clients: usize) -> Self {
        Self {
            burst: burst.into(),
            per_second: f64::from(refill_per_minute) / 60.0,
            max_clients,
            buckets: Mutex::new(LruCache::unbounded()),
        }
    }

    pub fn allow(&self, client: &str) -> bool {
        let now = Instant::now();
        let mut buckets = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        let tokens = match buckets.pop(client) {
            Some((tokens, at)) => {
                let refill = now.duration_since(at).as_secs_f64() * self.per_second;
                (tokens + refill).min(self.burst)
            }
            None => self.burst,
        };
        if buckets.len() >= self.max_clients {
            buckets.pop_lru();
        }
        let allowed = tokens >= 1.0;
        let left = if allowed { tokens - 1.0 } else { tokens };
        buckets.put(client.to_owned(), (left, now));
        allowed
    }
}

/// The client a request came from. Caddy replaces X-Forwarded-For with the address it saw, so its last
/// entry is the visitor and cannot be supplied by them. An IPv6 visitor counts per /64, which one host
/// usually holds whole.
pub fn request_client(forwarded_for: Option<&str>) -> String {
    let address = forwarded_for
        .and_then(|header| header.rsplit(',').next())
        .map(str::trim)
        .filter(|address| !address.is_empty());
    let Some(address) = address else {
        return "unknown".into();
    };
    if !address.contains(':') {
        return address.into();
    }
    let groups = |part: &str| -> Vec<String> {
        let groups = part.split(':').filter(|group| !group.is_empty());
        groups.map(str::to_owned).collect()
    };
    let (head, tail) = address.split_once("::").unwrap_or((address, ""));
    let (mut full, tail) = (groups(head), groups(tail));
    let zeros = 8usize.saturating_sub(full.len() + tail.len());
    full.extend(std::iter::repeat_n("0".to_owned(), zeros));
    full.extend(tail);
    full.truncate(4);
    format!("{}::/64", full.join(":"))
}

#[derive(Debug, Clone)]
struct Config {
    /// The whole probe, DID document and record together.
    timeout: Duration,
    /// How long a site the PDS does not have answers 404 without asking again.
    absent_ttl: Duration,
    /// How long a site the PDS has skips the probe while its repair runs.
    present_ttl: Duration,
}

impl Config {
    /// None when WISP_BACKFILL_ON_ACCESS=off restores the blind repair.
    fn from_env(env: &Env) -> Option<Self> {
        if env
            .get("WISP_BACKFILL_ON_ACCESS")
            .is_some_and(|v| v.trim() == "off")
        {
            return None;
        }
        let number = |name, fallback, max| bounded(env.get(name), fallback, 1, max);
        Some(Self {
            timeout: Duration::from_millis(number("WISP_BACKFILL_TIMEOUT_MS", 2_500, 30_000)),
            absent_ttl: Duration::from_secs(number(
                "WISP_BACKFILL_ABSENT_TTL_SECONDS",
                5 * 60,
                24 * 60 * 60,
            )),
            present_ttl: Duration::from_secs(60),
        })
    }
}

type Probe = Pin<Box<dyn Future<Output = SiteState> + Send>>;
/// Asks the owner's PDS about one site.
pub(crate) type Lookup = Arc<dyn Fn(String, String) -> Probe + Send + Sync>;

/// Bounded, remembered probes of site owners' PDSes.
#[derive(Clone)]
pub(crate) struct Backfill {
    config: Config,
    lookup: Lookup,
    answers: LookupCache<SiteState>,
    per_account: Arc<Allowance>,
    per_edge: Arc<Allowance>,
}

impl Backfill {
    pub fn new(env: &Env, lookup: Lookup) -> Option<Self> {
        Some(Self {
            config: Config::from_env(env)?,
            lookup,
            answers: LookupCache::new(Duration::MAX, 10_000),
            // An account publishing a handful of previews at once gets each of them probed.
            per_account: Arc::new(Allowance::new(5, 10, 10_000)),
            per_edge: Arc::new(Allowance::new(30, 120, 1)),
        })
    }

    /// A remembered answer, without probing.
    pub fn known(&self, did: &str, rkey: &str) -> Option<SiteState> {
        self.answers.get(&site_key(did, rkey))
    }

    /// Ask the owner's PDS, once at a time per site, and remember a definite answer.
    pub async fn check(&self, did: &str, rkey: &str) -> SiteState {
        let probe = || {
            let (this, did, rkey) = (self.clone(), did.to_owned(), rkey.to_owned());
            async move {
                let state = this.probe(did, rkey).await;
                let keep = match state {
                    SiteState::Absent => Keep::For(this.config.absent_ttl),
                    SiteState::Present => Keep::For(this.config.present_ttl),
                    SiteState::Unknown => Keep::No,
                };
                Ok((state, keep))
            }
        };
        self.answers
            .get_or_fetch(&site_key(did, rkey), probe)
            .await
            .unwrap_or(SiteState::Unknown)
    }

    async fn probe(&self, did: String, rkey: String) -> SiteState {
        // The account's bucket goes first, so one account cannot spend the edge's.
        if !self.per_account.allow(&did) || !self.per_edge.allow("edge") {
            tracing::info!(did, rkey, "[Backfill] Probe refused by rate limit");
            return SiteState::Unknown;
        }
        let started = Instant::now();
        let lookup = (self.lookup)(did.clone(), rkey.clone());
        let state = tokio::time::timeout(self.config.timeout, lookup)
            .await
            .unwrap_or(SiteState::Unknown);
        let answer = match state {
            SiteState::Present => "present",
            SiteState::Absent => "absent",
            SiteState::Unknown => "unknown",
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        tracing::info!(
            did,
            rkey,
            state = answer,
            durationMs = duration_ms,
            "[Backfill] Probed owner PDS for a site with no cached row"
        );
        state
    }

    pub fn sweep(&self) {
        self.answers.sweep();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const D: &str = "did:plc:a";

    fn backfill(
        env: &[(&str, &str)],
        answer: SiteState,
        delay: Duration,
    ) -> (Backfill, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let env = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let lookup: Lookup = Arc::new(move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                answer
            })
        });
        (Backfill::new(&env, lookup).unwrap(), calls)
    }

    #[tokio::test(start_paused = true)]
    async fn remembers_a_missing_site_then_asks_again() {
        let (backfill, calls) = backfill(&[], SiteState::Absent, Duration::ZERO);
        assert_eq!(backfill.known(D, "s"), None);
        for _ in 0..3 {
            assert_eq!(backfill.check(D, "s").await, SiteState::Absent);
        }
        assert_eq!(backfill.known(D, "s"), Some(SiteState::Absent));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(5 * 60 + 1)).await;
        assert_eq!(backfill.known(D, "s"), None);
        backfill.check(D, "s").await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_shares_one_probe_and_a_slow_pds_is_unknown_and_not_remembered() {
        let (backfill, calls) = backfill(&[], SiteState::Present, Duration::from_secs(60));
        let started = Instant::now();
        let burst = futures_util::future::join_all((0..20).map(|_| backfill.check(D, "s"))).await;
        assert!(burst.iter().all(|state| *state == SiteState::Unknown));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(started.elapsed(), Duration::from_millis(2_500));
        assert_eq!(backfill.known(D, "s"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn probes_are_limited_per_account_and_per_edge() {
        let (backfill, calls) = backfill(&[], SiteState::Present, Duration::ZERO);
        for i in 0..8 {
            backfill.check(D, &format!("s{i}")).await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 5);
        // The account's refused probes did not spend the edge's allowance of 30.
        for i in 0..40 {
            backfill.check(&format!("did:plc:{i}"), "s").await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 30);
        assert_eq!(backfill.check("did:plc:39", "s").await, SiteState::Unknown);
    }

    #[test]
    fn settings_are_bounded() {
        let config = |pairs: &[(&str, &str)]| {
            Config::from_env(
                &pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )
        };
        assert!(config(&[("WISP_BACKFILL_ON_ACCESS", " off ")]).is_none());
        let set = config(&[
            ("WISP_BACKFILL_ON_ACCESS", "no"),
            ("WISP_BACKFILL_TIMEOUT_MS", "30001"),
            ("WISP_BACKFILL_ABSENT_TTL_SECONDS", "7"),
        ])
        .unwrap();
        assert_eq!(set.timeout, Duration::from_millis(2_500));
        assert_eq!(set.absent_ttl, Duration::from_secs(7));
    }

    #[tokio::test(start_paused = true)]
    async fn allowances_refill_and_forget_the_oldest_client() {
        let allowance = Allowance::new(2, 6, 2);
        assert_eq!([(); 3].map(|()| allowance.allow("a")), [true, true, false]);
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!([(); 2].map(|()| allowance.allow("a")), [true, false]);
        allowance.allow("b");
        allowance.allow("c");
        // `a` was the least recently seen, so it starts over.
        assert!(allowance.allow("a"));
    }

    #[test]
    fn the_client_is_the_last_forwarded_address() {
        for (header, client) in [
            (None, "unknown"),
            (Some(" "), "unknown"),
            (Some("6.6.6.6, 1.2.3.4"), "1.2.3.4"),
            (Some("2001:db8:1:2:3:4:5:6"), "2001:db8:1:2::/64"),
            (Some("2001:db8::9"), "2001:db8:0:0::/64"),
            (Some("::1"), "0:0:0:0::/64"),
        ] {
            assert_eq!(request_client(header), client);
        }
    }
}

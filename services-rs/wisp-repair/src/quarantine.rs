//! Retries sites fenced by the dead-letter queue after a transient failure, and reports how many
//! sites are fenced and why.
//!
//! A fence makes hosting fail closed on a cache miss until a newer record version clears it. When a
//! site's latest dead letter is transient, this job runs the operator's verified repair on a long
//! schedule: verify every blob from the owner's PDS without writing anything, then enqueue the
//! repair and release the fence in one script that refuses if anything moved. The worker then
//! materializes the current record under its lock, or quarantines it again. Permanent or unreadable
//! failures are never retried, and after the last scheduled attempt the fence stays. Fences the
//! schedule is not working on are then probed for a repo that is gone (`absence`).

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use metrics::{counter, gauge};
use percent_encoding::percent_decode_str;
use redis::{Client, cmd};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use wisp_cache::revalidate::QUARANTINE_KEY_PREFIX;
use wisp_writer::VerifiedRepairRequest;

use crate::absence::{self, AbsenceCheck, Candidate};
use crate::config::number;
use crate::conn::{Fields, Redis};
use crate::pause;
use crate::policy::{Class, classify, error_kind};
use crate::protocol::{new_token, quarantine_generation_key, receipt_key};
use crate::repair::{
    FenceSnapshot, Release, assert_repair_worker, is_exact_site, release_and_enqueue,
};
use crate::work::SharedWork;
use crate::worker::JobContext;

const MINUTE_MS: i64 = 60_000;
/// Delay before each attempt: the first counts from the dead-letter time, the rest from the
/// previous attempt.
pub(crate) const SCHEDULE_MS: [i64; 4] = [
    15 * MINUTE_MS,
    60 * MINUTE_MS,
    6 * 60 * MINUTE_MS,
    24 * 60 * MINUTE_MS,
];
const RETRIES_PER_TICK: usize = 5;
/// One hash field per site under retry; the leader is its only writer.
pub(crate) const STATE_KEY: &str = "wisp:revalidate:quarantine-retry";
const TICK_INTERVAL: Duration = Duration::from_secs(5 * 60);
const FIRST_TICK_DELAY: Duration = Duration::from_secs(2 * 60);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const SCAN_COUNT: usize = 1_000;
const MAX_SCAN_CALLS: usize = 200;
const MAX_INSPECTED_FENCES: usize = 5_000;
const MAX_RETRY_STATES: usize = 5_000;
pub(crate) const MGET_CHUNK: usize = 200;
const PREFLIGHT_DEADLINE: Duration = Duration::from_secs(5 * 60);
const PREFLIGHT_BYTE_BUDGET: u64 = 1 << 30;

/// Wall time and jitter, replaceable in tests.
#[derive(Clone)]
pub(crate) struct Clock {
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// In `[0, 1)`.
    pub random: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            now: Arc::new(crate::now_ms),
            random: Arc::new(fastrand::f64),
        }
    }
}

impl Clock {
    pub fn now(&self) -> i64 {
        (self.now)()
    }

    /// Between 0.9 and 1.1, so fenced sites spread out.
    fn jitter(&self) -> f64 {
        0.9 + 0.2 * (self.random)()
    }

    /// When attempt `attempts + 1` is due, counted from `since`.
    fn retry_at(&self, since: i64, attempts: usize) -> i64 {
        let base = SCHEDULE_MS[attempts.min(SCHEDULE_MS.len() - 1)];
        since + (base as f64 * self.jitter()).round() as i64
    }
}

/// The site a fence key names. `field` is the key's encoded `<did>/<rkey>` suffix, which also
/// indexes the state hashes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SiteName {
    pub field: String,
    pub did: String,
    pub rkey: String,
}

impl SiteName {
    pub fn parse(field: &str) -> Option<Self> {
        let decode = |part| percent_decode_str(part).decode_utf8().ok();
        let (did, rkey) = field.split_once('/')?;
        let (did, rkey) = (decode(did)?.into_owned(), decode(rkey)?.into_owned());
        is_exact_site(&did, &rkey).then(|| Self {
            field: field.into(),
            did,
            rkey,
        })
    }

    fn fence_key(&self) -> String {
        format!("{QUARANTINE_KEY_PREFIX}{}", self.field)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DeadLetter {
    classification: String,
    error_code: String,
    quarantined_at: i64,
}

impl DeadLetter {
    fn from_fields(mut fields: Fields) -> Self {
        let quarantined_at = fields.get("quarantinedAt").and_then(|at| number(at));
        Self {
            classification: fields.remove("classification").unwrap_or_default(),
            error_code: fields.remove("errorCode").unwrap_or_default(),
            quarantined_at: quarantined_at.map_or(0, |at| at as i64),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RetryState {
    /// Fence value this schedule belongs to; a different fence without a repair in flight is a new
    /// incident.
    fence: String,
    attempts: usize,
    #[serde(deserialize_with = "lenient_ms")]
    next_at: i64,
    /// Verified-repair token of the attempt in flight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    gave_up: bool,
}

/// Milliseconds as JavaScript wrote them, which may have a fraction.
pub(crate) fn lenient_ms<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    Ok(f64::deserialize(deserializer)? as i64)
}

/// An unreadable state counts as none.
pub(crate) fn load_state<T: DeserializeOwned>(raw: Option<&str>) -> Option<T> {
    serde_json::from_str(raw?).ok()
}

/// Store or forget one site's state.
pub(crate) async fn save_state<T: Serialize>(
    redis: &Redis,
    key: &str,
    field: &str,
    state: Option<&T>,
) -> Result<()> {
    match state {
        Some(state) => redis.hset(key, field, &serde_json::to_string(state)?).await,
        None => redis.hdel(key, field).await,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FenceClass {
    Transient,
    Permanent,
    Unknown,
}

#[derive(Debug, Clone)]
struct FencedSite {
    name: SiteName,
    fence: String,
    generation: Option<String>,
    dead_letter: Option<DeadLetter>,
    state: Option<RetryState>,
}

impl FencedSite {
    /// `MAX_ATTEMPTS` is recorded as permanent, but it only means deliveries ran out without a
    /// classified failure.
    fn class(&self) -> FenceClass {
        let Some(letter) = &self.dead_letter else {
            return FenceClass::Unknown;
        };
        match letter.classification.as_str() {
            _ if letter.error_code == "MAX_ATTEMPTS" => FenceClass::Transient,
            "transient" => FenceClass::Transient,
            "permanent" => FenceClass::Permanent,
            _ => FenceClass::Unknown,
        }
    }

    fn quarantined_at(&self) -> Option<i64> {
        self.dead_letter
            .as_ref()
            .map(|letter| letter.quarantined_at)
            .filter(|at| *at != 0)
    }

    fn error_code(&self) -> Option<&str> {
        self.dead_letter
            .as_ref()
            .map(|letter| letter.error_code.as_str())
    }
}

/// What the leader last saw of the quarantine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub transient: usize,
    pub permanent: usize,
    pub unknown: usize,
    pub dlq_entries: u64,
    pub oldest_fence_age_seconds: i64,
}

impl Snapshot {
    fn new(sites: &[FencedSite], uninspected: usize, dlq_entries: u64, now: i64) -> Self {
        let mut snapshot = Self {
            unknown: uninspected,
            dlq_entries,
            ..Self::default()
        };
        for site in sites {
            match site.class() {
                FenceClass::Transient => snapshot.transient += 1,
                FenceClass::Permanent => snapshot.permanent += 1,
                FenceClass::Unknown => snapshot.unknown += 1,
            }
        }
        let oldest = sites.iter().filter_map(FencedSite::quarantined_at).min();
        snapshot.oldest_fence_age_seconds = oldest.map_or(0, |at| ((now - at) / 1000).max(0));
        snapshot
    }

    fn report(&self) {
        let counts = [self.transient, self.permanent, self.unknown].map(|count| count as f64);
        set_gauges(
            counts,
            self.dlq_entries as f64,
            self.oldest_fence_age_seconds as f64,
        );
    }
}

/// `NaN` stops a gauge from being exported.
fn set_gauges(fenced: [f64; 3], dlq_entries: f64, oldest_age: f64) {
    for (class, count) in ["transient", "permanent", "unknown"]
        .into_iter()
        .zip(fenced)
    {
        gauge!("revalidate_quarantined_sites", "classification" => class).set(count);
    }
    gauge!("revalidate_dlq_entries").set(dlq_entries);
    gauge!("revalidate_quarantine_oldest_age_seconds").set(oldest_age);
}

/// Another leader reports the quarantine once this one stops.
struct ReportedGauges;

impl Drop for ReportedGauges {
    fn drop(&mut self) {
        set_gauges([f64::NAN; 3], f64::NAN, f64::NAN);
    }
}

pub(crate) async fn run(client: Client, context: JobContext, stop: CancellationToken) {
    let _gauges = ReportedGauges;
    let is_on = |name: &str| context.env.get(name).is_none_or(|value| value != "off");
    let retry = QuarantineRetry {
        redis: Redis::new(client, COMMAND_TIMEOUT, stop.clone()),
        retries: is_on("WISP_QUARANTINE_RETRY"),
        absence: is_on("WISP_REPO_ABSENCE").then(|| absence::Policy::from_env(&context.env)),
        clock: Clock::default(),
        stop: stop.clone(),
        context,
    };
    let mut delay = FIRST_TICK_DELAY;
    while pause(&stop, delay).await {
        match retry.tick().await {
            Ok(tick) if !stop.is_cancelled() => {
                tick.snapshot.report();
                if !tick.outcomes.is_empty() {
                    info!(context = %counts(&tick.outcomes), "[QuarantineRetry] Tick complete");
                }
                if !tick.absence.is_empty() {
                    info!(context = %counts(&tick.absence), "[RepoAbsence] Tick complete");
                }
            }
            Ok(_) => {}
            Err(_) if stop.is_cancelled() => {}
            Err(error) => {
                warn!(
                    errorKind = error_kind(&error),
                    "[QuarantineRetry] Tick failed"
                );
            }
        }
        delay = TICK_INTERVAL.mul_f64(retry.clock.jitter());
    }
}

fn counts(outcomes: &BTreeMap<&'static str, usize>) -> serde_json::Value {
    serde_json::json!(outcomes)
}

pub(crate) struct QuarantineRetry {
    pub context: JobContext,
    pub redis: Redis,
    /// False keeps the gauges but never touches a fence.
    pub retries: bool,
    pub absence: Option<absence::Policy>,
    pub clock: Clock,
    pub stop: CancellationToken,
}

#[derive(Debug)]
pub(crate) struct Tick {
    pub snapshot: Snapshot,
    pub outcomes: BTreeMap<&'static str, usize>,
    pub absence: absence::Outcomes,
}

/// Counts transitions of the retry schedule and logs each one.
#[derive(Default)]
struct Recorder(BTreeMap<&'static str, usize>);

#[derive(Default)]
struct Detail<'a> {
    attempts: Option<usize>,
    error_code: Option<&'a str>,
    refusal: Option<&'a str>,
    stage: Option<&'a str>,
    stream_id: Option<&'a str>,
}

impl Recorder {
    fn record(&mut self, outcome: &'static str, site: &SiteName, detail: Detail<'_>) {
        *self.0.entry(outcome).or_default() += 1;
        counter!("revalidate_quarantine_retries_total", "outcome" => outcome).increment(1);
        let SiteName { did, rkey, .. } = site;
        let Detail {
            attempts,
            error_code,
            refusal,
            stage,
            stream_id,
        } = detail;
        macro_rules! log {
            ($level:ident) => {
                $level!(
                    did,
                    rkey,
                    attempts,
                    streamId = stream_id,
                    refusal,
                    errorCode = error_code,
                    stage,
                    "[QuarantineRetry] {outcome}: {did}/{rkey}"
                )
            };
        }
        match outcome {
            "gave-up" | "failed" => log!(warn),
            _ => log!(info),
        }
    }
}

impl QuarantineRetry {
    fn work(&self) -> &SharedWork {
        &self.context.work
    }

    /// One bounded pass: count fences, settle finished repairs, attempt a few that are due.
    pub async fn tick(&self) -> Result<Tick> {
        let (fields, complete) = self.scan_fences().await?;
        let inspected = &fields[..fields.len().min(MAX_INSPECTED_FENCES)];
        let (sites, invalid) = self.inspect(inspected).await?;
        let dlq_entries = self
            .redis
            .run(cmd("XLEN").arg(&self.context.options.dlq_stream))
            .await?;
        let uninspected = invalid + fields.len() - inspected.len();
        let snapshot = Snapshot::new(&sites, uninspected, dlq_entries, self.clock.now());
        if !complete {
            warn!("[QuarantineRetry] Fence scan stopped at its bound; counts are partial");
        }
        let mut recorder = Recorder::default();
        // Sites without a live retry schedule: never retryable, given up, or retries switched off.
        let idle = if self.retries {
            self.retry(sites, &mut recorder).await?
        } else {
            sites
        };
        let absence = match self.absence {
            Some(policy) if !self.stop.is_cancelled() => {
                let check = AbsenceCheck {
                    redis: self.redis.clone(),
                    work: self.work().clone(),
                    options: self.context.options.clone(),
                    policy,
                    clock: self.clock.clone(),
                    stop: self.stop.clone(),
                };
                let candidate = |site: FencedSite| Candidate {
                    name: site.name,
                    fence: Some(site.fence),
                    generation: site.generation,
                };
                check.run(idle.into_iter().map(candidate).collect()).await?
            }
            _ => absence::Outcomes::new(),
        };
        Ok(Tick {
            snapshot,
            outcomes: recorder.0,
            absence,
        })
    }

    /// Bounded SCAN of fence keys; false when it stopped at the bound.
    async fn scan_fences(&self) -> Result<(Vec<String>, bool)> {
        let mut fields = HashSet::new();
        let mut cursor = "0".to_string();
        for _ in 0..MAX_SCAN_CALLS {
            let mut scan = cmd("SCAN");
            scan.arg(&cursor)
                .arg("MATCH")
                .arg(format!("{QUARANTINE_KEY_PREFIX}*"));
            let (next, keys): (String, Vec<String>) =
                self.redis.run(scan.arg("COUNT").arg(SCAN_COUNT)).await?;
            let suffix = |key: &String| key.strip_prefix(QUARANTINE_KEY_PREFIX).map(String::from);
            fields.extend(keys.iter().filter_map(suffix));
            cursor = next;
            if cursor == "0" {
                return Ok((fields.into_iter().collect(), true));
            }
        }
        Ok((fields.into_iter().collect(), false))
    }

    /// The fenced sites among `fields`, and how many fields name no site.
    async fn inspect(&self, fields: &[String]) -> Result<(Vec<FencedSite>, usize)> {
        let mut sites = Vec::new();
        let mut invalid = 0;
        for chunk in fields.chunks(MGET_CHUNK) {
            let names: Vec<_> = chunk
                .iter()
                .filter_map(|field| SiteName::parse(field))
                .collect();
            invalid += chunk.len() - names.len();
            if names.is_empty() {
                continue;
            }
            let keys: Vec<_> = names
                .iter()
                .flat_map(|name| {
                    [
                        name.fence_key(),
                        quarantine_generation_key(&name.did, &name.rkey),
                    ]
                })
                .collect();
            let state_fields: Vec<_> = names.iter().map(|name| name.field.as_str()).collect();
            let values = self.redis.mget(&keys).await?;
            let states = self.redis.hmget(STATE_KEY, &state_fields).await?;
            let (pairs, _) = values.as_chunks::<2>();
            for ((name, [fence, generation]), state) in names.into_iter().zip(pairs).zip(states) {
                // Cleared between SCAN and MGET: no longer fenced.
                let Some(fence) = fence.clone() else {
                    continue;
                };
                let generation = generation.clone();
                let dead_letter = match &generation {
                    Some(id) => {
                        self.redis
                            .entry(&self.context.options.dlq_stream, id)
                            .await?
                    }
                    None => None,
                };
                sites.push(FencedSite {
                    name,
                    fence,
                    generation,
                    dead_letter: dead_letter.map(DeadLetter::from_fields),
                    state: load_state(state.as_deref()),
                });
            }
        }
        Ok((sites, invalid))
    }

    /// Advance every schedule and attempt the most overdue repairs. Returns the sites no schedule
    /// is working on.
    async fn retry(
        &self,
        sites: Vec<FencedSite>,
        recorder: &mut Recorder,
    ) -> Result<Vec<FencedSite>> {
        let fenced = sites.iter().map(|site| site.name.field.as_str()).collect();
        self.settle_unfenced(&fenced, recorder).await?;
        let mut idle = Vec::new();
        let mut due = Vec::new();
        for site in sites {
            match self.advance(&site, recorder).await? {
                Some(state) if !state.gave_up => {
                    if self.clock.now() >= state.next_at {
                        due.push((site, state));
                    }
                }
                _ => idle.push(site),
            }
        }
        due.sort_by_key(|(_, state)| state.next_at);
        for (site, state) in due.into_iter().take(RETRIES_PER_TICK) {
            if self.stop.is_cancelled() {
                break;
            }
            if let Err(error) = self.attempt(&site, state, recorder).await
                && !self.stop.is_cancelled()
            {
                warn!(
                    errorKind = error_kind(&error),
                    "[QuarantineRetry] Attempt failed before release for {}/{}",
                    site.name.did,
                    site.name.rkey
                );
            }
        }
        Ok(idle)
    }

    async fn has_receipt(&self, token: &str) -> Result<bool> {
        let key = receipt_key(&self.context.options.revalidate_stream, token);
        Ok(self.redis.get(&key).await?.is_some())
    }

    async fn save(&self, site: &SiteName, state: Option<&RetryState>) -> Result<()> {
        save_state(&self.redis, STATE_KEY, &site.field, state).await
    }

    /// Resolve a finished attempt, start or end the schedule, and persist only what changed.
    async fn advance(
        &self,
        site: &FencedSite,
        recorder: &mut Recorder,
    ) -> Result<Option<RetryState>> {
        let mut state = site.state.clone();
        let detail = |state: &RetryState| Detail {
            attempts: Some(state.attempts),
            error_code: site.error_code(),
            ..Detail::default()
        };
        if let Some(repair) = state.take_if(|state| state.token.is_some()) {
            if self
                .has_receipt(repair.token.as_deref().unwrap_or_default())
                .await?
            {
                // Repaired, then fenced again by a later failure: a new incident.
                recorder.record("recovered", &site.name, Detail::default());
            } else {
                // The worker quarantined the repair again. The attempt was counted when it was
                // enqueued, and the fence now holds the repair's version, so the schedule adopts it.
                recorder.record("failed", &site.name, detail(&repair));
                state = Some(RetryState {
                    fence: site.fence.clone(),
                    token: None,
                    ..repair
                });
            }
        }
        let retryable = site.class() == FenceClass::Transient;
        state = match state.filter(|state| state.fence == site.fence) {
            None => retryable.then(|| {
                let since = site.quarantined_at().unwrap_or_else(|| self.clock.now());
                let next_at = self.clock.retry_at(since, 0);
                let fence = site.fence.clone();
                RetryState {
                    fence,
                    attempts: 0,
                    next_at,
                    token: None,
                    gave_up: false,
                }
            }),
            Some(state)
                if !state.gave_up && (!retryable || state.attempts >= SCHEDULE_MS.len()) =>
            {
                recorder.record("gave-up", &site.name, detail(&state));
                Some(RetryState {
                    gave_up: true,
                    ..state
                })
            }
            unchanged => unchanged,
        };
        if state != site.state {
            self.save(&site.name, state.as_ref()).await?;
        }
        Ok(state)
    }

    /// Retry states whose fence is gone: a repair that completed, or a fence a newer record cleared.
    async fn settle_unfenced(&self, fenced: &HashSet<&str>, recorder: &mut Recorder) -> Result<()> {
        let mut unfenced = Vec::new();
        let mut cursor = "0".to_string();
        loop {
            let (next, page) = self.redis.hscan(STATE_KEY, &cursor, MGET_CHUNK).await?;
            unfenced.extend(
                page.into_iter()
                    .filter(|(field, _)| !fenced.contains(field.as_str())),
            );
            cursor = next;
            if cursor == "0" || unfenced.len() >= MAX_RETRY_STATES {
                break;
            }
        }
        for chunk in unfenced.chunks(MGET_CHUNK) {
            let keys: Vec<_> = chunk
                .iter()
                .map(|(field, _)| format!("{QUARANTINE_KEY_PREFIX}{field}"))
                .collect();
            for ((field, raw), fence) in chunk.iter().zip(self.redis.mget(&keys).await?) {
                // Fenced beyond this tick's inspection cap: leave it for a later tick.
                if fence.is_some() {
                    continue;
                }
                let state = load_state::<RetryState>(Some(raw));
                if let (Some(name), Some(state)) = (SiteName::parse(field), state)
                    && let Some(token) = &state.token
                {
                    if self.has_receipt(token).await? {
                        let attempts = Some(state.attempts);
                        let detail = Detail {
                            attempts,
                            ..Detail::default()
                        };
                        recorder.record("recovered", &name, detail);
                    } else if self.clock.now() < state.next_at {
                        // Still in the worker; every delay after an attempt outlasts its retries.
                        continue;
                    }
                }
                self.redis.hdel(STATE_KEY, field).await?;
            }
        }
        Ok(())
    }

    async fn attempt(
        &self,
        site: &FencedSite,
        state: RetryState,
        recorder: &mut Recorder,
    ) -> Result<()> {
        let name = &site.name;
        let options = &self.context.options;
        let (stream, group) = (&options.revalidate_stream, &options.group);
        if assert_repair_worker(&self.redis, stream, group)
            .await
            .is_err()
        {
            return self.defer(site, state, "refused-worker", recorder).await;
        }
        let snapshot = FenceSnapshot::read(&self.redis, &name.did, &name.rkey).await?;
        if snapshot.fence.as_ref() != Some(&site.fence) || snapshot.generation != site.generation {
            let refusal = Some("changed-fence");
            recorder.record(
                "skipped",
                name,
                Detail {
                    refusal,
                    ..Detail::default()
                },
            );
            return Ok(());
        }

        let attempts = state.attempts + 1;
        let preflight = self
            .work()
            .preflight(
                &name.did,
                &name.rkey,
                &self.stop,
                PREFLIGHT_DEADLINE,
                PREFLIGHT_BYTE_BUDGET,
            )
            .await;
        // A stopping leader is not a failed attempt.
        if self.stop.is_cancelled() {
            return Ok(());
        }
        let next = RetryState {
            fence: state.fence.clone(),
            attempts,
            next_at: self.clock.retry_at(self.clock.now(), attempts),
            token: None,
            gave_up: false,
        };
        let verified = match preflight {
            Ok(verified) => verified,
            Err(error) => {
                let failure = classify(&error);
                let gave_up = failure.class == Class::Permanent || attempts >= SCHEDULE_MS.len();
                self.save(name, Some(&RetryState { gave_up, ..next }))
                    .await?;
                let detail = Detail {
                    attempts: Some(attempts),
                    error_code: Some(&failure.code),
                    stage: Some("preflight"),
                    ..Detail::default()
                };
                recorder.record(if gave_up { "gave-up" } else { "failed" }, name, detail);
                return Ok(());
            }
        };

        // Saved before the release, so a lost reply still counts the attempt and its receipt still
        // proves recovery.
        let token = new_token();
        self.save(
            name,
            Some(&RetryState {
                token: Some(token.clone()),
                ..next
            }),
        )
        .await?;
        let request = VerifiedRepairRequest {
            token,
            record_cid: verified.record_cid,
            manifest_fingerprint: verified.manifest_fingerprint,
        };
        let max_len = options.stream_max_len;
        let site_key = (name.did.as_str(), name.rkey.as_str());
        let released = release_and_enqueue(
            &self.redis,
            stream,
            group,
            max_len,
            site_key,
            &snapshot,
            &request,
        );
        match released.await {
            Ok(Release::Enqueued(id)) => {
                let detail = Detail {
                    attempts: Some(attempts),
                    stream_id: Some(&id),
                    ..Detail::default()
                };
                recorder.record("retrying", name, detail);
                Ok(())
            }
            Ok(Release::Refused(refusal)) if refusal.starts_with("changed-") => {
                // A newer record or quarantine won the race; leave the fence to it.
                self.save(name, Some(&state)).await?;
                recorder.record(
                    "skipped",
                    name,
                    Detail {
                        refusal: Some(&refusal),
                        ..Detail::default()
                    },
                );
                Ok(())
            }
            Ok(Release::Refused(refusal)) => self.defer(site, state, &refusal, recorder).await,
            Err(error) => {
                warn!(
                    errorKind = error_kind(&error),
                    "[QuarantineRetry] Repair enqueue outcome unknown for {}/{}",
                    name.did,
                    name.rkey
                );
                Ok(())
            }
        }
    }

    /// Try again later without counting an attempt.
    async fn defer(
        &self,
        site: &FencedSite,
        state: RetryState,
        refusal: &str,
        recorder: &mut Recorder,
    ) -> Result<()> {
        let next_at = self.clock.retry_at(self.clock.now(), 0);
        self.save(&site.name, Some(&RetryState { next_at, ..state }))
            .await?;
        let detail = Detail {
            refusal: Some(refusal),
            ..Detail::default()
        };
        recorder.record("deferred", &site.name, detail);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(classification: &str, error_code: &str, quarantined_at: i64) -> FencedSite {
        FencedSite {
            name: SiteName::parse("did%3Aplc%3Aa/site").unwrap(),
            fence: String::new(),
            generation: None,
            dead_letter: Some(DeadLetter {
                classification: classification.into(),
                error_code: error_code.into(),
                quarantined_at,
            }),
            state: None,
        }
    }

    #[test]
    fn only_transient_failures_and_exhausted_attempts_are_retryable() {
        assert_eq!(
            site("transient", "FETCH_FAILED", 1).class(),
            FenceClass::Transient
        );
        assert_eq!(
            site("permanent", "MAX_ATTEMPTS", 1).class(),
            FenceClass::Transient
        );
        assert_eq!(
            site("permanent", "INVALID_RECORD", 1).class(),
            FenceClass::Permanent
        );
        assert_eq!(site("", "", 1).class(), FenceClass::Unknown);
        let unreadable = FencedSite {
            dead_letter: None,
            ..site("", "", 1)
        };
        assert_eq!(unreadable.class(), FenceClass::Unknown);
    }

    #[test]
    fn the_schedule_is_jittered_by_a_tenth_either_way() {
        let at = |random: f64| Clock {
            now: Arc::new(|| 0),
            random: Arc::new(move || random),
        };
        for (attempts, minutes) in [(0, 15), (1, 60), (2, 360), (3, 1440), (9, 1440)] {
            let base = minutes * MINUTE_MS;
            assert_eq!(at(0.5).retry_at(7, attempts), 7 + base);
            assert_eq!(at(0.0).retry_at(0, attempts), base * 9 / 10);
            assert_eq!(at(1.0).retry_at(0, attempts), base * 11 / 10);
        }
    }

    #[test]
    fn only_exact_encoded_names_are_sites() {
        let name = SiteName::parse("did%3Aplc%3Aabc/my-site").unwrap();
        assert_eq!(
            (name.did.as_str(), name.rkey.as_str()),
            ("did:plc:abc", "my-site")
        );
        let web = SiteName::parse("did%3Aweb%3Alocalhost%253A8000/site").unwrap();
        assert_eq!(web.did, "did:web:localhost%3A8000");
        for field in [
            "",
            "/site",
            "did%3Aplc%3Aabc",
            "did%3Aplc%3Aabc/",
            "did%3Aplc%3Aabc/a/b",
            "did%3Aplc%3Aabc/a%2Fb",
            "did%3Aplc%3Aabc/..",
            "did%3Aplc%3Aabc/%zz",
            "did%3Aplc%3Aabc/%FF",
            "alice.test/site",
        ] {
            assert_eq!(SiteName::parse(field), None, "{field}");
        }
    }

    #[test]
    fn a_snapshot_counts_classes_and_the_oldest_dead_letter() {
        let sites = [
            site("transient", "", 9_000),
            site("permanent", "", 4_000),
            FencedSite {
                dead_letter: None,
                ..site("", "", 0)
            },
        ];
        let expected = Snapshot {
            transient: 1,
            permanent: 1,
            unknown: 3,
            dlq_entries: 7,
            oldest_fence_age_seconds: 6,
        };
        assert_eq!(Snapshot::new(&sites, 2, 7, 10_500), expected);
        assert_eq!(Snapshot::new(&[], 0, 0, 1), Snapshot::default());
    }

    #[test]
    fn retry_states_keep_the_typescript_format() {
        let raw = r#"{"fence":"","attempts":1,"nextAt":5,"token":"t"}"#;
        let state = load_state::<RetryState>(Some(raw)).unwrap();
        assert_eq!(serde_json::to_string(&state).unwrap(), raw);
        let gave_up = RetryState {
            token: None,
            gave_up: true,
            ..state
        };
        let raw = r#"{"fence":"","attempts":1,"nextAt":5,"gaveUp":true}"#;
        assert_eq!(serde_json::to_string(&gave_up).unwrap(), raw);
        for raw in [
            "",
            "null",
            r#"{"fence":1,"attempts":1,"nextAt":5}"#,
            r#"{"fence":""}"#,
        ] {
            assert_eq!(load_state::<RetryState>(Some(raw)), None);
        }
    }
}

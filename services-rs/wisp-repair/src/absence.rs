//! Releases revalidation fences of sites whose owner's repo is gone from its PDS.
//!
//! A fence makes hosting fail closed with 503 on a cache miss, and only a newer record or a
//! verified repair clears it. When the owner's repo was deleted, deactivated for good or moved
//! without its data, neither ever comes, so the site answers 503 forever. This check probes fenced
//! sites that the retry schedule is not working on by resolving the DID afresh and asking the PDS
//! it names for the record.
//!
//! `RepoNotFound` counts only on separate probes of the same PDS, at least half a probe interval
//! apart, and confirms only after `min_checks` of them spanning `min_span`: a migration or PDS
//! outage can look the same for a while. A different PDS restarts the count, the repo answering
//! resets it, and anything else (5xx, timeouts, RepoDeactivated, RepoTakendown) neither counts nor
//! resets. A DID the PLC directory reports tombstoned confirms at once. Confirming marks the site
//! absent the way a confirmed `RecordNotFound` does, or tombstones a site with no cache row, and
//! then releases the exact fence it saw, so hosting answers 404. Nothing here deletes files or
//! touches domain claims.
//!
//! Confirmed sites stay watched: if the repo answers again, the absence mark is cleared and a
//! storage-miss repair is enqueued, so the normal path materializes the site again.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use anyhow::Result;
use metrics::counter;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use wisp_at::{RepoProbe, Resources};
use wisp_cache::revalidate::{self, quarantine_key};
use wisp_runtime::Env;

use crate::config::number;
use crate::conn::{Redis, eval};
use crate::policy::error_kind;
use crate::protocol::quarantine_generation_key;
use crate::quarantine::{Clock, MGET_CHUNK, SiteName, lenient_ms, load_state, save_state};
use crate::queue::QueueOptions;
use crate::work::SharedWork;

const HOUR_MS: f64 = 3_600_000.0;
/// One hash field per probed site, as in the fence key; the leader is its only writer.
pub(crate) const STATE_KEY: &str = "wisp:revalidate:repo-absence";
const PROBES_PER_TICK: usize = 10;
const MAX_STATES: usize = 5_000;
const PROBE_DEADLINE: Duration = Duration::from_secs(60);
const PROBE_BYTE_BUDGET: u64 = 4 * 1024 * 1024;
const RETURNED_REASON: &str = "storage-miss:repo-returned";

/// Deletes the fence only if it and its quarantine generation are still exactly what was probed.
const RELEASE_FENCE_SCRIPT: &str = "
if redis.call('GET', KEYS[1]) ~= ARGV[1] then return 0 end
local generation = redis.call('GET', KEYS[2])
if (ARGV[2] == '0' and generation ~= false) or (ARGV[2] == '1' and generation ~= ARGV[3]) then return 0 end
redis.call('DEL', KEYS[1])
return 1
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Policy {
    /// `RepoNotFound` answers needed before a repo counts as gone.
    pub min_checks: u32,
    /// Minimum time between the first and the confirming answer.
    pub min_span_ms: i64,
    /// Delay between probes of one site.
    pub probe_interval_ms: i64,
}

impl Policy {
    /// Values below the floors (2 checks, 1 hour, 15 minutes) or unparsable ones keep the default,
    /// so a typo can never make one answer enough.
    pub fn from_env(env: &Env) -> Self {
        let read = |name: &str, fallback: f64, floor: f64| {
            let value = env.get(name).and_then(|value| number(value));
            value.filter(|value| *value >= floor).unwrap_or(fallback)
        };
        let hours = |name, fallback, floor| (read(name, fallback, floor) * HOUR_MS) as i64;
        Self {
            min_checks: read("WISP_REPO_ABSENCE_MIN_CHECKS", 3.0, 2.0) as u32,
            min_span_ms: hours("WISP_REPO_ABSENCE_MIN_HOURS", 24.0, 1.0),
            probe_interval_ms: hours("WISP_REPO_ABSENCE_PROBE_HOURS", 8.0, 0.25),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct State {
    /// PDS that gave every counted answer; `None` before the first, or for a tombstoned DID.
    #[serde(default)]
    pds: Option<String>,
    checks: u32,
    #[serde(deserialize_with = "lenient_ms")]
    first_at: i64,
    #[serde(default, deserialize_with = "lenient_ms")]
    last_at: i64,
    #[serde(deserialize_with = "lenient_ms")]
    next_at: i64,
    /// Set once the site was marked absent and its fence released.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmed_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Action {
    Counted,
    Reset,
    Confirmed,
    Restored,
    Unchanged,
    Refused,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Self::Counted => "counted",
            Self::Reset => "reset",
            Self::Confirmed => "confirmed",
            Self::Restored => "restored",
            Self::Unchanged => "unchanged",
            Self::Refused => "refused",
        }
    }
}

/// What one probe answer means for a site's absence count.
fn decide(state: Option<&State>, probe: &RepoProbe, now: i64, policy: &Policy) -> (Action, State) {
    let next_at = now + policy.probe_interval_ms;
    let known = state.cloned().unwrap_or_default();
    let confirmed = known.confirmed_at.is_some();
    let counting = known.checks > 0;
    let cleared = State {
        next_at,
        ..State::default()
    };
    let unchanged = (
        Action::Unchanged,
        State {
            next_at,
            ..known.clone()
        },
    );
    match probe {
        RepoProbe::Present if confirmed => (Action::Restored, cleared),
        RepoProbe::Present if counting => (Action::Reset, cleared),
        // The repo exists, so it is not gone; a missing record is the absent-site sweeper's business.
        RepoProbe::RecordAbsent { .. } if counting || confirmed => (Action::Reset, cleared),
        RepoProbe::Present | RepoProbe::RecordAbsent { .. } => (Action::Unchanged, cleared),
        RepoProbe::Unavailable { .. } => unchanged,
        RepoProbe::DidTombstoned | RepoProbe::RepoAbsent { .. } if confirmed => unchanged,
        RepoProbe::DidTombstoned => {
            let first_at = if known.first_at == 0 {
                now
            } else {
                known.first_at
            };
            let checks = known.checks + 1;
            let confirmed_at = Some(now);
            let state = State {
                pds: None,
                checks,
                first_at,
                last_at: now,
                next_at,
                confirmed_at,
            };
            (Action::Confirmed, state)
        }
        RepoProbe::RepoAbsent { pds } => {
            if !counting || known.pds.as_ref() != Some(pds) {
                let action = if counting {
                    Action::Reset
                } else {
                    Action::Counted
                };
                let first = State {
                    pds: Some(pds.clone()),
                    checks: 1,
                    first_at: now,
                    last_at: now,
                    ..cleared
                };
                return (action, first);
            }
            if now - known.last_at < policy.probe_interval_ms / 2 {
                return unchanged;
            }
            let counted = State {
                checks: known.checks + 1,
                last_at: now,
                next_at,
                ..known
            };
            let is_gone =
                counted.checks >= policy.min_checks && now - counted.first_at >= policy.min_span_ms;
            if is_gone {
                (
                    Action::Confirmed,
                    State {
                        confirmed_at: Some(now),
                        ..counted
                    },
                )
            } else {
                (Action::Counted, counted)
            }
        }
    }
}

/// A fenced site the retry schedule is not working on, or (without a fence) a confirmed site under
/// watch.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub name: SiteName,
    pub fence: Option<String>,
    pub generation: Option<String>,
}

pub(crate) type Outcomes = BTreeMap<&'static str, usize>;

pub(crate) struct AbsenceCheck {
    pub redis: Redis,
    pub work: SharedWork,
    pub options: QueueOptions,
    pub policy: Policy,
    pub clock: Clock,
    pub stop: CancellationToken,
}

impl AbsenceCheck {
    /// One bounded pass over due sites among `fenced` and the confirmed sites under watch.
    pub async fn run(&self, fenced: Vec<Candidate>) -> Result<Outcomes> {
        let mut candidates = Vec::new();
        for chunk in fenced.chunks(MGET_CHUNK) {
            let fields: Vec<_> = chunk.iter().map(|site| site.name.field.as_str()).collect();
            let states = self.redis.hmget(STATE_KEY, &fields).await?;
            let states = states.iter().map(|raw| load_state::<State>(raw.as_deref()));
            candidates.extend(chunk.iter().cloned().zip(states));
        }
        let fields = fenced.iter().map(|site| site.name.field.as_str()).collect();
        for (site, state) in self.watched(&fields).await? {
            candidates.push((site, Some(state)));
        }
        let now = self.clock.now();
        candidates.retain(|(_, state)| state.as_ref().is_none_or(|state| state.next_at <= now));
        candidates.sort_by_key(|(_, state)| state.as_ref().map_or(0, |state| state.next_at));
        candidates.truncate(PROBES_PER_TICK);

        let mut outcomes = Outcomes::new();
        for (site, state) in candidates {
            if self.stop.is_cancelled() {
                break;
            }
            let resources = Resources::new(
                Some(PROBE_DEADLINE),
                Some(PROBE_BYTE_BUDGET),
                Some(&self.stop),
            );
            let probe = self
                .work
                .probe_repo(&site.name.did, &site.name.rkey, &resources)
                .await;
            if self.stop.is_cancelled() {
                break;
            }
            let action = self.apply(&site, state, &probe).await?;
            *outcomes.entry(action.as_str()).or_default() += 1;
        }
        Ok(outcomes)
    }

    async fn apply(
        &self,
        site: &Candidate,
        state: Option<State>,
        probe: &RepoProbe,
    ) -> Result<Action> {
        let SiteName { field, did, rkey } = &site.name;
        let now = self.clock.now();
        let (mut action, mut next) = decide(state.as_ref(), probe, now, &self.policy);
        let retry_at = now + self.policy.probe_interval_ms;
        let gone = matches!(
            probe,
            RepoProbe::RepoAbsent { .. } | RepoProbe::DidTombstoned
        );
        let mut failure = None;
        // Also releases again when a confirmed site was fenced again.
        if gone
            && next.confirmed_at.is_some()
            && (action == Action::Confirmed || site.fence.is_some())
        {
            let released = self.confirm(site).await.unwrap_or_else(|error| {
                failure = Some(error_kind(&error));
                false
            });
            action = if released {
                Action::Confirmed
            } else {
                Action::Refused
            };
            if !released {
                // Keep the count but not the confirmation, so the next absent answer confirms again.
                next = State {
                    confirmed_at: None,
                    next_at: retry_at,
                    ..next
                };
            }
        } else if action == Action::Restored
            && let Err(error) = self.restore(did, rkey).await
        {
            failure = Some(error_kind(&error));
            // Stay confirmed so the next probe restores again.
            next = State {
                next_at: retry_at,
                ..state.unwrap_or(next)
            };
            action = Action::Refused;
        }
        if self.stop.is_cancelled() {
            // The interrupted effect is unknown; probe again from the saved state.
            return Ok(Action::Unchanged);
        }
        report(site, probe, action, next.checks, failure);
        save_state(&self.redis, STATE_KEY, field, Some(&next)).await?;
        Ok(action)
    }

    /// Mark the site absent (or tombstone a missing row), tell hosting, then release the fence it
    /// was probed under.
    async fn confirm(&self, site: &Candidate) -> Result<bool> {
        let (did, rkey) = (&site.name.did, &site.name.rkey);
        let key = quarantine_key(did, rkey);
        if self.redis.get(&key).await? != site.fence {
            return Ok(false);
        }
        if self.work.mark_absent(did, rkey).await?.is_none() {
            self.work.tombstone_missing(did, rkey).await?;
        }
        self.work.publish_update(did, rkey).await;
        let Some(fence) = &site.fence else {
            return Ok(true);
        };
        let generation = site.generation.as_deref();
        let command = eval(
            RELEASE_FENCE_SCRIPT,
            &[&key, &quarantine_generation_key(did, rkey)],
            &[
                fence,
                if generation.is_some() { "1" } else { "0" },
                generation.unwrap_or_default(),
            ],
        );
        Ok(self.redis.run_once::<i64>(&command).await? == 1)
    }

    async fn restore(&self, did: &str, rkey: &str) -> Result<()> {
        self.work.clear_absent(did, rkey).await?;
        self.work.publish_update(did, rkey).await;
        // The producer script hosting uses, which respects a fence and existing work.
        let mut connection = self.redis.connection().await?;
        let request = revalidate::Request {
            stream: &self.options.revalidate_stream,
            max_len: self.options.stream_max_len,
            dedupe_ttl_seconds: self.options.dedupe_ttl_seconds,
            did,
            rkey,
            reason: RETURNED_REASON,
        };
        let enqueued = revalidate::enqueue_site(&mut connection, &request).await?;
        info!(
            ?enqueued,
            "[RepoAbsence] Repo answers again; repair enqueued: {did}/{rkey}"
        );
        Ok(())
    }

    /// Confirmed sites without a fence. Unconfirmed counts whose fence is gone (cleared by a newer
    /// record) are forgotten.
    async fn watched(&self, fenced: &HashSet<&str>) -> Result<Vec<(Candidate, State)>> {
        let mut unfenced = Vec::new();
        let mut cursor = "0".to_string();
        loop {
            let (next, page) = self.redis.hscan(STATE_KEY, &cursor, MGET_CHUNK).await?;
            for (field, raw) in page {
                if fenced.contains(field.as_str()) {
                    continue;
                }
                match SiteName::parse(&field) {
                    Some(name) => unfenced.push((name, load_state::<State>(Some(&raw)))),
                    None => self.redis.hdel(STATE_KEY, &field).await?,
                }
            }
            cursor = next;
            if cursor == "0" || unfenced.len() >= MAX_STATES {
                break;
            }
        }
        let mut watched = Vec::new();
        for chunk in unfenced.chunks(MGET_CHUNK) {
            let keys: Vec<_> = chunk
                .iter()
                .map(|(name, _)| quarantine_key(&name.did, &name.rkey))
                .collect();
            for ((name, state), fence) in chunk.iter().zip(self.redis.mget(&keys).await?) {
                // Fenced beyond this tick's inspection cap: leave it for a later tick.
                if fence.is_some() {
                    continue;
                }
                match state {
                    Some(state) if state.confirmed_at.is_some() => {
                        let site = Candidate {
                            name: name.clone(),
                            fence: None,
                            generation: None,
                        };
                        watched.push((site, state.clone()));
                    }
                    _ => self.redis.hdel(STATE_KEY, &name.field).await?,
                }
            }
        }
        Ok(watched)
    }
}

fn report(
    site: &Candidate,
    probe: &RepoProbe,
    action: Action,
    checks: u32,
    failure: Option<&'static str>,
) {
    let (kind, pds, reason) = match probe {
        RepoProbe::Present => ("present", None, None),
        RepoProbe::RecordAbsent { pds } => ("record-absent", Some(pds), None),
        RepoProbe::RepoAbsent { pds } => ("repo-absent", Some(pds), None),
        RepoProbe::DidTombstoned => ("did-tombstoned", None, None),
        RepoProbe::Unavailable { reason } => ("unavailable", None, Some(reason.to_string())),
    };
    let label = action.as_str();
    counter!("revalidate_repo_absence_probes_total", "probe" => kind, "action" => label)
        .increment(1);
    let SiteName { did, rkey, .. } = &site.name;
    match action {
        Action::Unchanged => {}
        Action::Refused => warn!(
            probe = kind,
            checks,
            errorKind = failure,
            reason,
            pds,
            "[RepoAbsence] {label}: {did}/{rkey}"
        ),
        _ => info!(
            probe = kind,
            checks, reason, pds, "[RepoAbsence] {label}: {did}/{rkey}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;
    const OLD_PDS: &str = "https://pds.old.example";
    const NEW_PDS: &str = "https://pds.new.example";

    fn policy() -> Policy {
        Policy::from_env(&Env::new())
    }

    fn gone(pds: &str) -> RepoProbe {
        RepoProbe::RepoAbsent { pds: pds.into() }
    }

    fn down() -> RepoProbe {
        RepoProbe::Unavailable {
            reason: "HTTP_503".into(),
        }
    }

    /// Feed answers `interval` apart, starting at t=0, and return every decision.
    fn run(answers: &[RepoProbe], interval: i64) -> Vec<(Action, State)> {
        let mut state = None;
        let decide_next = |(index, answer)| {
            let decision = decide(state.as_ref(), answer, index as i64 * interval, &policy());
            state = Some(decision.1.clone());
            decision
        };
        answers.iter().enumerate().map(decide_next).collect()
    }

    fn actions(answers: &[RepoProbe]) -> Vec<Action> {
        run(answers, 8 * HOUR)
            .into_iter()
            .map(|(action, _)| action)
            .collect()
    }

    #[test]
    fn confirms_only_after_the_minimum_checks_spanning_the_minimum_duration() {
        use Action::*;
        let answers = [gone(OLD_PDS), gone(OLD_PDS), gone(OLD_PDS), gone(OLD_PDS)];
        assert_eq!(actions(&answers), [Counted, Counted, Counted, Confirmed]);
        let expected = State {
            pds: Some(OLD_PDS.into()),
            checks: 4,
            first_at: 0,
            last_at: 24 * HOUR,
            next_at: 32 * HOUR,
            confirmed_at: Some(24 * HOUR),
        };
        assert_eq!(run(&answers, 8 * HOUR)[3].1, expected);
    }

    #[test]
    fn one_answer_never_confirms_however_old_the_first_sighting() {
        let first = run(&[gone(OLD_PDS)], 0).remove(0).1;
        let (action, state) = decide(Some(&first), &gone(OLD_PDS), 30 * 24 * HOUR, &policy());
        assert_eq!((action, state.checks), (Action::Counted, 2));
    }

    #[test]
    fn answers_closer_than_half_an_interval_count_once() {
        let answers: Vec<_> = (0..30).map(|_| gone(OLD_PDS)).collect();
        assert!(
            run(&answers, 60_000)
                .iter()
                .all(|(_, state)| state.checks == 1)
        );
    }

    #[test]
    fn another_pds_restarts_the_count_and_an_answering_repo_resets_it() {
        use Action::*;
        let moved = [OLD_PDS, OLD_PDS, NEW_PDS, NEW_PDS, NEW_PDS, NEW_PDS].map(gone);
        assert_eq!(
            actions(&moved),
            [Counted, Counted, Reset, Counted, Counted, Confirmed]
        );
        let landed = [
            gone(OLD_PDS),
            gone(OLD_PDS),
            RepoProbe::Present,
            gone(OLD_PDS),
        ];
        assert_eq!(actions(&landed), [Counted, Counted, Reset, Counted]);
        let no_record = [
            gone(OLD_PDS),
            RepoProbe::RecordAbsent {
                pds: OLD_PDS.into(),
            },
        ];
        assert_eq!(actions(&no_record), [Counted, Reset]);
    }

    #[test]
    fn an_outage_neither_counts_nor_resets() {
        let decisions = run(&[gone(OLD_PDS), down(), down(), down()], 8 * HOUR);
        assert!(
            decisions[1..]
                .iter()
                .all(|(action, _)| *action == Action::Unchanged)
        );
        let state = &decisions[3].1;
        assert_eq!((state.checks, state.first_at), (1, 0));
        let (action, resumed) = decide(Some(state), &gone(OLD_PDS), 48 * HOUR, &policy());
        assert_eq!(action, Action::Counted);
        let (action, _) = decide(Some(&resumed), &gone(OLD_PDS), 56 * HOUR, &policy());
        assert_eq!(action, Action::Confirmed);
    }

    #[test]
    fn a_tombstoned_did_confirms_at_once() {
        let (action, state) = run(&[RepoProbe::DidTombstoned], 0).remove(0);
        assert_eq!(
            (action, state.confirmed_at, state.pds),
            (Action::Confirmed, Some(0), None)
        );
    }

    #[test]
    fn a_confirmed_site_stays_confirmed_until_the_repo_answers() {
        let confirmed = run(&[0; 4].map(|_| gone(OLD_PDS)), 8 * HOUR).remove(3).1;
        for probe in [gone(OLD_PDS), down(), RepoProbe::DidTombstoned] {
            let (action, state) = decide(Some(&confirmed), &probe, 72 * HOUR, &policy());
            assert_eq!(
                (action, state.confirmed_at),
                (Action::Unchanged, confirmed.confirmed_at)
            );
        }
        let (action, state) = decide(Some(&confirmed), &RepoProbe::Present, 96 * HOUR, &policy());
        assert_eq!(
            (action, state.confirmed_at, state.checks),
            (Action::Restored, None, 0)
        );
    }

    #[test]
    fn the_policy_refuses_values_below_its_floors() {
        let read = |values: [&str; 3]| {
            let names = ["MIN_CHECKS", "MIN_HOURS", "PROBE_HOURS"];
            let vars = names.map(|name| format!("WISP_REPO_ABSENCE_{name}"));
            Policy::from_env(&vars.into_iter().zip(values.map(String::from)).collect())
        };
        let tuned = Policy {
            min_checks: 5,
            min_span_ms: 72 * HOUR,
            probe_interval_ms: 12 * HOUR,
        };
        assert_eq!(read(["5", "72", "12"]), tuned);
        assert_eq!(read(["1", "0", "soon"]), policy());
    }

    #[test]
    fn states_written_by_the_typescript_service_load() {
        let raw = r#"{"pds":"https://pds.old.example","checks":4,"firstAt":1,"lastAt":2.5,"nextAt":3,"confirmedAt":4}"#;
        let state = load_state::<State>(Some(raw)).unwrap();
        assert_eq!(
            (state.checks, state.last_at, state.confirmed_at),
            (4, 2, Some(4))
        );
        let cleared = State {
            next_at: 9,
            ..State::default()
        };
        assert_eq!(
            serde_json::to_string(&cleared).unwrap(),
            r#"{"pds":null,"checks":0,"firstAt":0,"lastAt":0,"nextAt":9}"#
        );
        assert!(load_state::<State>(Some(r#"{"checks":"x"}"#)).is_none());
    }
}

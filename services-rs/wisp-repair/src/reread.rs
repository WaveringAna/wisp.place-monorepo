//! A fenced event is not proof of a repair. Keep its reread outside the ordinary stream:
//! older workers would acknowledge a fenced entry without reading the PDS.
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use redis::Client;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use wisp_at::{Lookup, Resources};
use wisp_cache::revalidate::QUARANTINE_KEY_PREFIX;
use wisp_writer::{UpdateOptions, VerifiedRepairRequest, is_taken_down};

use crate::conn::{Redis, eval};
use crate::policy::{Class, classify, error_kind};
use crate::protocol::new_token;
use crate::quarantine::{SCHEDULE_MS, STATE_KEY};
use crate::queue::{
    QueueOptions, SITE_CREATE_FAILURE_REASON, SITE_DELETE_TOMBSTONE_REASON,
    SITE_UPDATE_FAILURE_REASON,
};
use crate::repair::{fence_keys, is_exact_site};
use crate::worker::JobContext;
use crate::{now_ms, pause};

// One slot per site. A second hint during the read replaces its token, so even a successful
// completion cannot lose an update. Do not postpone queued work or skip its backoff.
const SCHEDULE: &str = "
local previous = redis.call('HGET', KEYS[2], ARGV[1])
if not previous and redis.call('ZCARD', KEYS[1]) >= tonumber(ARGV[2]) then return 0 end
local request = cjson.encode({
  token=ARGV[3], attempts=0,
  deleting=ARGV[4]=='1' or (previous and cjson.decode(previous).deleting) or false,
  fence=redis.call('GET', KEYS[3]) or cjson.null,
  version=redis.call('GET', KEYS[4]) or cjson.null,
  generation=redis.call('GET', KEYS[5]) or cjson.null})
redis.call('HSET', KEYS[2], ARGV[1], request)
redis.call('ZADD', KEYS[1], 'NX', ARGV[5], ARGV[1])
return 1
";

// Leave work in Redis through a crash. Rotate a due site behind other ready sites so
// a superseding hint (or damaged state) cannot keep the worker on one site forever.
const NEXT: &str = "
local head = redis.call('ZRANGE', KEYS[1], 0, 0, 'WITHSCORES')
if #head == 0 then return {0, 0, '', ''} end
if tonumber(head[2]) <= tonumber(ARGV[1]) then
  redis.call('ZADD', KEYS[1], tonumber(ARGV[1])+1000, head[1])
end
return {redis.call('ZCARD', KEYS[1]), tonumber(head[2]), head[1], redis.call('HGET', KEYS[2], head[1])}
";

// Compare the full request, including the token and attempt count, before any mutation.
// A new fence, even at the same revision, needs its own read. Exhaustion records a new
// DLQ generation so the existing quarantine scheduler can find the latest failure.
const FINISH: &str = "
local current = redis.call('HGET', KEYS[2], ARGV[1])
if current ~= ARGV[2] then
  if current and ARGV[3] ~= '' then redis.call('ZADD', KEYS[1], 'XX', 'GT', ARGV[5], ARGV[1]) end
  return 0
end
local request = cjson.decode(current)
local fence = redis.call('GET', KEYS[3]) or cjson.null
local version = redis.call('GET', KEYS[4]) or cjson.null
local generation = redis.call('GET', KEYS[5]) or cjson.null
local changed = fence ~= request.fence or version ~= request.version or generation ~= request.generation
if changed and (fence ~= cjson.null or ARGV[3] ~= '') then
  request.fence, request.version, request.generation = fence, version, generation
  request.attempts = 0
  redis.call('HSET', KEYS[2], ARGV[1], cjson.encode(request))
  redis.call('ZADD', KEYS[1], ARGV[5], ARGV[1])
  return 0
end
if ARGV[3] == '' then
  if not changed then redis.call('DEL', KEYS[3]) end
elseif request.attempts + 1 < tonumber(ARGV[4]) then
  request.attempts = request.attempts + 1
  redis.call('HSET', KEYS[2], ARGV[1], cjson.encode(request))
  redis.call('ZADD', KEYS[1], ARGV[5], ARGV[1])
  return 1
else
  local id = redis.call('XADD', KEYS[6], 'MAXLEN', '~', ARGV[6], '*',
    'sourceId', request.token, 'did', ARGV[7], 'rkey', ARGV[8], 'reason', 'fenced-reread',
    'errorCode', ARGV[3], 'classification', ARGV[9], 'attempts', request.attempts + 1,
    'quarantinedAt', ARGV[10])
  redis.call('SET', KEYS[3], redis.call('GET', KEYS[4]) or '', 'NX')
  redis.call('SET', KEYS[5], id)
  redis.call('HDEL', KEYS[7], ARGV[11])
end
redis.call('ZREM', KEYS[1], ARGV[1])
redis.call('HDEL', KEYS[2], ARGV[1])
return 1
";

pub(crate) fn keys(options: &QueueOptions) -> [String; 2] {
    let due = format!("{}:fenced-reread:v1", options.revalidate_stream);
    let state = format!("{due}:state");
    [due, state]
}

pub(crate) fn site_event(reason: &str) -> bool {
    matches!(
        reason,
        SITE_DELETE_TOMBSTONE_REASON | SITE_CREATE_FAILURE_REASON | SITE_UPDATE_FAILURE_REASON
    )
}

/// False means capacity, not a durable handoff.
pub(crate) async fn schedule(
    redis: &Redis,
    options: &QueueOptions,
    did: &str,
    rkey: &str,
    reason: &str,
) -> Result<bool> {
    ensure!(is_exact_site(did, rkey), "Invalid fenced site");
    let [due, state] = keys(options);
    let [fence, version, generation] = fence_keys(did, rkey);
    let deleting = reason == SITE_DELETE_TOMBSTONE_REASON;
    let saved: i64 = redis
        .run(&eval(
            SCHEDULE,
            &[&due, &state, &fence, &version, &generation],
            &[
                &format!("{did}/{rkey}"),
                &options.stream_max_len.to_string(),
                &new_token(),
                if deleting { "1" } else { "0" },
                &now_ms().to_string(),
            ],
        ))
        .await?;
    Ok(saved == 1)
}

#[derive(Deserialize)]
struct Request {
    token: String,
    attempts: u64,
    deleting: bool,
}

async fn reread(
    context: &JobContext,
    stop: &CancellationToken,
    did: &str,
    rkey: &str,
    request: &Request,
) -> Result<()> {
    let work = &context.work;
    let config = &context.config;
    let resources = Resources::new(
        Some(config.deadline),
        Some(config.transfer_budget_bytes),
        Some(stop),
    );
    let lookup = match work.site_record(did, rkey, &resources).await {
        // Nothing is served behind the fence, so it can go. Lifting the takedown reads the site.
        Err(error) if is_taken_down(&error) => {
            return work.enforce_takedown(did, rkey, resources).await;
        }
        lookup => lookup?,
    };
    match lookup {
        Lookup::Absent { confirmed: false } => anyhow::bail!("Unconfirmed site absence"),
        Lookup::Absent { confirmed: true } if !request.deleting => {
            if work.mark_absent(did, rkey).await?.is_some() {
                work.publish_update(did, rkey).await;
            }
            return resources.check().map_err(Into::into);
        }
        Lookup::Absent { confirmed: true } => {
            // Delete checks again under the site lock. If the record returned, only a strict
            // repair of the current manifest can now justify releasing the fence.
            work.delete_site(did, rkey, resources.clone()).await?;
            match work.site_record(did, rkey, &resources).await? {
                Lookup::Absent { confirmed: true } => return Ok(()),
                Lookup::Absent { confirmed: false } => anyhow::bail!("Unconfirmed site absence"),
                Lookup::Present { .. } => {}
            }
        }
        Lookup::Present { .. } => {}
    }
    let proof = work
        .preflight(
            did,
            rkey,
            stop,
            config.deadline,
            config.transfer_budget_bytes,
        )
        .await?;
    let resources = Resources::new(None, None, Some(stop));
    resources.check()?;
    // The writer requires the same current manifest under its lock and strict publication.
    let options = UpdateOptions {
        verified_repair: Some(VerifiedRepairRequest {
            token: request.token.clone(),
            record_cid: proof.record_cid,
            manifest_fingerprint: proof.manifest_fingerprint,
        }),
        resources: Some(resources),
        ..UpdateOptions::default()
    };
    work.update_site(did, rkey, options).await
}

pub(crate) async fn step(
    redis: &Redis,
    context: &JobContext,
    stop: &CancellationToken,
) -> Result<bool> {
    let options = &context.options;
    let [due, state] = keys(options);
    let now = now_ms();
    let (size, at, field, raw): (u64, i64, String, String) = redis
        .run(&eval(NEXT, &[&due, &state], &[&now.to_string()]))
        .await?;
    metrics::gauge!("revalidate_fenced_rereads").set(size as f64);
    let late = if size == 0 {
        0
    } else {
        now.saturating_sub(at).max(0)
    };
    metrics::gauge!("revalidate_fenced_reread_overdue_seconds").set(late as f64 / 1000.0);
    if size == 0 || at > now {
        return Ok(false);
    }
    let (did, rkey) = field.split_once('/').context("Malformed reread site")?;
    ensure!(is_exact_site(did, rkey), "Invalid reread site");
    let request: Request = serde_json::from_str(&raw)?;
    ensure!(
        request.attempts < u64::MAX && !request.token.is_empty(),
        "Invalid reread request"
    );
    let result = reread(context, stop, did, rkey, &request).await;
    if stop.is_cancelled() {
        return Ok(false);
    }
    let mut limit = context.config.max_attempts;
    let mut delay = context.config.retry_backoff(request.attempts + 1);
    let (code, class) = match result {
        Ok(()) => (String::new(), ""),
        Err(error) => {
            let failure = classify(&error);
            // A normal quarantine preflight cannot settle a missing record. Keep a
            // transient tombstone here through the same extended retry schedule.
            if request.deleting && failure.class == Class::Transient {
                let round = (request.attempts + 1).checked_sub(limit);
                limit += SCHEDULE_MS.len() as u64;
                if let Some(ms) = round.and_then(|i| SCHEDULE_MS.get(i as usize)) {
                    delay = Duration::from_millis(*ms as u64);
                }
            }
            warn!(
                did,
                rkey,
                errorCode = failure.code,
                attempt = request.attempts + 1,
                "[Revalidate] Fenced reread failed"
            );
            (failure.code, failure.class.as_str())
        }
    };
    let [fence, version, generation] = fence_keys(did, rkey);
    let now = now_ms();
    let finished: i64 = redis
        .run(&eval(
            FINISH,
            &[
                &due,
                &state,
                &fence,
                &version,
                &generation,
                &options.dlq_stream,
                STATE_KEY,
            ],
            &[
                &field,
                &raw,
                &code,
                &limit.to_string(),
                &(now + delay.as_millis() as i64).to_string(),
                &options.dlq_max_len.to_string(),
                did,
                rkey,
                class,
                &now.to_string(),
                fence
                    .strip_prefix(QUARANTINE_KEY_PREFIX)
                    .expect("quarantine key prefix"),
            ],
        ))
        .await?;
    if finished == 1 && code.is_empty() {
        info!(did, rkey, "[Revalidate] Completed fenced reread");
    }
    Ok(true)
}

pub(crate) async fn run(client: Client, context: JobContext, stop: CancellationToken) {
    let redis = Redis::new(client, context.config.socket_timeout, stop.clone());
    while !stop.is_cancelled() {
        match step(&redis, &context, &stop).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) if !stop.is_cancelled() => warn!(
                errorKind = error_kind(&error),
                "[Revalidate] Fenced reread queue unavailable"
            ),
            Err(_) => break,
        }
        if !pause(&stop, Duration::from_secs(1)).await {
            break;
        }
    }
}

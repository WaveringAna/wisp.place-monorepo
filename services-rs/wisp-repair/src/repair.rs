//! The verified repair of one exact site: used by the operator's `repair-site` command and by the
//! quarantine retry schedule.
//!
//! Every blob is verified from the owner's PDS first. One script then compares the site's fence,
//! reconciled version and quarantine generation with what was seen before, enqueues the repair, and
//! releases the fence last.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use redis::{Value, cmd, from_owned_redis_value};
use serde::Serialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use url::Url;
use wisp_at::At;
use wisp_cache::revalidate::{quarantine_key, site_version_key};
use wisp_projection::{Db, Publisher};
use wisp_runtime::{Env, Runtime};
use wisp_store::Store;
use wisp_writer::{VerifiedRepairRequest, VerifiedSitePreflight, Writer};
use wispplace_core::constants::SUBFS_COLLECTION;
use wispplace_core::subfs::parse_subfs_subject;

use crate::config::number;
use crate::conn::{Redis, eval};
use crate::now_ms;
use crate::protocol::{
    PROTOCOL, REPAIR_REASON, Receipt, capability_key, new_token, parse_receipt,
    quarantine_generation_key, receipt_key,
};
use crate::work::Work;

const ACTIVE_CONSUMER_IDLE_MS: u64 = 60_000;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const PREFLIGHT_DEADLINE: Duration = Duration::from_secs(600);
const PREFLIGHT_BYTE_BUDGET: u64 = 1 << 30;
const PROOF_POLL: Duration = Duration::from_millis(250);

/// All checks precede the first mutation. Enqueue first; release the exact fence last.
const RELEASE_AND_ENQUEUE_SCRIPT: &str = "
local groups = redis.call('XINFO', 'GROUPS', KEYS[3])
if #groups ~= 1 then return {'refused-group', ''} end
local groupName = nil
for i = 1, #groups[1], 2 do
  if groups[1][i] == 'name' then groupName = groups[1][i+1] end
end
if groupName ~= ARGV[4] then return {'refused-group', ''} end
local consumers = redis.call('XINFO', 'CONSUMERS', KEYS[3], ARGV[4])
local active = 0
local activeName = nil
for _, consumer in ipairs(consumers) do
  local name = nil
  local idle = nil
  for i = 1, #consumer, 2 do
    if consumer[i] == 'name' then name = consumer[i+1] end
    if consumer[i] == 'idle' then idle = tonumber(consumer[i+1]) end
  end
  if idle and idle < 60000 then active = active + 1; activeName = name end
end
if active ~= 1 or redis.call('GET', KEYS[4]) ~= ARGV[5] .. ':' .. activeName then
  return {'refused-worker', ''}
end
local fence = redis.call('GET', KEYS[1])
local version = redis.call('GET', KEYS[2])
if (ARGV[14] == '0' and fence ~= false) or (ARGV[14] == '1' and fence ~= ARGV[1]) then return {'changed-fence', ''} end
local generation = redis.call('GET', KEYS[6])
if (ARGV[15] == '0' and generation ~= false) or (ARGV[15] == '1' and generation ~= ARGV[16]) then
  return {'changed-generation', ''}
end
if (ARGV[2] == '0' and version ~= false) or (ARGV[2] == '1' and version ~= ARGV[3]) then
  return {'changed-version', ''}
end
local existing = redis.call('GET', KEYS[5])
if existing then
  local found = redis.call('XRANGE', KEYS[3], existing, existing, 'COUNT', 1)
  if #found > 0 then return {'already-pending', ''} end
end
if redis.call('XLEN', KEYS[3]) >= tonumber(ARGV[6]) then return {'capacity', ''} end
local id = redis.call('XADD', KEYS[3], '*',
  'did', ARGV[7], 'rkey', ARGV[8], 'reason', ARGV[9], 'ts', ARGV[10],
  'sourceVersion', ARGV[3], 'repairProtocol', ARGV[5], 'repairToken', ARGV[11],
  'repairRecordCid', ARGV[12], 'repairManifestFingerprint', ARGV[13])
redis.call('SET', KEYS[5], id, 'EX', 86400)
if ARGV[14] == '1' then redis.call('DEL', KEYS[1]) end
return {'enqueued', id}
";

/// Whether these name one site: a DID, not a handle, list or prefix, and one record key.
pub(crate) fn is_exact_site(did: &str, rkey: &str) -> bool {
    parse_subfs_subject(&format!("at://{did}/{SUBFS_COLLECTION}/{rkey}")).is_ok()
}

/// The fence state a repair was verified against. An absent value is not an empty one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct FenceSnapshot {
    #[serde(rename = "quarantine")]
    pub fence: Option<String>,
    pub version: Option<String>,
    pub generation: Option<String>,
}

impl FenceSnapshot {
    pub async fn read(redis: &Redis, did: &str, rkey: &str) -> Result<Self> {
        let mut values = redis.mget(&fence_keys(did, rkey)).await?.into_iter();
        let mut next = || values.next().flatten();
        Ok(Self {
            fence: next(),
            version: next(),
            generation: next(),
        })
    }
}

pub(crate) fn fence_keys(did: &str, rkey: &str) -> [String; 3] {
    [
        quarantine_key(did, rkey),
        site_version_key(did, rkey),
        quarantine_generation_key(did, rkey),
    ]
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Release {
    Enqueued(String),
    Refused(String),
}

/// Enqueue a verified repair and release the fence in one step, refusing if anything moved since
/// `snapshot`. An error means the outcome is unknown.
pub(crate) async fn release_and_enqueue(
    redis: &Redis,
    stream: &str,
    group: &str,
    max_len: u64,
    (did, rkey): (&str, &str),
    snapshot: &FenceSnapshot,
    request: &VerifiedRepairRequest,
) -> Result<Release> {
    let [fence_key, version_key, generation_key] = fence_keys(did, rkey);
    let keys = [
        &fence_key,
        &version_key,
        stream,
        &capability_key(stream, group),
        &format!("revalidate:site:storage-miss:{did}:{rkey}"),
        &generation_key,
    ];
    let present = |value: &Option<String>| if value.is_some() { "1" } else { "0" };
    let text = |value: &'_ Option<String>| value.clone().unwrap_or_default();
    let args = [
        &text(&snapshot.fence),
        present(&snapshot.version),
        &text(&snapshot.version),
        group,
        PROTOCOL,
        &max_len.to_string(),
        did,
        rkey,
        REPAIR_REASON,
        &now_ms().to_string(),
        &request.token,
        &request.record_cid,
        &request.manifest_fingerprint,
        present(&snapshot.fence),
        present(&snapshot.generation),
        &text(&snapshot.generation),
    ];
    let (status, id): (String, String) = redis
        .run_once(&eval(RELEASE_AND_ENQUEUE_SCRIPT, &keys, &args))
        .await?;
    Ok(if status == "enqueued" {
        Release::Enqueued(id)
    } else {
        Release::Refused(status)
    })
}

/// A recent consumer alone is insufficient: require the versioned worker's expiring lease.
pub(crate) async fn assert_repair_worker(redis: &Redis, stream: &str, group: &str) -> Result<()> {
    let groups = info_rows(redis.run(cmd("XINFO").arg("GROUPS").arg(stream)).await?)?;
    ensure!(
        groups.len() == 1 && groups[0].0 == group,
        "Expected exactly the configured worker group; refusing repair"
    );
    let consumers = redis
        .run(cmd("XINFO").arg("CONSUMERS").arg(stream).arg(group))
        .await?;
    let mut active = info_rows(consumers)?;
    active.retain(|(_, idle)| idle.is_some_and(|idle| idle < ACTIVE_CONSUMER_IDLE_MS));
    let capability = redis.get(&capability_key(stream, group)).await?;
    let leased = match active.as_slice() {
        [(name, _)] => capability == Some(format!("{PROTOCOL}:{name}")),
        _ => false,
    };
    ensure!(
        leased,
        "No sole active worker with the verified-repair capability; deploy or wait for a healthy worker"
    );
    Ok(())
}

/// Name and idle time of each `XINFO` row.
fn info_rows(reply: Value) -> Result<Vec<(String, Option<u64>)>> {
    let rows: Vec<std::collections::HashMap<String, Value>> =
        from_owned_redis_value(reply).context("Invalid Redis consumer information")?;
    rows.into_iter()
        .map(|mut row| {
            let name = row
                .remove("name")
                .context("Invalid Redis consumer information")?;
            let idle = row
                .remove("idle")
                .and_then(|idle| from_owned_redis_value(idle).ok());
            Ok((from_owned_redis_value(name)?, idle))
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairOptions {
    pub did: String,
    pub rkey: String,
    /// False verifies the source and reports, without writing anything.
    pub apply: bool,
    pub wait: Duration,
    pub stream: String,
    pub group: String,
    pub max_stream_length: u64,
}

pub fn parse_repair_args(args: &[String], env: &Env) -> Result<RepairOptions> {
    let (mut did, mut rkey, mut wait_ms) = (None, None, None);
    let (mut apply, mut confirmed) = (false, false);
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let repeated = match flag.as_str() {
            "--apply" => std::mem::replace(&mut apply, true),
            "--confirm-worker-rollout" => std::mem::replace(&mut confirmed, true),
            "--did" | "--rkey" | "--wait-ms" => {
                let value = args
                    .next()
                    .filter(|value| !value.is_empty() && !value.starts_with("--"));
                let value = value.with_context(|| format!("Missing value for {flag}"))?;
                let slot = match flag.as_str() {
                    "--did" => &mut did,
                    "--rkey" => &mut rkey,
                    _ => &mut wait_ms,
                };
                slot.replace(value.clone()).is_some()
            }
            _ => bail!("Unknown argument: {flag}"),
        };
        ensure!(!repeated, "Repeated argument: {flag}");
    }
    let (did, rkey) = (did.unwrap_or_default(), rkey.unwrap_or_default());
    ensure!(
        is_exact_site(&did, &rkey),
        "--did must name exactly one DID and --rkey exactly one record key, not a handle, list or prefix"
    );
    ensure!(
        !apply || confirmed,
        "--apply requires --confirm-worker-rollout: all possible workers, including standby workers, must be upgraded"
    );
    let integer = |value: Option<&String>, fallback: u64, minimum: u64, maximum: u64| {
        let Some(value) = value else {
            return Some(fallback);
        };
        let value = number(value).filter(|value| value.fract() == 0.0 && *value >= 0.0)? as u64;
        (minimum..=maximum).contains(&value).then_some(value)
    };
    let wait_ms = integer(wait_ms.as_ref(), 600_000, 1_000, 1_800_000)
        .context("--wait-ms must be an integer in [1000, 1800000]")?;
    let set = |name: &str| env.get(name).filter(|value| !value.is_empty());
    let redis_url = set("REDIS_URL").context("REDIS_URL must be set explicitly")?;
    let scheme = Url::parse(redis_url)
        .ok()
        .map(|url| url.scheme().to_string());
    ensure!(
        matches!(scheme.as_deref(), Some("redis" | "rediss")),
        "Invalid REDIS_URL"
    );
    let stream_name = |name| set(name).filter(|value| is_stream_name(value)).cloned();
    let (Some(stream), Some(group)) = (
        stream_name("WISP_REVALIDATE_STREAM"),
        stream_name("WISP_REVALIDATE_GROUP"),
    ) else {
        bail!("WISP_REVALIDATE_STREAM and WISP_REVALIDATE_GROUP must be set explicitly");
    };
    let max_stream_length = integer(
        env.get("WISP_REVALIDATE_STREAM_MAXLEN"),
        10_000,
        1,
        1_000_000,
    )
    .context("WISP_REVALIDATE_STREAM_MAXLEN must be an integer in [1, 1000000]")?;
    let wait = Duration::from_millis(wait_ms);
    Ok(RepairOptions {
        did,
        rkey,
        apply,
        wait,
        stream,
        group,
        max_stream_length,
    })
}

fn is_stream_name(name: &str) -> bool {
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b":_-".contains(&byte);
    (1..=128).contains(&name.len()) && name.bytes().all(allowed)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RepairResult {
    DryRun {
        snapshot: FenceSnapshot,
        verified: VerifiedSitePreflight,
    },
    Materialized {
        stream_id: String,
        receipt: Receipt,
    },
}

/// Verify one site's source and, with `apply`, repair it and wait for proof of materialization.
/// Nothing short of that proof is reported as success.
pub(crate) async fn repair_site(
    options: &RepairOptions,
    redis: &Redis,
    work: &dyn Work,
    stop: &CancellationToken,
    on_enqueued: impl FnOnce(&str, &VerifiedRepairRequest),
) -> Result<RepairResult> {
    let RepairOptions {
        did,
        rkey,
        stream,
        group,
        ..
    } = options;
    let preflight = || work.preflight(did, rkey, stop, PREFLIGHT_DEADLINE, PREFLIGHT_BYTE_BUDGET);
    let ensure_active = || {
        ensure!(!stop.is_cancelled(), "Operator cancelled repair");
        Ok(())
    };
    ensure_active()?;
    assert_repair_worker(redis, stream, group).await?;
    let snapshot = FenceSnapshot::read(redis, did, rkey).await?;
    let verified = preflight().await?;
    ensure_active()?;
    if !options.apply {
        return Ok(RepairResult::DryRun { snapshot, verified });
    }
    let unchanged = |current: &VerifiedSitePreflight| {
        current.record_cid == verified.record_cid
            && current.manifest_fingerprint == verified.manifest_fingerprint
    };
    // Verify the complete source again, including mutable cross-repository SubFS records.
    ensure!(
        unchanged(&preflight().await?),
        "Source manifest changed during preflight; no fence released"
    );
    ensure_active()?;
    let request = VerifiedRepairRequest {
        token: new_token(),
        record_cid: verified.record_cid.clone(),
        manifest_fingerprint: verified.manifest_fingerprint.clone(),
    };
    let (max_len, site) = (options.max_stream_length, (did.as_str(), rkey.as_str()));
    let release = release_and_enqueue(redis, stream, group, max_len, site, &snapshot, &request)
        .await
        .with_context(|| {
            let receipt = receipt_key(stream, &request.token);
            format!(
                "Repair enqueue outcome is unknown; token={} receipt={receipt}. Inspect before retrying.",
                request.token
            )
        })?;
    let stream_id = match release {
        Release::Enqueued(id) => id,
        Release::Refused(refusal) => bail!("Repair release refused: {refusal}"),
    };
    on_enqueued(&stream_id, &request);

    let proof = await_proof(options, redis, &request, &stream_id);
    let unconfirmed = || {
        anyhow!("Repair {stream_id} remains unconfirmed; timeout or cancellation is not success")
    };
    let receipt = tokio::select! {
        biased;
        () = stop.cancelled() => return Err(unconfirmed()),
        proof = tokio::time::timeout(options.wait, proof) => proof.map_err(|_| unconfirmed())??,
    };
    ensure!(
        unchanged(&preflight().await?),
        "Source changed after enqueue; requested repair cannot be confirmed"
    );
    let released = FenceSnapshot::read(redis, did, rkey).await?;
    ensure!(
        released
            == FenceSnapshot {
                fence: None,
                ..snapshot
            },
        "Site fence/version changed after enqueue; repair cannot be confirmed"
    );
    ensure_active()?;
    Ok(RepairResult::Materialized { stream_id, receipt })
}

async fn await_proof(
    options: &RepairOptions,
    redis: &Redis,
    request: &VerifiedRepairRequest,
    stream_id: &str,
) -> Result<Receipt> {
    let RepairOptions {
        did, rkey, stream, ..
    } = options;
    let key = receipt_key(stream, &request.token);
    loop {
        if let Some(receipt) = redis.get(&key).await? {
            return parse_receipt(&receipt, request, did, rkey);
        }
        ensure!(
            redis.get(&quarantine_key(did, rkey)).await?.is_none(),
            "Repair was quarantined again; preserve DLQ evidence and inspect the worker"
        );
        if redis.entry(stream, stream_id).await?.is_none() {
            // The receipt is written before the ACK; read again to close the race between the two.
            let receipt = redis.get(&key).await?;
            let receipt = receipt.context(
                "Repair entry disappeared without materialization proof; outcome is unconfirmed",
            )?;
            return parse_receipt(&receipt, request, did, rkey);
        }
        tokio::time::sleep(PROOF_POLL).await;
    }
}

/// The `repair-site` operator command. Prints one JSON line per step.
pub async fn repair_site_main(args: Vec<String>, env: Env) -> Result<()> {
    let options = parse_repair_args(&args, &env)?;
    ensure!(
        env.get("DATABASE_URL").is_some_and(|url| !url.is_empty()),
        "DATABASE_URL must be explicit for read-only quota admission"
    );
    let rt = Runtime::new(env, false).await?;
    let store = Store::new(&rt, false).await?;
    let publisher = Publisher::new(&rt)?;
    let writer = Writer::new(&rt, store, At::firehose(&rt)?, Db::new(&rt), publisher)?;
    let client = rt
        .redis_client
        .clone()
        .context("REDIS_URL must be set explicitly")?;
    let redis = Redis::new(client, COMMAND_TIMEOUT, CancellationToken::new());

    let stop = CancellationToken::new();
    let cancel = stop.clone();
    let signal = tokio::spawn(async move {
        wisp_runtime::shutdown_signal().await;
        cancel.cancel();
    });
    let RepairOptions {
        did, rkey, stream, ..
    } = &options;
    let on_enqueued = |stream_id: &str, request: &VerifiedRepairRequest| {
        let line = json!({
            "status": "enqueued-unconfirmed",
            "did": did,
            "rkey": rkey,
            "stream": stream,
            "streamId": stream_id,
            "receiptKey": receipt_key(stream, &request.token),
            "token": request.token,
            "recordCid": request.record_cid,
            "manifestFingerprint": request.manifest_fingerprint,
        });
        println!("{line}");
    };
    let result = repair_site(&options, &redis, &writer, &stop, on_enqueued).await;
    signal.abort();
    writer.db().close().await;
    let line = match result? {
        RepairResult::DryRun { snapshot, verified } => json!({
            "status": "dry-run",
            "did": did,
            "rkey": rkey,
            "snapshot": snapshot,
            "verified": {
                "recordCid": verified.record_cid,
                "manifestFingerprint": verified.manifest_fingerprint,
                "fileCount": verified.file_count,
                "totalBytes": verified.total_bytes,
            },
        }),
        RepairResult::Materialized { stream_id, receipt } => {
            json!({ "status": "materialized", "streamId": stream_id, "receipt": receipt })
        }
    };
    println!("{line}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DID: &str = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa";

    fn env() -> Env {
        [
            ("REDIS_URL", "redis://localhost:6379"),
            ("WISP_REVALIDATE_STREAM", "live"),
            ("WISP_REVALIDATE_GROUP", "worker"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .into()
    }

    fn parse(args: &[&str], env: &Env) -> Result<RepairOptions> {
        parse_repair_args(
            &args.iter().map(ToString::to_string).collect::<Vec<_>>(),
            env,
        )
    }

    #[test]
    fn a_command_names_one_exact_site_and_is_a_dry_run_by_default() {
        let options = parse(&["--did", DID, "--rkey", "site"], &env()).unwrap();
        let expected = RepairOptions {
            did: DID.into(),
            rkey: "site".into(),
            apply: false,
            wait: Duration::from_secs(600),
            stream: "live".into(),
            group: "worker".into(),
            max_stream_length: 10_000,
        };
        assert_eq!(options, expected);
        let list = format!("{DID},did:plc:other");
        for args in [
            &[][..],
            &["--did", DID],
            &["--rkey", "site"],
            &["--did", &list, "--rkey", "site"],
            &["--did", "alice.test", "--rkey", "site"],
            &["--did", DID, "--rkey", "*"],
            &["--did", DID, "--rkey", ".."],
            &["--did", DID, "--rkey", "site", "--apply", "--apply"],
            &["--did", DID, "--did", DID, "--rkey", "site"],
            &["--did", "--rkey", "site"],
            &["--did", DID, "--rkey", "site", "--force"],
            &["--did", DID, "--rkey", "site", "--wait-ms", "999"],
            &["--did", DID, "--rkey", "site", "--wait-ms", "1000.5"],
        ] {
            assert!(parse(args, &env()).is_err(), "{args:?}");
        }
    }

    #[test]
    fn apply_needs_the_fleet_to_be_acknowledged() {
        let args = [
            "--did",
            DID,
            "--rkey",
            "site",
            "--apply",
            "--confirm-worker-rollout",
        ];
        let error = parse(&args[..5], &env()).unwrap_err().to_string();
        assert!(error.contains("--confirm-worker-rollout"));
        assert!(parse(&args, &env()).unwrap().apply);
    }

    #[test]
    fn redis_stream_and_group_are_never_guessed() {
        let args = ["--did", DID, "--rkey", "site"];
        for name in env().keys() {
            let mut env = env();
            env.remove(name);
            assert!(parse(&args, &env).is_err(), "{name}");
            env.insert(name.clone(), "https://not valid".into());
            assert!(parse(&args, &env).is_err(), "{name}");
        }
        let mut env = env();
        env.insert("WISP_REVALIDATE_STREAM_MAXLEN".into(), "0".into());
        assert!(parse(&args, &env).is_err());
    }
}

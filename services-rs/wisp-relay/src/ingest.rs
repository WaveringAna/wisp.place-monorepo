//! One relay's event stream: connect, read, verify, deliver, reconnect.
//!
//! Frames are handled strictly one after another. One that cannot be read stops
//! the stream and is replayed from the safe cursor, so no later sequence ever
//! passes it. One that cannot be verified is delivered as such instead, so that
//! a single account cannot hold up the rest.

use std::{future::Future, time::Duration};

use anyhow::{Context, Result, ensure};
use cid::Cid;
use futures_util::future::BoxFuture;
use jacquard_common::types::crypto::PublicKey;
use tokio::time::{sleep, timeout};

use crate::{
    Action, Commit,
    cursor::is_valid_seq,
    frame::{self, Body, Frame, Kind},
    socket::{End, FrameQueue, Socket, SocketLimits},
    verify::Proof,
};

/// Resolves the key that signs a DID's repository.
pub trait KeyResolver: Send + Sync + 'static {
    /// `refresh` bypasses any cache. Only `wisp_at::NoSigningKey` is definitive.
    /// Dropping the future must be harmless.
    fn resolve<'a>(
        &'a self,
        did: &'a str,
        refresh: bool,
    ) -> BoxFuture<'a, Result<PublicKey<'static>>>;
}

impl KeyResolver for wisp_at::At {
    fn resolve<'a>(
        &'a self,
        did: &'a str,
        refresh: bool,
    ) -> BoxFuture<'a, Result<PublicKey<'static>>> {
        Box::pin(self.resolve_atproto_key(did, refresh))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Connection,
    Frame,
}

/// What ingest reports to. Calls stop as soon as the ingest future is dropped.
pub trait Sink: Send + Sync {
    /// The last safely completed sequence.
    fn cursor(&self) -> Option<u64>;
    fn connected(&self);
    fn disconnected(&self);
    fn failed(&self, kind: Failure, error: &anyhow::Error);
    /// Waits while the consumer has no room.
    fn deliver(&self, event: Event) -> impl Future<Output = ()> + Send;
}

/// A sequence, with the wisp operations of its commit if it is one.
#[derive(Debug)]
pub struct Event {
    pub seq: u64,
    pub time: Option<String>,
    pub commits: Vec<Commit>,
}

#[derive(Clone, Copy, Debug)]
pub struct IngestLimits {
    pub socket: SocketLimits,
    /// The first reconnect waits two of these, then it doubles.
    pub reconnect_unit: Duration,
    pub max_reconnect_units: u32,
    /// Wait before replaying a frame that could not be handled.
    pub replay_delay: Duration,
    /// Wait before the only retry of a failed key lookup. Later frames wait too.
    pub key_retry_delay: Duration,
}

impl Default for IngestLimits {
    fn default() -> Self {
        Self {
            socket: SocketLimits::default(),
            reconnect_unit: Duration::from_secs(1),
            max_reconnect_units: 64,
            replay_delay: Duration::from_secs(2),
            key_retry_delay: Duration::from_millis(500),
        }
    }
}

/// Follow a relay until dropped. Returns only when a frame failed and there is
/// no cursor to replay it from: starting over at the live head would skip it.
pub async fn run(service: &str, keys: &dyn KeyResolver, sink: &impl Sink, limits: &IngestLimits) {
    let mut replay_cursor = None;
    loop {
        let error = subscribe(service, keys, sink, limits, replay_cursor).await;
        sink.failed(Failure::Frame, &error);
        replay_cursor = sink.cursor();
        if replay_cursor.is_none() {
            return;
        }
        sleep(limits.replay_delay).await;
    }
}

/// Reconnect until a frame fails, and return why it did.
async fn subscribe(
    service: &str,
    keys: &dyn KeyResolver,
    sink: &impl Sink,
    limits: &IngestLimits,
    replay_cursor: Option<u64>,
) -> anyhow::Error {
    let mut attempts = 0u32;
    // After an overflow the queued frames were still delivered, so without a
    // safe cursor the last delivered sequence is where to go on.
    let mut last_delivered = None;
    let mut resume_after = None;
    loop {
        let cursor = sink.cursor().or(replay_cursor).or(resume_after.take());
        let reason = match timeout(limits.socket.open_timeout, Socket::open(service, cursor)).await
        {
            Ok(Ok(socket)) => {
                attempts = 0;
                sink.connected();
                let queue = FrameQueue::default();
                let read = async {
                    let end = socket.receive(&queue, &limits.socket).await;
                    sink.disconnected();
                    queue.close();
                    anyhow::Ok(end)
                };
                let consume = async {
                    while let Some(bytes) = queue.pop().await {
                        let seq = handle_frame(&bytes, keys, sink, limits).await?;
                        last_delivered = seq.or(last_delivered);
                    }
                    anyhow::Ok(())
                };
                match tokio::try_join!(read, consume) {
                    Ok((End::Overflow, ())) => {
                        tracing::warn!(
                            "[Firehose] Fell behind the relay; reconnecting from cursor"
                        );
                        resume_after = last_delivered;
                        continue;
                    }
                    Ok((End::Closed(reason), ())) => anyhow::anyhow!(reason),
                    Err(error) => {
                        // The socket went with the reader it was dropped with.
                        sink.disconnected();
                        return error.context("Invalid subscription frame");
                    }
                }
            }
            Ok(Err(error)) => error,
            Err(_) => anyhow::anyhow!("Connection attempt timed out"),
        };
        attempts = attempts.saturating_add(1);
        sink.failed(
            Failure::Connection,
            &reason.context(format!("Reconnect attempt {attempts}")),
        );
        let units = 2u32
            .saturating_pow(attempts)
            .min(limits.max_reconnect_units);
        sleep(limits.reconnect_unit * units).await;
    }
}

/// Returns the frame's sequence, whatever its type. Only commits and notices
/// are events: like the TypeScript service, ingest neither counts nor
/// checkpoints the rest.
async fn handle_frame(
    bytes: &[u8],
    keys: &dyn KeyResolver,
    sink: &impl Sink,
    limits: &IngestLimits,
) -> Result<Option<u64>> {
    let Frame { kind, body } = frame::decode(bytes)?;
    let Some(seq) = body.seq().filter(|seq| is_valid_seq(*seq)) else {
        if kind != Kind::Other {
            tracing::warn!("[Firehose] Ignoring event without a valid relay sequence");
        }
        return Ok(None);
    };
    let commits = match kind {
        Kind::Notice => Some(vec![]),
        Kind::Commit => commits(&body, seq, keys, limits.key_retry_delay).await?,
        Kind::Other => None,
    };
    if let Some(commits) = commits {
        let time = body.time().map(str::to_owned);
        sink.deliver(Event { seq, time, commits }).await;
    }
    Ok(Some(seq))
}

/// One operation on a wisp collection.
struct Change<'a> {
    /// `None` for an action this version does not know.
    action: Option<Action>,
    path: &'a str,
    collection: &'a str,
    rkey: &'a str,
    cid: Option<&'a Cid>,
}

/// A commit's operations on wisp collections, verified against the signed
/// repository, or `None` when it is no event. As in the TypeScript service,
/// operations with an unknown action do not make a commit one if it verifies.
///
/// A commit that does not verify, even with a freshly resolved key, would fail
/// the same way on every replay and hold up everybody, so its operations are
/// passed on as unverified: the consumer re-reads those records from the PDS.
/// So are those of a commit whose key is definitively absent, or could not be
/// looked up: the refresh doubles as the one retry, so no commit costs more than
/// two lookups, however long an identity server is down.
async fn commits(
    body: &Body<'_>,
    seq: u64,
    keys: &dyn KeyResolver,
    retry_delay: Duration,
) -> Result<Option<Vec<Commit>>> {
    let changes = wisp_changes(body)?;
    if changes.is_empty() {
        return Ok(None);
    }
    let did = body.repo()?;
    let mut verified = None;
    for refresh in [false, true] {
        let key = match keys.resolve(did, refresh).await {
            Ok(key) => key,
            Err(error) if error.is::<wisp_at::NoSigningKey>() => break,
            Err(_) => {
                tracing::warn!(did, seq, refresh, "[Firehose] Signing key lookup failed");
                if !refresh {
                    sleep(retry_delay).await;
                }
                continue;
            }
        };
        verified = verified_records(body, did, &key, &changes).await.ok();
        if verified.is_some() {
            break;
        }
    }
    let unverified = verified.is_none();
    let mut records = verified.unwrap_or_default().into_iter();
    let commits: Vec<_> = changes
        .iter()
        .filter_map(|change| {
            let record = records.next().flatten();
            Some(Commit {
                did: did.to_owned(),
                collection: change.collection.to_owned(),
                rkey: change.rkey.to_owned(),
                rev: if unverified {
                    String::new()
                } else {
                    body.rev().to_owned()
                },
                cid: change.cid.filter(|_| record.is_some()).map(Cid::to_string),
                action: change.action?,
                record,
                seq,
                time: body.time().map(str::to_owned),
                unverified,
            })
        })
        .collect();
    Ok((unverified || !commits.is_empty()).then_some(commits))
}

fn wisp_changes<'a>(body: &'a Body<'a>) -> Result<Vec<Change<'a>>> {
    Ok(body
        .wisp_ops()?
        .iter()
        .filter_map(|op| {
            // Repo paths are not URLs. A query, fragment or extra slash cannot name a
            // record and must not turn into work for a different, valid key.
            let (collection, rkey) = op.path().split_once('/')?;
            if !wispplace_core::record::is_record_key(rkey) {
                return None;
            }
            Some(Change {
                action: match op.action() {
                    Some("create") => Some(Action::Create),
                    Some("update") => Some(Action::Update),
                    Some("delete") => Some(Action::Delete),
                    _ => None,
                },
                path: op.path(),
                collection,
                rkey,
                cid: op.cid(),
            })
        })
        .collect())
}

/// The record of each change in order, `None` for a deletion.
async fn verified_records(
    body: &Body<'_>,
    did: &str,
    key: &PublicKey<'_>,
    changes: &[Change<'_>],
) -> Result<Vec<Option<serde_json::Value>>> {
    let proof = Proof::open(body.blocks()?, did, key).await?;
    changes
        .iter()
        .map(|change| {
            if change.action == Some(Action::Delete) {
                ensure!(proof.is_absent(change.path)?, "Deleted record still exists");
                return Ok(None);
            }
            let cid = change.cid.context("Missing record CID")?;
            proof.record(change.path, cid).map(Some)
        })
        .collect()
}

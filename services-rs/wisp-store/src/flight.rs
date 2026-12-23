//! Overlapping reads share a buffer or a file handle, never a stream position.
use crate::{
    LOG, SMALL_BODY, Store, WarmFile, belongs_in_hot, describe,
    disk::DiskBody,
    fence::{Hold, Stamp},
    metadata::{Metadata, Object, Source},
    s3::{Opened, S3Object},
    source::{Cold, ReadError, report},
};
use anyhow::{Result, anyhow};
use bytes::Bytes;
use futures_util::{
    FutureExt,
    future::{BoxFuture, Shared, WeakShared},
};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
};

/// Which tier a read is of. Reads of one key share an answer within a lane.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Lane {
    Warm,
    Cold,
    /// Open on disk (warm cache or disk source), buffering only small objects.
    DiskStream,
    /// Open in S3, buffering only small objects.
    S3Stream,
}

#[derive(Clone)]
pub(crate) enum Fetched {
    Full(Bytes, Arc<Metadata>),
    File(WarmFile, Arc<Metadata>),
    /// A small S3 result. Only the demand readers compete to account for the GET.
    Page(Object, Arc<AtomicBool>),
    /// An S3 body still arriving. It has one reader: the first caller to take it.
    Arriving(Arc<Mutex<Option<Box<S3Object>>>>),
}

impl Fetched {
    pub fn into_full(self) -> (Bytes, Arc<Metadata>) {
        match self {
            Self::Full(data, info) => (data, info),
            Self::File(..) | Self::Page(..) | Self::Arriving(_) => {
                unreachable!("only the streaming lanes leave a body open")
            }
        }
    }
}

pub(crate) type Answer = Result<Option<Fetched>, ReadError>;
type Flight = Shared<BoxFuture<'static, Answer>>;
type FlightKey = (Lane, Arc<str>);

struct Running {
    serial: u64,
    started: Stamp,
    flight: WeakShared<BoxFuture<'static, Answer>>,
}

#[derive(Default)]
pub(crate) struct Flights {
    running: Mutex<HashMap<FlightKey, Running>>,
    serial: AtomicU64,
}

/// Removes a flight from the list when its future finishes or is dropped.
struct FlightEnd {
    flights: Arc<Flights>,
    key: FlightKey,
    serial: u64,
}

impl Drop for FlightEnd {
    fn drop(&mut self) {
        let mut running = self.flights.running.lock();
        if running
            .get(&self.key)
            .is_some_and(|r| r.serial == self.serial)
        {
            running.remove(&self.key);
        }
    }
}

impl Store {
    /// Join the read of this key already under way, if its answer will still be current, or start
    /// one. It lives as long as any caller waits for it.
    pub(crate) async fn fly(&self, lane: Lane, hold: &Hold, stamp: Stamp) -> Answer {
        let flight = {
            let mut running = self.0.flights.running.lock();
            let id = (lane, hold.key.clone());
            let joined = running
                .get(&id)
                .filter(|r| hold.is_current(r.started))
                .and_then(|r| r.flight.upgrade());
            match joined {
                Some(flight) => flight,
                None => {
                    let serial = self.0.flights.serial.fetch_add(1, Relaxed);
                    let end = FlightEnd {
                        flights: self.0.flights.clone(),
                        key: id.clone(),
                        serial,
                    };
                    let store = self.clone();
                    let flight: Flight = async move {
                        let answer = store.fetch(lane, &end.key.1).await;
                        drop(end);
                        answer
                    }
                    .boxed()
                    .shared();
                    let entry = Running {
                        serial,
                        started: stamp,
                        flight: flight.downgrade().expect("not yet polled"),
                    };
                    running.insert(id, entry);
                    flight
                }
            }
        };
        flight.await
    }

    pub(crate) async fn fetch(&self, lane: Lane, key: &Arc<str>) -> Answer {
        let disk = match (lane, &self.0.cold) {
            (Lane::Cold | Lane::DiskStream, Cold::Disk(disk)) => disk,
            (Lane::Cold, Cold::S3 { .. }) => {
                return Ok(
                    match self.open_s3("getWithMetadata", key, u64::MAX).await? {
                        Some(Opened::Full(object)) => Some(Fetched::Full(object.data, object.info)),
                        _ => None,
                    },
                );
            }
            (Lane::S3Stream, _) => {
                let opened = self.open_s3("getStream", key, SMALL_BODY).await?;
                return Ok(opened.map(|opened| match opened {
                    Opened::Full(object) => Fetched::Page(object, Arc::new(AtomicBool::new(false))),
                    Opened::Stream(object) => Fetched::Arriving(Arc::new(Mutex::new(Some(object)))),
                }));
            }
            _ => self.0.warm.as_ref().expect("warm lanes need a warm tier"),
        };
        let strict = self.0.warm.is_some();
        let limit = match lane {
            Lane::DiskStream if strict && belongs_in_hot(key) => self.0.hot_max_object_bytes,
            Lane::DiskStream => self.small_limit(key),
            _ => u64::MAX,
        };
        let read = disk.open(key.clone(), limit, strict).await?;
        Ok(read.map(|object| {
            let info = describe(object.info, key, object.len);
            match object.body {
                DiskBody::Full(data) => Fetched::Full(data, info),
                DiskBody::File(file) => Fetched::File(WarmFile::new(file, object.len), info),
            }
        }))
    }

    /// Open an object in S3 for streaming. Overlapping public reads of a page, style or script
    /// share the request if its body is small. If it is not, one of them takes the body and the
    /// others ask for their own, late by the wait for the first response's headers. Media, more
    /// often large, never waits; private and writer reads have no memory tier and never share.
    pub(crate) async fn open_stream(
        &self,
        hold: &Hold,
        stamp: Stamp,
    ) -> Result<Option<Opened>, ReadError> {
        if self.0.hot.is_some() && belongs_in_hot(&hold.key) {
            match self.fly(Lane::S3Stream, hold, stamp).await? {
                Some(Fetched::Arriving(body)) => {
                    let taken = body.lock().take();
                    if taken.is_some() {
                        return Ok(taken.map(Opened::Stream));
                    }
                }
                Some(Fetched::Page(mut object, claimed)) => {
                    // Claim on receipt, not on starting the flight: the initiator may be gone.
                    if claimed.swap(true, Relaxed) {
                        object.source = Source::Coalesced;
                    }
                    return Ok(Some(Opened::Full(object)));
                }
                None => return Ok(None),
                Some(_) => unreachable!("only S3 results in the S3 stream lane"),
            }
        }
        self.open_s3("getStream", &hold.key, SMALL_BODY).await
    }

    pub(crate) async fn warm_answer(
        &self,
        lane: Lane,
        hold: &Hold,
        stamp: Stamp,
    ) -> Result<Option<Fetched>> {
        match self.fly(lane, hold, stamp).await {
            Ok(found) => Ok(found),
            Err(ReadError::Disk(error)) => warm_read_failed(&error).map(|()| None),
            Err(error) => Err(report(error)),
        }
    }
}

/// The warm tier is only a cache, so an object it cannot read is one it does not have. A key it
/// refuses is refused altogether.
fn warm_read_failed(error: &io::Error) -> Result<()> {
    if error.kind() == io::ErrorKind::InvalidInput {
        return Err(anyhow!("{error}"));
    }
    tracing::warn!(target: LOG, errorKind = ?error.kind(), "Warm tier read failed; reading the source instead");
    Ok(())
}

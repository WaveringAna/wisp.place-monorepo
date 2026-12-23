//! Batches log lines to Loki's push API.

use std::mem;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use serde::Serialize;
use tokio::sync::Notify;
use tokio::time::{MissedTickBehavior, interval};
use tokio_util::sync::CancellationToken;

use crate::Console;
use crate::transport::Endpoint;

const BATCH_ENTRIES: usize = 100;
/// Backends commonly refuse pushes above 4 MiB.
const MAX_PUSH_BYTES: usize = 1024 * 1024;
/// Lines held while a push is slow. Past this, new lines reach only the console.
const MAX_QUEUED_BYTES: usize = 8 * 1024 * 1024;
/// What an entry costs besides its line, so empty lines count too.
const ENTRY_OVERHEAD: usize = mem::size_of::<Entry>();

pub struct Entry {
    pub service: String,
    pub level: &'static str,
    /// The first occurrence of an error message, kept in a stream of its own.
    pub aggregated: bool,
    pub nanos: u64,
    pub line: String,
}

impl Entry {
    fn cost(&self) -> usize {
        self.line.len() + self.service.len() + ENTRY_OVERHEAD
    }
}

#[derive(Default)]
struct Queue {
    entries: Vec<Entry>,
    bytes: usize,
    dropped: u64,
}

pub struct Loki {
    endpoint: Endpoint,
    job: &'static str,
    instance: String,
    queue: Mutex<Queue>,
    batch_ready: Notify,
    console: Console,
}

impl Loki {
    pub fn new(endpoint: Endpoint, job: &'static str, instance: String, console: Console) -> Self {
        Self {
            endpoint,
            job,
            instance,
            queue: Mutex::default(),
            batch_ready: Notify::new(),
            console,
        }
    }

    pub fn push(&self, entry: Entry) {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        let cost = entry.cost();
        if queue.bytes + cost > MAX_QUEUED_BYTES {
            queue.dropped += 1;
            return;
        }
        queue.bytes += cost;
        queue.entries.push(entry);
        if queue.entries.len() >= BATCH_ENTRIES {
            self.batch_ready.notify_one();
        }
    }

    /// Pushes every `period`, or sooner once a batch is full. Returns after a last push when stopped.
    pub async fn run(self: Arc<Self>, period: Duration, stop: CancellationToken) {
        let mut ticks = interval(period);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ticks.tick().await;
        while !stop.is_cancelled() {
            tokio::select! {
                _ = ticks.tick() => {}
                () = self.batch_ready.notified() => {}
                () = stop.cancelled() => {}
            }
            self.flush().await;
        }
        // Lines logged while the last push was in flight.
        self.flush().await;
    }

    /// A push that fails loses its lines, which the console already has.
    async fn flush(&self) {
        let queue = mem::take(&mut *self.queue.lock().unwrap_or_else(PoisonError::into_inner));
        if queue.dropped > 0 {
            let dropped = queue.dropped;
            (self.console)(
                "error",
                &format!("[LokiExporter] Queue full; {dropped} log lines not sent to Loki"),
            );
        }
        let mut entries = queue.entries.into_iter().peekable();
        while entries.peek().is_some() {
            let mut bytes = 0;
            let mut push = Vec::new();
            while let Some(entry) =
                entries.next_if(|entry| push.is_empty() || bytes + entry.cost() <= MAX_PUSH_BYTES)
            {
                bytes += entry.cost();
                push.push(entry);
            }
            let body = self.encode(&push);
            drop(push);
            let sent = self.endpoint.send("application/json", body).await;
            if let Err(error) = sent {
                (self.console)(
                    "error",
                    &format!(
                        "[LokiExporter] Failed to send logs to Loki: Loki push failed: {error}"
                    ),
                );
            }
        }
    }

    fn encode(&self, entries: &[Entry]) -> Vec<u8> {
        let mut streams: Vec<Stream<'_>> = Vec::new();
        for entry in entries {
            let labels = Labels {
                service: &entry.service,
                level: entry.level,
                job: self.job,
                instance: &self.instance,
                kind: entry.aggregated.then_some("aggregated_error"),
            };
            let value = (entry.nanos.to_string(), entry.line.as_str());
            match streams.iter_mut().find(|stream| stream.stream == labels) {
                Some(stream) => stream.values.push(value),
                None => streams.push(Stream {
                    stream: labels,
                    values: vec![value],
                }),
            }
        }
        let mut out = GzEncoder::new(Vec::new(), Compression::fast());
        serde_json::to_writer(&mut out, &Push { streams }).expect("strings serialize to memory");
        out.finish().expect("gzip writes to memory")
    }
}

#[derive(Serialize)]
struct Push<'a> {
    streams: Vec<Stream<'a>>,
}

#[derive(Serialize)]
struct Stream<'a> {
    stream: Labels<'a>,
    values: Vec<(String, &'a str)>,
}

#[derive(PartialEq, Serialize)]
struct Labels<'a> {
    service: &'a str,
    level: &'a str,
    job: &'a str,
    instance: &'a str,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
}

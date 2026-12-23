//! Per-request timing of lookups and storage reads, on only with `TRACE_REQUESTS=true`.
use std::{future::Future, sync::Mutex, time::Instant};

use serde_json::{Map, Value, json};

pub(crate) struct Trace(Option<Active>);

struct Active {
    started: Instant,
    spans: Mutex<Map<String, Value>>,
}

fn milliseconds(since: Instant) -> Value {
    json!((since.elapsed().as_secs_f64() * 100_000.0).round() / 100.0)
}

impl Trace {
    pub fn new(enabled: bool) -> Self {
        Self(enabled.then(|| Active {
            started: Instant::now(),
            spans: Mutex::default(),
        }))
    }

    pub async fn span<T>(&self, name: impl FnOnce() -> String, work: impl Future<Output = T>) -> T {
        let Some(active) = &self.0 else {
            return work.await;
        };
        let started = Instant::now();
        let result = work.await;
        if let Ok(mut spans) = active.spans.lock() {
            spans.insert(name(), milliseconds(started));
        }
        result
    }

    pub fn log(self, path: &str) {
        let Some(active) = self.0 else {
            return;
        };
        let mut context = Map::from_iter([("total".to_owned(), milliseconds(active.started))]);
        context.extend(active.spans.into_inner().unwrap_or_default());
        let label = if path.is_empty() { "/" } else { path };
        let context = Value::Object(context);
        tracing::info!(target: "file-serving", context = %context, "TRACE {label}");
    }
}

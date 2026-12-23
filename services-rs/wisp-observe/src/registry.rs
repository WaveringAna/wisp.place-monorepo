//! In-process metric storage behind the `metrics` facade.
//!
//! Each series is one small allocation holding its labels and value. Histograms are fixed bucket
//! counts, never samples. Series are bounded per metric, and counters and histograms nobody has
//! touched for hours are dropped.

use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use hashbrown::{DefaultHashBuilder, HashTable};
use metrics::{
    Counter, CounterFn, Gauge, GaugeFn, Histogram, HistogramFn, Key, KeyName, Label, Metadata,
    Recorder, SharedString, Unit,
};

use crate::instruments::{Instrument, instrument};
use crate::redact::sanitize_text;

/// Past this, new label sets of a metric share one overflow series, as in the OpenTelemetry SDK.
const MAX_SERIES_PER_METRIC: usize = 10_000;
const OVERFLOW_LABEL: Label = Label::from_static_parts("otel.metric.overflow", "true");
/// Exports a counter or histogram may go untouched before it is dropped: six hours at one per 5 s.
/// If its labels return, it restarts from zero with a new start time, like after a process restart.
const MAX_IDLE_EXPORTS: u32 = 6 * 60 * 60 / 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Counter,
    Gauge,
    Histogram,
}

/// One metric: its identity and description, shared by all of its series.
pub struct Family {
    pub name: KeyName,
    pub kind: Kind,
    pub instrument: &'static Instrument,
}

#[derive(Clone)]
pub struct Distribution {
    /// One count per boundary, then the count above the last.
    pub buckets: Box<[u64]>,
    pub count: u64,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
}

pub enum Value {
    Counter(AtomicU64),
    /// `f64` bits. NaN means the gauge has nothing to report.
    Gauge(AtomicU64),
    Histogram(Mutex<Distribution>),
}

pub struct Series {
    pub family: Arc<Family>,
    pub labels: Box<[Label]>,
    pub start_nanos: u64,
    pub value: Value,
    last_used: AtomicU32,
}

impl Series {
    fn new(family: Arc<Family>, labels: Vec<Label>, epoch: u32) -> Self {
        let value = match family.kind {
            Kind::Counter => Value::Counter(AtomicU64::new(0)),
            Kind::Gauge => Value::Gauge(AtomicU64::new(f64::NAN.to_bits())),
            Kind::Histogram => Value::Histogram(Mutex::new(Distribution {
                buckets: vec![0; family.instrument.bounds.len() + 1].into(),
                count: 0,
                sum: 0.0,
                min: f64::INFINITY,
                max: f64::NEG_INFINITY,
            })),
        };
        Self {
            family,
            labels: labels.into(),
            start_nanos: unix_nanos(),
            value,
            last_used: AtomicU32::new(epoch),
        }
    }

    /// Whether there is a value to export: a gauge that is set, or a histogram with a sample.
    fn has_value(&self) -> bool {
        match &self.value {
            Value::Counter(_) => true,
            Value::Gauge(bits) => !f64::from_bits(bits.load(Relaxed)).is_nan(),
            Value::Histogram(state) => lock(state).count > 0,
        }
    }

    fn update_gauge(&self, update: impl Fn(f64) -> f64) {
        let Value::Gauge(bits) = &self.value else {
            return;
        };
        let _ = bits.try_update(Relaxed, Relaxed, |bits| {
            let current = f64::from_bits(bits);
            let base = if current.is_nan() { 0.0 } else { current };
            Some(update(base).to_bits())
        });
    }
}

impl CounterFn for Series {
    fn increment(&self, amount: u64) {
        if let Value::Counter(total) = &self.value {
            total.fetch_add(amount, Relaxed);
        }
    }

    fn absolute(&self, value: u64) {
        if let Value::Counter(total) = &self.value {
            total.fetch_max(value, Relaxed);
        }
    }
}

impl GaugeFn for Series {
    fn increment(&self, amount: f64) {
        self.update_gauge(|value| value + amount);
    }

    fn decrement(&self, amount: f64) {
        self.update_gauge(|value| value - amount);
    }

    fn set(&self, value: f64) {
        self.update_gauge(|_| value);
    }
}

impl HistogramFn for Series {
    fn record(&self, value: f64) {
        let Value::Histogram(state) = &self.value else {
            return;
        };
        if value.is_nan() {
            return;
        }
        // Boundaries are inclusive upper bounds.
        let bucket = self
            .family
            .instrument
            .bounds
            .partition_point(|bound| *bound < value);
        let mut state = lock(state);
        state.buckets[bucket] += 1;
        state.count += 1;
        state.sum += value;
        state.min = state.min.min(value);
        state.max = state.max.max(value);
    }
}

/// The series of one metric that have something to export.
pub struct MetricSnapshot {
    pub family: Arc<Family>,
    pub series: Vec<Arc<Series>>,
}

impl MetricSnapshot {
    /// A gauge read at export time rather than stored.
    pub fn observed<const N: usize>(
        name: &'static str,
        points: impl IntoIterator<Item = ([Label; N], f64)>,
    ) -> Self {
        let family = Arc::new(Family {
            name: KeyName::from_const_str(name),
            kind: Kind::Gauge,
            instrument: instrument(name),
        });
        let series = points
            .into_iter()
            .map(|(labels, value)| {
                let series = Series::new(family.clone(), labels.into(), 0);
                series.set(value);
                Arc::new(series)
            })
            .collect();
        Self { family, series }
    }
}

struct Tables {
    series: HashTable<Arc<Series>>,
    families: Vec<(Arc<Family>, usize)>,
}

pub struct Registry {
    tables: RwLock<Tables>,
    hasher: DefaultHashBuilder,
    epoch: AtomicU32,
}

impl Registry {
    pub fn new() -> Self {
        Self {
            tables: RwLock::new(Tables {
                series: HashTable::new(),
                families: Vec::new(),
            }),
            hasher: DefaultHashBuilder::default(),
            epoch: AtomicU32::new(0),
        }
    }

    /// Label order does not matter: `{a,b}` and `{b,a}` are one series.
    fn hash<'a>(&self, kind: Kind, name: &str, labels: impl Iterator<Item = &'a Label>) -> u64 {
        labels.fold(self.hasher.hash_one((kind, name)), |hash, label| {
            hash.wrapping_add(self.hasher.hash_one(label))
        })
    }

    fn series(&self, kind: Kind, key: &Key) -> Arc<Series> {
        let epoch = self.epoch.load(Relaxed);
        let name = key.name();
        let hash = self.hash(kind, name, key.labels());
        {
            let tables = self.tables.read().unwrap_or_else(PoisonError::into_inner);
            let found = tables.series.find(hash, |series| {
                matches(series, kind, name, key.labels().len(), key.labels())
            });
            if let Some(series) = found {
                // Skipping the store when nothing changes keeps hot series' cache lines shared.
                if series.last_used.load(Relaxed) != epoch {
                    series.last_used.store(epoch, Relaxed);
                }
                return series.clone();
            }
        }
        self.insert(kind, key, epoch)
    }

    fn insert(&self, kind: Kind, key: &Key, epoch: u32) -> Arc<Series> {
        let mut labels: Vec<Label> = key.labels().map(sanitize_label).collect();
        let name = key.name();
        let mut tables = self.tables.write().unwrap_or_else(PoisonError::into_inner);
        let Tables { series, families } = &mut *tables;

        let position = families
            .iter()
            .position(|(family, _)| family.kind == kind && family.name.as_str() == name)
            .unwrap_or_else(|| {
                let family = Family {
                    name: key.name_shared(),
                    kind,
                    instrument: instrument(name),
                };
                families.push((Arc::new(family), 0));
                families.len() - 1
            });
        let (family, count) = &mut families[position];

        let mut hash = self.hash(kind, name, labels.iter());
        if let Some(found) = find(series, hash, kind, name, &labels) {
            return found;
        }
        if *count >= MAX_SERIES_PER_METRIC - 1 {
            labels = vec![OVERFLOW_LABEL];
            hash = self.hash(kind, name, labels.iter());
            if let Some(found) = find(series, hash, kind, name, &labels) {
                return found;
            }
        }
        *count += 1;
        let added = Arc::new(Series::new(family.clone(), labels, epoch));
        series.insert_unique(hash, added.clone(), |series| {
            self.hash(
                series.family.kind,
                series.family.name.as_str(),
                series.labels.iter(),
            )
        });
        added
    }

    /// Everything to export now. Also drops idle series and starts the next idle period.
    pub fn snapshot(&self) -> Vec<MetricSnapshot> {
        let epoch = self.epoch.fetch_add(1, Relaxed);
        self.drop_idle(epoch);

        let tables = self.tables.read().unwrap_or_else(PoisonError::into_inner);
        let mut metrics: Vec<MetricSnapshot> = tables
            .families
            .iter()
            .map(|(family, count)| MetricSnapshot {
                family: family.clone(),
                series: Vec::with_capacity(*count),
            })
            .collect();
        for series in tables.series.iter().filter(|series| series.has_value()) {
            if let Some(metric) = metrics
                .iter_mut()
                .find(|metric| Arc::ptr_eq(&metric.family, &series.family))
            {
                metric.series.push(series.clone());
            }
        }
        metrics.retain(|metric| !metric.series.is_empty());
        metrics
    }

    fn drop_idle(&self, epoch: u32) {
        let is_idle = |series: &Arc<Series>| {
            series.family.kind != Kind::Gauge
                && epoch.saturating_sub(series.last_used.load(Relaxed)) > MAX_IDLE_EXPORTS
                // A caller may keep a handle and never look the series up again.
                && Arc::strong_count(series) == 1
        };
        let any_idle = {
            let tables = self.tables.read().unwrap_or_else(PoisonError::into_inner);
            tables.series.iter().any(is_idle)
        };
        if !any_idle {
            return;
        }
        let mut tables = self.tables.write().unwrap_or_else(PoisonError::into_inner);
        let Tables { series, families } = &mut *tables;
        series.retain(|series| {
            let idle = is_idle(series);
            if idle
                && let Some((_, count)) = families
                    .iter_mut()
                    .find(|(family, _)| Arc::ptr_eq(family, &series.family))
            {
                *count -= 1;
            }
            !idle
        });
        series.shrink_to_fit(|series| {
            self.hash(
                series.family.kind,
                series.family.name.as_str(),
                series.labels.iter(),
            )
        });
    }
}

fn matches<'a>(
    series: &Series,
    kind: Kind,
    name: &str,
    count: usize,
    mut labels: impl Iterator<Item = &'a Label>,
) -> bool {
    series.family.kind == kind
        && series.labels.len() == count
        && series.family.name.as_str() == name
        && labels.all(|label| series.labels.contains(label))
}

fn find(
    table: &HashTable<Arc<Series>>,
    hash: u64,
    kind: Kind,
    name: &str,
    labels: &[Label],
) -> Option<Arc<Series>> {
    table
        .find(hash, |series| {
            matches(series, kind, name, labels.len(), labels.iter())
        })
        .cloned()
}

/// Request paths and methods come from clients; every other label is a closed set or a site identity.
/// A label that changes here is never found by the fast lookup, so secrets are not kept as keys.
fn sanitize_label(label: &Label) -> Label {
    if !matches!(label.key(), "path" | "method") {
        return label.clone();
    }
    let value = sanitize_text(label.value()).into_owned();
    Label::new(label.key().to_owned(), value)
}

fn lock(state: &Mutex<Distribution>) -> std::sync::MutexGuard<'_, Distribution> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn unix_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as u64)
}

/// The global `metrics` recorder. Units and descriptions come from [`instrument`], not `describe_*!`.
#[derive(Clone)]
pub struct MetricsRecorder(pub Arc<Registry>);

impl Recorder for MetricsRecorder {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

    fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
        Counter::from_arc(self.0.series(Kind::Counter, key))
    }

    fn register_gauge(&self, key: &Key, _: &Metadata<'_>) -> Gauge {
        Gauge::from_arc(self.0.series(Kind::Gauge, key))
    }

    fn register_histogram(&self, key: &Key, _: &Metadata<'_>) -> Histogram {
        Histogram::from_arc(self.0.series(Kind::Histogram, key))
    }
}

#[cfg(test)]
mod tests {
    use metrics::{counter, gauge, histogram, with_local_recorder};

    use super::*;

    fn recorder() -> MetricsRecorder {
        MetricsRecorder(Arc::new(Registry::new()))
    }

    fn metric(recorder: &MetricsRecorder, name: &str) -> Vec<Arc<Series>> {
        recorder
            .0
            .snapshot()
            .into_iter()
            .find(|metric| metric.family.name.as_str() == name)
            .map_or_else(Vec::new, |metric| metric.series)
    }

    fn total(series: &Series) -> u64 {
        match &series.value {
            Value::Counter(total) => total.load(Relaxed),
            _ => panic!("not a counter"),
        }
    }

    #[test]
    fn label_order_does_not_split_a_series() {
        let recorder = recorder();
        with_local_recorder(&recorder, || {
            counter!("c", "a" => "1", "b" => "2").increment(1);
            counter!("c", "b" => "2", "a" => "1").increment(2);
            counter!("c", "a" => "2", "b" => "1").increment(5);
            counter!("c", "a" => "1").increment(7);
        });
        let mut totals: Vec<u64> = metric(&recorder, "c").iter().map(|s| total(s)).collect();
        totals.sort();
        assert_eq!(totals, [3, 5, 7]);
    }

    #[test]
    fn histogram_boundaries_are_inclusive_and_fine_enough_for_hot_reads() {
        let recorder = recorder();
        with_local_recorder(&recorder, || {
            for ms in [0.4, 1.0, 3.0, 180.0, 240.0, 20_000.0, f64::NAN] {
                histogram!("hosting_response_time_ms", "tier" => "hot").record(ms);
            }
        });
        let series = metric(&recorder, "hosting_response_time_ms");
        let Value::Histogram(state) = &series[0].value else {
            panic!("not a histogram")
        };
        let state = lock(state).clone();
        assert_eq!(*state.buckets, [2, 0, 1, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 1]);
        assert_eq!((state.count, state.min, state.max), (6, 0.4, 20_000.0));
        assert_eq!(state.sum, 20_424.4);
    }

    #[test]
    fn a_gauge_set_to_nan_stops_reporting_and_can_return() {
        let recorder = recorder();
        let set = |value: f64| {
            with_local_recorder(&recorder, || gauge!("revalidate_dlq_entries").set(value))
        };
        set(581.0);
        assert_eq!(metric(&recorder, "revalidate_dlq_entries").len(), 1);
        set(f64::NAN);
        assert!(metric(&recorder, "revalidate_dlq_entries").is_empty());
        set(2.0);
        assert_eq!(metric(&recorder, "revalidate_dlq_entries").len(), 1);
    }

    #[test]
    fn new_label_sets_past_the_bound_share_one_overflow_series() {
        let recorder = recorder();
        with_local_recorder(&recorder, || {
            for site in 0..MAX_SERIES_PER_METRIC + 500 {
                counter!("site_requests_total", "site" => site.to_string()).increment(1);
            }
            counter!("site_requests_total", "site" => "0").increment(1);
            counter!("other_total", "site" => "new").increment(1);
        });
        let series = metric(&recorder, "site_requests_total");
        assert_eq!(series.len(), MAX_SERIES_PER_METRIC);
        let overflow = series
            .iter()
            .find(|s| *s.labels == [OVERFLOW_LABEL])
            .unwrap();
        assert_eq!(total(overflow), 501);
        assert_eq!(
            series.iter().map(|s| total(s)).sum::<u64>(),
            MAX_SERIES_PER_METRIC as u64 + 501
        );
        assert_eq!(metric(&recorder, "other_total")[0].labels[0].value(), "new");
    }

    #[test]
    fn idle_counters_are_dropped_but_gauges_and_held_handles_stay() {
        let recorder = recorder();
        let held = with_local_recorder(&recorder, || {
            counter!("c", "site" => "idle").increment(9);
            counter!("c", "site" => "busy").increment(1);
            gauge!("g").set(1.0);
            counter!("held")
        });
        for _ in 0..MAX_IDLE_EXPORTS + 2 {
            recorder.0.snapshot();
            with_local_recorder(&recorder, || counter!("c", "site" => "busy").increment(1));
        }
        let left = metric(&recorder, "c");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].labels[0].value(), "busy");
        assert_eq!(metric(&recorder, "g").len(), 1);
        held.increment(3);
        assert_eq!(total(&metric(&recorder, "held")[0]), 3);

        with_local_recorder(&recorder, || counter!("c", "site" => "idle").increment(1));
        let back = metric(&recorder, "c");
        let back = back.iter().find(|s| s.labels[0].value() == "idle").unwrap();
        assert_eq!(total(back), 1);
    }

    #[test]
    fn request_paths_are_redacted_before_they_become_labels() {
        let recorder = recorder();
        with_local_recorder(&recorder, || {
            for token in ["one", "two"] {
                counter!("http_requests_total", "path" => format!("/p/{token}/x")).increment(1);
            }
            counter!("site_requests_total", "site" => "/p/one").increment(1);
        });
        let requests = metric(&recorder, "http_requests_total");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].labels[0].value(), "/p/<redacted>/x");
        assert_eq!(total(&requests[0]), 2);
        assert_eq!(
            metric(&recorder, "site_requests_total")[0].labels[0].value(),
            "/p/one"
        );
    }

    #[test]
    fn concurrent_recording_loses_nothing() {
        let recorder = recorder();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    with_local_recorder(&recorder, || {
                        for i in 0..5_000u32 {
                            counter!("c", "site" => (i % 100).to_string()).increment(1);
                            histogram!("h").record(1.0);
                        }
                    });
                });
            }
            for _ in 0..50 {
                recorder.0.snapshot();
            }
        });
        let series = metric(&recorder, "c");
        assert_eq!(series.len(), 100);
        assert!(series.iter().all(|s| total(s) == 400));
        let Value::Histogram(state) = &metric(&recorder, "h")[0].value else {
            panic!("not a histogram")
        };
        assert_eq!(lock(state).count, 40_000);
    }
}

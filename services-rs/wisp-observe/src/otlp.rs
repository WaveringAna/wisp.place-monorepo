//! OTLP metrics requests, written straight into a gzip stream so thousands of series never need an
//! uncompressed buffer. Protobuf messages carry their length first; every value here has a fixed
//! width, so lengths depend only on names and labels and stay right while values change.

use std::io::{self, Write};
use std::sync::atomic::Ordering::Relaxed;

use flate2::Compression;
use flate2::write::GzEncoder;
use metrics::Label;
use serde_json::{Value as Json, json};

use crate::registry::{Distribution, Kind, MetricSnapshot, Series, Value};

const CUMULATIVE: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Protobuf,
    Json,
}

impl Encoding {
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Protobuf => "application/x-protobuf",
            Self::Json => "application/json",
        }
    }
}

/// What every request says about this process.
pub struct Resource {
    pub service: &'static str,
    pub version: &'static str,
    pub instance: String,
}

impl Resource {
    fn attributes(&self) -> [(&str, &str); 3] {
        [
            ("service.name", self.service),
            ("service.version", self.version),
            ("instance", &self.instance),
        ]
    }
}

/// One gzip-compressed `ExportMetricsServiceRequest`.
pub fn encode(
    encoding: Encoding,
    resource: &Resource,
    metrics: &[MetricSnapshot],
    now_nanos: u64,
) -> io::Result<Vec<u8>> {
    let mut out = GzEncoder::new(Vec::new(), Compression::fast());
    match encoding {
        Encoding::Protobuf => write_protobuf(&mut out, resource, metrics, now_nanos)?,
        Encoding::Json => write_json(&mut out, resource, metrics, now_nanos)?,
    }
    out.finish()
}

fn gauge_or_counter(value: &Value) -> f64 {
    match value {
        Value::Counter(total) => total.load(Relaxed) as f64,
        Value::Gauge(bits) => f64::from_bits(bits.load(Relaxed)),
        Value::Histogram(_) => unreachable!("histograms are written as distributions"),
    }
}

fn distribution(value: &Value) -> Option<Distribution> {
    match value {
        Value::Histogram(state) => Some(state.lock().unwrap_or_else(|e| e.into_inner()).clone()),
        _ => None,
    }
}

// Protobuf field keys: every field number here is below 16, so a key is one byte.
const fn fixed64(field: u8) -> u8 {
    field << 3 | 1
}
const fn delimited(field: u8) -> u8 {
    field << 3 | 2
}
const fn varint(field: u8) -> u8 {
    field << 3
}

fn varint_len(value: usize) -> usize {
    (value.max(1).ilog2() / 7 + 1) as usize
}

/// Length of a delimited field with a `len`-byte body, key and length prefix included.
fn field_len(len: usize) -> usize {
    1 + varint_len(len) + len
}

fn write_header(out: &mut impl Write, key: u8, mut len: usize) -> io::Result<()> {
    out.write_all(&[key])?;
    while len >= 0x80 {
        out.write_all(&[len as u8 | 0x80])?;
        len >>= 7;
    }
    out.write_all(&[len as u8])
}

fn write_text(out: &mut impl Write, key: u8, text: &str) -> io::Result<()> {
    write_header(out, key, text.len())?;
    out.write_all(text.as_bytes())
}

fn write_fixed(out: &mut impl Write, field: u8, bytes: [u8; 8]) -> io::Result<()> {
    out.write_all(&[fixed64(field)])?;
    out.write_all(&bytes)
}

/// `KeyValue { key = 1, value = 2: AnyValue { string_value = 1 } }`
fn attribute_len(key: &str, value: &str) -> usize {
    field_len(key.len()) + field_len(field_len(value.len()))
}

fn write_attribute(out: &mut impl Write, field: u8, key: &str, value: &str) -> io::Result<()> {
    write_header(out, delimited(field), attribute_len(key, value))?;
    write_text(out, delimited(1), key)?;
    write_header(out, delimited(2), field_len(value.len()))?;
    write_text(out, delimited(1), value)
}

fn point_len(series: &Series) -> usize {
    let attributes: usize = series
        .labels
        .iter()
        .map(|label| field_len(attribute_len(label.key(), label.value())))
        .sum();
    let values = match series.family.kind {
        // start, time, value
        Kind::Counter | Kind::Gauge => 3 * 9,
        // start, time, count, sum, min, max, then packed counts and bounds
        Kind::Histogram => {
            let bounds = series.family.instrument.bounds.len();
            6 * 9 + field_len(8 * (bounds + 1)) + field_len(8 * bounds)
        }
    };
    attributes + values
}

/// `NumberDataPoint` or `HistogramDataPoint`
fn write_point(out: &mut impl Write, series: &Series, now_nanos: u64) -> io::Result<()> {
    write_header(out, delimited(1), point_len(series))?;
    write_fixed(out, 2, series.start_nanos.to_le_bytes())?;
    write_fixed(out, 3, now_nanos.to_le_bytes())?;
    let attributes_field = match distribution(&series.value) {
        None => {
            write_fixed(out, 4, gauge_or_counter(&series.value).to_le_bytes())?;
            7
        }
        Some(state) => {
            let bounds = series.family.instrument.bounds;
            write_fixed(out, 4, state.count.to_le_bytes())?;
            write_fixed(out, 5, state.sum.to_le_bytes())?;
            write_header(out, delimited(6), 8 * state.buckets.len())?;
            for count in &state.buckets {
                out.write_all(&count.to_le_bytes())?;
            }
            write_header(out, delimited(7), 8 * bounds.len())?;
            for bound in bounds {
                out.write_all(&bound.to_le_bytes())?;
            }
            write_fixed(out, 11, state.min.to_le_bytes())?;
            write_fixed(out, 12, state.max.to_le_bytes())?;
            9
        }
    };
    for label in &series.labels {
        write_attribute(out, attributes_field, label.key(), label.value())?;
    }
    Ok(())
}

struct MetricLengths {
    data: usize,
    metric: usize,
}

fn metric_lengths(metric: &MetricSnapshot) -> MetricLengths {
    let family = &metric.family;
    let points: usize = metric
        .series
        .iter()
        .map(|series| field_len(point_len(series)))
        .sum();
    // Two bytes each for the temporality and monotonic fields.
    let data = points
        + match family.kind {
            Kind::Counter => 4,
            Kind::Gauge => 0,
            Kind::Histogram => 2,
        };
    let metric = field_len(family.name.as_str().len())
        + field_len(family.instrument.description.len())
        + field_len(family.instrument.unit.len())
        + field_len(data);
    MetricLengths { data, metric }
}

fn write_metric(
    out: &mut impl Write,
    metric: &MetricSnapshot,
    lengths: &MetricLengths,
    now_nanos: u64,
) -> io::Result<()> {
    let family = &metric.family;
    write_header(out, delimited(2), lengths.metric)?;
    write_text(out, delimited(1), family.name.as_str())?;
    write_text(out, delimited(2), family.instrument.description)?;
    write_text(out, delimited(3), family.instrument.unit)?;
    let data_field = match family.kind {
        Kind::Gauge => 5,
        Kind::Counter => 7,
        Kind::Histogram => 9,
    };
    write_header(out, delimited(data_field), lengths.data)?;
    for series in &metric.series {
        write_point(out, series, now_nanos)?;
    }
    match family.kind {
        Kind::Gauge => Ok(()),
        Kind::Histogram => out.write_all(&[varint(2), CUMULATIVE]),
        Kind::Counter => out.write_all(&[varint(2), CUMULATIVE, varint(3), 1]),
    }
}

fn write_protobuf(
    out: &mut impl Write,
    resource: &Resource,
    metrics: &[MetricSnapshot],
    now_nanos: u64,
) -> io::Result<()> {
    let attributes = resource.attributes();
    let resource_len: usize = attributes
        .iter()
        .map(|(key, value)| field_len(attribute_len(key, value)))
        .sum();
    let scope_len = field_len(resource.service.len());
    let lengths: Vec<MetricLengths> = metrics.iter().map(metric_lengths).collect();
    let scope_metrics_len = field_len(scope_len)
        + lengths
            .iter()
            .map(|len| field_len(len.metric))
            .sum::<usize>();

    write_header(
        out,
        delimited(1),
        field_len(resource_len) + field_len(scope_metrics_len),
    )?;
    write_header(out, delimited(1), resource_len)?;
    for (key, value) in attributes {
        write_attribute(out, 1, key, value)?;
    }
    write_header(out, delimited(2), scope_metrics_len)?;
    write_header(out, delimited(1), scope_len)?;
    write_text(out, delimited(1), resource.service)?;
    for (metric, lengths) in metrics.iter().zip(&lengths) {
        write_metric(out, metric, lengths, now_nanos)?;
    }
    Ok(())
}

fn json_attribute(key: &str, value: &str) -> Json {
    json!({ "key": key, "value": { "stringValue": value } })
}

fn json_point(series: &Series, now_nanos: u64) -> Json {
    let attributes: Vec<Json> = series
        .labels
        .iter()
        .map(|label: &Label| json_attribute(label.key(), label.value()))
        .collect();
    let start = series.start_nanos.to_string();
    let now = now_nanos.to_string();
    match distribution(&series.value) {
        None => json!({
            "attributes": attributes,
            "startTimeUnixNano": start,
            "timeUnixNano": now,
            "asDouble": gauge_or_counter(&series.value),
        }),
        Some(state) => json!({
            "attributes": attributes,
            "bucketCounts": state.buckets,
            "explicitBounds": series.family.instrument.bounds,
            "count": state.count,
            "sum": state.sum,
            "min": state.min,
            "max": state.max,
            "startTimeUnixNano": start,
            "timeUnixNano": now,
        }),
    }
}

/// Writes `items` separated by commas.
fn write_list<T>(
    out: &mut impl Write,
    items: &[T],
    mut write: impl FnMut(&mut dyn Write, &T) -> io::Result<()>,
) -> io::Result<()> {
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.write_all(b",")?;
        }
        write(out, item)?;
    }
    Ok(())
}

fn write_json(
    out: &mut impl Write,
    resource: &Resource,
    metrics: &[MetricSnapshot],
    now_nanos: u64,
) -> io::Result<()> {
    let attributes = resource
        .attributes()
        .map(|(key, value)| json_attribute(key, value));
    write!(
        out,
        r#"{{"resourceMetrics":[{{"resource":{},"scopeMetrics":[{{"scope":{},"metrics":["#,
        json!({ "attributes": attributes, "droppedAttributesCount": 0 }),
        json!({ "name": resource.service }),
    )?;
    write_list(out, metrics, |mut out, metric| {
        let family = &metric.family;
        let (data, suffix) = match family.kind {
            Kind::Gauge => ("gauge", ""),
            Kind::Histogram => ("histogram", r#","aggregationTemporality":2"#),
            Kind::Counter => ("sum", r#","aggregationTemporality":2,"isMonotonic":true"#),
        };
        write!(
            out,
            r#"{{"name":{},"description":{},"unit":{},"{data}":{{"dataPoints":["#,
            json!(family.name.as_str()),
            json!(family.instrument.description),
            json!(family.instrument.unit),
        )?;
        write_list(&mut out, &metric.series, |out, series| {
            write!(out, "{}", json_point(series, now_nanos))
        })?;
        write!(out, "]{suffix}}}}}")
    })?;
    out.write_all(b"]}]}]}")
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::sync::Arc;

    use metrics::{counter, gauge, histogram, with_local_recorder};
    use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
    use opentelemetry_proto::tonic::common::v1::{KeyValue, any_value};
    use opentelemetry_proto::tonic::metrics::v1::{metric::Data, number_data_point};
    use prost::Message;

    use super::*;
    use crate::registry::{MetricsRecorder, Registry};

    fn resource() -> Resource {
        Resource {
            service: "hosting-service",
            version: "1.0.0",
            instance: "hosting-service-edge1".into(),
        }
    }

    fn sample() -> Vec<MetricSnapshot> {
        let recorder = MetricsRecorder(Arc::new(Registry::new()));
        with_local_recorder(&recorder, || {
            counter!("site_requests_total", "did" => "did:plc:é", "site" => "x".repeat(300), "html" => "").increment(41);
            counter!("site_requests_total", "did" => "did:plc:b", "site" => "b", "html" => "true")
                .increment(1);
            gauge!("revalidate_dlq_entries").set(-581.5);
            for ms in [0.5, 7.0, 99_999.0] {
                histogram!("hosting_response_time_ms", "tier" => "hot").record(ms);
            }
        });
        let mut metrics = recorder.0.snapshot();
        let label = Label::from_static_parts("kind", "rss");
        metrics.push(MetricSnapshot::observed(
            "process_memory_bytes",
            [([label], 5e9)],
        ));
        metrics
    }

    fn unzip(bytes: &[u8]) -> Vec<u8> {
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(bytes)
            .read_to_end(&mut raw)
            .unwrap();
        raw
    }

    fn labels(attributes: &[KeyValue]) -> Vec<(String, String)> {
        attributes
            .iter()
            .map(|attribute| {
                let value = attribute.value.clone().and_then(|value| value.value);
                let Some(any_value::Value::StringValue(text)) = value else {
                    panic!("not a string: {value:?}")
                };
                (attribute.key.clone(), text)
            })
            .collect()
    }

    /// Decodes with the published OTLP schema, so a wrong length or field number cannot pass.
    #[test]
    fn protobuf_decodes_with_the_official_schema() {
        let body = unzip(
            &encode(
                Encoding::Protobuf,
                &resource(),
                &sample(),
                1_800_000_000_000_000_000,
            )
            .unwrap(),
        );
        let request = ExportMetricsServiceRequest::decode(&*body).unwrap();

        let [resource_metrics] = &request.resource_metrics[..] else {
            panic!("one resource")
        };
        assert_eq!(
            labels(&resource_metrics.resource.as_ref().unwrap().attributes),
            [
                ("service.name", "hosting-service"),
                ("service.version", "1.0.0"),
                ("instance", "hosting-service-edge1")
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
        );
        let scope = &resource_metrics.scope_metrics[0];
        assert_eq!(scope.scope.as_ref().unwrap().name, "hosting-service");
        let metric = |name: &str| {
            scope
                .metrics
                .iter()
                .find(|metric| metric.name == name)
                .unwrap()
        };
        assert_eq!(scope.metrics.len(), 4);

        let Some(Data::Sum(sum)) = &metric("site_requests_total").data else {
            panic!("counter")
        };
        assert!(sum.is_monotonic && sum.aggregation_temporality == 2);
        assert_eq!(sum.data_points.len(), 2);
        let long = sum
            .data_points
            .iter()
            .find(|point| labels(&point.attributes)[1].1.len() == 300)
            .unwrap();
        assert_eq!(long.value, Some(number_data_point::Value::AsDouble(41.0)));
        assert_eq!(
            labels(&long.attributes)[0],
            ("did".into(), "did:plc:é".into())
        );
        assert_eq!(labels(&long.attributes)[2], ("html".into(), String::new()));
        assert_eq!(long.time_unix_nano, 1_800_000_000_000_000_000);
        assert!(long.start_time_unix_nano > 0);

        let Some(Data::Gauge(gauge)) = &metric("revalidate_dlq_entries").data else {
            panic!("gauge")
        };
        assert_eq!(
            gauge.data_points[0].value,
            Some(number_data_point::Value::AsDouble(-581.5))
        );

        let response = metric("hosting_response_time_ms");
        assert_eq!(response.unit, "ms");
        assert!(
            response
                .description
                .starts_with("Hosting time to response headers")
        );
        let Some(Data::Histogram(histogram)) = &response.data else {
            panic!("histogram")
        };
        assert_eq!(histogram.aggregation_temporality, 2);
        let point = &histogram.data_points[0];
        assert_eq!(point.explicit_bounds.len(), 13);
        assert_eq!(
            point.bucket_counts,
            [1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]
        );
        assert_eq!((point.count, point.sum), (3, Some(100_006.5)));
        assert_eq!((point.min, point.max), (Some(0.5), Some(99_999.0)));
        assert_eq!(labels(&point.attributes), [("tier".into(), "hot".into())]);
    }

    #[test]
    fn json_carries_the_same_points() {
        let body = unzip(&encode(Encoding::Json, &resource(), &sample(), 7).unwrap());
        let request: Json = serde_json::from_slice(&body).unwrap();
        let resource_metrics = &request["resourceMetrics"][0];
        assert_eq!(
            resource_metrics["resource"]["attributes"][0],
            json!({ "key": "service.name", "value": { "stringValue": "hosting-service" } })
        );
        let metrics = resource_metrics["scopeMetrics"][0]["metrics"]
            .as_array()
            .unwrap();
        let metric = |name: &str| {
            metrics
                .iter()
                .find(|metric| metric["name"] == name)
                .unwrap()
        };
        let sum = &metric("site_requests_total")["sum"];
        assert_eq!(
            (&sum["aggregationTemporality"], &sum["isMonotonic"]),
            (&json!(2), &json!(true))
        );
        assert_eq!(sum["dataPoints"].as_array().unwrap().len(), 2);
        let point = &metric("hosting_response_time_ms")["histogram"]["dataPoints"][0];
        assert_eq!(
            (&point["count"], &point["timeUnixNano"]),
            (&json!(3), &json!("7"))
        );
        assert_eq!(
            metric("process_memory_bytes")["gauge"]["dataPoints"][0]["asDouble"],
            5e9
        );
        assert_eq!(metric("process_memory_bytes")["unit"], "By");
    }

    #[test]
    fn varint_lengths_match_what_is_written() {
        for len in [0, 1, 127, 128, 16_383, 16_384, 2_097_151, 2_097_152] {
            let mut out = Vec::new();
            write_header(&mut out, 0, len).unwrap();
            assert_eq!(out.len(), 1 + varint_len(len), "{len}");
        }
    }
}

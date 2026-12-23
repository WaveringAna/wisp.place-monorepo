//! Units, descriptions and histogram boundaries of the metrics both services export.

pub struct Instrument {
    pub description: &'static str,
    pub unit: &'static str,
    /// Inclusive upper bounds; only histograms use them.
    pub bounds: &'static [f64],
}

/// Hot reads answer in about a millisecond and cold S3 reads in hundreds, so buckets start at 1 ms.
const RESPONSE_BOUNDS_MS: &[f64] = &[
    1.0, 2.5, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0,
];
/// The OpenTelemetry SDK default.
const DEFAULT_BOUNDS: &[f64] = &[
    0.0, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0, 500.0, 750.0, 1000.0, 2500.0, 5000.0, 7500.0,
    10000.0,
];

const fn plain(description: &'static str) -> Instrument {
    with_unit(description, "")
}

const fn with_unit(description: &'static str, unit: &'static str) -> Instrument {
    Instrument {
        description,
        unit,
        bounds: DEFAULT_BOUNDS,
    }
}

const fn response_time(description: &'static str) -> Instrument {
    Instrument {
        description,
        unit: "ms",
        bounds: RESPONSE_BOUNDS_MS,
    }
}

static UNKNOWN: Instrument = plain("");

static INSTRUMENTS: &[(&str, Instrument)] = &[
    (
        "http_requests_total",
        plain("Total number of HTTP requests"),
    ),
    (
        "http_request_duration_ms",
        with_unit("HTTP request duration in milliseconds", "ms"),
    ),
    ("errors_total", plain("Total number of errors")),
    (
        "site_requests_total",
        plain("Requests served for a hosted site"),
    ),
    (
        "hosting_response_time_ms",
        response_time("Hosting time to response headers by serving tier, status class and kind"),
    ),
    (
        "hosting_takedown_list_age_seconds",
        with_unit("Seconds since hosting last verified its takedown list", "s"),
    ),
    (
        "hosting_not_found_total",
        plain("Hosting 404 responses by reason"),
    ),
    (
        "hosting_db_read_retries_total",
        plain("Hosting replica reads retried after a dropped connection, by outcome"),
    ),
    (
        "hosting_warm_mirror_objects_total",
        plain("Storage keys the warm mirror visited, by outcome"),
    ),
    (
        "hosting_warm_mirror_bytes_total",
        with_unit(
            "Bytes the warm mirror copied from cold storage into the warm tier",
            "By",
        ),
    ),
    (
        "s3_request_duration_ms",
        response_time("S3 command time to response headers by operation and outcome"),
    ),
    (
        "revalidate_fenced_rereads",
        plain("Sites awaiting a fenced firehose reread"),
    ),
    (
        "revalidate_fenced_reread_overdue_seconds",
        with_unit("Time since the oldest fenced reread was due", "s"),
    ),
    (
        "revalidate_quarantined_sites",
        plain("Sites fenced by the revalidation dead-letter queue, by latest failure class"),
    ),
    (
        "revalidate_dlq_entries",
        plain("Entries in the revalidation dead-letter stream"),
    ),
    (
        "revalidate_quarantine_oldest_age_seconds",
        with_unit(
            "Age of the oldest fenced site with a readable dead-letter record",
            "s",
        ),
    ),
    (
        "revalidate_quarantine_retries_total",
        plain("Quarantine retry transitions by outcome"),
    ),
    (
        "revalidate_repo_absence_probes_total",
        plain("Repo-absence probes of fenced sites' owner PDS, by answer and resulting action"),
    ),
    (
        "process_memory_bytes",
        with_unit("Process memory, by kind", "By"),
    ),
    (
        "process_uptime_seconds",
        with_unit(
            "Seconds since the process started, to compare memory at equal uptime across restarts",
            "s",
        ),
    ),
    (
        "cgroup_memory_bytes",
        with_unit(
            "Container memory from this process's cgroup v2 files, by kind; limit is absent when unlimited",
            "By",
        ),
    ),
    ("service_instance_info", plain("Service instance presence")),
];

pub fn instrument(name: &str) -> &'static Instrument {
    INSTRUMENTS
        .iter()
        .find_map(|(known, instrument)| (*known == name).then_some(instrument))
        .unwrap_or(&UNKNOWN)
}

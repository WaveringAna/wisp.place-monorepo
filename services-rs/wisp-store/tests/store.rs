//! The store against a loopback S3: caching, fencing, outages and the persisted formats.
mod support;

use bytes::Bytes;
use futures_util::TryStreamExt;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use support::{FakeS3, Fault};
use tempfile::TempDir;
use wisp_runtime::Env;
use wisp_store::{
    Body, ByteStream, Fill, Kind, Metadata, Source, Store, StreamObject, unavailable,
};

const PAGE: &str = "cas/bafpage.0a1b2c3d.html";
const IMAGE: &str = "cas/bafimage.0a1b2c3d.png";

fn custom(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn bytes(len: usize) -> Bytes {
    (0..len)
        .map(|n| (n * 31 % 251) as u8)
        .collect::<Vec<_>>()
        .into()
}

async fn collect(body: ByteStream) -> std::io::Result<Vec<u8>> {
    let chunks: Vec<_> = body.try_collect().await?;
    Ok(chunks.concat())
}

async fn read_all(object: StreamObject) -> std::io::Result<Vec<u8>> {
    collect(object.body.into_stream()).await
}

/// Stop at the last byte, as an HTTP server that has sent its content length does.
async fn read_exactly(object: StreamObject) -> Vec<u8> {
    let size = object.info.size as usize;
    let mut stream = object.body.into_stream();
    let mut data = Vec::new();
    while data.len() < size {
        data.extend(stream.try_next().await.unwrap().unwrap());
    }
    data
}

fn staged(cache: &Path) -> Vec<PathBuf> {
    fs::read_dir(cache.join(".staging"))
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().path())
        .collect()
}

fn failed_with(error: anyhow::Error) -> Kind {
    let text = format!("{error:#} {error:?}");
    for secret in ["cas/", "test-bucket", "127.0.0.1", "secret.example"] {
        assert!(!text.contains(secret), "{text}");
    }
    unavailable(&error)
        .unwrap_or_else(|| panic!("not an outage: {error:#}"))
        .kind
}

#[tokio::test]
async fn what_the_firehose_writes_hosting_serves_from_each_tier() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let meta = custom(&[
        ("encoding", "gzip"),
        ("mimeType", "text/html"),
        ("sourceCid", "bafsource"),
    ]);
    s3.firehose()
        .await
        .put(PAGE, "<h1>hi</h1>".into(), meta.clone())
        .await
        .unwrap();

    let headers = s3.object(&format!("sites/{PAGE}")).unwrap().headers;
    assert_eq!(headers["x-amz-meta-key"], "cas%2Fbafpage.0a1b2c3d.html");
    assert_eq!(headers["x-amz-meta-size"], "11");
    assert_eq!(headers["x-amz-meta-accesscount"], "0");
    assert_eq!(headers["x-amz-meta-compressed"], "false");
    assert!(!headers.contains_key("x-amz-meta-ttl"));
    assert_eq!(
        headers["x-amz-meta-custom"],
        r#"{"encoding":"gzip","mimeType":"text/html","sourceCid":"bafsource"}"#
    );

    let store = s3.hosting(cache.path()).await;
    let mut seen = Vec::new();
    for step in 0..3 {
        let object = store.get(PAGE).await.unwrap().unwrap();
        assert_eq!(
            (&object.data[..], &*object.metadata),
            (&b"<h1>hi</h1>"[..], &meta)
        );
        assert_eq!(
            object.info.checksum.as_bytes(),
            headers["x-amz-meta-checksum"].as_bytes()
        );
        seen.push(object.source);
        store.settle().await;
        if step == 1 {
            store.clear_hot().await;
        }
    }
    assert_eq!(seen, [Source::Cold, Source::Hot, Source::Warm]);
    assert_eq!(s3.count("GET sites/cas/"), 1);
    assert!(store.is_hot(PAGE) && store.warm_has(PAGE).await.unwrap());
    let stats = store.stats().await.unwrap();
    assert_eq!(
        (
            stats.warm.unwrap().items,
            stats.cold.items,
            stats.hot.unwrap().bytes
        ),
        (1, 1, 11)
    );
}

#[tokio::test]
async fn a_streamed_body_fills_the_warm_tier_by_its_last_byte() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let data = bytes(1_000_000);
    s3.firehose()
        .await
        .put(IMAGE, data.clone(), HashMap::new())
        .await
        .unwrap();
    let store = s3.hosting(cache.path()).await;

    let object = store.get_stream(IMAGE).await.unwrap().unwrap();
    assert!(matches!(object.body, Body::Stream(_)));
    assert_eq!(object.source, Source::Cold);
    assert!(read_exactly(object).await == data);
    store.settle().await;

    let object = store.get_stream(IMAGE).await.unwrap().unwrap();
    assert!(matches!(object.body, Body::File(_)));
    assert_eq!((object.source, object.info.size), (Source::Warm, 1_000_000));
    assert!(read_all(object).await.unwrap() == data);
    assert_eq!(s3.count("GET sites/cas/"), 1);
    assert!(!store.is_hot(IMAGE), "media stays out of memory");
    assert!(staged(cache.path()).is_empty());
}

#[tokio::test]
async fn streamed_pages_enter_memory_only_by_placement_and_size() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let (firehose, store) = (s3.firehose().await, s3.hosting(cache.path()).await);
    let small_image = "cas/small.0a1b2c3d.png";
    for (key, len) in [
        ("a/index.html", 200_000),
        ("b/index.html", 300_000),
        (small_image, 10),
        ("c.css", 0),
    ] {
        firehose.put(key, bytes(len), HashMap::new()).await.unwrap();
        assert!(
            read_exactly(store.get_stream(key).await.unwrap().unwrap()).await == bytes(len),
            "{key}"
        );
    }
    store.settle().await;
    let hot = ["a/index.html", "b/index.html", small_image, "c.css"].map(|key| store.is_hot(key));
    assert_eq!(hot, [true, false, false, true]);
    // A buffered read is a request for the bytes themselves, so size alone decides.
    assert_eq!(
        store.get(small_image).await.unwrap().unwrap().source,
        Source::Warm
    );
    assert!(store.is_hot(small_image));
    // Refilled from disk once memory has let go of it.
    store.clear_hot().await;
    let object = store.get_stream("a/index.html").await.unwrap().unwrap();
    assert!(matches!(object.body, Body::Full(_)) && object.source == Source::Warm);
    assert!(store.is_hot("a/index.html"));
}

#[tokio::test]
async fn an_abandoned_or_broken_stream_caches_nothing() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    s3.firehose()
        .await
        .put(IMAGE, bytes(4_000_000), HashMap::new())
        .await
        .unwrap();
    let store = s3.hosting(cache.path()).await;

    let mut stream = store
        .get_stream(IMAGE)
        .await
        .unwrap()
        .unwrap()
        .body
        .into_stream();
    let mut taken = 0;
    while taken < 600_000 {
        taken += stream.try_next().await.unwrap().unwrap().len();
    }
    assert!(taken < 4_000_000);
    assert_eq!(staged(cache.path()).len(), 1);
    drop(stream);
    s3.fault(Fault::Truncate);
    assert!(
        read_all(store.get_stream(IMAGE).await.unwrap().unwrap())
            .await
            .is_err()
    );
    store.settle().await;
    assert!(!store.warm_has(IMAGE).await.unwrap());
    assert!(staged(cache.path()).is_empty());

    s3.fault(None);
    read_all(store.get_stream(IMAGE).await.unwrap().unwrap())
        .await
        .unwrap();
    store.settle().await;
    assert!(
        store.warm_has(IMAGE).await.unwrap(),
        "the key can be copied again"
    );
}

#[tokio::test]
async fn a_distant_range_transfers_little_else_and_caches_nothing() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let data = Bytes::from(bytes(1_000_003).repeat(32));
    s3.seed(&format!("sites/{IMAGE}"), data.clone(), &[]);
    s3.seed(&format!("private-sites/{IMAGE}"), data.clone(), &[]);
    let public = s3.hosting(cache.path()).await;
    for store in [&public, &public.private()] {
        let first = s3.inner.lock().unwrap().sent.len();
        let before = s3.count("GET ");
        let object = store.get_stream(IMAGE).await.unwrap().unwrap();
        let ranges = object.ranges.clone().unwrap();
        let end = data.len() as u64;
        for near_or_invalid in [0..end, 10..20, 2_000_000..2_000_000, 2_000_000..end + 1] {
            assert!(ranges.open(near_or_invalid).await.is_none());
        }
        assert_eq!(s3.count("GET "), before + 1);

        let part = ranges.open(20_000_000..20_100_000).await.unwrap();
        drop(object);
        assert!(collect(part).await.unwrap() == data[20_000_000..20_100_000]);
        let tail = ranges.open(end - 7..end).await.unwrap();
        assert!(collect(tail).await.unwrap() == data[data.len() - 7..]);
        let sent = s3.inner.lock().unwrap().sent[first..].to_vec();
        assert_eq!(sent[1..], [100_000, 7]);
        // What the sockets took before the first body was dropped.
        assert!(sent[0] < data.len() / 2, "{sent:?}");
        store.settle().await;
    }
    assert!(!public.is_hot(IMAGE) && !public.warm_has(IMAGE).await.unwrap());
    assert!(staged(cache.path()).is_empty());
}

#[tokio::test]
async fn a_range_the_source_does_not_answer_exactly_leaves_the_original() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let store = s3.hosting(cache.path()).await;
    let data = bytes(3_000_000);
    let old = [
        ("x-amz-meta-checksum", "old"),
        ("x-amz-meta-custom", r#"{"sourceCid":"old"}"#),
    ];
    // The fake's ETag covers the length and first byte only, so just the first replacement has a
    // new one.
    let (mut other_tag, mut same_tag) = (data.to_vec(), data.to_vec());
    other_tag[0] ^= 1;
    same_tag[2_000_000] ^= 1;
    let cases = [
        (Some(Fault::Status(503, "SlowDown")), None),
        (Some(Fault::Status(403, "AccessDenied")), None),
        (Some(Fault::Status(404, "NoSuchKey")), None),
        (Some(Fault::IgnoreRange), None),
        (Some(Fault::WrongRange), None),
        (Some(Fault::RangeAsOk), None),
        (None, Some((other_tag, old))),
        (
            None,
            Some((same_tag, [("x-amz-meta-checksum", "new"), old[1]])),
        ),
        (
            None,
            Some((
                data.to_vec(),
                [old[0], ("x-amz-meta-custom", r#"{"sourceCid":"new"}"#)],
            )),
        ),
    ];
    for (n, (fault, replacement)) in cases.into_iter().enumerate() {
        let key = format!("cas/{n}.0a1b2c3d.png");
        let stored = format!("sites/{key}");
        s3.fault(None);
        s3.seed(&stored, data.clone(), &old);
        let object = store.get_stream(&key).await.unwrap().unwrap();
        s3.fault(fault);
        if let Some((body, headers)) = replacement {
            s3.seed(&stored, body, &headers);
        }
        let ranges = object.ranges.clone().unwrap();
        assert!(ranges.open(2_000_000..2_000_100).await.is_none(), "{n}");
        assert_eq!(s3.count(&format!("GET {stored}")), 2, "{n}: asked once");
        assert!(read_all(object).await.unwrap() == data, "{n}");
        assert_eq!(store.read_health().status, "healthy", "{n}");
    }
}

#[tokio::test]
async fn a_stalled_range_gives_way_to_the_original() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let store = s3.hosting(cache.path()).await;
    let data = bytes(3_000_000);
    s3.seed(&format!("sites/{IMAGE}"), data.clone(), &[]);
    let object = store.get_stream(IMAGE).await.unwrap().unwrap();
    let ranges = object.ranges.clone().unwrap();
    let _closed = s3.gate.clone().write_owned().await;
    let part = tokio::time::timeout(Duration::from_secs(6), ranges.open(2_000_000..2_000_100));
    assert!(part.await.expect("bounded").is_none());
    assert!(read_all(object).await.unwrap() == data);
}

#[tokio::test]
async fn a_range_cut_short_is_an_error() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let store = s3.hosting(cache.path()).await;
    s3.seed(&format!("sites/{IMAGE}"), bytes(3_000_000), &[]);
    let object = store.get_stream(IMAGE).await.unwrap().unwrap();
    s3.fault(Fault::Truncate);
    let part = object.ranges.unwrap().open(2_000_000..2_900_000).await;
    assert!(collect(part.unwrap()).await.is_err());
    store.settle().await;
    assert!(!store.warm_has(IMAGE).await.unwrap());
}

#[tokio::test]
async fn only_a_large_tagged_body_from_the_source_offers_ranges() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let store = s3.hosting(cache.path()).await;
    s3.seed(&format!("sites/{IMAGE}"), bytes(3_000_000), &[]);
    s3.seed(&format!("sites/{PAGE}"), "small", &[]);
    let open = async |key| store.get_stream(key).await.unwrap().unwrap();
    assert!(open(PAGE).await.ranges.is_none());
    s3.fault(Fault::NoEtag);
    assert!(open(IMAGE).await.ranges.is_none());
    s3.fault(None);
    let object = open(IMAGE).await;
    assert!(object.ranges.is_some());
    read_exactly(object).await;
    store.settle().await;
    let warm = open(IMAGE).await;
    assert!(matches!(warm.body, Body::File(_)) && warm.ranges.is_none());
}

#[tokio::test]
async fn an_invalidation_discards_copies_of_what_was_read_before_it() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let (key, sibling) = (
        "did:plc:a/site/.rewritten/index.html",
        "did:plc:a/other/.rewritten/index.html",
    );
    let firehose = s3.firehose().await;
    for key in [key, sibling] {
        firehose
            .put(key, bytes(200_000), HashMap::new())
            .await
            .unwrap();
    }
    let store = s3.hosting(cache.path()).await;
    let (stale, unrelated) = (
        store.get_stream(key).await.unwrap().unwrap(),
        store.get_stream(sibling).await.unwrap().unwrap(),
    );
    store.invalidate_prefix("did:plc:a/site/").await;
    read_exactly(stale).await;
    read_exactly(unrelated).await;
    store.settle().await;
    assert!(!store.is_hot(key) && !store.warm_has(key).await.unwrap());
    assert!(
        store.is_hot(sibling) && store.warm_has(sibling).await.unwrap(),
        "only the prefix is affected"
    );

    // The same for a buffered read, and for each way of invalidating.
    for case in ["prefix", "key", "clear"] {
        store.evict(key).await.unwrap();
        let closed = s3.gate.clone().write_owned().await;
        let reader = tokio::spawn({
            let store = store.clone();
            async move { store.get(key).await.unwrap().unwrap() }
        });
        let before = s3.count("GET sites/did");
        while s3.count("GET sites/did") == before {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        match case {
            "prefix" => drop(store.invalidate_prefix("did:plc:a/site/").await),
            "key" => store.evict(key).await.unwrap(),
            _ => store.clear_hot().await,
        }
        drop(closed);
        assert_eq!(reader.await.unwrap().data.len(), 200_000);
        store.settle().await;
        assert!(
            !store.is_hot(key) && !store.warm_has(key).await.unwrap(),
            "{case}"
        );
    }
}

#[tokio::test]
async fn invalidation_reports_and_removes_both_tiers() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let (firehose, store) = (s3.firehose().await, s3.hosting(cache.path()).await);
    for key in ["d/s/index.html", "d/s/a.css", "d/s2/index.html"] {
        firehose.put(key, "x".into(), HashMap::new()).await.unwrap();
        store.get(key).await.unwrap();
    }
    store.settle().await;
    assert!(store.is_hot("d/s/a.css") && store.warm_has("d/s/a.css").await.unwrap());
    store.evict("d/s/a.css").await.unwrap();
    assert!(!store.is_hot("d/s/a.css") && !store.warm_has("d/s/a.css").await.unwrap());
    let evicted = store.get("d/s/a.css").await.unwrap().unwrap();
    assert_eq!(evicted.source, Source::Cold, "the bucket still has it");
    store.evict("d/s/a.css").await.unwrap();
    let result = store.invalidate_prefix("d/s/").await;
    assert_eq!(
        (
            result.hot_deleted,
            result.warm_deleted,
            result.failures.len()
        ),
        (1, 1, 0)
    );
    assert!(store.is_hot("d/s2/index.html") && store.warm_has("d/s2/index.html").await.unwrap());
    assert_eq!(
        store.get("d/s/index.html").await.unwrap().unwrap().source,
        Source::Cold,
        "the source is untouched"
    );
}

#[tokio::test]
async fn concurrent_reads_share_one_request() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    s3.firehose()
        .await
        .put(PAGE, "x".into(), HashMap::new())
        .await
        .unwrap();
    let store = s3.hosting(cache.path()).await;
    let closed = s3.gate.clone().write_owned().await;
    let readers: Vec<_> = (0..20)
        .map(|_| {
            let store = store.clone();
            tokio::spawn(async move { store.get(PAGE).await.unwrap().unwrap().data })
        })
        .collect();
    while s3.count("GET sites/cas/") == 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    // Once the others have joined it, the first caller going away must not strand them.
    tokio::time::sleep(Duration::from_millis(100)).await;
    readers[0].abort();
    drop(closed);
    for reader in readers.into_iter().skip(1) {
        assert_eq!(reader.await.unwrap(), "x");
    }
    assert_eq!(s3.count("GET sites/cas/"), 1);
    store.settle().await;
    assert!(store.warm_has(PAGE).await.unwrap());
}

type Opening = tokio::task::JoinHandle<anyhow::Result<Option<StreamObject>>>;

/// Start streamed reads while the gate is closed, and see them make exactly `requests` requests.
async fn open_gated(
    s3: &FakeS3,
    store: &Store,
    key: &'static str,
    readers: usize,
    requests: usize,
) -> Vec<Opening> {
    let expected = s3.count("GET ") + requests;
    let opening = (0..readers)
        .map(|_| {
            let store = store.clone();
            tokio::spawn(async move { store.get_stream(key).await })
        })
        .collect();
    tokio::time::timeout(Duration::from_secs(5), async {
        while s3.count("GET ") < expected {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("readers reached the gated source");
    // Time for the others to join, or to make a request they should not.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(s3.count("GET "), expected, "{key}");
    opening
}

async fn cancel(opening: Opening) {
    opening.abort();
    assert!(opening.await.is_err_and(|error| error.is_cancelled()));
}

#[tokio::test]
async fn a_prefetch_uses_spare_memory_and_does_not_count_as_demand() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let store = s3
        .hosting_with(cache.path(), &[("HOT_CACHE_SIZE", "10")])
        .await;
    let other = "cas/other.0123abcd.html";
    s3.seed(&format!("sites/{PAGE}"), "page", &[]);
    s3.seed(&format!("sites/{other}"), "oversized", &[]);
    assert!(store.prewarm(PAGE).await.unwrap());
    assert!(!store.prewarm(PAGE).await.unwrap());
    assert!(!store.prewarm(other).await.unwrap());
    assert!(!store.private().prewarm(PAGE).await.unwrap());
    assert_eq!(s3.count("GET "), 2);
    assert_eq!(store.access_stats().pending_keys, 0);
    assert!(!store.warm_has(PAGE).await.unwrap());
    assert!(store.is_hot(PAGE) && !store.is_hot(other));
    let page = store.get_stream(PAGE).await.unwrap().unwrap();
    assert_eq!(page.source, Source::Hot);
    assert_eq!(read_all(page).await.unwrap(), b"page");
    store.evict(PAGE).await.unwrap();
    assert!(!store.is_hot(PAGE));

    let closed = s3.gate.clone().write_owned().await;
    let held = store.clone();
    let prefetch = tokio::spawn(async move { held.prewarm(PAGE).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while s3.count("GET ") < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    store.clear_hot().await;
    drop(closed);
    assert!(!prefetch.await.unwrap().unwrap());
    assert!(!store.is_hot(PAGE));
}

#[tokio::test]
async fn a_memory_hit_counts_for_disk_eviction() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let store = s3
        .hosting_with(cache.path(), &[("WARM_CACHE_SIZE", "2")])
        .await;
    for key in [PAGE, IMAGE, "next.css"] {
        s3.seed(&format!("sites/{key}"), "x", &[]);
    }
    for key in [PAGE, IMAGE] {
        store.get_stream(key).await.unwrap().unwrap();
        store.settle().await;
    }
    // Eviction ranks have millisecond resolution.
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(
        store.get_stream(PAGE).await.unwrap().unwrap().source,
        Source::Hot
    );
    store.get_stream("next.css").await.unwrap().unwrap();
    store.settle().await;
    assert!(store.warm_has(PAGE).await.unwrap());
    assert!(!store.warm_has(IMAGE).await.unwrap());
}

#[tokio::test]
async fn concurrent_streams_of_a_small_page_share_one_request() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let (data, meta) = (bytes(65_536), custom(&[("mimeType", "text/html")]));
    s3.firehose()
        .await
        .put(PAGE, data.clone(), meta.clone())
        .await
        .unwrap();
    let store = s3.hosting(cache.path()).await;

    // A read nobody waits for any more leaves nothing to join.
    let closed = s3.gate.clone().write_owned().await;
    for opening in open_gated(&s3, &store, PAGE, 2, 1).await {
        cancel(opening).await;
    }
    let mut initiator = open_gated(&s3, &store, PAGE, 1, 1).await;
    let readers = open_gated(&s3, &store, PAGE, 19, 0).await;
    cancel(initiator.pop().unwrap()).await;
    drop(closed);
    let mut cold = 0;
    for reader in readers {
        let object = reader.await.unwrap().unwrap().unwrap();
        assert!(matches!(object.source, Source::Cold | Source::Coalesced));
        cold += usize::from(object.source == Source::Cold);
        assert_eq!(&*object.metadata, &meta);
        assert_eq!((&*object.info.key, object.info.size), (PAGE, 65_536));
        assert!(matches!(object.body, Body::Full(body) if body == data));
    }
    assert_eq!(cold, 1);
    assert_eq!(s3.count("GET "), 2);
    store.settle().await;
    assert!(store.is_hot(PAGE) && store.warm_has(PAGE).await.unwrap());
    assert_eq!(
        store.get_stream(PAGE).await.unwrap().unwrap().source,
        Source::Hot
    );
}

#[tokio::test]
async fn speculative_warming_does_not_take_the_foreground_claim() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    s3.seed(&format!("sites/{PAGE}"), "small", &[]);
    let store = s3.hosting(cache.path()).await;
    let closed = s3.gate.clone().write_owned().await;
    let warming = store.clone();
    let prefetch = tokio::spawn(async move { warming.prewarm(PAGE).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while s3.count("GET ") == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let readers = open_gated(&s3, &store, PAGE, 2, 0).await;
    drop(closed);
    prefetch.await.unwrap().unwrap();
    let mut tiers = vec![];
    for reader in readers {
        let object = reader.await.unwrap().unwrap().unwrap();
        tiers.push(object.source);
        assert_eq!(read_all(object).await.unwrap(), b"small");
    }
    assert!(tiers.contains(&Source::Cold) && tiers.contains(&Source::Coalesced));
    assert_eq!(s3.count("GET "), 1);
    store.settle().await;
    assert!(store.warm_has(PAGE).await.unwrap());
}

#[tokio::test]
async fn concurrent_streams_of_a_large_page_each_get_a_body() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let store = s3.hosting(cache.path()).await;
    for size in [65_537, 1_000_000] {
        let data = bytes(size);
        s3.seed(&format!("sites/{PAGE}"), data.clone(), &[]);
        let before = s3.count("GET ");
        let closed = s3.gate.clone().write_owned().await;
        let mut readers = open_gated(&s3, &store, PAGE, 4, 1).await;
        cancel(readers.remove(0)).await;
        drop(closed);
        let mut objects = Vec::new();
        for reader in readers {
            objects.push(reader.await.unwrap().unwrap().unwrap());
        }
        for object in objects {
            assert_eq!(object.source, Source::Cold);
            assert!(matches!(object.body, Body::Stream(_)) && object.ranges.is_some());
            assert!(read_exactly(object).await == data);
        }
        assert_eq!(s3.count("GET "), before + 3, "one took the first body");
        store.settle().await;
        assert!(store.warm_has(PAGE).await.unwrap());
        store.evict(PAGE).await.unwrap();
    }
}

#[tokio::test]
async fn a_stream_opened_after_an_invalidation_does_not_join_one_from_before() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let store = s3.hosting(cache.path()).await;
    for size in [1_000, 200_000] {
        s3.seed(&format!("sites/{PAGE}"), bytes(size), &[]);
        for reopened in [false, true] {
            let closed = s3.gate.clone().write_owned().await;
            let mut readers = open_gated(&s3, &store, PAGE, 1, 1).await;
            store.invalidate_prefix("cas/").await;
            if reopened {
                readers.extend(open_gated(&s3, &store, PAGE, 1, 1).await);
            }
            drop(closed);
            for reader in readers {
                let object = reader.await.unwrap().unwrap().unwrap();
                assert_eq!(object.source, Source::Cold);
                assert!(read_exactly(object).await == bytes(size));
            }
            store.settle().await;
            if !reopened {
                assert!(!store.is_hot(PAGE) && !store.warm_has(PAGE).await.unwrap());
            } else if size == 1_000 {
                // Of two large bodies only one is copied, and it may be the stale one.
                assert!(store.is_hot(PAGE));
            }
            store.evict(PAGE).await.unwrap();
        }
    }
}

#[tokio::test]
async fn concurrent_streams_share_a_failure_and_an_absence() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let store = s3.hosting(cache.path()).await;
    let closed = s3.gate.clone().write_owned().await;
    let readers = open_gated(&s3, &store, PAGE, 5, 1).await;
    drop(closed);
    for reader in readers {
        assert!(reader.await.unwrap().unwrap().is_none());
    }

    s3.seed(&format!("sites/{PAGE}"), bytes(1_000), &[]);
    s3.fault(Fault::Truncate);
    let closed = s3.gate.clone().write_owned().await;
    let readers = open_gated(&s3, &store, PAGE, 5, 1).await;
    drop(closed);
    for reader in readers {
        let error = reader.await.unwrap().err().unwrap();
        assert_eq!(failed_with(error), Kind::Network);
    }
    let health = serde_json::to_value(store.read_health()).unwrap();
    assert_eq!(health["totalFailures"], 1, "one request failed, once");
    assert_eq!(health["breaker"], "closed");
    store.settle().await;
    assert!(!store.is_hot(PAGE) && !store.warm_has(PAGE).await.unwrap());
}

#[tokio::test]
async fn media_private_and_writer_streams_are_not_shared() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let store = s3.hosting(cache.path()).await;
    let (private, firehose) = (store.private(), s3.firehose().await);
    for key in [PAGE, IMAGE] {
        s3.seed(&format!("sites/{key}"), "public", &[]);
        s3.seed(&format!("private-sites/{key}"), "secret", &[]);
    }
    for (store, key, body) in [
        (&store, IMAGE, "public"),
        (&private, PAGE, "secret"),
        (&firehose, PAGE, "public"),
    ] {
        let closed = s3.gate.clone().write_owned().await;
        let readers = open_gated(&s3, store, key, 3, 3).await;
        drop(closed);
        for reader in readers {
            let object = reader.await.unwrap().unwrap().unwrap();
            assert_eq!(read_all(object).await.unwrap(), body.as_bytes());
        }
    }
}

#[tokio::test]
async fn absence_is_not_an_outage() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let (firehose, store) = (s3.firehose().await, s3.hosting(cache.path()).await);
    for store in [&store, &store.private(), &firehose] {
        assert!(store.get(PAGE).await.unwrap().is_none());
        assert!(store.get_stream(PAGE).await.unwrap().is_none());
        assert!(store.head(PAGE).await.unwrap().is_none());
        assert!(!store.exists(PAGE).await.unwrap());
        store.delete(PAGE).await.unwrap();
    }
    assert_eq!(store.read_health().status, "healthy");
    // A missing bucket is an error to the writer, who must not take it for an empty one.
    s3.fault(Fault::Status(404, "NoSuchBucket"));
    assert!(store.get(PAGE).await.unwrap().is_none());
    assert!(firehose.get(PAGE).await.is_err());
    assert!(firehose.list("cas/").await.is_err());
    assert_eq!(
        failed_with(store.list("cas/").await.unwrap_err()),
        Kind::Unknown
    );
}

#[tokio::test]
async fn an_outage_is_typed_and_opens_the_breaker() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    s3.firehose()
        .await
        .put(PAGE, "x".into(), HashMap::new())
        .await
        .unwrap();
    let store = s3.hosting(cache.path()).await;
    store.get(PAGE).await.unwrap();
    store.settle().await;

    s3.fault(Fault::Status(403, "AccessDenied"));
    assert_eq!(
        failed_with(store.get(IMAGE).await.unwrap_err()),
        Kind::Authentication
    );
    assert_eq!(store.read_health().status, "degraded");
    assert_eq!(
        failed_with(store.head(IMAGE).await.unwrap_err()),
        Kind::Authentication
    );
    assert_eq!(
        failed_with(store.get_stream(IMAGE).await.err().unwrap()),
        Kind::Authentication
    );
    let requests = s3.count("");
    assert_eq!(
        failed_with(store.get(IMAGE).await.unwrap_err()),
        Kind::CircuitOpen
    );
    assert_eq!(
        failed_with(store.list("").await.unwrap_err()),
        Kind::CircuitOpen
    );
    assert_eq!(s3.count(""), requests, "an open breaker spares the source");
    let health = serde_json::to_value(store.read_health()).unwrap();
    assert_eq!(health["status"], "unavailable");
    assert_eq!(health["breaker"], "open");
    assert_eq!(health["lastErrorKind"], "authentication");
    assert_eq!(health["circuitRejections"], 2);
    assert_eq!(health["totalFailures"], 3);

    // What the caches hold is still served, and the private source has its own breaker.
    assert_eq!(store.get(PAGE).await.unwrap().unwrap().source, Source::Hot);
    store.clear_hot().await;
    assert_eq!(store.get(PAGE).await.unwrap().unwrap().source, Source::Warm);
    assert_eq!(store.private().read_health().breaker, "closed");
}

#[tokio::test]
async fn failures_are_classified() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    s3.firehose()
        .await
        .put(PAGE, bytes(1000), HashMap::new())
        .await
        .unwrap();
    let store = s3.hosting(cache.path()).await;
    s3.fault(Fault::Status(503, "SlowDown"));
    assert_eq!(
        failed_with(store.get(PAGE).await.unwrap_err()),
        Kind::Service
    );
    assert_eq!(
        s3.count("GET sites/cas/"),
        3,
        "retried like the JavaScript SDK"
    );
    s3.fault(None);
    store.head(PAGE).await.unwrap();
    s3.fault(Fault::Truncate);
    for _ in 0..3 {
        assert_eq!(
            failed_with(store.get(PAGE).await.unwrap_err()),
            Kind::Network
        );
    }
    assert_eq!(
        store.read_health().breaker,
        "open",
        "a body that breaks off is a failed read"
    );

    let closed = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let env = s3.env(
        cache.path(),
        &[("S3_ENDPOINT", &format!("http://{closed}"))],
    );
    let store = Store::from_env(&env, true).await.unwrap();
    assert_eq!(
        failed_with(store.get(PAGE).await.unwrap_err()),
        Kind::Network
    );
    let error = Store::from_env(&env, false)
        .await
        .unwrap()
        .put(PAGE, "x".into(), HashMap::new())
        .await;
    assert_eq!(
        error.unwrap_err().to_string(),
        "S3 PutObject failed: ECONNREFUSED"
    );
}

#[tokio::test]
async fn hosting_never_changes_the_bucket() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    s3.firehose()
        .await
        .put(PAGE, "x".into(), HashMap::new())
        .await
        .unwrap();
    let store = s3.hosting(cache.path()).await;
    let info = store.get(PAGE).await.unwrap().unwrap().info;
    store
        .put("new/index.html", "y".into(), HashMap::new())
        .await
        .unwrap();
    store.delete(PAGE).await.unwrap();
    store.delete_many(&[PAGE.to_owned()]).await.unwrap();
    assert!(
        !store
            .add_source_cid(PAGE, &info.checksum, "baf")
            .await
            .unwrap()
    );
    assert!(!store.copy(PAGE, "b", &info, &info.checksum).await.unwrap());
    assert_eq!(s3.count("PUT"), 1);
    assert_eq!(s3.count("DELETE") + s3.count("POST"), 0);
    assert!(s3.object(&format!("sites/{PAGE}")).is_some());
}

#[tokio::test]
async fn listing_follows_pages_and_refuses_a_partial_answer() {
    let s3 = FakeS3::start().await;
    let store = s3.firehose().await;
    let keys: Vec<_> = (0..5).map(|n| format!("cas/{n} é")).collect();
    for key in &keys {
        store.put(key, "xyz".into(), HashMap::new()).await.unwrap();
    }
    s3.seed("private-sites/cas/9", "x", &[]);
    assert_eq!(store.list("cas/").await.unwrap(), keys);
    assert_eq!(store.list("cas/3").await.unwrap(), keys[3..4]);
    let stats = store.stats().await.unwrap();
    assert_eq!((stats.cold.items, stats.cold.bytes), (5, 15));
    for fault in [Fault::MissingToken, Fault::RepeatedToken] {
        s3.fault(fault);
        assert!(store.list("cas/").await.is_err());
        assert!(store.stats().await.is_err());
    }
    s3.fault(Fault::PartialDelete);
    assert!(store.delete_many(&keys).await.is_err());
    s3.fault(None);
    store.delete_many(&keys).await.unwrap();
    assert!(store.list("").await.unwrap().is_empty());
}

#[tokio::test]
async fn copies_and_provenance_are_fenced_on_the_source() {
    let s3 = FakeS3::start().await;
    let store = s3.firehose().await;
    let from = "did:plc:x/site/a (1)!.html";
    store
        .put(from, "abc".into(), custom(&[("base64", "false")]))
        .await
        .unwrap();
    let source = store.head(from).await.unwrap().unwrap();
    let target = Metadata {
        access_count: 0,
        custom: Arc::new(custom(&[("sourceCid", "baf")])),
        ..(*source).clone()
    };
    assert!(
        !store
            .copy(from, PAGE, &target, "other checksum")
            .await
            .unwrap()
    );
    assert!(
        !store
            .copy("gone", PAGE, &target, &source.checksum)
            .await
            .unwrap()
    );
    s3.fault(Fault::NoEtag);
    assert!(
        !store
            .copy(from, PAGE, &target, &source.checksum)
            .await
            .unwrap()
    );
    s3.fault(None);
    assert_eq!(s3.count("PUT sites/cas"), 0);
    assert!(
        store
            .copy(from, PAGE, &target, &source.checksum)
            .await
            .unwrap()
    );
    let copied = store.get(PAGE).await.unwrap().unwrap();
    assert_eq!(
        (copied.data.as_ref(), copied.metadata["sourceCid"].as_str()),
        (&b"abc"[..], "baf")
    );
    assert_eq!(copied.info.key, PAGE);

    assert!(!store.add_source_cid(from, "other", "baf2").await.unwrap());
    assert!(
        store
            .add_source_cid(from, &source.checksum, "baf2")
            .await
            .unwrap()
    );
    let info = store.head(from).await.unwrap().unwrap();
    assert_eq!(
        *info.custom,
        custom(&[("base64", "false"), ("sourceCid", "baf2")])
    );
    s3.fault(Fault::Status(403, "AccessDenied"));
    assert!(
        store
            .copy(from, PAGE, &target, &source.checksum)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_background_fill_reaches_warm_only_and_goes_first() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let (firehose, visited, filled) = (
        s3.firehose().await,
        "cas/v.0a1b2c3d.png",
        "cas/f.0a1b2c3d.html",
    );
    for key in [visited, filled, "cas/n.0a1b2c3d.png"] {
        firehose
            .put(key, bytes(100_000), HashMap::new())
            .await
            .unwrap();
    }
    let store = s3
        .hosting_with(cache.path(), &[("WARM_CACHE_SIZE", "250000")])
        .await;
    assert_eq!(
        store.fill_warm("cas/none", |_| true).await.unwrap(),
        Fill::Missing
    );
    assert_eq!(
        store
            .fill_warm(filled, |size| size < 100_000)
            .await
            .unwrap(),
        Fill::Rejected
    );
    assert!(!store.warm_has(filled).await.unwrap());
    read_exactly(store.get_stream(visited).await.unwrap().unwrap()).await;
    store.settle().await;
    assert_eq!(
        store
            .fill_warm(filled, |size| size == 100_000)
            .await
            .unwrap(),
        Fill::Copied(100_000)
    );
    assert!(!store.is_hot(filled));
    let requests = s3.count("");
    assert_eq!(
        store.fill_warm(filled, |_| true).await.unwrap(),
        Fill::AlreadyWarm
    );
    assert_eq!(s3.count(""), requests);
    assert_eq!(store.warm_usage().unwrap().used_bytes, 200_000);

    read_exactly(
        store
            .get_stream("cas/n.0a1b2c3d.png")
            .await
            .unwrap()
            .unwrap(),
    )
    .await;
    store.settle().await;
    assert!(!store.warm_has(filled).await.unwrap() && store.warm_has(visited).await.unwrap());

    s3.fault(Fault::Truncate);
    assert!(store.fill_warm(filled, |_| true).await.is_err());
    assert!(staged(cache.path()).is_empty());
}

#[tokio::test]
async fn private_reads_stay_out_of_every_cache() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let key = "private/site-id/a b%é.html";
    s3.seed(&format!("private-sites/{key}"), "secret", &[]);
    s3.seed(&format!("sites/{key}"), "public", &[]);
    let store = s3.hosting(cache.path()).await;
    for _ in 0..2 {
        assert_eq!(
            store.private().get(key).await.unwrap().unwrap().data,
            "secret"
        );
        let streamed = store.private().get_stream(key).await.unwrap().unwrap();
        assert_eq!(
            (streamed.info.size, read_all(streamed).await.unwrap()),
            (6, b"secret".to_vec())
        );
    }
    store.settle().await;
    store.private().settle().await;
    assert_eq!(s3.count("GET private-sites/"), 4);
    assert!(!store.is_hot(key) && !store.warm_has(key).await.unwrap());
    assert_eq!(store.warm_usage().unwrap().used_bytes, 0);
}

/// Objects other tools uploaded carry none of our metadata. Their bytes are never interpreted, even
/// when they happen to look like base64 or gzip.
#[tokio::test]
async fn foreign_objects_are_served_byte_for_byte() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let store = s3.hosting(cache.path()).await;
    let gzip = [0x1f, 0x8b, 8, 0].as_slice();
    for (name, body) in [
        ("page.html", b"private bytes".as_slice()),
        ("a.css", b"AAAA"),
        ("b.js", gzip),
        ("c.json", b"H4sIAAAA"),
    ] {
        let headers = [("content-type", "text/plain;charset=utf-8")];
        s3.seed(&format!("private-sites/private/id/{name}"), body, &headers);
        s3.seed(&format!("sites/up/{name}"), body, &headers);
        let (private, public) = (format!("private/id/{name}"), format!("up/{name}"));
        for (store, key) in [
            (&store.private(), &private),
            (&store, &public),
            (&store, &public),
        ] {
            let object = store.get(key).await.unwrap().unwrap();
            assert_eq!(
                (&object.data[..], object.info.size),
                (body, body.len() as u64),
                "{key}"
            );
            assert!(
                object.metadata.is_empty() && object.info.checksum.is_empty(),
                "{key}"
            );
            assert_eq!(
                read_all(store.get_stream(key).await.unwrap().unwrap())
                    .await
                    .unwrap(),
                body
            );
        }
        store.settle().await;
        store.clear_hot().await;
        let warm = store.get(&public).await.unwrap().unwrap();
        assert_eq!((warm.source, &warm.data[..]), (Source::Warm, body));
    }
}

#[tokio::test]
async fn expired_objects_are_absent() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let store = s3.hosting(cache.path()).await;
    s3.seed(
        "sites/old.css",
        "x",
        &[
            ("x-amz-meta-key", "old.css"),
            ("x-amz-meta-ttl", "2020-01-01T00:00:00.000Z"),
        ],
    );
    assert!(store.get("old.css").await.unwrap().is_none());
    assert!(store.get_stream("old.css").await.unwrap().is_none());
    assert!(!store.exists("old.css").await.unwrap());
}

#[tokio::test]
async fn read_counts_survive_a_restart_and_rank_the_bootstrap() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    let firehose = s3.firehose().await;
    let store = s3.hosting(cache.path()).await;
    for (key, reads) in [("a.css", 1), ("b.css", 5), ("c.css", 3)] {
        firehose.put(key, "x".into(), HashMap::new()).await.unwrap();
        store.get(key).await.unwrap();
        store.settle().await;
        for _ in 0..reads {
            store.clear_hot().await;
            store.get(key).await.unwrap();
        }
    }
    assert_eq!(store.access_stats().pending_keys, 3);
    store.shutdown().await;
    assert_eq!(
        (
            store.access_stats().pending_keys,
            store.access_stats().flushed_keys
        ),
        (0, 3)
    );
    let written: serde_json::Value =
        serde_json::from_slice(&fs::read(cache.path().join("b.css.meta")).unwrap()).unwrap();
    assert_eq!(written["accessCount"], 5);

    let store = s3.hosting(cache.path()).await;
    assert_eq!(store.bootstrap_hot(2).await.unwrap(), 2);
    assert_eq!(
        ["a.css", "b.css", "c.css"].map(|key| store.is_hot(key)),
        [false, true, true]
    );
    // With room for two of the three bodies, the least read one is the one that goes.
    let store = s3
        .hosting_with(cache.path(), &[("HOT_CACHE_SIZE", "2")])
        .await;
    assert_eq!(store.bootstrap_hot(3).await.unwrap(), 3);
    assert_eq!(
        ["a.css", "b.css", "c.css"].map(|key| store.is_hot(key)),
        [false, true, true]
    );
    assert_eq!(s3.count("GET sites/"), 3);
}

fn disk_env(cache: &Path) -> Env {
    Env::from([
        ("NODE_ENV".into(), "test".into()),
        ("CACHE_DIR".into(), cache.to_str().unwrap().into()),
    ])
}

#[test]
fn concurrent_disk_streams_share_only_the_open_in_progress() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let dir = TempDir::new().unwrap();
            let store = Store::from_env(&disk_env(dir.path()), true).await.unwrap();
            for size in [65_536, 300_000] {
                let data = bytes(size);
                store
                    .put(IMAGE, data.clone(), HashMap::new())
                    .await
                    .unwrap();
                // Park the only blocking thread until all readers have joined.
                let (resume, wait) = std::sync::mpsc::channel::<()>();
                let gate = tokio::task::spawn_blocking(move || wait.recv());
                let start = || Box::pin(store.get_stream(IMAGE));
                let mut cancelled = start();
                let mut a = start();
                let mut b = start();
                for read in [&mut cancelled, &mut a, &mut b] {
                    assert!(futures_util::poll!(read).is_pending());
                }
                drop(cancelled);
                store.evict(IMAGE).await.unwrap();
                let mut later = start();
                assert!(futures_util::poll!(&mut later).is_pending());
                let private = store.private();
                let mut left = Box::pin(private.get_stream(IMAGE));
                let mut right = Box::pin(private.get_stream(IMAGE));
                assert!(futures_util::poll!(&mut left).is_pending());
                assert!(futures_util::poll!(&mut right).is_pending());
                resume.send(()).unwrap();
                gate.await.unwrap().unwrap();
                let a = a.await.unwrap().unwrap();
                let b = b.await.unwrap().unwrap();
                let later = later.await.unwrap().unwrap();
                assert!(Arc::ptr_eq(&a.info, &b.info));
                assert!(!Arc::ptr_eq(&b.info, &later.info));
                let left = left.await.unwrap().unwrap();
                let right = right.await.unwrap().unwrap();
                assert!(!Arc::ptr_eq(&left.info, &right.info));
                assert!(!store.is_hot(IMAGE));
                store.delete(IMAGE).await.unwrap();
                assert!(store.get_stream(IMAGE).await.unwrap().is_none());
                let (left, right) = tokio::join!(read_all(a), read_all(b));
                assert!(left.unwrap() == data && right.unwrap() == data);
            }
        });
}

#[tokio::test]
async fn a_single_node_shares_one_directory() {
    let dir = TempDir::new().unwrap();
    let cache = dir.path().join("cache");
    let firehose = Store::from_env(&disk_env(&cache), false).await.unwrap();
    assert!(!cache.exists(), "opening the store must not touch the disk");
    let store = Store::from_env(&disk_env(&cache), true).await.unwrap();
    assert!(cache.exists() && store.warm_usage().is_none());
    assert_eq!(store.read_health().status, "not-configured");

    let large = bytes(500_000);
    firehose
        .put(PAGE, "x".into(), custom(&[("mimeType", "text/html")]))
        .await
        .unwrap();
    firehose
        .put(IMAGE, large.clone(), HashMap::new())
        .await
        .unwrap();
    let object = store.get(PAGE).await.unwrap().unwrap();
    assert_eq!(
        (object.source, object.metadata["mimeType"].as_str()),
        (Source::Cold, "text/html")
    );
    assert!(store.is_hot(PAGE));
    let object = store.get_stream(IMAGE).await.unwrap().unwrap();
    assert!(matches!(object.body, Body::File(_)) && object.source == Source::Cold);
    assert!(read_all(object).await.unwrap() == large);

    store.evict(PAGE).await.unwrap();
    store.invalidate_prefix("cas/").await;
    let mut keys = store.list("cas/").await.unwrap();
    keys.sort();
    assert_eq!(keys, [IMAGE, PAGE], "the caches are not the source");
    let checksum = &store.head(PAGE).await.unwrap().unwrap().checksum;
    assert!(
        firehose
            .add_source_cid(PAGE, checksum, "baf")
            .await
            .unwrap()
    );
    assert_eq!(
        store.get(PAGE).await.unwrap().unwrap().metadata["sourceCid"],
        "baf"
    );

    let private = store.private();
    private
        .put("private/id/a", "p".into(), HashMap::new())
        .await
        .unwrap();
    assert!(cache.join("private/id/a.meta").exists());
    assert_eq!(
        private.get("private/id/a").await.unwrap().unwrap().data,
        "p"
    );
    assert!(!store.is_hot("private/id/a"));
    firehose.delete(PAGE).await.unwrap();
    store.clear_hot().await;
    assert!(store.get(PAGE).await.unwrap().is_none());
}

#[tokio::test]
async fn a_dead_disk_does_not_hide_the_source() {
    let (s3, cache) = (FakeS3::start().await, TempDir::new().unwrap());
    s3.firehose()
        .await
        .put(PAGE, "x".into(), HashMap::new())
        .await
        .unwrap();
    let store = s3.hosting(cache.path()).await;
    // A name the filesystem cannot hold fails on disk only.
    let long = format!("cas/{}.css", "a".repeat(300));
    s3.firehose()
        .await
        .put(&long, "y".into(), HashMap::new())
        .await
        .unwrap();
    assert_eq!(store.get(&long).await.unwrap().unwrap().data, "y");
    let streamed = store.get_stream(&long).await.unwrap().unwrap();
    assert_eq!(streamed.source, Source::Hot);
    let requests = s3.count("");
    assert!(
        store.get("a/../cas/x").await.is_err() && store.get_stream("a/../cas/x").await.is_err()
    );
    assert_eq!(s3.count(""), requests, "an unsafe key reaches neither tier");
    store.settle().await;
    fs::remove_dir_all(cache.path()).unwrap();
    store.clear_hot().await;
    assert_eq!(store.get(PAGE).await.unwrap().unwrap().source, Source::Cold);
    store.settle().await;
    assert!(
        store.warm_has(PAGE).await.unwrap(),
        "the directory comes back"
    );
}

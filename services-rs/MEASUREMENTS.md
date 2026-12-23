# Hosting and ingestion checks, 2026-12-23

The baseline was commit `7eaef6eb522a764199eb719369e5da04db89baef` with Bun 1.4.4. The candidate was the Rust workspace in this change, built with Rust 1.99.1 in release mode. The Jacquard revision was `87ec0751475d5eed85a5bb4c28fd97c3bc4cce11`. The host was focalor, a Ryzen 7 5800X running Linux x86-64. No production systems or customer data supplied the benchmark workload.

## Hosting

The two compiled servers ran one at a time on CPUs 0 and 1. `wrk` used CPUs 2 and 3, two threads and 64 connections over loopback. Each process ran with production logging, no exporters, a fresh database and disk directory, and the same 1,000-path manifest. The paths reference two distinct bodies. The benchmark requests the two paths below, not a random sample of sites. PostgreSQL and Redis ran in separate containers.

Each path had a two-second warmup and a five-second measurement. The harness checked the HTTP status and bytes before and after load, verified the source tier after warmup and rejected socket and HTTP errors. There were 2,193,987 measured responses. The table gives the median of three runs per binary, including the median of each run's latency percentiles. The process high-water mark comes from Linux `VmHWM` and includes all preceding work in the same process. The binary read streams from the disk tier without entering the hot cache. The OS page cache was not dropped.

| Request | Server | Requests/s | p50 ms | p99 ms | Peak RSS MiB |
| --- | --- | ---: | ---: | ---: | ---: |
| 4 KiB hot HTML | Bun | 14,428 | 4.36 | 5.37 | 99.5 |
| 4 KiB hot HTML | Rust | 97,825 | 0.664 | 1.05 | 21.5 |
| 64 KiB disk asset | Bun | 5,680 | 10.53 | 18.10 | 138.6 |
| 64 KiB disk asset | Rust | 26,046 | 2.47 | 4.14 | 66.7 |

Both cases exceeded the planned 10% throughput improvement and reduced peak RSS. These results do not predict a cold S3 read, multi-tenant cache hit ratio, TLS throughput or sustained memory use.

## Firehose

`tests/parity.mjs` served a local PLC document, signed repo commits and blob replies. The measured interval starts before constructing the first signed commit. It ends when PostgreSQL shows both the manifest and settings records, polled every 40 ms. It includes an eight-file site with a SubFS mount, gzip and HTML rewriting, Redis and MinIO. It excludes worker startup. The RSS sample was taken after updates and deletions, not at the peak. This test used development settings, the Bun source entrypoint and the Rust release binary. It does not measure relay capacity or large-site memory.

| Worker | Initial projection ms | Final RSS MiB |
| --- | ---: | ---: |
| Bun | 261 | 135.3 |
| Rust | 138 | 26.7 |

## Second hosting pass: Rust against Rust

This run compared the original Rust binary (`5710ea649aef9a52d33d8fc2acc93a9bec8ac24a6ec4258a837b591669c4a1fc`) to the optimized one (`efcefd9a0140ab8865be043c1fc33d1888ef9d16d5c9f154eea57964eb981900`). The first table above still describes the original binary. Both versions ran again on focalor with the same CPU placement, connection count, warmup and sampling intervals as before. Neither ran alongside a build. Each pair used a new server for each version, in the order original/optimized, optimized/original, original/optimized. The disk asset followed HTML in the same process. The rotating test ran in a separate process.

The server now borrows more request data, avoids redundant site lookups and allocates less on cache hits. Overlapping public requests for the same disk object share a read or an open file with independent offsets. Subsequent requests still go to disk. Each disk tier limits concurrent opens to the available parallelism clamped to 4–16. Queuing opens can cost latency on a slow disk. The limit does not cover subsequent reads from open files.

The rotating workload cycles through 256 paths with distinct 64 KiB bodies on one site. The harness checks every path's bytes, status and disk tier before and after load. All three workloads together produced 4,941,742 measured responses without reported socket or HTTP errors. The table shows medians of three runs.

| Request | Requests/s before → after | Change | p50 ms | p99 ms | Peak RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| 4 KiB hot HTML | 90,790 → 110,321 | +21.5% | 0.721 → 0.542 | 1.080 → 1.120 | 21.8 → 21.6 |
| 64 KiB disk asset | 25,539 → 44,272 | +73.3% | 2.520 → 1.410 | 4.160 → 2.870 | 71.0 → 24.7 |
| 256 rotating disk assets | 25,222 → 28,652 | +13.6% | 2.540 → 2.330 | 4.770 → 3.550 | 65.5 → 40.1 |

Throughput increased in every pair. HTML p99 increased by 0.04 ms at the median. The optimized single-asset p99 ranged from 2.76 to 4.78 ms. These short runs measure local disk reads with a warm OS page cache, not cold storage, unrelated tenants or production traffic.

| Run | Build | HTML req/s | Disk req/s | Rotating req/s |
| --- | --- | ---: | ---: | ---: |
| 1 | Original | 91007.12 | 25586.99 | 25031.65 |
| 2 | Optimized | 107717.42 | 44272.25 | 28939.30 |
| 3 | Optimized | 120188.38 | 43492.93 | 26588.75 |
| 4 | Original | 90789.95 | 25535.66 | 25244.28 |
| 5 | Original | 89787.89 | 25539.41 | 25221.99 |
| 6 | Optimized | 110321.08 | 44645.94 | 28652.49 |

## First byte on a custom domain

The original hosting binary was `acb2c887b76b6906e105a7a26243e0940e27ddcae515e60ff8b0eee30f3a827a` after the service fixes. The candidate was `7ddbc49dee6b8c44cdd1d4cb484d2a1edc549e2a32206be48a7c630b5da57ca1`. A cold visit used to read the domain, manifest and settings in sequence. The candidate reads the last two in a single indexed left join. The caches keep separate lifetimes. A racing settings invalidation discards the extra result and the request uses the normal settings lookup.

`tests/ttfb.mjs` measures from writing an HTTP/1.1 request on a connected loopback socket to the first client data callback. It uses one request per connection, one at a time. It also measures time to EOF, and rejects an unexpected status, site header, body or tier. The server ran on CPUs 0–1 and the Bun 1.4.4 driver on 2–3. Local HTTP to MinIO required test mode. Redis and telemetry exporters were off.

Each run starts a fresh Rust server, primes the connection pools on one domain, then measures 500 hot 4 KiB HTML reads and 500 warm 64 KiB disk reads there. It then visits 100 different custom domains for the first time, each with its own settings, two-path manifest and distinct 4 KiB HTML object in MinIO. There are no redirect files. The second configuration delays data sent to PostgreSQL by 8 ms through a local TCP proxy. This isolates sensitivity to database latency. It does not simulate a whole region or measure DNS, connection setup, TLS, edge proxies or browser rendering.

The table shows milliseconds, taking the median of each percentile across three runs per build. The order was original/candidate, candidate/original, original/candidate, with both database configurations per build. All 13,200 measured responses passed the checks.

| Request | Added database delay | First byte p50 before → after | p95 before → after | p99 before → after | EOF p50 before → after |
| --- | ---: | ---: | ---: | ---: | ---: |
| New domain, cold HTML | 0 ms | 1.008 → 0.928 | 1.317 → 1.100 | 1.425 → 1.315 | 1.048 → 0.971 |
| Hot HTML | 0 ms | 0.067 → 0.069 | 0.077 → 0.080 | 0.085 → 0.093 | 0.101 → 0.102 |
| Warm disk asset | 0 ms | 0.132 → 0.132 | 0.148 → 0.158 | 0.174 → 0.303 | 0.190 → 0.187 |
| New domain, cold HTML | 8 ms | 25.367 → 17.165 | 25.813 → 17.553 | 52.641 → 18.128 | 25.415 → 17.205 |
| Hot HTML | 8 ms | 0.070 → 0.067 | 0.217 → 0.078 | 0.540 → 0.097 | 0.105 → 0.100 |
| Warm disk asset | 8 ms | 0.135 → 0.128 | 0.303 → 0.148 | 0.647 → 0.171 | 0.190 → 0.184 |

Cold p50 fell in all six pairs, by 8% at the local median and 32% with the delay. With no added delay, disk p95 rose about 10 µs and p99 rose 129 µs. Hot and disk medians were within 3 µs of their local baselines. Neither control needs the joined query. Their tails varied in both directions across runs. With 100 cold samples per run, p99 is only the second-slowest observation.

A follow-up reversed the order of the three pairs with no added database delay, increasing the hot and disk sample counts to 2,000 and 5,000 per run. The disk slowdown did not repeat: median disk p50 was 0.130 → 0.129 ms, p95 was 0.161 → 0.156 ms and p99 was 0.654 → 0.621 ms. Candidate disk p99 varied from 0.160 to 0.774 ms. These runs do not establish a change in cached response times.

Run with the disposable Compose services and buckets started by the parity command below. Build the parity image from the version under test and use the same driver on both versions:

```sh
docker build -f services-rs/Dockerfile --target parity -t wisp-first .
for delay in 0 8; do
    docker run --rm --init --memory=3g --cpus=4 --network container:wisp-check-objects-1 \
        -v "$PWD/services-rs/tests:/test/services-rs/tests:ro" \
        wisp-first taskset -c 2,3 bun --no-env-file services-rs/tests/ttfb.mjs "$delay" || exit 1
done
```

## Cache hits under pressure

`tests/hits.mjs` sent the same requests to the previous Rust release (`7ddbc49dee6b8c44cdd1d4cb484d2a1edc549e2a32206be48a7c630b5da57ca1`) and the candidate (`dd98a19b37e9b9f30800f0e8cb4b13a4c7bd456f0f60874e72a22a53da9e4680`). Each trace started a fresh server on focalor with empty caches, 32 entries and 128 KiB of memory, 384 KiB of disk and a 60-second memory TTL. Every object was 4 KiB. These small budgets force eviction. The driver checked the status, site header, tier and exact body. PostgreSQL and MinIO ran locally, without Redis or a warm mirror. The table pools three paired runs with seeds 41, 181 and 1783. The order alternated between pairs.

The first rate counts memory hits. The second includes disk hits. Both come from HTTP `x-cache-tier`. The last column counts GetObject calls from the service's S3 log, including speculative reads. Both builds in this table reported the whole group as cold when one GET served several requests. The follow-up below separates those waiters. These synthetic mixes do not estimate fleet hit rates or an S3 bill.

| Trace | Requests per build | Hot before → after | Hot or disk before → after | S3 GETs before → after |
| --- | ---: | ---: | ---: | ---: |
| scan | 2,088 | 34.5% → 40.2% | 46.0% → 46.0% | 1,128 → 1,128 |
| skew | 9,000 | 36.1% → 38.1% | 61.0% → 61.2% | 3,511 → 3,494 |
| shift | 2,880 | 80.0% → 80.0% | 80.0% → 80.0% | 576 → 576 |
| large | 75 | 72.0% → 80.0% | 88.0% → 80.0% | 486 → 36 |
| small | 75 | 96.0% → 96.0% | 96.0% → 96.0% | 18 → 18 |
| burst | 1,536 | 21.5% → 1.7% | 21.5% → 1.7% | 1,205 → 58 |
| near-capacity | 7,200 | 90.0% → 88.2% | 90.0% → 90.0% | 720 → 720 |
| stable | 7,200 | 98.8% → 98.8% | 98.8% → 98.8% | 90 → 90 |
| All | 30,054 | 67.6% → 67.2% | 75.9% → 74.9% | 7,734 → 6,120 |

Across the 28,518 serial requests per build, memory hits rose from 70.1% to 70.7% and local hits from 78.8% to 78.9%. Across all traces, the local fraction fell one percentage point, mostly because more burst requests waited on a shared cold fetch. Origin reads fell 20.9%. On the 160-page site, limiting read-ahead saved 150 GETs per run but two more visitor requests reached the origin. Small-site navigation was unchanged.

A preliminary version protected old entries for too long. An additional shift test with 30 keys in a 32-key cache yielded 1,430 hot responses in 2,400 requests, versus 2,160 originally. Using the recent eviction history raised that to 2,118. The remaining 42 per run came from disk rather than memory. The table includes this additional test and a stable control, both rerun on the original and final binaries.

The scan alternates a 16-file working set with 72 new assets. The skewed trace draws 3,000 indices as `floor(256 × U³)` with a seeded uniform U. The shift changes all 24 popular keys between phases. The navigation traces visit six paths after giving HTML prewarming 1.5 seconds to complete. The burst issues 32 concurrent requests for each of 16 cold stylesheets. The last two controls use 30 files, either replacing all 30 at once or keeping them stable.

### Shared read accounting

A subsequent run of the same three seeds with the new tier (`23fedaa336d1eb41a736e3774c6ece673c430976d7cd2d138348aef44e71e143`) checked the HTTP headers against the S3 log. Of 1,536 burst responses, 28 were hot, 0 warm, 57 cold and 1,451 coalesced. The cold count matched the logged GET count in each run. The stylesheets triggered no HTML prefetches. No serial request reported coalesced. Coalescing avoids an extra download, not the wait for the first one. Use the original driver for the historical builds: the current driver asserts the new accounting.

With the same disposable Compose network and parity image as the first-byte test:

```sh
for seed in 41 181 1783; do
    docker run --rm --init --memory=3g --cpus=4 --network container:wisp-check-objects-1 \
        -v "$PWD/services-rs/tests:/test/services-rs/tests:ro" \
        wisp-first taskset -c 2,3 bun --no-env-file services-rs/tests/hits.mjs "$seed" || exit 1
done
```

## Release drills against 1.3.60

The Rust tree was carried forward to `7a1bd7ff` before these checks. Before the change to retain replica lists, the amd64 hosting and firehose executable SHA-256s were `f9da907ec283386bcd82ee8ac4eb8de57ce40b1e005242ca2d692d4cac5e2f6b` and `0de85f4ab3a431f4ce9aeb6040b516cf2985aeb33357a89a4ed6be7410b446bb`. The test network on focalor used PostgreSQL 16, Redis and MinIO. No production requests or credentials were used.

- Rollback: Rust read a 96 KiB object cold. Bun read the same bytes warm from the Rust directory. Rust then read them warm after Bun. Each restart loaded the previous stream ID, processed a new invalidation and persisted the next ID. All three distinct visits survived. The drill used the compiled Alpine binary from the production Dockerfile with its musl loader and libraries in the test image. The stock benchmark image runs this check with glibc Bun instead.
- Hosting shutdown: idle exit took less than 1 ms. Both 64 MiB transfers paused for 3 s completed in full, with exit 3.64 s after SIGTERM. Permanently stalled readers were cut off after 10.004 s cold and 10.003 s warm. The listener refused new connections during drain.
- Firehose shutdown: the worker cancelled a pending blob request, settled handlers and checkpointed **before** the unfinished commit. The observed checkpoints before takeover were 0 and 1. In each case the next leader received one commit and applied it without queuing a repair. Idle exit saved 2. Exit took 3–4 ms and the reader observed lease handoff at its first 10 ms poll. These timings exclude exporter failures and remote service delays. The grace recommendations in the service guide allow for those timeouts.
- Moderation: the initial build stopped serving 40 seconds after the last replayed commit. The revised build rejected a paused standby on startup (503), then accepted the first list after replay resumed. When replay paused again for 42 seconds, health stayed ready, the public site returned 200 and the taken-down site still returned 451. Replay applied the reversal and the primary took over after reconnect. A loopback OTLP receiver observed the list age rise to 59 seconds and fall below 9 seconds. The test used a disposable physical replica named `standby` on the Compose network. `standby.mjs` pauses WAL replay for that server, so never run it on a shared cluster.
- Architecture: the amd64 builder produced four AArch64 executables. Under QEMU user-mode emulation, the arm64 worker ingested a signed fixture and the arm64 server returned the exact homepage and nested SubFS file. Both health endpoints answered via the image's wget and both processes exited cleanly. This did not test native arm64 hardware or arm64 supervisor and watchdog operation.

### Full disk tier

On each run a 112 MiB video arrived in a flat `cas/` with 200,000 objects and no space left under the configured cap. Two hot and four warm request loops read a different site. The test checked the downloaded body and its warm copy, every probe response, the exact LRU victims, metadata pairs, byte cap and empty staging directory after shutdown. The table shows one run per size on the final binary. Eviction is time from the last received byte or first removal, whichever came first, to visibility on disk. It is not an HTTP stall.

| Mean idle size | Objects evicted | Eviction | Hot p99 / max | Warm p99 / max | Peak process RSS |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 53,687 B | 2,188 | 173 ms | 3.79 / 3.84 ms | 4.65 / 5.47 ms | 59.56 MiB |
| 4,096 B | 28,672 | 1,700 ms | 1.87 / 4.14 ms | 2.99 / 10.43 ms | 58.90 MiB |

The first cap was about 10 GiB, the second 781 MiB. Idle files were sparse, metadata was on disk and the page cache was warm. RSS includes indexing but not filesystem cache or the driver. A preliminary run during other builds took 274 ms and 2,233 ms respectively. These runs check for a wedge and validate eviction, not a latency or memory bound for an edge.

Run after building `wisp-bench` and starting the disposable services and buckets below, before `down -v`. Use a fresh project name if `wisp-check` is in use. The pressure drill needs space for 400,000 directory entries. It uses CPUs 0–1 for hosting and 2–3 for the driver.

```sh
for test in rollback grace; do
    docker run --rm --init --network container:wisp-check-objects-1 --entrypoint bun \
        wisp-bench --no-env-file services-rs/tests/"$test".mjs || exit 1
done
for mean in 53687 4096; do
    docker run --rm --init --network container:wisp-check-objects-1 --memory=2g --cpus=4 \
        --entrypoint taskset wisp-bench -c 2,3 bun --no-env-file services-rs/tests/pressure.mjs "$mean" || exit 1
done
```

## Reproduction

From the repository root, on Linux with CPUs 0 through 3 available:

```sh
docker compose -p wisp-check -f services-rs/tests/compose.yaml run --build --rm parity
docker build -f services-rs/Dockerfile --target benchmark -t wisp-bench .
for mode in bun rust rust bun bun rust; do
    docker run --rm --init --memory=3g --cpus=4 --network container:wisp-check-objects-1 wisp-bench "$mode" || exit 1
done
for mode in bun rust rust bun bun rust; do
    docker run --rm --init --memory=3g --cpus=4 --network container:wisp-check-objects-1 \
        --entrypoint bun wisp-bench --no-env-file services-rs/tests/parity.mjs "$mode" || exit 1
done
docker run --rm --init --memory=3g --cpus=4 --network container:wisp-check-objects-1 \
    wisp-bench rust --rotate
docker compose -p wisp-check -f services-rs/tests/compose.yaml down -v
```

The original Bun/Rust comparison used a single container per loop and a fresh child process per iteration. The benchmark image ID was `0929f340f028fbded9df4a247497196b17465bcf9b7e2811342b430dd305ec9b`.

| Run | Server | HTML req/s | Asset req/s | Peak MiB | Projection ms | Worker RSS MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 1 | Bun | 14427.95 | 5653.42 | 138.64 | 260.98 | 136.71 |
| 2 | Rust | 103908.36 | 26045.87 | 67.12 | 138.23 | 26.50 |
| 3 | Rust | 97825.45 | 26186.38 | 61.84 | 138.33 | 27.10 |
| 4 | Bun | 14742.98 | 5751.62 | 144.95 | 262.53 | 135.30 |
| 5 | Bun | 14351.71 | 5679.86 | 136.77 | 220.29 | 131.26 |
| 6 | Rust | 95430.53 | 25515.05 | 66.66 | 138.45 | 26.68 |

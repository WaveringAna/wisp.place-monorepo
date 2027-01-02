# Hosting and firehose services

The two Linux services run without Bun. The main app still owns database migrations. No bucket conversion, migration, cache flush or cursor reset is required. See [release setup](../deploy/README.md) for the registry builds.

## Build

Run from the repository root. The Docker build needs BuildKit. The firehose worker needs `--init` or Compose `init: true`: its supervisor must be able to stop it, so the worker cannot be PID 1.

```sh
docker build -f services-rs/Dockerfile --target hosting -t wisp-hosting:rust .
docker build -f services-rs/Dockerfile --target firehose -t wisp-firehose:rust .
```

On an amd64 builder, use `docker buildx build --platform linux/arm64 --load` instead of `docker build` in either command to cross-compile for arm64. Both targets include `wget` and `/bin/sh`. The arm64 runtime uses `buildpack-deps:bookworm-curl` so the build need not run target code. Build the parity and benchmark targets for the builder's own architecture.

The images install `hosting`, or `firehose`, `firehose-supervisor` and `firehose-watchdog`, in `/usr/local/bin`. For a local build, use `cd services-rs && cargo build --locked --release --workspace --bins`. The executables are in `target/release`. A supervised run outside Docker needs `FIREHOSE_SUPERVISOR_PATH` and `FIREHOSE_WATCHDOG_PATH` set to the built executables.

The processes read exported variables, not `.env` files. Use the existing service environment with `NODE_ENV=production` for production. Hosting uses `PORT` and firehose uses `HEALTH_PORT`, both defaulting to 3001. Set different ports on a shared network. Hosting exposes `/live` and `/health`. Firehose exposes `/health`, including the standby state. A standby does not ingest.

- Public lookups use `DATABASE_READ_URL` when set, otherwise `DATABASE_URL`. Private authorization and firehose writes use the primary. Replicas use the same Redis, bucket, prefix and leadership configuration. Each hosting process needs its own writable cache and invalidation cursor.
- Before starting hosting, run the labeler so it creates `labeler_labels`. Hosting reads `seq`, `uri`, `neg`, `exp`, `val` and `src` from this table on `DATABASE_URL`, and main-app's `cas_purged` list on the same connection. A restricted hosting role needs `GRANT SELECT` on both there. When both database URLs differ, hosting opens at most one extra connection to the primary. If only `DATABASE_READ_URL` is configured, that endpoint must supply the labels. For startup fallback with split endpoints, the hosting replica role also needs those six columns and permission to execute `public.wisp_replica_receiver_status()`. Do not expand the main app's restricted read role. Neither reader needs moderator notes. Set `WISP_LABELER_DID=off` only for installations intentionally running without moderation.
- Keep `CACHE_DIR` writable on a real filesystem. In addition to the warm tier, private reads can use up to 1 GiB for anonymous temporary files. This lets hosting check the complete upstream response before sending any private data. If it runs out of space, the read fails closed.
- Use `stop_grace_period: 60s` for hosting and `150s` for firehose at the default 30 s drain. These are starting margins, not hard bounds on storage shutdown. Docker's default 10 s can kill hosting during its HTTP drain. Signal the worker, not its entire process group. Exporters flush concurrently with a one-second timeout and can drop the final batch. Check DNS and TLS in the target container: signing-key lookups have a three-second deadline per attempt.

## Deployment progress

Set `WISP_EDGE_ID` on each hosting process. Give each a distinct name of up to 32 lowercase letters,
digits, underscores or hyphens, starting with a letter or digit. Set `WISP_DEPLOY_EDGES` on every
main-app instance to the same comma-separated list of all those names (1 to 32). For one edge use
`local` for both. Missing IDs disable acknowledgements; without a configured list the query returns
`Unavailable`. Never omit a down edge merely to make a deploy report `live`.

All three services need the same Redis and `WISP_CACHE_INVALIDATION_STREAM`. The worker and edges
use `EVAL` for the expiring records and acknowledgement sets under `<stream>:deploy:v1:`. The edge
acknowledges a successful purge on durable replay. Losing an acknowledgement, for example on a hard
restart, can leave a deploy unconfirmed even after it is serving. These records expire after one hour.

Publish the updated `place.wisp.authHosting` and `place.wisp.authFullAccess` permission sets first, then
roll out the worker and all edges, then main-app. The dashboard asks people whose sign-in lacks the query
to sign in again, which only helps once the sets are published. Old sessions can still deploy meanwhile.

## Data paths

`wisp-relay` admits bounded WebSocket frames, verifies CAR blocks, signatures and repository proofs with Jacquard, and schedules work in site order. `wisp-at` resolves identities and issues typed Jacquard requests over a client that checks resolved addresses before connecting. `wisp-writer` fetches the authoritative record under the site lock. It shares the download limit across sites and budgets large downloads and decoded copies separately. These budgets do not cap process RSS. `wisp-projection` changes the manifest and object references in one transaction. `wisp-repair` owns durable retries, quarantine, absence checks and garbage collection.

`hosting-service` routes requests over Hyper. `wisp-cache` stores manifest strings together and checks the PostgreSQL row version before reloading an expired manifest. `wisp-files` resolves public paths against that snapshot. `wisp-store` shares immutable byte buffers and streams larger bodies. `wisp-private` checks the session against the primary on every request. `wisp-observe` exports logs and metrics. The shared crates under `cli-rs` own path and record validation, SubFS expansion, redirects, MIME and CID handling, page generation, HTML rewrites, CAS keys and bounded gzip. Both workspaces pin the same Jacquard revision in their lockfiles.

The memory cache admits new bodies into an ordinary LRU. A hit can move a body into a second LRU that holds at most a quarter of both the byte and item budgets. This protects reused files during a scan without reserving any space when the cache is empty. A run of misses on recently evicted objects releases protected space earlier than the turnover limit. The eviction history holds only fingerprints, at most 1,024. Four cache turnovers without a hit also allow eviction from the protected segment. Promotion never renews the TTL. A memory hit also updates disk LRU rank when the index is immediately available.

HTML read-ahead considers at most eight distinct objects per site, starting with the default index pages. It uses only spare memory and never fills disk. On S3 it accepts only complete bodies up to 64 KiB. Use the optional `WARM_MIRROR` for broader disk coverage. Read-ahead is not a visitor hit.

Overlapping public reads of hot-eligible HTML, CSS and JavaScript share a cold GET when the response fits the 64 KiB buffer. A larger or unknown-length response still streams independently to each reader. Followers can wait for the first request's headers before starting their own. Media and private reads do not wait. For a shared small S3 body, the first foreground reader reports `X-Cache-Tier: cold` and other readers report `X-Cache-Tier: coalesced`. Read-ahead cannot claim that first response. These labels also feed the hosting latency histogram. Site headers cannot override `X-Cache-Tier`. Coalesced reads save a GET but do not count as local hits. The store's memory hit rate still counts memory lookups only.

See [measurements and reproduction steps](MEASUREMENTS.md) for hosting throughput, cache hits, time to first byte and signed publication.

## Takedowns

A site is taken down when the newest `!takedown` label on it or its account is neither negated nor expired. `wisp-runtime` holds that query for both services. A hold (`moderation_holds`, private to the labeler) has the same effect on fetching and the opposite one on deletion.

`wisp-writer` is the only way to an owner's PDS in the firehose service. It asks for the standing of a site under the site lock before every update, delete and settings change, and before every record read, listing, probe and preflight outside the lock. While an update downloads it asks again every five seconds. A failed query is a retryable error. Without the `labeler_labels` table, or with `WISP_LABELER_DID=off`, nothing is taken down. Set `WISP_LABELER_DID` alike on hosting, firehose, main-app and webhook-service.

| | taken down | on hold |
| --- | --- | --- |
| update, delete and settings events | no request; copies purged | no request; copies untouched |
| verified repair, preflight | refused | refused |
| another site's SubFS mount of the account | refused | refused |
| collector, absent-site sweeper | as usual | nothing to collect or remove |

**Purging needs `WISP_TAKEDOWN_PURGE=on` on the firehose service.** It is off by default: taken-down sites are not fetched, and the log says how many still have copies. Place every hold that is needed first, because a purge cannot be undone. Nothing is purged either while `moderation_holds` or main-app's tables are missing, as they can be for some minutes of a release.

The leader purges up to 20 sites every 30 seconds, each under its lock, and checks the standing again there. A purge removes the per-site files, then in one transaction writes `takedown_purges` and `takedown_purged_files` (path, CID, CAS key, record CID and time, never contents), leaves a tombstone, drops the settings and marks the bodies. Marked bodies go in the same sweep, up to 500, once no site references them. They have no grace period. An update names the bodies it counts on in `cas_claims` before it looks at any, and the collector takes the body's row lock before it reads the claims; see `wisp-projection/src/cas.rs`. An update that failed keeps its claims for `CAS_GC_GRACE_SECONDS`, so a body it shares with a purged site can stay that long.

Each deleted body is listed in `cas_purged`. Every edge reads on from its own position, in `takedown-purges.lastid` beside `CACHE_DIR`, and drops the body from memory and disk. An edge that was away catches up, and a new one starts at the beginning.

Sites whose events were skipped are in `takedown_missed`. When nothing forbids them any more, by negation, expiry or release, the leader queues one revalidation of the site and one of its settings.

## Firehose recovery

A dropped Redis connection during lease renewal permits one reconnect and resend of the same token within the original command deadline. A negative reply, timeout, server error or lost PostgreSQL lock still stops the worker. Acquisition and release are not retried.

A relay switch uses the second oldest of eight completed source sequence times, rewound by five minutes. Each target probe uses the second newest of eight increasing sequences and keeps the first sequence as its position. It reads at most 64 candidate binary frames. A single skewed timestamp cannot set the position on either side. Correlated clock errors can still misplace a seek. With too few samples, the worker needs a stored checkpoint on the target if it has a position on the source. Check sequence progress as well as readiness after a switch.

A quarantine fence can outlive its dead letter. Before advancing past a fenced site event, the worker records an authoritative reread outside the normal stream. The leader owns one serial consumer. It verifies the current manifest and blobs, then requires the same source under the site lock. A delete hint requires an explicit `RecordNotFound` and a second check under the lock. Other missing records follow the absence policy. A new hint during a read needs a new read. A changed fence, generation or site version prevents a stale success from lifting a newer fence.

The sorted set `<stream>:fenced-reread:v1` holds one `did/rkey` per site, scored by due time in Unix milliseconds. The hash at the same key plus `:state` stores the request token, delete flag, attempts and fence snapshot. The cap is `WISP_REVALIDATE_STREAM_MAXLEN` distinct sites, separate from the normal stream. Updating a pending site never needs another slot. When full, new sites wait. Exhaustion records a new DLQ generation; transient tombstones first get the extended retry schedule because an ordinary quarantine preflight cannot resolve an absent record.

**Before handing leadership to an older worker**, check `ZCARD` on the sorted set using the actual `WISP_REVALIDATE_STREAM`. Aim for zero. Older workers leave these requests queued until a compatible leader returns. Do not delete the keys. Rust exports `revalidate_fenced_rereads` and `revalidate_fenced_reread_overdue_seconds`; neither metric updates under the old leader.

## Verification

```sh
cd services-rs
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cd ../cli-rs
cargo test --workspace --locked
```

Database and network cases in the Rust suites return early when their variables are absent. The default count alone does not establish integration coverage. Use disposable instances only. `WISP_REPAIR_TEST_REDIS_URL` must name an empty, dedicated database: those tests flush it. Use separate database names for the test groups and a private Redis server because pub/sub spans database numbers.

| Cases | Opt-in variables |
| --- | --- |
| Hosting SQL and process | `TEST_DATABASE_URL`, `TEST_REDIS_URL` |
| Cache | `WISP_CACHE_TEST_DATABASE_URL`, `WISP_CACHE_TEST_REDIS_URL` |
| Private | `WISP_PRIVATE_TEST_DATABASE_URL`, `WISP_PRIVATE_TEST_S3_ADDR` (host:port), `WISP_PRIVATE_TEST_S3_BUCKET`, `WISP_PRIVATE_TEST_S3_ACCESS_KEY`, `WISP_PRIVATE_TEST_S3_SECRET_KEY` |
| Storage | `WISP_STORE_TEST_S3_ENDPOINT`, `WISP_STORE_TEST_S3_ACCESS_KEY`, `WISP_STORE_TEST_S3_SECRET_KEY` (bucket `test-store`) |
| Projection and writer | `WISP_TEST_DATABASE_URL`, `WISP_TEST_REDIS_URL` |
| Worker and leadership | `FIREHOSE_TEST_DATABASE_URL`, `FIREHOSE_TEST_REDIS_URL` |
| Repair | `WISP_REPAIR_TEST_DATABASE_URL`, `WISP_REPAIR_TEST_REDIS_URL` |
| Public read-only tests | `WISP_AT_LIVE_TEST=1`, `WISP_TEST_RELAY_URL`, optional `WISP_TEST_RELAY_REWIND`, `WISP_TEST_REPO` (DID), `WISP_TEST_REPO_PDS` |

The comparison below builds its own test image and uses disposable PostgreSQL, Redis and MinIO. It needs no host credentials and publishes no ports. Run from the repository root, with a unique Compose project name per run.

```sh
docker compose -p wisp-check -f services-rs/tests/compose.yaml run --build --rm parity
docker compose -p wisp-check -f services-rs/tests/compose.yaml run --rm parity bun --no-env-file services-rs/tests/restart.mjs
docker compose -p wisp-check -f services-rs/tests/compose.yaml down -v
```

The test uses the main app migrations, signed commits and a loopback PDS. It compares the Rust pair with 68 observations recorded from Bun at `59348eed` (`tests/parity.json`), then hands leadership to a second Rust worker. It checks stored rows, CAS references, SubFS files, private access and revocation, HTTP bodies and headers, ranges, settings changes, removals, health and resume cursors. It excludes transport headers, timestamps, request IDs and random cookie values. The Rust suites also replay recorded Bun responses. The file-serving fixtures normalize implicit response headers and leading slashes in repair reasons. The socket tests check actual framing separately.

## Intentional corrections

- A malformed record path cannot block a valid operation in the same commit. The relay ignores paths that cannot name a record, without interpreting a query or fragment as part of a different key. An undecodable frame still stops progress. Replaying the same sequence does not reset the failure count. After progress, switching to a different relay requires a time-based position or a saved checkpoint. A full local queue is not a relay failure.
- A definitive missing key goes straight to revalidation. A failed key lookup gets one retry after 500 ms. If that fails too, or the proof still fails after refreshing the key, the worker hands off only the site and action. No unverified record, CID or revision becomes authoritative. The writer requires an explicit PDS `RecordNotFound` before removing a site or its settings. A fatal backfill after intake starts now drains and attempts the final checkpoint before exiting nonzero.
- Hosting waits up to three seconds before listening. Without a current takedown list, public requests that would serve files and `/health` return 503. File requests carry `Retry-After: 5` and `Cache-Control: no-store`. `/live` remains available.
- Before the first primary load, a connection failure can send the lookup to a separate PostgreSQL standby. The receiver must be streaming, have heard from its upstream within 30 seconds and have no received WAL left to replay. Paused replay does not qualify. A quiet database needs no artificial writes. A missing table or a denied query does not authorize fallback.
- Once loaded from either source, the last good list stays in memory through refresh failures. New takedowns and restorations can be delayed during an outage. Once the primary answers, hosting no longer falls back. A restart still needs a successful load. See the [optional staleness alert](../deploy/observability/README.md#takedown-list-age-opt-in).
- Custom and redirect 404 pages ignore ranges and conditional validators. Fifty Bun fixture responses that were partial or empty now have the same body as an unconditional error response. HEAD still omits the body. SPA fallback remains range-aware.
- A distant range on an eligible cold S3 stream can cost a second GET. Starting at 1 MiB, hosting requests the part with `If-Match` and checks the 206, ETag, extent and metadata before discarding the first stream. A refused or inconsistent reply falls back to that stream. The ranged read never populates the warm cache. Disk files already use positional reads.
- Loki now receives the full service name and actual severity. Replace filters such as `service="hosting", level="service"` with `service="hosting-service"` and the desired `level`. The `job` label is unchanged.

The comparison also holds a fenced site's PDS read open after two failed key lookups and requires a second site to publish before the first can recover. A separate Rust-only recovery case checks the missing-key path. It checks two Redis handoffs with the signing key absent, then a verified update alongside a malformed operation, a cold suffix read and complete 404 responses.

## Other known differences

- Hyper rejects some malformed HTTP targets and hosts that Bun accepts or reports as server errors. Unknown methods can return 404 instead of a disconnect. Stream framing approximates when Bun can announce the length. A missing path such as `/constructor` can return 404 instead of a repair response. Non-Latin-1 redirect locations are percent-encoded instead of throwing. HTTP and WebSocket idle deadlines differ.
- Requests that fail during startup, database outages or cache invalidation can have different timing. The subscriber checks liveness sooner. A stale disk object can fall back to S3.
- The decoder bounds untrusted frames and JSON depth. Rust rejects lone surrogate escapes. A DNS failure, timeout or malformed key response is not proof that a signing key is absent. Some transport error classifications and diagnostic messages differ.
- Native memory metrics omit JavaScript external and array-buffer series. The exporters bound queue size and label cardinality. A real Grafana deployment, production TLS, sustained traffic and a fleet rollout require separate checks.

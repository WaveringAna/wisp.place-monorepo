# durable wisp observability

## source of truth and ownership

komodo owns application topology, compose paths and stack environments. releases
only change `WISP_TAG`. the production compose files already carry explicit
`GRAFANA_LOKI_URL` and `GRAFANA_LOKI_PATH`; a native release preserves them.
`app-logging.compose.yaml` records the main-app settings restored on us-west and
singapore. it is a recovery template, not an automatically loaded file; it leaves
hosting/firehose public HTTPS settings unchanged. do not add it to an unverified
stack or redeploy apps to apply it.

existing `scripts/monitoring/` and `docs/operations/self-hosted-monitoring.md`
belong to the earlier gatus deployment. this directory extends that deployment
without replacing its files, discord contact or original 24 checks.

| host | existing app compose files |
| --- | --- |
| us-west, eu | `/root/docker/docker-compose.yml`, `docker-compose.observability.yml` |
| us-east | `/home/regent/docker/docker-compose.yml`, `docker-compose.observability.yml`, `docker-compose.baal.yml` |
| singapore | `/home/regent/docker/docker-compose.yml` |

verify actual komodo `GetStack.config.file_paths` and env file before using these
paths. render with the stack's exact files/environment, then pipe directly into
`verify-logging.py`. never print expanded compose, container environments or
secrets. the guard accepts the existing public or private log URL and requires
`/insert/loki/api/v1/push`; it prints only failing service/key names.

```sh
docker compose --env-file komodo.env -f docker-compose.yml -f docker-compose.observability.yml config --format json | python3 verify-logging.py
```

if a host loses logging, back up its compose first. restore only the two log
settings for the existing services, or append the supplied overlay to the verified
komodo `file_paths` with a read-modify-write. preserve all existing files and stack
environment. render and compare without exposing values. applying source does not
require recreating an app; coordinate activation with its next approved rollout.

## restored monitoring stack

`compose.yaml` and `grafana/provisioning/` are snapshots of the existing valefar
stack at `/home/regent/docker/observability`. images remain pinned by their
existing digests; no new services, images or packages were introduced. grafana
state remains in its named volume; VictoriaMetrics and VictoriaLogs data live
on the host under `/storage/wisp-observability/`. keep the existing private
`.env` and dashboards directory; these are not replaced by this snapshot. the
old `wisp-observability_victoria_metrics_data` Docker volume is retained as a
rollback copy after the move to host `/storage`.

on 2026-09-12, victoria-metrics and grafana had empty docker network membership
while their localhost health checks passed. only these two services were recreated
with `--no-deps --force-recreate`, restoring the existing compose network. victoria
logs was not recreated. backup:
`/home/regent/docker/observability/backup-network-restore-20260912T050458Z`.

- logs: `http://valefar.mesh.wisp.place:9428`, 30-day retention, maximum disk usage 80%.
- metrics: `http://valefar.mesh.wisp.place:8428`, 90-day retention.
- grafana: `http://valefar.mesh.wisp.place:3030`, anonymous Admin access; no login screen.
- public log route: `logs.Caddyfile`, merged into baal's existing
  `/home/regent/docker/Caddyfile`. only POST `/insert/loki/api/v1/push`
  reaches VictoriaLogs; do not replace the whole Caddyfile.

ports bind only valefar's wireguard mesh address (`10.88.0.10`, the name above) and
its tailnet address (`100.64.0.11` on vpn.klbr.net). the wisp servers reach them over
the mesh. metrics and grafana have no audited public DNS route;
do not expose them to satisfy a public health check. public VictoriaLogs
queries are blocked; the public Loki ingestion path remains unauthenticated
for existing exporters, so restrict its write access separately if needed.

## hosting latency and 404s

hosting exports `hosting_response_time_ms` (time to response headers, labels
`tier` hot/warm/cold/coalesced/none, `status_class` 2xx/3xx/404/4xx/5xx, `kind`
html/asset/other) and `hosting_not_found_total{reason}`. every label is a closed
set; hosts never become labels. the hosts behind each 404 reason are in the
hosting log line `[NotFound] 404 summary`, once every 5 minutes per reason with its top
5 hosts. `grafana/infra-monitoring/hosting-visibility.json` charts both; there
are no alert rules for them yet.

rust hosting reports one `cold` reader per shared small S3 result. the other
readers report `coalesced`. they waited for the fetch but did not issue their
own GET. on file responses, count `hot` + `warm` for local hits and add
`coalesced` for requests that avoided a separate origin read. exclude `none`
from both denominators. use S3 request metrics for actual backend traffic,
including prefetches and failures. bun does not distinguish shared reads.

## revalidation quarantine

the firehose leader exports `revalidate_quarantined_sites{classification}`
(transient/permanent/unknown, from each fence's latest dead-letter record;
MAX_ATTEMPTS counts as transient), `revalidate_dlq_entries`,
`revalidate_quarantine_oldest_age_seconds` and
`revalidate_quarantine_retries_total{outcome}`
(retrying/recovered/failed/gave-up/deferred/skipped). gauges come only from the
leader and stop when it steps down, so aggregate with `max`, not `sum`, across
instances. a bounded SCAN refreshes them every ~5 minutes.
`grafana/infra-monitoring/revalidate-quarantine.json` charts them; there are no
alert rules for them yet. transient fences are retried automatically 15 min,
1 h, 6 h and 24 h after failing (`WISP_QUARANTINE_RETRY=off` keeps the gauges
and stops the retries); permanent and unknown ones still need the owner to
redeploy or an operator to run `firehose repair-site --did <did> --rkey <rkey>`
inside the firehose container. Set `REDIS_URL`, `WISP_REVALIDATE_STREAM` and
`WISP_REVALIDATE_GROUP` explicitly. The command verifies the source without
writing by default. Add `--apply --confirm-worker-rollout` only after checking
that all workers, including standbys, support verified repairs.

## service memory

hosting, main and firehose export their own memory through the same OTLP path,
read only when the exporter collects (every 5 s; webhook-service never starts the
exporter, so it reports nothing): `process_memory_bytes{kind}`
(rss for Rust; Bun also reports heap_used/heap_total/external/array_buffers),
`process_uptime_seconds`, and `cgroup_memory_bytes{kind}`
(current/anon/file/shmem/swap/peak/limit from the container's cgroup v2 files;
`limit` is absent without a memory limit, and the whole metric is absent outside
cgroup v2). the only label is `kind`; `instance` and `service.name` come from the
OTel resource, so restarts keep the same series. under bun, Buffers and typed
arrays count in `external`, not `array_buffers`. edge netdata cannot do this:
it names containers by id only. `grafana/infra-monitoring/service-memory.json`
charts them, including memory against uptime so restarts overlay; there are no
alert rules for them yet.

## focused alert rules

`probe.py` runs once per minute on each app host. stolas also runs the central
log check against valefar over tailscale. valefar uses immutable nixos systemd
configuration; no probe unit or nix rebuild was added there. the probe uses
python's standard library, docker and existing redis-cli in stolas's redis container. no application code or image is changed.

| gatus endpoint | signal and threshold |
| --- | --- |
| each region / database-replica | main `/api/health`: configured `database.readEndpoint`, mode `healthy`, no primary fallback, probe age <5 minutes; up to 30 seconds of clock skew allowed |
| each region / log-exporter | all three containers running with log URL/path, fewer than 3 exporter errors in the last 5 minutes (bounded to last 2000 docker log lines, including stderr) |
| operations / ingestion | only acquired leader reports: ready, connected, last firehose event <5 minutes, consecutive failures <5; standby withholds updates |
| operations / relay-lag | only acquired leader reports: `firehose.replay.status` is `caught-up` and `replayAgeMs` <5 minutes, i.e. the relay event time of accepted events, not local receipt time; standby withholds updates. added 2026-10-01 after a leader replayed a 26-hour-old relay checkpoint while `ingestion` stayed green |
| operations / revalidation | oldest pending <30 minutes; pending+consumer lag >=100 must persist 15 minutes; new DLQ entry marks unhealthy for 10 minutes, except `FETCH_FAILED` entries (a user's own PDS not serving their record) from fewer than 3 accounts in one probe interval |
| operations / log-ingestion | any main/hosting/firehose log ingested within 30 minutes, using VictoriaLogs `/select/logsql/query` |
| operations / metrics-scrape | no VictoriaMetrics scrape target failed every scrape of the last 5 minutes (`max_over_time(up{job!="strata"}[5m]) == 0` is empty; strata is on a desktop that is often off). added 2026-10-27 after baal and stolas caddy metrics were rejected for 4 days by `sample_limit` without anyone noticing |
| operations / takedown-list (opt-in) | no hosting instance reports `hosting_takedown_list_age_seconds` >=5 minutes; see below |

all failing predicates require 3 continuous minutes before pushing `success=false`.
gatus alerts through the **existing discord contact** after 1 failed push and
recovers after 2 successful pushes. missing heartbeats fail after 4 minutes,
including a stopped timer or unreachable central logging host. no body, site id,
record, redis URL, credential or log line is sent to gatus; only booleans.

replication lag and receiver safety use the app's existing assessment; quiet,
caught-up replicas do not fail because their last replayed transaction is old.
main logs are sparse (DNS verification can take 10 minutes); no per-instance
silence alert is installed. the global 30-minute log check cannot detect one
silent app while another app logs. exporter failures cover some, not all, of
that gap. metrics are not invented for revalidation: redis `EVAL_RO` reads
`XINFO GROUPS`, `XPENDING`, and DLQ `XINFO STREAM`. source stream, group, database
and credentials come from the current firehose container environment. sampling
runs once on stolas, even while its local firehose is standby.

historical DLQ entries establish a baseline, not an incident. new
`last-generated-id` advancement detects growth even when stream trimming keeps
length flat. this is **new quarantine activity**, not an exact count of quarantine
fence keys. state older than 5 minutes establishes a fresh baseline after downtime;
entries added during that unobserved interval do not page retroactively. pending
age means message age, not idle time. production sets
`WISP_REVALIDATE_CLAIM_IDLE_MS=300000` on both firehose hosts (baal's
`docker-compose.yml`, stolas's `wisp-firehose.<rev>.env`), so a transient
failure is reclaimed and retried within about 5 minutes and a message still
pending at 30 minutes is a real stall. claim idle was 1 hour until 2026-10-22,
which made every transient fetch failure page for half an hour. keep claim idle
well under the 30-minute threshold. the probe never replays, claims,
acknowledges or deletes work.
standby nodes never publish false shared ingestion checks on probe errors.

## takedown list age (opt-in)

rust hosting keeps its last good takedown list when a reload fails, so an edge can
serve on an old list without an outage. `hosting_takedown_list_age_seconds` is the
monotonic time since a successful primary or eligible replica read. hosting samples
it every 10 seconds, independently of database requests. failed reads never reset it. the check queries VictoriaMetrics for
`last_over_time(hosting_takedown_list_age_seconds[2m]) >= 300`. any result fails it.

the gauge travels the same OTLP path as the other hosting metrics, so the service
needs `GRAFANA_PROMETHEUS_URL`. VictoriaMetrics runs without
`-opentelemetry.usePrometheusNaming` and stores the name as sent. the only labels are
the resource's `service.name`, `service.version` and `instance`
(`hosting-service-<hostname>`).

nothing changes for a setup that does not opt in. to enable it:

1. confirm the edges report. every rust edge with takedowns on should be listed,
   with a value that stays near 0:
   `curl -sG http://valefar.mesh.wisp.place:8428/api/v1/query --data-urlencode 'query=last_over_time(hosting_takedown_list_age_seconds[2m])'`
2. run `gatus-overlay.py config.json --with takedown-list` and add
   `OPS_OPERATIONS_TAKEDOWN_LIST_TOKEN` to the gatus `secrets.env`.
3. install the new `probe.py` on **one** host that has `metrics_url` (stolas) and add
   the destination there. the destination is the switch:
   `"takedown-list": {"url": "https://status.wisp.place/api/v1/endpoints/operations_takedown-list/external", "token": "REPLACE"}`
4. recreate gatus, then start the probe within 4 minutes, when the endpoint would alert
   on its missing heartbeat. look for `takedown-list: healthy; status accepted`. until
   gatus has the endpoint the probe logs `status withheld` and exits 1.

to try it in staging without gatus or a token, run the predicate alone against the
VictoriaMetrics that staging exports to. it prints `True` while healthy:

```sh
cd deploy/observability && python3 -c 'import probe, sys; print(probe.takedown_list_ok(sys.argv[1]))' http://valefar.mesh.wisp.place:8428
```

then block a staging edge's primary database after its list has loaded. the predicate
turns `False` about 5 minutes later and `True` again after the first good reload. with
the probe installed, the 3-minute confirmation puts the page about 8 to 10 minutes after
the last good load. the query covers every instance in that VictoriaMetrics, so a
staging edge that exports to the shared one also pages the shared endpoint.

what it does not see:

- bun edges and `WISP_LABELER_DID=off` have no series, and no series is healthy. the
  same is true of an edge that stopped exporting, so this is not a liveness check.
- an edge that has never loaded a list has no age. it answers public sites and health
  with 503 instead, which the health checks catch.
- a stopped or replaced container's last value drops out after 2 minutes, before the
  3-minute confirmation, so a rollout does not page.
- a failed query fails the check, so a VictoriaMetrics outage pages here as well as in
  `metrics-scrape`.

to disable it, remove the gatus endpoint first, then the destination.

## install and recover

1. back up gatus config/secrets and existing probe files with root-only permissions.
2. run `gatus-overlay.py` against the actual existing JSON-format gatus config.
   it appends the operational endpoints the config does not have yet and leaves
   installed ones and the old checks/contact unchanged, so rerun it after adding one. generate one independent token per endpoint;
   only operations/ingestion and operations/relay-lag are shared across app hosts.
3. add `OPS_*_TOKEN` variables to the existing private gatus `secrets.env`. distribute
   only scoped destinations to each host's `/etc/wisp-operations/config.json`
   (directory 0700, file 0600). never write secrets into this repository.
4. install `probe.py` to `/usr/local/lib/wisp-operations/probe.py` and the two units
   under `/etc/systemd/system`. create `/var/lib/wisp-operations` mode 0700.
5. validate private samples before enabling alerts. recreate only gatus, start
   probes and verify all 35 checks. leave existing wisp-status units unchanged.

fleet config shape (replace scoped tokens privately):

```json
{
  "apps": {"main": "wisp-place", "hosting": "wisp-hosting-service", "firehose": "wisp-firehose-service"},
  "destinations": {
    "database": {"url": "https://status.wisp.place/api/v1/endpoints/us-west_database-replica/external", "token": "REPLACE"},
    "exporter": {"url": "https://status.wisp.place/api/v1/endpoints/us-west_log-exporter/external", "token": "REPLACE"},
    "ingestion": {"url": "https://status.wisp.place/api/v1/endpoints/operations_ingestion/external", "token": "REPLACE"}
  }
}
```

stolas additionally sets `redis_container: "wisp-redis-replica"` and a `queue`
destination for `operations_revalidation`. stolas also sets
`logs_url: "http://valefar.mesh.wisp.place:9428"` and a `logs` destination for
`operations_log-ingestion`, and `metrics_url: "http://valefar.mesh.wisp.place:8428"`
with a `metrics` destination for `operations_metrics-scrape`. default network is `proxy_network`.

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now wisp-operations.timer
sudo systemctl start wisp-operations.service
sudo journalctl -u wisp-operations.service -n 20 --no-pager
```

rollback: remove only the 11 operational endpoints from gatus and recreate it,
then disable the new timers. preserve the original 24 endpoints and wisp-status
units. keep state/config backups. stopping a timer without removing its heartbeat
correctly alerts. the existing status host remains a single failure domain; its
own outage cannot deliver discord notifications.

## albedo alerts

every gatus alert also goes to an albedo session webhook, through the `custom`
provider `scripts/monitoring/gatus-config.py` defines (same thresholds as discord):

- gatus posts to `http://127.0.0.1:8091/`, where `scripts/monitoring/gatus-relay.ts`
  runs as the `gatus-relay` quadlet inside gatus's network namespace
  (`Network=container:gatus`, nothing published). it signs the raw body
  (`x-albedo-signature: sha256=<hmac-sha256 hex>`) and forwards it to the hook url.
- install: `gatus-relay.ts` to `/opt/wisp-status/`, `gatus-relay.container` to
  `/etc/containers/systemd/`, then `/opt/wisp-status/gatus-relay.env` (0600) with
  `ALBEDO_WEBHOOK_URL` and `ALBEDO_WEBHOOK_SECRET`; `systemctl daemon-reload &&
  systemctl start gatus-relay`. never write the secret into this repository.
- if the relay or albedo is unreachable only the custom alert fails; discord still delivers.
- rollback: drop the `custom` provider and alerts from the config, stop the unit and
  remove the quadlet.

## activation evidence (2026-09-12)

- gatus config/secrets/compose backup:
  `/opt/wisp-status/backup-operations-20260912T051258Z`.
- host probe backups: `/var/backups/wisp-operations/20260912T051258Z`
  (singapore ends `051259Z`; stolas central log config backup ends `051324Z`).
- all four installed units exited 0. all 35 gatus endpoints reported healthy,
  including the original 24. runtime sampling found singapore as acquired leader;
  the other three nodes correctly withheld the shared ingestion heartbeat.
- one explicitly labeled direct discord delivery test returned HTTP 204. this
  verifies the existing webhook transport, not an induced production outage.
  no production endpoint was deliberately marked failed.
- public logs HTTPS health and remote tailscale metrics/grafana health returned
  HTTP 200 from baal. both authenticated grafana datasource health checks returned
  HTTP 200 / OK. no public metrics/grafana route was found or added.
- each existing host Compose render passed `verify-logging.py`. no app container,
  image, compose environment or komodo stack setting changed in this task.

## offline checks

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s deploy/observability -p 'test_*.py' -v
bun check
```

biome does not process these python/yaml/markdown files under the current repo
configuration; the targeted biome invocation reports no files processed.

mock tests cover alert windows, historical/new DLQ behavior, active/standby policy,
replica fallback, missing data, credential transport, stderr exporter failures,
logging drift and preservation of existing gatus checks. read-only live sampling
must precede activation; one isolated, explicitly labeled discord delivery test
may be used without marking a production endpoint down.

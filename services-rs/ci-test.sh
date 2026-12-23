#!/usr/bin/env bash
# Run as an unprivileged user in a disposable Linux VM, never against shared services.
set -euo pipefail
cd "$(dirname "$0")"

work=$(mktemp -d /tmp/wisp-services.XXXXXXXX)
cleanup() {
    if [[ -n ${redis_pid:-} ]]; then
        kill "$redis_pid" 2>/dev/null || true
        wait "$redis_pid" || true
    fi
    if [[ -f "$work/pg/postmaster.pid" ]]; then
        pg_ctl -D "$work/pg" -m immediate stop || return 1
    fi
    rm -rf "$work"
}
trap cleanup EXIT

export PGHOST=127.0.0.1 PGPORT=15432 PGUSER=postgres
initdb -D "$work/pg" -U "$PGUSER" --auth=trust --no-locale -E UTF8 >/dev/null
pg_ctl -D "$work/pg" -l "$work/pg.log" -o "-F -h $PGHOST -p $PGPORT -k $work" -w start || {
    cat "$work/pg.log"
    exit 1
}
for db in hosting cache private firehose projection repair; do
    createdb -h "$work" "$db"
done
pg="postgres://$PGUSER@$PGHOST:$PGPORT"
export TEST_DATABASE_URL="$pg/hosting"
export WISP_CACHE_TEST_DATABASE_URL="$pg/cache"
export WISP_PRIVATE_TEST_DATABASE_URL="$pg/private"
export FIREHOSE_TEST_DATABASE_URL="$pg/firehose"
export WISP_TEST_DATABASE_URL="$pg/projection"
export WISP_REPAIR_TEST_DATABASE_URL="$pg/repair"

# The repair tests flush their database. Check that the server answering on
# this port is the one we just started, even if another Redis is listening.
redis_port=16379
redis-server --bind 127.0.0.1 --port "$redis_port" --dir "$work" --save '' --appendonly no &
redis_pid=$!
for _ in {1..100}; do
    kill -0 "$redis_pid"
    if redis-cli -p "$redis_port" ping 2>/dev/null | grep -qx PONG; then break; fi
    sleep 0.1
done
redis-cli -p "$redis_port" info server | tr -d '\r' | grep -x "process_id:$redis_pid"
redis="redis://127.0.0.1:$redis_port"
export TEST_REDIS_URL="$redis/1"
export WISP_CACHE_TEST_REDIS_URL="$redis/2"
export FIREHOSE_TEST_REDIS_URL="$redis/3"
export WISP_TEST_REDIS_URL="$redis/4"
export WISP_REPAIR_TEST_REDIS_URL="$redis/5"

# Without their optional endpoints these tests return early and Cargo reports
# them as passing. Filter them explicitly so they appear as filtered out.
skip=(
    reads_a_public_account
    reads_a_live_relay
    proves_the_records_of_a_live_repo
    a_real_server_accepts_every_request
    objects_come_from_the_private_bucket_prefix_and_are_never_kept
)
echo "Postgres and Redis enabled. Skipping ${#skip[@]} public network and S3 tests:"
printf '  %s\n' "${skip[@]}"
cargo test --locked --workspace --no-fail-fast -- "${skip[@]/#/--skip=}"

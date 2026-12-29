#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
LIB="$ROOT/bench/ref-pg/extra-lib/usr/lib/x86_64-linux-gnu"
BIN="$ROOT/bench/ref-pg/postgresql-17.2.0-x86_64-unknown-linux-gnu/bin"
DATA="$ROOT/bench/data"
PG_DATA="$DATA/ref_pg_17"
BPG_DATA="$DATA/bloodpg_17"
PG_PORT="${PG_PORT:-15542}"
BPG_PORT="${BPG_PORT:-15543}"
SCALE="${SCALE:-10}"
DUR="${DUR:-5}"
SKIP_PG="${SKIP_PG:-0}"
SKIP_PG_RW="${SKIP_PG_RW:-0}"
CHECK_DIAG="${CHECK_DIAG:-0}"
REUSE_PG="${REUSE_PG:-1}"

export LD_LIBRARY_PATH="$LIB"

cleanup() {
    "$BIN/psql" -h 127.0.0.1 -p "$BPG_PORT" -U postgres -d postgres -c "SHUTDOWN;" >/dev/null 2>&1 || true
    if [ "$REUSE_PG" != "1" ] && [ -d "$PG_DATA" ] && [ -f "$PG_DATA/postmaster.pid" ]; then
        "$BIN/pg_ctl" -D "$PG_DATA" -m fast stop >/dev/null 2>&1 || true
    fi
}
trap cleanup EXIT

mkdir -p "$DATA"
rm -rf "$BPG_DATA"

if [ "$SKIP_PG" != "1" ]; then
    if ! "$BIN/psql" -h 127.0.0.1 -p "$PG_PORT" -U postgres -d postgres -c "SELECT 1;" >/dev/null 2>&1; then
        echo "=== Initializing Reference PostgreSQL 17.2 (port $PG_PORT, scale=$SCALE) ==="
        rm -rf "$PG_DATA"
        "$BIN/initdb" -D "$PG_DATA" -U postgres --auth=trust --no-sync >/dev/null 2>&1
        cat >> "$PG_DATA/postgresql.conf" <<EOF
listen_addresses = '127.0.0.1'
port = $PG_PORT
shared_buffers = 2GB
work_mem = 64MB
maintenance_work_mem = 256MB
max_connections = 200
wal_buffers = 64MB
checkpoint_timeout = 15min
max_wal_size = 4GB
synchronous_commit = on
wal_sync_method = fdatasync
max_worker_processes = 0
max_parallel_workers = 0
max_parallel_maintenance_workers = 0
max_parallel_workers_per_gather = 0
max_logical_replication_workers = 0
autovacuum = off
EOF
        "$BIN/pg_ctl" -D "$PG_DATA" -l "$DATA/ref_pg_17.log" start >/dev/null
    fi
fi

echo "=== Starting bloodpg (port $BPG_PORT, scale=$SCALE) ==="
"$ROOT/bloodpg" --data "$BPG_DATA" --port "$BPG_PORT" --sync on </dev/null >"$DATA/bloodpg_17.log" 2>&1 &
sleep 0.5

run_olap() {
    local PORT="$1"
    local NAME="$2"
    local SQL="$3"
    # Warmup once, then take median of 5 psql runs using \timing on (server+wire time, excluding connect).
    local TIMES
    TIMES=$(
        {
            echo "\\timing on"
            echo "$SQL"
            echo "$SQL"
            echo "$SQL"
            echo "$SQL"
            echo "$SQL"
            echo "$SQL"
        } | "$BIN/psql" -h 127.0.0.1 -p "$PORT" -U postgres -d postgres -t -A 2>&1 | \
        grep "^Time: " | tail -n 5 | awk '{print $2}' | sort -n
    )
    local MED
    MED=$(echo "$TIMES" | sed -n '3p')
    local OUT
    OUT=$("$BIN/psql" -h 127.0.0.1 -p "$PORT" -U postgres -d postgres -t -A -c "$SQL" 2>&1 | head -n 2 | tr '\n' ' ')
    echo "${NAME}_MS=${MED}  result=[${OUT}]  samples=[$(echo "$TIMES" | tr '\n' ' ')]"
}

run_create_table_diag() {
    local PORT="$1"
    local PREFIX="bench_create_diag_${BASHPID}"
    echo "--- CREATE_TABLE_DIAG (4 CREATE TABLE + DROP TABLE timings) ---"
    {
        echo '\timing on'
        for i in 1 2 3 4; do
            echo "DROP TABLE IF EXISTS ${PREFIX}_${i};"
        done
        for i in 1 2 3 4; do
            echo "\\echo CREATE_TABLE_${i}"
            echo "CREATE TABLE ${PREFIX}_${i} (id integer, payload text);"
        done
        for i in 1 2 3 4; do
            echo "\\echo DROP_TABLE_${i}"
            echo "DROP TABLE ${PREFIX}_${i};"
        done
    } | "$BIN/psql" -X -q -t -A -h 127.0.0.1 -p "$PORT" -U postgres -d postgres 2>&1 |
        awk '/^CREATE_TABLE_[1-4]$|^DROP_TABLE_[1-4]$/{label=$0} /^Time: / && label != "" {printf "CREATE_TABLE_DIAG_%s_MS=%s\n", label, $2; label=""}'
}

capture_balances() {
    local PORT="$1"
    "$BIN/psql" -X -q -t -A -F '|' -h 127.0.0.1 -p "$PORT" -U postgres -d postgres \
        -c "SELECT COALESCE((SELECT SUM(abalance) FROM pgbench_accounts), 0), COALESCE((SELECT SUM(bbalance) FROM pgbench_branches), 0), COALESCE((SELECT SUM(tbalance) FROM pgbench_tellers), 0);"
}

check_consistency() {
    local PORT="$1"
    local NAME="$2"
    local BEFORE_A="$3"
    local BEFORE_B="$4"
    local BEFORE_T="$5"
    local AFTER_A AFTER_B AFTER_T HISTORY_SUM HISTORY_COUNT
    IFS='|' read -r AFTER_A AFTER_B AFTER_T HISTORY_SUM HISTORY_COUNT <<EOF
$($BIN/psql -X -q -t -A -F '|' -h 127.0.0.1 -p "$PORT" -U postgres -d postgres \
    -c "SELECT (SELECT COALESCE(SUM(abalance), 0) FROM pgbench_accounts), (SELECT COALESCE(SUM(bbalance), 0) FROM pgbench_branches), (SELECT COALESCE(SUM(tbalance), 0) FROM pgbench_tellers), (SELECT COALESCE(SUM(delta), 0) FROM pgbench_history), (SELECT COUNT(*) FROM pgbench_history);" 2>/dev/null)
EOF
    local DELTA_A=$((AFTER_A - BEFORE_A))
    local DELTA_B=$((AFTER_B - BEFORE_B))
    local DELTA_T=$((AFTER_T - BEFORE_T))
    local PASS=1
    [ "$AFTER_A" -eq "$AFTER_B" ] || PASS=0
    [ "$AFTER_A" -eq "$AFTER_T" ] || PASS=0
    [ "$DELTA_A" -eq "$DELTA_B" ] || PASS=0
    [ "$DELTA_A" -eq "$DELTA_T" ] || PASS=0
    [ "$DELTA_A" -eq "$HISTORY_SUM" ] || PASS=0
    if [ "$PASS" -eq 1 ]; then
        echo "ACID_CHECK_${NAME}: PASS before=${BEFORE_A}|${BEFORE_B}|${BEFORE_T} after=${AFTER_A}|${AFTER_B}|${AFTER_T} delta=${DELTA_A} history_delta=${HISTORY_SUM} history_rows=${HISTORY_COUNT}"
    else
        echo "ACID_CHECK_${NAME}: FAIL before=${BEFORE_A}|${BEFORE_B}|${BEFORE_T} after=${AFTER_A}|${AFTER_B}|${AFTER_T} delta=${DELTA_A}|${DELTA_B}|${DELTA_T} history_delta=${HISTORY_SUM} history_rows=${HISTORY_COUNT}"
    fi
}

run_suite() {
    local LABEL="$1"
    local PORT="$2"
    local IS_PG="${3:-0}"
    echo ""
    echo "============================================================"
    echo "SERVER: $LABEL (port $PORT)"
    echo "============================================================"

    echo "--- [1] pgbench -i -s $SCALE (bulk COPY + PK build) ---"
    timeout 60 "$BIN/pgbench" -i -s "$SCALE" -h 127.0.0.1 -p "$PORT" -U postgres postgres 2>&1 | tail -n 3

    echo "--- [2] pgbench -S -M simple -c 1 -j 1 -T $DUR ---"
    timeout 30 "$BIN/pgbench" -S -M simple -c 1 -j 1 -T "$DUR" -h 127.0.0.1 -p "$PORT" -U postgres postgres 2>&1 | grep -E "transactions actually|failed|latency average|tps ="

    echo "--- [3] pgbench -S -M simple -c 16 -j 16 -T $DUR ---"
    timeout 30 "$BIN/pgbench" -S -M simple -c 16 -j 16 -T "$DUR" -h 127.0.0.1 -p "$PORT" -U postgres postgres 2>&1 | grep -E "transactions actually|failed|latency average|tps ="

    echo "--- [4] pgbench -S -M simple -c 32 -j 16 -T $DUR ---"
    timeout 30 "$BIN/pgbench" -S -M simple -c 32 -j 16 -T "$DUR" -h 127.0.0.1 -p "$PORT" -U postgres postgres 2>&1 | grep -E "transactions actually|failed|latency average|tps ="

    echo "--- [5] pgbench -S -M prepared -c 32 -j 16 -T $DUR ---"
    timeout 30 "$BIN/pgbench" -S -M prepared -c 32 -j 16 -T "$DUR" -h 127.0.0.1 -p "$PORT" -U postgres postgres 2>&1 | grep -E "transactions actually|failed|latency average|tps ="

    echo "--- [5a] pgbench -S -M prepared -c 16 -j 16 -T $DUR ---"
    timeout 30 "$BIN/pgbench" -S -M prepared -c 16 -j 16 -T "$DUR" -h 127.0.0.1 -p "$PORT" -U postgres postgres 2>&1 | grep -E "transactions actually|failed|latency average|tps ="

    echo "--- [5b] pgbench -S -M prepared -c 1 -j 1 -T $DUR ---"
    timeout 30 "$BIN/pgbench" -S -M prepared -c 1 -j 1 -T "$DUR" -h 127.0.0.1 -p "$PORT" -U postgres postgres 2>&1 | grep -E "transactions actually|failed|latency average|tps ="

    if [ "$CHECK_DIAG" = "1" ]; then
        run_create_table_diag "$PORT"
    fi

    echo "--- [6] pgbench RW (sync=on) -M simple -c 16 -j 16 -T $DUR ---"
    if [ "$IS_PG" = "1" ] && [ "$SKIP_PG_RW" = "1" ]; then
        echo "SKIPPED_PG_RW_SYNC_ON=1"
    else
        IFS='|' read -r BEFORE_A BEFORE_B BEFORE_T <<< "$(capture_balances "$PORT")"
        timeout 30 "$BIN/pgbench" -M simple -c 16 -j 16 -T "$DUR" -h 127.0.0.1 -p "$PORT" -U postgres postgres 2>&1 | grep -E "transactions actually|failed|latency average|tps ="
        check_consistency "$PORT" "SYNC_ON_SIMPLE" "$BEFORE_A" "$BEFORE_B" "$BEFORE_T"
    fi

    echo "--- [7] pgbench RW (sync=off) -M simple -c 16 -j 16 -T $DUR ---"
    local OFF_SCRIPT="$DATA/tpcb_off.sql"
    cat > "$OFF_SCRIPT" <<'EOSQL'
\set aid random(1, 100000 * :scale)
\set bid random(1, 1 * :scale)
\set tid random(1, 10 * :scale)
\set delta random(-5000, 5000)
SET synchronous_commit = off;
BEGIN;
UPDATE pgbench_accounts SET abalance = abalance + :delta WHERE aid = :aid;
SELECT abalance FROM pgbench_accounts WHERE aid = :aid;
UPDATE pgbench_tellers SET tbalance = tbalance + :delta WHERE tid = :tid;
UPDATE pgbench_branches SET bbalance = bbalance + :delta WHERE bid = :bid;
INSERT INTO pgbench_history (tid, bid, aid, delta, mtime) VALUES (:tid, :bid, :aid, :delta, CURRENT_TIMESTAMP);
END;
EOSQL
    if [ "$IS_PG" = "1" ] && [ "$SKIP_PG_RW" = "1" ]; then
        echo "SKIPPED_PG_RW_SYNC_OFF_SIMPLE=1"
    else
        IFS='|' read -r BEFORE_A BEFORE_B BEFORE_T <<< "$(capture_balances "$PORT")"
        timeout 30 "$BIN/pgbench" -M simple -c 16 -j 16 -T "$DUR" -f "$OFF_SCRIPT" -h 127.0.0.1 -p "$PORT" -U postgres postgres 2>&1 | grep -E "transactions actually|failed|latency average|tps ="
        check_consistency "$PORT" "SYNC_OFF_SIMPLE" "$BEFORE_A" "$BEFORE_B" "$BEFORE_T"
    fi

    echo "--- [8] pgbench RW (sync=off) -M prepared -c 32 -j 16 -T $DUR ---"
    IFS='|' read -r BEFORE_A BEFORE_B BEFORE_T <<< "$(capture_balances "$PORT")"
    timeout 30 "$BIN/pgbench" -M prepared -c 32 -j 16 -T "$DUR" -f "$OFF_SCRIPT" -h 127.0.0.1 -p "$PORT" -U postgres postgres 2>&1 | grep -E "transactions actually|failed|latency average|tps ="
    check_consistency "$PORT" "SYNC_OFF_PREPARED" "$BEFORE_A" "$BEFORE_B" "$BEFORE_T"

    echo "--- [9] OLAP Queries on pgbench_accounts (1M rows at scale 10, median of 5 warm runs) ---"
    run_olap "$PORT" "OLAP_UNGROUPED" "SELECT COUNT(*), SUM(abalance), AVG(abalance), MIN(aid), MAX(aid) FROM pgbench_accounts;"
    run_olap "$PORT" "OLAP_GROUPBY" "SELECT bid, COUNT(*), SUM(abalance) FROM pgbench_accounts GROUP BY bid ORDER BY bid;"
    run_olap "$PORT" "RANGE_BETWEEN" "SELECT COUNT(*), SUM(abalance) FROM pgbench_accounts WHERE aid BETWEEN 100000 AND 200000;"
    run_olap "$PORT" "JOIN" "SELECT COUNT(*) FROM pgbench_accounts a INNER JOIN pgbench_branches b ON a.bid = b.bid;"
}

if [ "$SKIP_PG" != "1" ]; then
    run_suite "PostgreSQL 17.2 (tuned, single-worker due to seccomp)" "$PG_PORT" 1
fi
run_suite "bloodpg 0.1.0 (pure Blood)" "$BPG_PORT" 0

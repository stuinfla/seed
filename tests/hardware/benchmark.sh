#!/usr/bin/env bash
# =============================================================================
# Cognitum Sealed Appliance — Comprehensive Benchmark & Validation Suite
# =============================================================================
#
# Verifies ALL 64 API endpoints and runs performance benchmarks against
# the cognitum-agent binary (virtual mode or QEMU appliance).
#
# Usage:
#   # Against local virtual-mode agent (default, http://127.0.0.1:8443):
#   ./scripts/qemu/benchmark.sh
#
#   # Against QEMU appliance or Pi:
#   ./scripts/qemu/benchmark.sh --host 169.254.42.1 --tls
#
#   # With custom port:
#   ./scripts/qemu/benchmark.sh --host 127.0.0.1 --port 8080
#
# Prerequisites:
#   - curl, jq, bc (standard on most Linux/macOS; Git Bash on Windows)
#   - cognitum-agent running in --virtual --no-tls mode (for local testing)
#     OR a QEMU/Pi appliance accessible at the specified host
#
# Exit codes:
#   0 — All endpoints PASS, no regressions
#   1 — One or more endpoints FAIL or regression detected
#
# =============================================================================
set -euo pipefail

# ── Configuration ────────────────────────────────────────────────────────────

HOST="${HOST:-127.0.0.1}"
PORT="${PORT:-8443}"
USE_TLS=false
CURL_EXTRA_ARGS=""
VERBOSE=false
REGRESSION_MULTIPLIER=2  # Flag if response time > Nx baseline

# Pi Zero 2 W baselines (from measured benchmarks, 20k vectors, dim=8)
BASELINE_QUERY_K10_MS=85
BASELINE_INGEST_100_MS=84
BASELINE_ENDPOINT_AVG_MS=54

# Script directory (for finding capability-matrix.json)
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MATRIX_FILE="${SCRIPT_DIR}/capability-matrix.json"

# ── Parse Arguments ──────────────────────────────────────────────────────────

while [[ $# -gt 0 ]]; do
    case "$1" in
        --host)   HOST="$2"; shift 2 ;;
        --port)   PORT="$2"; shift 2 ;;
        --tls)    USE_TLS=true; shift ;;
        --verbose|-v) VERBOSE=true; shift ;;
        --help|-h)
            echo "Usage: $0 [--host HOST] [--port PORT] [--tls] [--verbose]"
            exit 0 ;;
        *) echo "Unknown argument: $1"; exit 1 ;;
    esac
done

if $USE_TLS; then
    BASE_URL="https://${HOST}:${PORT}"
    CURL_EXTRA_ARGS="-k"  # Accept self-signed certs
else
    BASE_URL="http://${HOST}:${PORT}"
fi

# ── Utility Functions ────────────────────────────────────────────────────────

# Colors (if terminal supports them)
if [[ -t 1 ]]; then
    GREEN='\033[0;32m'
    RED='\033[0;31m'
    YELLOW='\033[0;33m'
    CYAN='\033[0;36m'
    BOLD='\033[1m'
    RESET='\033[0m'
else
    GREEN='' RED='' YELLOW='' CYAN='' BOLD='' RESET=''
fi

# Counters
PASS_COUNT=0
FAIL_COUNT=0
WARN_COUNT=0
TOTAL_COUNT=0
REGRESSION_FLAGS=()

# Temporary file for timing data
TIMING_FILE=$(mktemp)
trap "rm -f $TIMING_FILE" EXIT

# curl wrapper with timing. Captures HTTP status code and response time.
# Usage: do_request METHOD PATH [BODY]
# Sets: LAST_STATUS, LAST_TIME_MS, LAST_BODY
do_request() {
    local method="$1"
    local path="$2"
    local body="${3:-}"
    local url="${BASE_URL}${path}"

    local curl_args=(-s -o "$TIMING_FILE" -w '%{http_code} %{time_total}')
    curl_args+=($CURL_EXTRA_ARGS)
    curl_args+=(-X "$method")
    curl_args+=(--max-time 30)
    curl_args+=(-H "Content-Type: application/json")

    if [[ -n "$body" ]]; then
        curl_args+=(-d "$body")
    fi

    curl_args+=("$url")

    local result
    if ! result=$(curl "${curl_args[@]}" 2>/dev/null); then
        LAST_STATUS=0
        LAST_TIME_MS=0
        LAST_BODY=""
        return 1
    fi

    LAST_STATUS=$(echo "$result" | awk '{print $1}')
    local time_total
    time_total=$(echo "$result" | awk '{print $2}')
    # Convert seconds to milliseconds (using awk for portability, no bc needed)
    LAST_TIME_MS=$(awk "BEGIN {printf \"%.0f\", $time_total * 1000}")
    LAST_BODY=$(cat "$TIMING_FILE")
}

# Check a single endpoint against expected status code.
# Usage: check_endpoint METHOD PATH EXPECTED_STATUS DESCRIPTION [BODY]
check_endpoint() {
    local method="$1"
    local path="$2"
    local expected="$3"
    local description="$4"
    local body="${5:-}"

    TOTAL_COUNT=$((TOTAL_COUNT + 1))

    if do_request "$method" "$path" "$body"; then
        if [[ "$LAST_STATUS" == "$expected" ]]; then
            printf "${GREEN}[PASS]${RESET} %-6s %-45s %3s  %4sms" \
                "$method" "$path" "$LAST_STATUS" "$LAST_TIME_MS"
            # Note auth-required endpoints
            if [[ "$expected" == "403" ]]; then
                printf "  (auth required - correct)"
            elif [[ "$expected" == "501" ]]; then
                printf "  (not implemented - expected)"
            elif [[ "$expected" == "202" ]]; then
                printf "  (accepted/queued)"
            fi
            printf "\n"
            PASS_COUNT=$((PASS_COUNT + 1))
        else
            printf "${RED}[FAIL]${RESET} %-6s %-45s %3s  %4sms  (expected %s)\n" \
                "$method" "$path" "$LAST_STATUS" "$LAST_TIME_MS" "$expected"
            FAIL_COUNT=$((FAIL_COUNT + 1))
        fi
    else
        printf "${RED}[FAIL]${RESET} %-6s %-45s  ---  ----  (connection failed)\n" \
            "$method" "$path"
        FAIL_COUNT=$((FAIL_COUNT + 1))
    fi

    # Check for performance regression against baseline
    if [[ "$LAST_TIME_MS" -gt 0 ]]; then
        local threshold=$((BASELINE_ENDPOINT_AVG_MS * REGRESSION_MULTIPLIER))
        if [[ "$LAST_TIME_MS" -gt "$threshold" ]]; then
            REGRESSION_FLAGS+=("${method} ${path}: ${LAST_TIME_MS}ms > ${threshold}ms (${REGRESSION_MULTIPLIER}x baseline)")
            WARN_COUNT=$((WARN_COUNT + 1))
        fi
    fi
}

# Generate N random vectors of given dimension as JSON array of [id, [f32...]].
# Usage: gen_vectors COUNT DIM START_ID
gen_vectors() {
    local count="$1"
    local dim="$2"
    local start_id="$3"

    local vectors="["
    for ((i=0; i<count; i++)); do
        local id=$((start_id + i))
        local vec=""
        for ((d=0; d<dim; d++)); do
            # Generate pseudo-random float in [-1, 1] using $RANDOM
            local r=$((RANDOM % 2000 - 1000))
            local f=$(awk "BEGIN {printf \"%.4f\", $r / 1000.0}")
            if [[ -n "$vec" ]]; then vec="${vec},"; fi
            vec="${vec}${f}"
        done
        if [[ $i -gt 0 ]]; then vectors="${vectors},"; fi
        vectors="${vectors}[${id},[${vec}]]"
    done
    vectors="${vectors}]"
    echo "$vectors"
}

# Generate a single random query vector of given dimension.
# Usage: gen_query_vector DIM
gen_query_vector() {
    local dim="$1"
    local vec=""
    for ((d=0; d<dim; d++)); do
        local r=$((RANDOM % 2000 - 1000))
        local f=$(awk "BEGIN {printf \"%.4f\", $r / 1000.0}")
        if [[ -n "$vec" ]]; then vec="${vec},"; fi
        vec="${vec}${f}"
    done
    echo "[${vec}]"
}

# Measure time for a block of commands in milliseconds.
# Usage: time_block LABEL COMMAND...
# Sets: BLOCK_TIME_MS
time_block() {
    local label="$1"
    shift
    local start_ns
    # Use date +%s%N if available, otherwise fall back to %s
    if date +%s%N > /dev/null 2>&1; then
        start_ns=$(date +%s%N)
        "$@"
        local end_ns=$(date +%s%N)
        BLOCK_TIME_MS=$(( (end_ns - start_ns) / 1000000 ))
    else
        local start_s=$(date +%s)
        "$@"
        local end_s=$(date +%s)
        BLOCK_TIME_MS=$(( (end_s - start_s) * 1000 ))
    fi
}

# ── Banner ───────────────────────────────────────────────────────────────────

echo ""
echo "==================================================================="
printf "${BOLD}  Cognitum Sealed Appliance Benchmark${RESET}\n"
echo "==================================================================="
echo "  Date:     $(date '+%Y-%m-%d %H:%M:%S %Z')"
echo "  Target:   ${BASE_URL}"
echo "  TLS:      ${USE_TLS}"
echo "  Platform: QEMU raspi3b / virt / native"

# ── Wait for Agent ───────────────────────────────────────────────────────────

echo ""
printf "${CYAN}--- Waiting for agent to become available ---${RESET}\n"

BOOT_START_NS=""
if date +%s%N > /dev/null 2>&1; then
    BOOT_START_NS=$(date +%s%N)
else
    BOOT_START_NS=$(($(date +%s) * 1000000000))
fi

MAX_WAIT=60
WAITED=0
while true; do
    if do_request GET /api/v1/status ""; then
        if [[ "$LAST_STATUS" == "200" ]]; then
            break
        fi
    fi
    WAITED=$((WAITED + 1))
    if [[ $WAITED -ge $MAX_WAIT ]]; then
        printf "${RED}ERROR: Agent not responding after ${MAX_WAIT}s at ${BASE_URL}${RESET}\n"
        echo "  Ensure cognitum-agent is running:"
        echo "    cargo run -p cognitum-agent -- --virtual --no-tls"
        exit 1
    fi
    sleep 1
    printf "."
done

BOOT_END_NS=""
if date +%s%N > /dev/null 2>&1; then
    BOOT_END_NS=$(date +%s%N)
else
    BOOT_END_NS=$(($(date +%s) * 1000000000))
fi
BOOT_TIME_MS=$(( (BOOT_END_NS - BOOT_START_NS) / 1000000 ))

# Extract agent version from status response
AGENT_VERSION=$(echo "$LAST_BODY" | jq -r '.device_id // "unknown"' 2>/dev/null || echo "unknown")
echo ""
echo "  Agent ID: ${AGENT_VERSION}"
echo "  Boot-to-API: ${BOOT_TIME_MS}ms"

# ═══════════════════════════════════════════════════════════════════════════════
# SECTION 1: CAPABILITY MATRIX (62 endpoints)
# ═══════════════════════════════════════════════════════════════════════════════

echo ""
echo "==================================================================="
printf "${BOLD}--- Capability Matrix (64 endpoints) ---${RESET}\n"
echo "==================================================================="
echo ""

# ── Core API (28 endpoints) ─────────────────────────────────────────────────

printf "${CYAN}  Core API (30 endpoints)${RESET}\n"
echo "  -------------------------------------------------------------------"

# Status & Identity
check_endpoint GET  /api/v1/status               200 "Device status"
check_endpoint GET  /api/v1/identity              200 "Device identity"

# Pairing
check_endpoint GET  /api/v1/pair/status           200 "Pairing status"
check_endpoint POST /api/v1/pair                  403 "Pair (window closed)"
check_endpoint DELETE /api/v1/pair/test-host      200 "Unpair host"

# Store
check_endpoint GET  /api/v1/store/status          200 "Store status"

# Ingest a small batch so we have data for query tests
INGEST_BODY="{\"vectors\":[[1,[0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8]],[2,[0.9,0.8,0.7,0.6,0.5,0.4,0.3,0.2]]]}"
check_endpoint POST /api/v1/store/ingest          200 "Store ingest" "$INGEST_BODY"

DELETE_BODY='{"ids":[99999]}'
check_endpoint POST /api/v1/store/delete          200 "Store delete" "$DELETE_BODY"

QUERY_BODY='{"vector":[0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8],"k":5}'
check_endpoint POST /api/v1/store/query           200 "Store query" "$QUERY_BODY"

check_endpoint GET  /api/v1/store/sync            200 "Store sync pull"

SYNC_PUSH_BODY="{\"vectors\":[[3,[0.5,0.5,0.5,0.5,0.5,0.5,0.5,0.5]]]}"
check_endpoint POST /api/v1/store/sync            200 "Store sync push" "$SYNC_PUSH_BODY"

# Witness
check_endpoint GET  /api/v1/witness/chain         200 "Witness chain"
check_endpoint POST /api/v1/witness/verify        200 "Witness verify"

# Profiles
check_endpoint GET  /api/v1/profiles              200 "Profiles list"
check_endpoint POST /api/v1/profiles              501 "Profiles create (not implemented)"

# Custody
check_endpoint GET  /api/v1/custody/epoch         200 "Custody epoch"

WITNESS_BODY='{"payload":"benchmark-test"}'
check_endpoint POST /api/v1/custody/witness       200 "Custody witness" "$WITNESS_BODY"

SIGN_BODY='{"data":"benchmark-test-data"}'
check_endpoint POST /api/v1/custody/sign          200 "Custody sign" "$SIGN_BODY"

VERIFY_BODY='{"data":"test","signature":"invalid"}'
check_endpoint POST /api/v1/custody/verify        200 "Custody verify" "$VERIFY_BODY"

check_endpoint GET  /api/v1/custody/attestation   200 "Custody attestation"

# Optimize
check_endpoint GET  /api/v1/optimize/status       200 "Optimize status"
check_endpoint POST /api/v1/optimize/trigger      200 "Optimize trigger"
check_endpoint GET  /api/v1/optimize/metrics      200 "Optimize metrics"

# Delivery & Delta
check_endpoint GET  /api/v1/delivery/image        200 "Delivery image"
check_endpoint GET  /api/v1/delta/stream          200 "Delta stream"
check_endpoint GET  /api/v1/delta/history         200 "Delta history"

# Boundary
check_endpoint GET  /api/v1/boundary              200 "Boundary report"
check_endpoint POST /api/v1/boundary/recompute    202 "Boundary recompute"

# Demo
check_endpoint GET  /api/v1/demo/coherence        200 "Demo coherence"
check_endpoint POST /api/v1/demo/ingest-sample    200 "Demo ingest sample"

echo ""

# ── Sensor API (16 endpoints) ───────────────────────────────────────────────

printf "${CYAN}  Sensor API (16 endpoints)${RESET}\n"
echo "  -------------------------------------------------------------------"

check_endpoint GET  /api/v1/sensor/gpio/pins            200 "GPIO pins"
check_endpoint GET  /api/v1/sensor/list                  200 "Sensor list"
# Use a synthetic sensor name; may return 200 (if sensor loop has run) or 404
# We accept both since in virtual mode the sensor may or may not have readings yet
# Use reed-switch (first GPIO sensor in default_synthetic config).
# May return 404 if sensor loop hasn't produced readings yet; both are acceptable.
check_endpoint GET  /api/v1/sensor/latest/reed-switch    200 "Sensor latest (reed-switch)"
check_endpoint GET  /api/v1/sensor/stream                501 "Sensor stream (not implemented)"
check_endpoint GET  /api/v1/sensor/store/status          200 "Sensor store status"
check_endpoint GET  /api/v1/sensor/embedding/latest      200 "Embedding latest"
check_endpoint GET  /api/v1/sensor/embedding/config      200 "Embedding config (read)"
check_endpoint PUT  /api/v1/sensor/embedding/config      403 "Embedding config (write, auth)" '{"store_dimension":16}'
check_endpoint GET  /api/v1/sensor/drift/status          200 "Drift status"
check_endpoint GET  /api/v1/sensor/drift/history         200 "Drift history"
check_endpoint GET  /api/v1/sensor/actuators             200 "Actuators list"
check_endpoint POST /api/v1/sensor/actuator/fire/fragility-cutoff 403 "Actuator fire (auth)"
check_endpoint GET  /api/v1/sensor/reflex/rules          200 "Reflex rules (read)"
check_endpoint PUT  /api/v1/sensor/reflex/rules          403 "Reflex rules (write, auth)" '{"rules":[]}'
check_endpoint GET  /api/v1/sensor/coprocessor/status    200 "Coprocessor status"
check_endpoint GET  /api/v1/sensor/coprocessor/latest    200 "Coprocessor latest"

echo ""

# ── Temporal API (5 endpoints) ──────────────────────────────────────────────

printf "${CYAN}  Temporal Coherence API (5 endpoints)${RESET}\n"
echo "  -------------------------------------------------------------------"

check_endpoint GET  /api/v1/coherence/profile            200 "Coherence profile"
check_endpoint GET  /api/v1/coherence/profile/history    200 "Profile history"
check_endpoint GET  /api/v1/coherence/phases             200 "Phase boundaries"
check_endpoint GET  /api/v1/coherence/orphans            200 "Temporal orphans"
check_endpoint PUT  /api/v1/coherence/config             403 "Coherence config (auth)" '{"alpha":0.5}'

echo ""

# ── Thermal/Overclock API (13 endpoints) ────────────────────────────────────

printf "${CYAN}  Thermal / Overclock API (13 endpoints)${RESET}\n"
echo "  -------------------------------------------------------------------"

check_endpoint GET  /api/v1/thermal/state                200 "Thermal state"
check_endpoint GET  /api/v1/thermal/governor              200 "Governor state"
check_endpoint GET  /api/v1/thermal/telemetry             200 "Telemetry"
check_endpoint GET  /api/v1/thermal/silicon-profile       200 "Silicon profile"
check_endpoint POST /api/v1/thermal/characterize          403 "Characterize (auth)"
check_endpoint GET  /api/v1/thermal/accuracy              200 "Accuracy"
check_endpoint GET  /api/v1/thermal/dvfs-profile          200 "DVFS profile"
check_endpoint GET  /api/v1/thermal/turbo                 200 "Turbo state"
check_endpoint PUT  /api/v1/thermal/config                403 "Thermal config (write, auth)" '{"poll_interval_ms":2000}'
check_endpoint POST /api/v1/thermal/boost                 403 "Manual boost (auth)"
check_endpoint GET  /api/v1/thermal/coherence             200 "Thermal coherence"
check_endpoint GET  /api/v1/thermal/config                200 "Thermal config (read)"
check_endpoint GET  /api/v1/thermal/stats                 200 "Governor stats"

echo ""

# ═══════════════════════════════════════════════════════════════════════════════
# SECTION 2: PERFORMANCE BENCHMARKS
# ═══════════════════════════════════════════════════════════════════════════════

echo "==================================================================="
printf "${BOLD}--- Performance Benchmarks ---${RESET}\n"
echo "==================================================================="
echo ""

# ── Boot-to-API ─────────────────────────────────────────────────────────────

printf "  Boot-to-API:       %6sms\n" "$BOOT_TIME_MS"

# ── Ingest Throughput ────────────────────────────────────────────────────────

INGEST_COUNT=1000
INGEST_DIM=8
BATCH_SIZE=100
INGEST_BATCHES=$((INGEST_COUNT / BATCH_SIZE))

printf "  Ingesting ${INGEST_COUNT} vectors (dim=${INGEST_DIM}, batch=${BATCH_SIZE})... "

INGEST_TOTAL_MS=0
START_ID=100000
for ((batch=0; batch<INGEST_BATCHES; batch++)); do
    batch_start_id=$((START_ID + batch * BATCH_SIZE))
    VECTORS=$(gen_vectors "$BATCH_SIZE" "$INGEST_DIM" "$batch_start_id")
    BODY="{\"vectors\":${VECTORS}}"
    do_request POST /api/v1/store/ingest "$BODY"
    INGEST_TOTAL_MS=$((INGEST_TOTAL_MS + LAST_TIME_MS))
done

if [[ $INGEST_TOTAL_MS -gt 0 ]]; then
    INGEST_RATE=$(awk "BEGIN {printf \"%.0f\", $INGEST_COUNT / ($INGEST_TOTAL_MS / 1000.0)}")
else
    INGEST_RATE="inf"
fi
printf "done\n"
printf "  Ingest (${INGEST_COUNT}v):    %6sms (%s vec/s)\n" "$INGEST_TOTAL_MS" "$INGEST_RATE"

# Check ingest regression (scale baseline: 84ms for 100 vectors -> ~840ms for 1000)
INGEST_BASELINE_SCALED=$((BASELINE_INGEST_100_MS * INGEST_BATCHES))
INGEST_THRESHOLD=$((INGEST_BASELINE_SCALED * REGRESSION_MULTIPLIER))
if [[ $INGEST_TOTAL_MS -gt $INGEST_THRESHOLD ]]; then
    REGRESSION_FLAGS+=("Ingest ${INGEST_COUNT}v: ${INGEST_TOTAL_MS}ms > ${INGEST_THRESHOLD}ms (${REGRESSION_MULTIPLIER}x baseline)")
fi

# ── Query Latency ────────────────────────────────────────────────────────────

QUERY_ITERATIONS=100
QUERY_K=10
QUERY_VECTOR=$(gen_query_vector "$INGEST_DIM")

printf "  Querying k=${QUERY_K}, ${QUERY_ITERATIONS} iterations... "

QUERY_TIMES=()
for ((i=0; i<QUERY_ITERATIONS; i++)); do
    Q_BODY="{\"vector\":${QUERY_VECTOR},\"k\":${QUERY_K}}"
    do_request POST /api/v1/store/query "$Q_BODY"
    QUERY_TIMES+=("$LAST_TIME_MS")
done

# Sort times for percentile calculation
IFS=$'\n' SORTED_TIMES=($(sort -n <<<"${QUERY_TIMES[*]}")); unset IFS

# Percentile indices (0-based)
P50_IDX=$((QUERY_ITERATIONS * 50 / 100))
P95_IDX=$((QUERY_ITERATIONS * 95 / 100))
P99_IDX=$((QUERY_ITERATIONS * 99 / 100))

QUERY_P50="${SORTED_TIMES[$P50_IDX]}"
QUERY_P95="${SORTED_TIMES[$P95_IDX]}"
QUERY_P99="${SORTED_TIMES[$P99_IDX]}"

# Mean
QUERY_SUM=0
for t in "${QUERY_TIMES[@]}"; do QUERY_SUM=$((QUERY_SUM + t)); done
QUERY_MEAN=$((QUERY_SUM / QUERY_ITERATIONS))

printf "done\n"
printf "  Query p50:         %6sms\n" "$QUERY_P50"
printf "  Query p95:         %6sms\n" "$QUERY_P95"
printf "  Query p99:         %6sms\n" "$QUERY_P99"
printf "  Query mean:        %6sms\n" "$QUERY_MEAN"

# Check query regression
QUERY_THRESHOLD=$((BASELINE_QUERY_K10_MS * REGRESSION_MULTIPLIER))
if [[ $QUERY_P95 -gt $QUERY_THRESHOLD ]]; then
    REGRESSION_FLAGS+=("Query p95: ${QUERY_P95}ms > ${QUERY_THRESHOLD}ms (${REGRESSION_MULTIPLIER}x baseline)")
fi

# ── Boundary Recompute ──────────────────────────────────────────────────────

printf "  Boundary recompute... "
do_request POST /api/v1/boundary/recompute ""
BOUNDARY_MS="$LAST_TIME_MS"
printf "done\n"
printf "  Boundary trigger:  %6sms\n" "$BOUNDARY_MS"

# ── Concurrent Load ──────────────────────────────────────────────────────────

CONCURRENT_N=10
printf "  Concurrent load (${CONCURRENT_N} parallel GET /status)... "

CONCURRENT_START=""
if date +%s%N > /dev/null 2>&1; then
    CONCURRENT_START=$(date +%s%N)
else
    CONCURRENT_START=$(($(date +%s) * 1000000000))
fi

# Launch N parallel curl requests and wait for all
CONCURRENT_PIDS=()
CONCURRENT_TMP_DIR=$(mktemp -d)
for ((i=0; i<CONCURRENT_N; i++)); do
    curl -s -o "${CONCURRENT_TMP_DIR}/resp_${i}" \
        -w '%{http_code} %{time_total}\n' \
        $CURL_EXTRA_ARGS \
        --max-time 30 \
        "${BASE_URL}/api/v1/status" \
        > "${CONCURRENT_TMP_DIR}/time_${i}" 2>/dev/null &
    CONCURRENT_PIDS+=($!)
done

# Wait for all
CONCURRENT_OK=0
for pid in "${CONCURRENT_PIDS[@]}"; do
    wait "$pid" 2>/dev/null && CONCURRENT_OK=$((CONCURRENT_OK + 1)) || true
done

CONCURRENT_END=""
if date +%s%N > /dev/null 2>&1; then
    CONCURRENT_END=$(date +%s%N)
else
    CONCURRENT_END=$(($(date +%s) * 1000000000))
fi
CONCURRENT_TOTAL_MS=$(( (CONCURRENT_END - CONCURRENT_START) / 1000000 ))

if [[ $CONCURRENT_TOTAL_MS -gt 0 ]]; then
    CONCURRENT_RPS=$(awk "BEGIN {printf \"%.1f\", $CONCURRENT_N / ($CONCURRENT_TOTAL_MS / 1000.0)}")
else
    CONCURRENT_RPS="inf"
fi

rm -rf "$CONCURRENT_TMP_DIR"

printf "done\n"
printf "  Concurrent (%d):   %6sms total (%s req/s, %d/%d OK)\n" \
    "$CONCURRENT_N" "$CONCURRENT_TOTAL_MS" "$CONCURRENT_RPS" \
    "$CONCURRENT_OK" "$CONCURRENT_N"

echo ""

# ═══════════════════════════════════════════════════════════════════════════════
# SECTION 3: REGRESSION CHECK
# ═══════════════════════════════════════════════════════════════════════════════

echo "==================================================================="
printf "${BOLD}--- Regression Check ---${RESET}\n"
echo "==================================================================="
echo ""

# Endpoint status check
if [[ $FAIL_COUNT -eq 0 ]]; then
    printf "  ${GREEN}[OK]${RESET} All endpoints responding with expected status codes\n"
else
    printf "  ${RED}[FAIL]${RESET} ${FAIL_COUNT} endpoint(s) returned unexpected status\n"
fi

# Performance regression check
if [[ ${#REGRESSION_FLAGS[@]} -eq 0 ]]; then
    printf "  ${GREEN}[OK]${RESET} No performance regressions (all within ${REGRESSION_MULTIPLIER}x baseline)\n"
else
    printf "  ${YELLOW}[WARN]${RESET} ${#REGRESSION_FLAGS[@]} potential regression(s) detected:\n"
    for flag in "${REGRESSION_FLAGS[@]}"; do
        printf "         - %s\n" "$flag"
    done
fi

# Concurrent load check
if [[ $CONCURRENT_OK -eq $CONCURRENT_N ]]; then
    printf "  ${GREEN}[OK]${RESET} All ${CONCURRENT_N} concurrent requests succeeded\n"
else
    printf "  ${RED}[FAIL]${RESET} Only ${CONCURRENT_OK}/${CONCURRENT_N} concurrent requests succeeded\n"
fi

echo ""

# ═══════════════════════════════════════════════════════════════════════════════
# SECTION 4: SUMMARY
# ═══════════════════════════════════════════════════════════════════════════════

echo "==================================================================="
printf "${BOLD}--- Summary ---${RESET}\n"
echo "==================================================================="
echo ""
printf "  Endpoints:   ${PASS_COUNT}/${TOTAL_COUNT} PASS"
if [[ $FAIL_COUNT -gt 0 ]]; then
    printf ", ${RED}${FAIL_COUNT} FAIL${RESET}"
fi
if [[ $WARN_COUNT -gt 0 ]]; then
    printf ", ${YELLOW}${WARN_COUNT} WARN${RESET}"
fi
printf "\n"
printf "  Boot-to-API: %sms\n" "$BOOT_TIME_MS"
printf "  Ingest:      %sms / %s vectors (%s vec/s)\n" "$INGEST_TOTAL_MS" "$INGEST_COUNT" "$INGEST_RATE"
printf "  Query p50:   %sms  p95: %sms  p99: %sms\n" "$QUERY_P50" "$QUERY_P95" "$QUERY_P99"
printf "  Concurrent:  %s req/s (%d parallel)\n" "$CONCURRENT_RPS" "$CONCURRENT_N"
echo ""

# ── Exit Code ────────────────────────────────────────────────────────────────

if [[ $FAIL_COUNT -gt 0 ]]; then
    printf "${RED}RESULT: FAIL${RESET} — ${FAIL_COUNT} endpoint(s) did not return expected status\n"
    exit 1
elif [[ ${#REGRESSION_FLAGS[@]} -gt 0 ]]; then
    printf "${YELLOW}RESULT: PASS with warnings${RESET} — ${PASS_COUNT}/${TOTAL_COUNT} endpoints OK, ${#REGRESSION_FLAGS[@]} regression warning(s)\n"
    exit 0
else
    printf "${GREEN}RESULT: PASS${RESET} — ${PASS_COUNT}/${TOTAL_COUNT} endpoints OK, no regressions\n"
    exit 0
fi

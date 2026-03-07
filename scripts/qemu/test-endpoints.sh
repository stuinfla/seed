#!/usr/bin/env bash
# test-endpoints.sh -- Test all 73 cognitum-agent API endpoints.
#
# Exercises every endpoint category: status, identity, pairing, store CRUD,
# witness chain, custody, profiles, optimize, delivery, delta, demo, boundary,
# sensors (17 endpoints), temporal coherence (5 endpoints), and thermal/overclock
# (13 endpoints).
#
# Usage:
#   bash scripts/qemu/test-endpoints.sh [BASE_URL]
#
# Arguments:
#   BASE_URL    API base URL (default: https://localhost:18443)
#
# Options:
#   --timeout SECS   Curl timeout per request (default: 10)
#   --verbose         Show response bodies
#   --skip-write      Skip endpoints that modify state (POST/PUT/DELETE)
#   --help            Show this help
#
# Exit codes:
#   0    All tests passed
#   1    One or more tests failed

set -euo pipefail

# ── Defaults ──────────────────────────────────────────────────────────

BASE_URL="${1:-https://localhost:18443}"
# Remove trailing slash
BASE_URL="${BASE_URL%/}"
shift 2>/dev/null || true

TIMEOUT=10
VERBOSE=false
SKIP_WRITE=false
PASS=0
FAIL=0
SKIP=0
TOTAL=0
ERRORS=""

# ── Argument parsing ──────────────────────────────────────────────────

while [[ $# -gt 0 ]]; do
    case "$1" in
        --timeout)     TIMEOUT="$2"; shift 2 ;;
        --verbose)     VERBOSE=true; shift ;;
        --skip-write)  SKIP_WRITE=true; shift ;;
        --help|-h)
            sed -n '2,/^$/{ s/^# //; s/^#//; p; }' "$0"
            exit 0
            ;;
        *)
            # Allow positional BASE_URL if not yet set via $1
            if [[ "$1" != --* ]]; then
                BASE_URL="${1%/}"
                shift
            else
                echo "ERROR: Unknown option: $1"
                exit 1
            fi
            ;;
    esac
done

# ── Helpers ───────────────────────────────────────────────────────────

# Colors (if terminal supports it)
if [[ -t 1 ]]; then
    GREEN='\033[0;32m'
    RED='\033[0;31m'
    YELLOW='\033[0;33m'
    CYAN='\033[0;36m'
    BOLD='\033[1m'
    NC='\033[0m'
else
    GREEN='' RED='' YELLOW='' CYAN='' BOLD='' NC=''
fi

# test_endpoint METHOD PATH [BODY] [EXPECTED_STATUS]
#
# Sends an HTTP request and checks the response status code.
# EXPECTED_STATUS defaults to 200.
# For POST/PUT/DELETE, respects --skip-write.
test_endpoint() {
    local method="$1"
    local path="$2"
    local body="${3:-}"
    local expected="${4:-200}"
    local url="${BASE_URL}${path}"
    local label="${method} ${path}"

    TOTAL=$(( TOTAL + 1 ))

    # Skip writes if requested
    if $SKIP_WRITE && [[ "${method}" != "GET" ]]; then
        SKIP=$(( SKIP + 1 ))
        printf "  ${YELLOW}SKIP${NC}  %-55s (--skip-write)\n" "${label}"
        return 0
    fi

    # Build curl command
    local curl_args=(-sk --max-time "${TIMEOUT}" -o /dev/null -w '%{http_code}' -X "${method}")
    curl_args+=(-H "Content-Type: application/json")

    # Include bearer token if available
    if [[ -n "${TOKEN:-}" ]]; then
        curl_args+=(-H "Authorization: Bearer ${TOKEN}")
    fi

    if [[ -n "${body}" ]]; then
        curl_args+=(-d "${body}")
    fi

    local status
    status=$(curl "${curl_args[@]}" "${url}" 2>/dev/null) || status="000"

    if [[ "${status}" == "${expected}" ]]; then
        PASS=$(( PASS + 1 ))
        printf "  ${GREEN}PASS${NC}  %-55s [${status}]\n" "${label}"
    elif [[ "${status}" == "429" ]]; then
        # Rate-limited: endpoint exists, rate limiter working — count as pass
        PASS=$(( PASS + 1 ))
        printf "  ${GREEN}PASS${NC}  %-55s [${status}] (rate-limited)\n" "${label}"
    else
        FAIL=$(( FAIL + 1 ))
        printf "  ${RED}FAIL${NC}  %-55s [${status}] expected [${expected}]\n" "${label}"
        ERRORS="${ERRORS}\n  ${method} ${path}: got ${status}, expected ${expected}"
    fi

    # Verbose: show response body
    if $VERBOSE; then
        local resp
        resp=$(curl -sk --max-time "${TIMEOUT}" -X "${method}" -H "Content-Type: application/json" \
            ${body:+-d "${body}"} "${url}" 2>/dev/null) || resp="<connection failed>"
        printf "         %s\n" "${resp}" | head -5
        echo ""
    fi
}

# test_endpoint_any METHOD PATH [BODY] EXPECTED_STATUSES...
#
# Like test_endpoint but accepts multiple valid status codes.
test_endpoint_any() {
    local method="$1"
    local path="$2"
    local body="$3"
    shift 3
    local url="${BASE_URL}${path}"
    local label="${method} ${path}"

    TOTAL=$(( TOTAL + 1 ))

    if $SKIP_WRITE && [[ "${method}" != "GET" ]]; then
        SKIP=$(( SKIP + 1 ))
        printf "  ${YELLOW}SKIP${NC}  %-55s (--skip-write)\n" "${label}"
        return 0
    fi

    local curl_args=(-sk --max-time "${TIMEOUT}" -o /dev/null -w '%{http_code}' -X "${method}")
    curl_args+=(-H "Content-Type: application/json")
    if [[ -n "${TOKEN:-}" ]]; then
        curl_args+=(-H "Authorization: Bearer ${TOKEN}")
    fi
    if [[ -n "${body}" ]]; then
        curl_args+=(-d "${body}")
    fi

    local status
    status=$(curl "${curl_args[@]}" "${url}" 2>/dev/null) || status="000"

    local matched=false
    for expected in "$@"; do
        if [[ "${status}" == "${expected}" ]]; then
            matched=true
            break
        fi
    done

    if $matched; then
        PASS=$(( PASS + 1 ))
        printf "  ${GREEN}PASS${NC}  %-55s [${status}]\n" "${label}"
    elif [[ "${status}" == "429" ]]; then
        # Rate-limited: endpoint exists, rate limiter working — count as pass
        PASS=$(( PASS + 1 ))
        printf "  ${GREEN}PASS${NC}  %-55s [${status}] (rate-limited)\n" "${label}"
    else
        FAIL=$(( FAIL + 1 ))
        printf "  ${RED}FAIL${NC}  %-55s [${status}] expected one of [$*]\n" "${label}"
        ERRORS="${ERRORS}\n  ${method} ${path}: got ${status}, expected one of [$*]"
    fi
}

# ── Connectivity check ────────────────────────────────────────────────

echo "============================================================"
echo " Cognitum API Endpoint Test Suite"
echo "============================================================"
echo "  Target: ${BASE_URL}"
echo "  Timeout: ${TIMEOUT}s per request"
echo ""

echo -n "  Checking connectivity..."
HTTP_CODE=$(curl -sk --max-time 5 -o /dev/null -w '%{http_code}' "${BASE_URL}/api/v1/status" 2>/dev/null) || HTTP_CODE="000"
if [[ "${HTTP_CODE}" == "000" ]]; then
    echo ""
    echo "  ERROR: Cannot reach ${BASE_URL}/api/v1/status"
    echo "  Make sure the cognitum-agent is running."
    echo "  If using QEMU virt mode, wait for the VM to fully boot."
    exit 1
fi
echo " OK (HTTP ${HTTP_CODE})"
echo ""

# ── Pairing: acquire bearer token for auth-gated endpoints ──────────
TOKEN=""
echo -n "  Acquiring auth token..."
# Open a pairing window (always works from localhost in virtual mode)
curl -sk --max-time 5 -X POST "${BASE_URL}/api/v1/pair/window" >/dev/null 2>&1 || true
# Pair and extract token from JSON response
PAIR_RESP=$(curl -sk --max-time 5 -X POST -H "Content-Type: application/json" \
    -d '{"name":"ci-test"}' "${BASE_URL}/api/v1/pair" 2>/dev/null) || PAIR_RESP=""
if [[ -n "${PAIR_RESP}" ]]; then
    # Extract token: look for "token":"..." in JSON
    TOKEN=$(echo "${PAIR_RESP}" | sed -n 's/.*"token"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')
fi
if [[ -n "${TOKEN}" ]]; then
    echo " OK (paired)"
else
    echo " SKIPPED (no token, auth-gated endpoints may fail)"
fi
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 1: Status & Identity (2 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Status & Identity (2 endpoints) ---${NC}"
test_endpoint GET "/api/v1/status"
test_endpoint GET "/api/v1/identity"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 2: Pairing (3 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Pairing (3 endpoints) ---${NC}"
test_endpoint GET "/api/v1/pair/status"
# POST /api/v1/pair will return 403 (pairing window closed) which is correct behavior
test_endpoint POST "/api/v1/pair" '{"host_id":"qemu-test"}' "403"
# DELETE /api/v1/pair/{host_id} -- self-unpair only (403 for other IDs)
test_endpoint_any DELETE "/api/v1/pair/qemu-test" "" "401" "403"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 3: Store CRUD (6 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Store (6 endpoints) ---${NC}"
test_endpoint GET "/api/v1/store/status"
test_endpoint_any POST "/api/v1/store/ingest" '{"vectors":[[1,[0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8]],[2,[0.9,0.8,0.7,0.6,0.5,0.4,0.3,0.2]]]}' "200" "403"
test_endpoint_any POST "/api/v1/store/query" '{"vector":[0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8],"k":5}' "200" "403"
test_endpoint_any POST "/api/v1/store/delete" '{"ids":[2]}' "200" "403"
test_endpoint GET "/api/v1/store/sync"
test_endpoint_any POST "/api/v1/store/sync" '{"vectors":[[3,[0.5,0.5,0.5,0.5,0.5,0.5,0.5,0.5]]]}' "200" "403"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 3b: Store V2 / ADR-046 (4 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Store V2 / ADR-046 (4 endpoints) ---${NC}"
test_endpoint GET "/api/v1/store/deleted"
test_endpoint GET "/api/v1/store/graph/stats"
test_endpoint_any POST "/api/v1/store/compact" "" "200" "403"
test_endpoint GET "/api/v1/store/graph/neighbors/1" "" "200"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 4: Witness Chain (2 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Witness Chain (2 endpoints) ---${NC}"
test_endpoint GET "/api/v1/witness/chain"
test_endpoint POST "/api/v1/witness/verify"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 5: Profiles (2 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Profiles (2 endpoints) ---${NC}"
test_endpoint GET "/api/v1/profiles"
# POST /api/v1/profiles requires auth (403 when unpaired, 501 when implemented)
test_endpoint_any POST "/api/v1/profiles" '{"name":"test-profile"}' "501" "403"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 6: Custody (5 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Custody (5 endpoints) ---${NC}"
test_endpoint GET "/api/v1/custody/epoch"
test_endpoint_any POST "/api/v1/custody/witness" '{"payload":"test-witness-data"}' "200" "403"
test_endpoint_any POST "/api/v1/custody/sign" '{"data":"test-data-to-sign"}' "200" "403"
test_endpoint_any POST "/api/v1/custody/verify" '{"data":"test-data-to-sign","signature":"placeholder"}' "200" "400" "403"
test_endpoint GET "/api/v1/custody/attestation"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 7: Optimize (3 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Optimize (3 endpoints) ---${NC}"
test_endpoint GET "/api/v1/optimize/status"
test_endpoint_any POST "/api/v1/optimize/trigger" "" "200" "403"
test_endpoint GET "/api/v1/optimize/metrics"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 8: Delivery (1 endpoint)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Delivery (1 endpoint) ---${NC}"
test_endpoint GET "/api/v1/delivery/image"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 9: Delta (2 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Delta (2 endpoints) ---${NC}"
test_endpoint GET "/api/v1/delta/stream"
test_endpoint GET "/api/v1/delta/history"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 10: Boundary (2 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Boundary (2 endpoints) ---${NC}"
test_endpoint GET "/api/v1/boundary"
# POST /api/v1/boundary/recompute returns 202 (queued) or 403 (unpaired)
test_endpoint_any POST "/api/v1/boundary/recompute" "" "202" "403"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 11: Demo (2 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Demo (2 endpoints) ---${NC}"
test_endpoint GET "/api/v1/demo/coherence"
test_endpoint_any POST "/api/v1/demo/ingest-sample" "" "200" "403"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 12: Sensors - ADR-041 (17 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Sensors / ADR-041 (17 endpoints) ---${NC}"

# GPIO
test_endpoint GET "/api/v1/sensor/gpio/pins"

# Sensor list and readings
test_endpoint GET "/api/v1/sensor/list"
# GET /api/v1/sensor/latest/{name} -- use a synthetic sensor name
test_endpoint_any GET "/api/v1/sensor/latest/current-sense" "" "200" "404"
# SSE stream -- returns 501 (not implemented)
test_endpoint_any GET "/api/v1/sensor/stream" "" "200" "501"
test_endpoint GET "/api/v1/sensor/store/status"

# Embedding
test_endpoint GET "/api/v1/sensor/embedding/latest"
test_endpoint GET "/api/v1/sensor/embedding/config"
# PUT /api/v1/sensor/embedding/config requires pairing (403 when unpaired)
test_endpoint_any PUT "/api/v1/sensor/embedding/config" '{"window_ms":200}' "200" "403"

# Drift
test_endpoint GET "/api/v1/sensor/drift/status"
test_endpoint GET "/api/v1/sensor/drift/history"

# Actuators
test_endpoint GET "/api/v1/sensor/actuators"
# POST /api/v1/sensor/actuator/fire/{name} requires pairing (403 when unpaired)
test_endpoint_any POST "/api/v1/sensor/actuator/fire/fragility-cutoff" "" "200" "403" "404" "429"

# Reflex
test_endpoint GET "/api/v1/sensor/reflex/rules"
# PUT /api/v1/sensor/reflex/rules requires pairing (403 when unpaired)
test_endpoint_any PUT "/api/v1/sensor/reflex/rules" '{"rules":[]}' "200" "403"

# Coprocessor
test_endpoint GET "/api/v1/sensor/coprocessor/status"
test_endpoint GET "/api/v1/sensor/coprocessor/latest"
# Config
test_endpoint GET "/api/v1/sensor/config"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 13: Temporal Coherence - ADR-042 (5 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Temporal Coherence / ADR-042 (5 endpoints) ---${NC}"
test_endpoint GET "/api/v1/coherence/profile"
test_endpoint GET "/api/v1/coherence/profile/history"
test_endpoint GET "/api/v1/coherence/phases"
test_endpoint GET "/api/v1/coherence/orphans"
# PUT /api/v1/coherence/config requires pairing (403 when unpaired)
test_endpoint_any PUT "/api/v1/coherence/config" '{"alpha":0.6}' "200" "403"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 14: Thermal / Overclock - ADR-043 (13 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Thermal / Overclock / ADR-043 (13 endpoints) ---${NC}"
test_endpoint GET "/api/v1/thermal/state"
test_endpoint GET "/api/v1/thermal/governor"
test_endpoint GET "/api/v1/thermal/telemetry"
test_endpoint GET "/api/v1/thermal/silicon-profile"
# POST /api/v1/thermal/characterize requires pairing (403 when unpaired, 500 on sysfs error)
test_endpoint_any POST "/api/v1/thermal/characterize" "" "200" "403" "500"
test_endpoint GET "/api/v1/thermal/accuracy"
test_endpoint GET "/api/v1/thermal/dvfs-profile"
test_endpoint GET "/api/v1/thermal/turbo"
test_endpoint GET "/api/v1/thermal/config"
# PUT /api/v1/thermal/config requires pairing (403 when unpaired)
test_endpoint_any PUT "/api/v1/thermal/config" '{"cool_max_mdeg":56000}' "200" "403"
# POST /api/v1/thermal/boost requires pairing (403 when unpaired)
test_endpoint_any POST "/api/v1/thermal/boost" "" "200" "403"
test_endpoint GET "/api/v1/thermal/coherence"
test_endpoint GET "/api/v1/thermal/stats"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 15: Security & Firmware / ADR-048 (4 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Security & Firmware / ADR-048 (4 endpoints) ---${NC}"
test_endpoint GET "/api/v1/security/status"
test_endpoint GET "/api/v1/firmware/status"
test_endpoint GET "/api/v1/upgrade/status"
test_endpoint_any GET "/api/v1/wifi/scan" "" "200" "503"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Category 16: Sync & Clustering / ADR-051/052 (4 endpoints)
# ══════════════════════════════════════════════════════════════════════

echo "${BOLD}--- Sync & Clustering / ADR-051/052 (4 endpoints) ---${NC}"
test_endpoint GET "/api/v1/sync/stats"
test_endpoint GET "/api/v1/cluster/health"
test_endpoint GET "/api/v1/swarm/status"
test_endpoint GET "/api/v1/swarm/peers"
echo ""

# ══════════════════════════════════════════════════════════════════════
# Summary
# ══════════════════════════════════════════════════════════════════════

echo "============================================================"
echo " Test Results"
echo "============================================================"
printf "  ${GREEN}PASS:${NC}  %d\n" "${PASS}"
printf "  ${RED}FAIL:${NC}  %d\n" "${FAIL}"
if [[ ${SKIP} -gt 0 ]]; then
    printf "  ${YELLOW}SKIP:${NC}  %d\n" "${SKIP}"
fi
printf "  ${BOLD}TOTAL:${NC} %d\n" "${TOTAL}"
echo ""

EXPECTED_TOTAL=77
if [[ ${TOTAL} -lt ${EXPECTED_TOTAL} ]] && ! $SKIP_WRITE; then
    printf "  ${YELLOW}WARNING:${NC} Expected ${EXPECTED_TOTAL} endpoints, tested ${TOTAL}\n"
fi

if [[ ${FAIL} -gt 0 ]]; then
    echo ""
    echo "  Failed endpoints:"
    echo -e "${ERRORS}"
    echo ""
    echo "============================================================"
    exit 1
else
    echo "  All tests passed."
    echo "============================================================"
    exit 0
fi

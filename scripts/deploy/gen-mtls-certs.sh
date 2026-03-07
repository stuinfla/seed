#!/usr/bin/env bash
# gen-mtls-certs.sh — Generate a CA + client certificate pair for Cognitum mTLS.
#
# Usage:
#   ./gen-mtls-certs.sh [OPTIONS]
#
# Options:
#   --output-dir DIR      Directory for output files (default: current directory)
#   --client-name NAME    CN for the client certificate (default: cognitum-host)
#   --force               Overwrite existing certificate files
#   --help, -h            Show this help message
#
# Output files:
#   client-ca.pem         CA certificate (copy to Pi as the mTLS trust anchor)
#   client-ca-key.pem     CA private key  (keep offline — used to sign client certs)
#   client.pem            Client certificate (use with curl --cert)
#   client-key.pem        Client private key  (use with curl --key)
#
# Certificate lifetimes:
#   CA:     10 years (3650 days)
#   Client:  1 year  (365 days)
#
# Deploy to Pi:
#   scp client-ca.pem genesis@cognitum.local:/var/lib/cognitum/tls/client-ca.pem
#   # The agent auto-detects client-ca.pem at the well-known path and enables mTLS.
#
# Test with curl:
#   curl -sk --cert client.pem --key client-key.pem \
#        https://169.254.42.1:8443/api/v1/security/status | jq .mtls_enabled
#
# This script is idempotent: it will refuse to overwrite existing files unless
# --force is passed.

set -euo pipefail

# ── Defaults ──────────────────────────────────────────────────────────

OUTPUT_DIR="."
CLIENT_NAME="cognitum-host"
CA_CN="Cognitum mTLS CA"
CA_DAYS=3650
CLIENT_DAYS=365
FORCE=0

# ── Parse arguments ───────────────────────────────────────────────────

while [[ $# -gt 0 ]]; do
    case "$1" in
        --output-dir)
            OUTPUT_DIR="$2"
            shift 2
            ;;
        --client-name)
            CLIENT_NAME="$2"
            shift 2
            ;;
        --force)
            FORCE=1
            shift
            ;;
        --help|-h)
            # Print the header comment block as help text
            sed -n '2,/^set -/{ /^set -/d; s/^# \?//; p }' "$0"
            exit 0
            ;;
        *)
            echo "ERROR: Unknown option: $1" >&2
            echo "Run '$0 --help' for usage." >&2
            exit 1
            ;;
    esac
done

# ── Validate CN length ────────────────────────────────────────────────

if [[ ${#CLIENT_NAME} -gt 64 ]]; then
    echo "ERROR: --client-name must be 64 characters or fewer (X.509 CN limit)." >&2
    echo "       Got ${#CLIENT_NAME} characters: $CLIENT_NAME" >&2
    exit 1
fi

# ── Check for openssl ─────────────────────────────────────────────────

if ! command -v openssl &>/dev/null; then
    echo "ERROR: openssl not found. Install it and try again." >&2
    exit 1
fi

# ── Output paths ──────────────────────────────────────────────────────

CA_CERT="$OUTPUT_DIR/client-ca.pem"
CA_KEY="$OUTPUT_DIR/client-ca-key.pem"
CLIENT_CERT="$OUTPUT_DIR/client.pem"
CLIENT_KEY="$OUTPUT_DIR/client-key.pem"
CLIENT_CSR="$OUTPUT_DIR/client.csr"

# ── Idempotency check ─────────────────────────────────────────────────

for f in "$CA_CERT" "$CA_KEY" "$CLIENT_CERT" "$CLIENT_KEY"; do
    if [[ -f "$f" && "$FORCE" -eq 0 ]]; then
        echo "ERROR: File already exists: $f" >&2
        echo "       Use --force to overwrite existing certificates." >&2
        exit 1
    fi
done

# ── Create output directory ───────────────────────────────────────────

mkdir -p "$OUTPUT_DIR"

echo "=== Cognitum mTLS Certificate Generator ==="
echo "  CA CN:       $CA_CN"
echo "  Client CN:   $CLIENT_NAME"
echo "  CA validity: $CA_DAYS days (10 years)"
echo "  Client validity: $CLIENT_DAYS days (1 year)"
echo "  Output dir:  $OUTPUT_DIR/"
echo

# ── Step 1: Generate CA key (RSA-2048) + self-signed CA cert ─────────

echo "[1/4] Generating CA private key (RSA-2048)..."
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 \
    -out "$CA_KEY" 2>/dev/null
chmod 0400 "$CA_KEY"
echo "      $CA_KEY (permissions: 0400)"

echo "[2/4] Generating self-signed CA certificate ($CA_DAYS days)..."
openssl req -new -x509 \
    -key "$CA_KEY" \
    -out "$CA_CERT" \
    -days "$CA_DAYS" \
    -subj "/CN=$CA_CN/O=Cognitum" \
    -addext "basicConstraints=critical,CA:TRUE,pathlen:0" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" \
    2>/dev/null
echo "      $CA_CERT"

# ── Step 2: Generate client key (RSA-2048) ────────────────────────────

echo "[3/4] Generating client private key (RSA-2048) + CSR..."
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 \
    -out "$CLIENT_KEY" 2>/dev/null
chmod 0400 "$CLIENT_KEY"
echo "      $CLIENT_KEY (permissions: 0400)"

# ── Step 3: Generate CSR ──────────────────────────────────────────────

openssl req -new \
    -key "$CLIENT_KEY" \
    -out "$CLIENT_CSR" \
    -subj "/CN=$CLIENT_NAME/O=Cognitum Client" \
    2>/dev/null

# ── Step 4: Sign client cert with CA ──────────────────────────────────

echo "[4/4] Signing client certificate with CA ($CLIENT_DAYS days)..."

# Write extensions to a temp file (avoids relying on -addext for x509 -req)
EXT_FILE=$(mktemp)
trap 'rm -f "$EXT_FILE" "$CLIENT_CSR" "$OUTPUT_DIR/client-ca.srl"' EXIT

cat > "$EXT_FILE" <<'EOF'
basicConstraints = CA:FALSE
keyUsage = critical, digitalSignature, keyEncipherment
extendedKeyUsage = clientAuth
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid,issuer
EOF

openssl x509 -req \
    -in "$CLIENT_CSR" \
    -CA "$CA_CERT" \
    -CAkey "$CA_KEY" \
    -CAcreateserial \
    -out "$CLIENT_CERT" \
    -days "$CLIENT_DAYS" \
    -extfile "$EXT_FILE" \
    2>/dev/null
echo "      $CLIENT_CERT"

# ── Summary ───────────────────────────────────────────────────────────

echo
echo "=== Done ==="
echo
echo "Files generated:"
printf "  %-30s  CA certificate — copy to Pi\n" "$CA_CERT"
printf "  %-30s  CA private key — keep offline!\n" "$CA_KEY"
printf "  %-30s  Client certificate\n" "$CLIENT_CERT"
printf "  %-30s  Client private key\n" "$CLIENT_KEY"
echo
echo "Deploy CA cert to Pi (enables mTLS auto-detection):"
echo "  scp $CA_CERT genesis@cognitum.local:/var/lib/cognitum/tls/client-ca.pem"
echo "  # The agent auto-detects client-ca.pem and enables mTLS in optional mode."
echo "  # For required mode: restart agent with --mtls-required flag."
echo
echo "Verify mTLS is active:"
echo "  curl -sk https://169.254.42.1:8443/api/v1/security/status | jq .mtls_enabled"
echo
echo "Test mTLS authentication:"
echo "  curl -sk --cert $CLIENT_CERT --key $CLIENT_KEY \\"
echo "       https://169.254.42.1:8443/api/v1/status"
echo
echo "Issue additional client certs (reuses existing CA):"
echo "  $0 --output-dir $OUTPUT_DIR --client-name another-host --force"
echo "  # Note: --force is required when CA files already exist."
echo
echo "CA expires: $(openssl x509 -in "$CA_CERT" -noout -enddate 2>/dev/null | cut -d= -f2)"
echo "Client expires: $(openssl x509 -in "$CLIENT_CERT" -noout -enddate 2>/dev/null | cut -d= -f2)"

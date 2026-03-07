#!/usr/bin/env bash
# generate-client-cert.sh — Generate a CA and client certificate for mTLS.
#
# Outputs:
#   ca.pem           — CA certificate (install on the Pi as --mtls-ca)
#   ca-key.pem       — CA private key (keep safe, used to issue client certs)
#   client.pem       — Client certificate (use with curl --cert)
#   client-key.pem   — Client private key (use with curl --key)
#
# Usage:
#   ./generate-client-cert.sh [OPTIONS]
#
# Options:
#   --cn NAME        Common Name for client cert (default: cognitum-host)
#   --days N         Validity in days (default: 365)
#   --out DIR        Output directory (default: current directory)
#   --ca-cn NAME     Common Name for CA cert (default: Cognitum CA)
#   --help           Show this help

set -euo pipefail

# Defaults
CLIENT_CN="cognitum-host"
CA_CN="Cognitum CA"
DAYS=365
OUT_DIR="."

# Parse args
while [[ $# -gt 0 ]]; do
    case "$1" in
        --cn)     CLIENT_CN="$2"; shift 2 ;;
        --ca-cn)  CA_CN="$2"; shift 2 ;;
        --days)   DAYS="$2"; shift 2 ;;
        --out)    OUT_DIR="$2"; shift 2 ;;
        --help|-h)
            sed -n '2,/^$/p' "$0" | sed 's/^# \?//'
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
    esac
done

mkdir -p "$OUT_DIR"

echo "=== Generating Cognitum mTLS certificates ==="
echo "  CA CN:     $CA_CN"
echo "  Client CN: $CLIENT_CN"
echo "  Validity:  $DAYS days"
echo "  Output:    $OUT_DIR/"
echo

# ── Step 1: Generate CA key + self-signed CA cert ─────────────────────

CA_KEY="$OUT_DIR/ca-key.pem"
CA_CERT="$OUT_DIR/ca.pem"

if [[ -f "$CA_CERT" && -f "$CA_KEY" ]]; then
    echo "[1/4] CA already exists, reusing: $CA_CERT"
else
    echo "[1/4] Generating CA keypair..."
    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 \
        -out "$CA_KEY" 2>/dev/null

    openssl req -new -x509 -key "$CA_KEY" \
        -out "$CA_CERT" \
        -days "$DAYS" \
        -subj "/CN=$CA_CN/O=Cognitum" \
        -addext "basicConstraints=critical,CA:TRUE,pathlen:0" \
        -addext "keyUsage=critical,keyCertSign,cRLSign" 2>/dev/null

    echo "  Created: $CA_CERT (CA certificate)"
    echo "  Created: $CA_KEY (CA private key — keep safe!)"
fi

# ── Step 2: Generate client key ───────────────────────────────────────

CLIENT_KEY="$OUT_DIR/client-key.pem"
CLIENT_CSR="$OUT_DIR/client.csr"
CLIENT_CERT="$OUT_DIR/client.pem"

echo "[2/4] Generating client keypair..."
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 \
    -out "$CLIENT_KEY" 2>/dev/null
echo "  Created: $CLIENT_KEY"

# ── Step 3: Generate CSR ──────────────────────────────────────────────

echo "[3/4] Generating certificate signing request..."
openssl req -new -key "$CLIENT_KEY" \
    -out "$CLIENT_CSR" \
    -subj "/CN=$CLIENT_CN/O=Cognitum Client" 2>/dev/null

# ── Step 4: Sign client cert with CA ──────────────────────────────────

echo "[4/4] Signing client certificate with CA..."

# Create extensions file for client cert
EXT_FILE=$(mktemp)
cat > "$EXT_FILE" <<EOF
basicConstraints = CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = clientAuth
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid,issuer
EOF

openssl x509 -req -in "$CLIENT_CSR" \
    -CA "$CA_CERT" -CAkey "$CA_KEY" \
    -CAcreateserial \
    -out "$CLIENT_CERT" \
    -days "$DAYS" \
    -extfile "$EXT_FILE" 2>/dev/null

rm -f "$CLIENT_CSR" "$EXT_FILE" "$OUT_DIR/ca.srl"
echo "  Created: $CLIENT_CERT"

# ── Summary ───────────────────────────────────────────────────────────

echo
echo "=== Done ==="
echo
echo "Files created:"
echo "  $CA_CERT         — CA certificate (copy to Pi)"
echo "  $CA_KEY      — CA private key (keep offline!)"
echo "  $CLIENT_CERT     — Client certificate"
echo "  $CLIENT_KEY  — Client private key"
echo
echo "On the Pi, start cognitum-agent with mTLS:"
echo "  cognitum-agent --mtls-ca /var/lib/cognitum/tls/ca.pem"
echo
echo "Copy CA cert to Pi:"
echo "  scp $CA_CERT genesis@cognitum.local:/var/lib/cognitum/tls/ca.pem"
echo
echo "Test with curl:"
echo "  curl -sk --cert $CLIENT_CERT --key $CLIENT_KEY https://cognitum.local:8443/api/v1/status"
echo
echo "Issue additional client certs (same CA):"
echo "  $0 --cn another-host --ca-cn \"$CA_CN\" --out $OUT_DIR"
echo "  (Will reuse existing CA)"

#!/usr/bin/env bash
# setup-verity.sh — Generate dm-verity hash tree for a squashfs slot image.
#
# ADR-045: Cognitum Sealed Appliance — dm-verity integrity verification.
#
# Usage:
#   sudo bash setup-verity.sh <squashfs-image> [hash-device] [boot-cfg-path] [slot]
#
# Arguments:
#   squashfs-image  Path to the squashfs image file or block device
#   hash-device     Path for the dm-verity hash device (default: <image>.verity)
#   boot-cfg-path   Path to cognitum-boot.cfg (default: /boot/firmware/cognitum-boot.cfg)
#   slot            Slot being set up: "a" or "b" (default: "b" = inactive)
#
# The script:
#   1. Verifies the input is a squashfs image (magic: 'hsqs')
#   2. Runs veritysetup format to create the Merkle hash tree
#   3. Extracts the root hash
#   4. Updates the boot config with the verity root hash for the slot
#
# Requires: cryptsetup (provides veritysetup), jq
#
# Exit codes:
#   0 — success
#   1 — missing dependencies or arguments
#   2 — invalid input (not squashfs, not a file)
#   3 — veritysetup failed
#   4 — boot config update failed

set -euo pipefail

# ── Arguments ──────────────────────────────────────────────────────────

IMAGE="${1:-}"
HASH_DEVICE="${2:-}"
BOOT_CFG="${3:-/boot/firmware/cognitum-boot.cfg}"
SLOT="${4:-b}"

if [ -z "$IMAGE" ]; then
    echo "Usage: setup-verity.sh <squashfs-image> [hash-device] [boot-cfg-path] [slot]"
    exit 1
fi

if [ -z "$HASH_DEVICE" ]; then
    HASH_DEVICE="${IMAGE}.verity"
fi

# ── Dependency check ───────────────────────────────────────────────────

if ! command -v veritysetup &>/dev/null; then
    echo "ERROR: veritysetup not found. Install cryptsetup:"
    echo "  apt-get install -y cryptsetup-bin"
    exit 1
fi

# ── Validate input ─────────────────────────────────────────────────────

if [ ! -e "$IMAGE" ]; then
    echo "ERROR: Image not found: $IMAGE"
    exit 2
fi

# Check squashfs magic (first 4 bytes = 'hsqs')
if [ -f "$IMAGE" ]; then
    MAGIC=$(head -c4 "$IMAGE" | od -An -tx1 | tr -d ' ')
    if [ "$MAGIC" != "68737173" ]; then
        echo "WARNING: $IMAGE does not have squashfs magic (expected hsqs, got $MAGIC)"
        echo "         Proceeding anyway (may be a block device)..."
    fi
fi

# Validate slot
if [ "$SLOT" != "a" ] && [ "$SLOT" != "b" ]; then
    echo "ERROR: slot must be 'a' or 'b', got: $SLOT"
    exit 2
fi

# ── Generate dm-verity hash tree ───────────────────────────────────────

echo "[verity] Generating dm-verity hash tree for $IMAGE..."
echo "[verity]   Hash device: $HASH_DEVICE"
echo "[verity]   Slot: $SLOT"

VERITY_OUTPUT=$(veritysetup format "$IMAGE" "$HASH_DEVICE" 2>&1)

if [ $? -ne 0 ]; then
    echo "ERROR: veritysetup format failed:"
    echo "$VERITY_OUTPUT"
    exit 3
fi

# Extract root hash from output
ROOT_HASH=$(echo "$VERITY_OUTPUT" | grep "Root hash:" | awk '{print $3}')

if [ -z "$ROOT_HASH" ]; then
    echo "ERROR: Could not parse root hash from veritysetup output:"
    echo "$VERITY_OUTPUT"
    exit 3
fi

echo "[verity] Root hash: $ROOT_HASH"

# Extract other parameters for verification
HASH_TYPE=$(echo "$VERITY_OUTPUT" | grep "Hash type:" | awk '{print $3}')
DATA_BLOCKS=$(echo "$VERITY_OUTPUT" | grep "Data blocks:" | awk '{print $3}')
DATA_BLOCK_SIZE=$(echo "$VERITY_OUTPUT" | grep "Data block size:" | awk '{print $4}')
HASH_BLOCK_SIZE=$(echo "$VERITY_OUTPUT" | grep "Hash block size:" | awk '{print $4}')
SALT=$(echo "$VERITY_OUTPUT" | grep "Salt:" | awk '{print $2}')

echo "[verity] Hash type: ${HASH_TYPE:-1}"
echo "[verity] Data blocks: ${DATA_BLOCKS:-unknown}"
echo "[verity] Salt: ${SALT:-none}"

# ── Update boot config ────────────────────────────────────────────────

if [ -f "$BOOT_CFG" ]; then
    # Try JSON format first
    if python3 -c "import json; json.load(open('$BOOT_CFG'))" 2>/dev/null || \
       jq . "$BOOT_CFG" >/dev/null 2>&1; then
        # JSON format — use jq if available, else python3
        if command -v jq &>/dev/null; then
            VERITY_KEY="slot_${SLOT}_verity_root"
            jq --arg root "$ROOT_HASH" ".${VERITY_KEY} = \$root" "$BOOT_CFG" > "${BOOT_CFG}.tmp" && \
                mv "${BOOT_CFG}.tmp" "$BOOT_CFG"
            echo "[verity] Updated $BOOT_CFG (JSON): ${VERITY_KEY}=$ROOT_HASH"
        else
            echo "[verity] WARNING: jq not available, cannot update JSON boot config"
            echo "[verity] Manually set slot_${SLOT}_verity_root=$ROOT_HASH in $BOOT_CFG"
            exit 4
        fi
    else
        # Legacy INI format — append or update
        VERITY_KEY="verity_root_${SLOT}"
        if grep -q "^${VERITY_KEY}=" "$BOOT_CFG" 2>/dev/null; then
            sed -i "s|^${VERITY_KEY}=.*|${VERITY_KEY}=${ROOT_HASH}|" "$BOOT_CFG"
        else
            echo "${VERITY_KEY}=${ROOT_HASH}" >> "$BOOT_CFG"
        fi
        echo "[verity] Updated $BOOT_CFG (INI): ${VERITY_KEY}=$ROOT_HASH"
    fi
else
    echo "[verity] Boot config not found at $BOOT_CFG — creating new JSON config"
    cat > "$BOOT_CFG" <<EOF
{
  "active_slot": "a",
  "slot_a_hash": "",
  "slot_b_hash": "",
  "slot_a_verity_root": "",
  "slot_b_verity_root": "",
  "rollback_pending": false,
  "boot_count": 0,
  "max_boot_attempts": 3,
  "last_good_slot": "a",
  "firmware_version": ""
}
EOF
    if command -v jq &>/dev/null; then
        VERITY_KEY="slot_${SLOT}_verity_root"
        jq --arg root "$ROOT_HASH" ".${VERITY_KEY} = \$root" "$BOOT_CFG" > "${BOOT_CFG}.tmp" && \
            mv "${BOOT_CFG}.tmp" "$BOOT_CFG"
    fi
    echo "[verity] Created $BOOT_CFG with verity root for slot $SLOT"
fi

# ── Summary ────────────────────────────────────────────────────────────

HASH_SIZE=$(stat -c%s "$HASH_DEVICE" 2>/dev/null || stat -f%z "$HASH_DEVICE" 2>/dev/null || echo "unknown")
echo ""
echo "[verity] Setup complete:"
echo "  Image:       $IMAGE"
echo "  Hash device: $HASH_DEVICE ($HASH_SIZE bytes)"
echo "  Root hash:   $ROOT_HASH"
echo "  Slot:        $SLOT"
echo "  Boot config: $BOOT_CFG"
echo ""
echo "To verify at boot, use mount-verified-slot.sh or:"
echo "  veritysetup open $IMAGE verity-slot-${SLOT} $HASH_DEVICE $ROOT_HASH"
echo "  mount /dev/mapper/verity-slot-${SLOT} /mnt -o ro"

#!/usr/bin/env bash
# Sync native/ to random and run cargo build/test/clippy there (keeping ghostwheel build-free).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REMOTE_HOST="${REMOTE_HOST:-random}"
REMOTE_DIR="${REMOTE_DIR:-~/builds/open-hf-2800/native}"
CARGO_CMD="${*:-test --workspace}"

echo "[sync] Syncing native/ and profiles/ to ${REMOTE_HOST}:${REMOTE_DIR} ..."
ssh "${REMOTE_HOST}" "mkdir -p ${REMOTE_DIR} ${REMOTE_DIR}/../profiles"
rsync -az --delete \
  --exclude 'target' \
  "${SCRIPT_DIR}/" "${REMOTE_HOST}:${REMOTE_DIR}/"
if [ -d "${SCRIPT_DIR}/../profiles" ]; then
  rsync -az --delete \
    "${SCRIPT_DIR}/../profiles/" "${REMOTE_HOST}:${REMOTE_DIR}/../profiles/"
fi

echo "[cargo] Running 'cargo ${CARGO_CMD}' on ${REMOTE_HOST} ..."
ssh "${REMOTE_HOST}" "bash -lc '
  set -euo pipefail
  export PATH=\"\$HOME/.cargo/bin:\$PATH\"
  cd ${REMOTE_DIR}
  cargo ${CARGO_CMD}
'"

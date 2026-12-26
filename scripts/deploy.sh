#!/usr/bin/env bash
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="${HOME}/.local/bin"
BUN_BIN="$(command -v bun || echo "${HOME}/.bun/bin/bun")"
HEALTH_URL="${ORCH_BRIDGE_HEALTH_URL:-http://127.0.0.1:8899/health}"
SERVICE_NAME="deepai-orch-bridge.service"

if [[ ! -x "${BUN_BIN}" ]]; then
  echo "error: bun not found at ${BUN_BIN}" >&2
  exit 1
fi

echo "[deploy] repo: ${REPO_DIR}"
cd "${REPO_DIR}"

echo "[deploy] running typecheck and tests..."
"${BUN_BIN}" run typecheck
"${BUN_BIN}" test

mkdir -p "${BIN_DIR}"
write_wrapper() {
  local name="$1"
  local target="$2"
  local dest="${BIN_DIR}/${name}"
  cat > "${dest}" <<EOF
#!/bin/sh
exec ${BUN_BIN} run ${REPO_DIR}/${target} "\$@"
EOF
  chmod +x "${dest}"
}

echo "[deploy] updating wrappers in ${BIN_DIR}..."
write_wrapper "deepai-acp" "src/bin/deepai-acp.ts"
write_wrapper "deepai-control" "src/bin/deepai-control.ts"
write_wrapper "deepai-orch-bridge" "src/bin/deepai-bridge.ts"

echo "[deploy] restarting ${SERVICE_NAME}..."
systemctl --user restart "${SERVICE_NAME}"

echo "[deploy] checking ${HEALTH_URL}..."
for _ in $(seq 1 10); do
  if resp="$(curl -sf "${HEALTH_URL}" 2>/dev/null)"; then
    echo "[deploy] healthy: ${resp:0:240}"
    exit 0
  fi
  sleep 0.5
done

echo "error: health check did not pass at ${HEALTH_URL}" >&2
systemctl --user status "${SERVICE_NAME}" --no-pager -l || true
exit 1

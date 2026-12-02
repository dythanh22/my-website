#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BIN="${REPO_ROOT}/target/debug/site-server"
TMP_DIR="$(mktemp -d /tmp/m2-e2e-XXXXXX)"
SERVER_PID=""

cleanup() {
  if [ -n "${SERVER_PID}" ]; then
    kill -TERM "${SERVER_PID}" 2>/dev/null || true
    wait "${SERVER_PID}" 2>/dev/null || true
  fi
  rm -rf "${TMP_DIR}"
}
trap cleanup EXIT

export DATABASE_URL="sqlite://${TMP_DIR}/site.db?mode=rwc"
export MEDIA_DIR="${TMP_DIR}/media"
export OG_CACHE_DIR="${TMP_DIR}/og-cache"
export STATIC_DIR="${REPO_ROOT}/static"
export TEMPLATES_DIR="${REPO_ROOT}/templates"
export DATA_DIR="${REPO_ROOT}/data"
export ASSETS_DIR="${REPO_ROOT}/assets"
export HOST="127.0.0.1"
export PORT="${M2_PORT:-3100}"
export SITE_NOW_UTC="${M0_FROZEN_CLOCK_UTC:-2026-11-06T12:00:00.000Z}"
export REVALIDATE_SECRET="m2-verify-secret"
export M2_BASE_URL="http://127.0.0.1:${PORT}"

"${BIN}" import \
  --fixtures "${REPO_ROOT}/baseline/fixtures/fixtures.json" \
  --media-dir "${REPO_ROOT}/baseline/fixtures/media"

"${BIN}" serve >"${TMP_DIR}/server.log" 2>&1 &
SERVER_PID=$!

for _ in $(seq 1 40); do
  if node -e "fetch('${M2_BASE_URL}/robots.txt').then(r=>process.exit(r.ok?0:1)).catch(()=>process.exit(1))"; then
    break
  fi
  sleep 0.2
done

NODE_PATH="${M0_PW_DIR:-/tmp/m0-pw}/node_modules" \
  node "${REPO_ROOT}/baseline/scripts/verify-m2-browser.mjs"

kill -TERM "${SERVER_PID}"
wait "${SERVER_PID}" || true
SERVER_PID=""
grep -E "Listening|shut down" "${TMP_DIR}/server.log" || true

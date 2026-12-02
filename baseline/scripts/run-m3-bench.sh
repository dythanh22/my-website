#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BIN="${REPO_ROOT}/target/release/site-server"
TMP_DIR="$(mktemp -d /tmp/m3-bench-XXXXXX)"
SERVER_PID=""

cleanup() {
  if [ -n "${SERVER_PID}" ]; then
    kill -TERM "${SERVER_PID}" 2>/dev/null || true
    wait "${SERVER_PID}" 2>/dev/null || true
  fi
  rm -rf "${TMP_DIR}"
}
trap cleanup EXIT

PORT="${M3_BENCH_PORT:-3104}"
export DATABASE_URL="sqlite://${TMP_DIR}/site.db?mode=rwc"
export MEDIA_DIR="${TMP_DIR}/media"
export OG_CACHE_DIR="${TMP_DIR}/og-cache"
export STATIC_DIR="${REPO_ROOT}/static"
export TEMPLATES_DIR="${REPO_ROOT}/templates"
export DATA_DIR="${REPO_ROOT}/data"
export ASSETS_DIR="${REPO_ROOT}/assets"
export HOST="127.0.0.1"
export PORT="${PORT}"
export SITE_URL="http://127.0.0.1:${PORT}"
export SITE_NOW_UTC="2026-11-06T12:00:00.000Z"
export MEDIA_MAX_CONCURRENT="2"

echo "=== Host Environment ==="
echo "arch=$(uname -m) cpus=$(nproc) mem_total=$(grep MemTotal /proc/meminfo | awk '{print $2 " " $3}')"
echo "binary=${BIN} size=$(du -h "${BIN}" | awk '{print $1}')"
echo "config: MEDIA_MAX_CONCURRENT=${MEDIA_MAX_CONCURRENT}, sqlite_max_connections=8"

"${BIN}" import \
  --fixtures "${REPO_ROOT}/baseline/fixtures/fixtures.json" \
  --media-dir "${REPO_ROOT}/baseline/fixtures/media"

"${BIN}" create-admin --username bench --password bench-password-123

"${BIN}" serve >"${TMP_DIR}/server.log" 2>&1 &
SERVER_PID=$!

for _ in $(seq 1 40); do
  if node -e "fetch('http://127.0.0.1:${PORT}/robots.txt').then(r=>process.exit(r.ok?0:1)).catch(()=>process.exit(1))"; then
    break
  fi
  sleep 0.2
done

echo "=== Release Benchmark ==="
BENCH_BASE_URL="http://127.0.0.1:${PORT}" \
BENCH_SERVER_PID="${SERVER_PID}" \
BENCH_SAMPLE_IMAGE="${REPO_ROOT}/baseline/fixtures/media/cover-landscape.png" \
  node "${REPO_ROOT}/baseline/scripts/bench-m3.mjs"

echo "=== Disk Usage ==="
du -sh "${TMP_DIR}/site.db"* "${TMP_DIR}/media" "${TMP_DIR}/og-cache" 2>/dev/null || true

echo "=== Restart Persistence Check ==="
kill -TERM "${SERVER_PID}"
wait "${SERVER_PID}" || true
SERVER_PID=""

"${BIN}" serve >"${TMP_DIR}/server-restart.log" 2>&1 &
SERVER_PID=$!
for _ in $(seq 1 40); do
  if node -e "fetch('http://127.0.0.1:${PORT}/robots.txt').then(r=>process.exit(r.ok?0:1)).catch(()=>process.exit(1))"; then
    break
  fi
  sleep 0.2
done

BASE="http://127.0.0.1:${PORT}" node -e '
(async () => {
  const base = process.env.BASE;
  const postRes = await fetch(`${base}/blog/benchmark-post`);
  if (!postRes.ok) throw new Error(`post after restart -> ${postRes.status}`);
  const postHtml = await postRes.text();
  if (!postHtml.includes("Benchmark persisted content.")) throw new Error("post content missing after restart");
  const mediaMatch = postHtml.match(/\/media\/([0-9a-f]{64})/);
  if (!mediaMatch) throw new Error("cover media missing after restart");
  const mediaRes = await fetch(`${base}${mediaMatch[0]}`);
  if (!mediaRes.ok) throw new Error(`cover media after restart -> ${mediaRes.status}`);
  console.log("restart-persistence:ok", { postStatus: postRes.status, coverMedia: mediaMatch[0], coverStatus: mediaRes.status });
})().catch((e) => { console.error(e); process.exit(1); });
'

kill -TERM "${SERVER_PID}"
wait "${SERVER_PID}" || true
SERVER_PID=""
grep -E "Listening|shut down" "${TMP_DIR}/server-restart.log" || true

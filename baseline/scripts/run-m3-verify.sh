#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BIN="${REPO_ROOT}/target/release/site-server"
if [ ! -x "${BIN}" ]; then
  BIN="${REPO_ROOT}/target/debug/site-server"
fi
TMP_DIR="$(mktemp -d /tmp/m3-e2e-XXXXXX)"
SERVER_PID=""
MOCK_PID=""

cleanup() {
  if [ -n "${SERVER_PID}" ]; then
    kill -TERM "${SERVER_PID}" 2>/dev/null || true
    wait "${SERVER_PID}" 2>/dev/null || true
  fi
  if [ -n "${MOCK_PID}" ]; then
    kill -TERM "${MOCK_PID}" 2>/dev/null || true
    wait "${MOCK_PID}" 2>/dev/null || true
  fi
  rm -rf "${TMP_DIR}"
}
trap cleanup EXIT

MOCK_PORT="${M3_MOCK_PORT:-3193}"
PORT="${M3_PORT:-3103}"

# Local mock Buttondown API + newsletter preview HTML
MOCK_PORT="${MOCK_PORT}" node -e '
const http = require("node:http");
const server = http.createServer((req, res) => {
  if (req.method === "POST" && req.url === "/v1/subscribers") {
    let body = "";
    req.on("data", (c) => (body += c));
    req.on("end", () => {
      if (req.headers.authorization !== "Token m3-browser-key") {
        res.writeHead(401, { "content-type": "application/json" });
        res.end(JSON.stringify({ detail: "unauthorized" }));
        return;
      }
      if (body.includes("redirect@example.com")) {
        res.writeHead(302, { location: "https://buttondown.email/login" });
        res.end("redirect");
        return;
      }
      res.writeHead(201, { "content-type": "application/json" });
      res.end(JSON.stringify({ id: "sub_mock_ok" }));
    });
    return;
  }
  if (req.method === "GET" && req.url.startsWith("/preview")) {
    res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
    res.end("<!doctype html><html lang=\"en\"><body><h1>Sample Newsletter Issue</h1><p>Calm tools and essays.</p></body></html>");
    return;
  }
  res.writeHead(404);
  res.end("not found");
});
server.listen(Number(process.env.MOCK_PORT), "127.0.0.1");
' >"${TMP_DIR}/mock.log" 2>&1 &
MOCK_PID=$!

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
export SITE_NOW_UTC="${M0_FROZEN_CLOCK_UTC:-2026-11-06T12:00:00.000Z}"
export REVALIDATE_SECRET="m3-verify-secret"
export BUTTONDOWN_API_KEY="m3-browser-key"
export BUTTONDOWN_API_URL="http://127.0.0.1:${MOCK_PORT}/v1/subscribers"
export ADMIN_TOTP_KEY="m3-browser-totp-key-32-byte-secret"
export MEDIA_MAX_CONCURRENT="2"
export M3_BASE_URL="http://127.0.0.1:${PORT}"

"${BIN}" import \
  --fixtures "${REPO_ROOT}/baseline/fixtures/fixtures.json" \
  --media-dir "${REPO_ROOT}/baseline/fixtures/media"

"${BIN}" create-admin --username admin --password m3-browser-password

"${BIN}" serve >"${TMP_DIR}/server.log" 2>&1 &
SERVER_PID=$!

for _ in $(seq 1 40); do
  if node -e "fetch('${M3_BASE_URL}/robots.txt').then(r=>process.exit(r.ok?0:1)).catch(()=>process.exit(1))"; then
    break
  fi
  sleep 0.2
done

NODE_PATH="${M0_PW_DIR:-/tmp/m0-pw}/node_modules" \
  node "${REPO_ROOT}/baseline/scripts/verify-m3-browser.mjs"

kill -TERM "${SERVER_PID}"
wait "${SERVER_PID}" || true
SERVER_PID=""
grep -E "Listening|shut down" "${TMP_DIR}/server.log" || true

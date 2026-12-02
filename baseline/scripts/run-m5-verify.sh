#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BIN="$ROOT/target/release/site-server"
TMP_ROOT="$(mktemp -d /tmp/m5-verify-XXXXXX)"
EVIDENCE_DIR="$ROOT/baseline/evidence/m5"
mkdir -p "$EVIDENCE_DIR"
export BUTTONDOWN_API_KEY=""

SERVER_PID=""
cleanup() {
  if [[ -n "$SERVER_PID" ]] && kill -0 "$SERVER_PID" 2>/dev/null; then
    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
  rm -rf "$TMP_ROOT"
}
trap cleanup EXIT

wait_for_server() {
  local url="$1"
  for _ in $(seq 1 50); do
    if curl -fsS "$url" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.1
  done
  echo "Server did not become ready at $url" >&2
  return 1
}

build_personal_release_bundle() {
  local dest="$1"
  mkdir -p "$dest/static" "$dest/data"
  cp -R "$ROOT/static/css" "$dest/static/css"
  cp -R "$ROOT/static/fonts" "$dest/static/fonts"
  cp -R "$ROOT/static/js" "$dest/static/js"
  cp "$ROOT/static/lightswitch.mp3" "$dest/static/lightswitch.mp3"
  cp -R "$ROOT/personal-release/static/." "$dest/static/"
  cp -R "$ROOT/personal-release/data/." "$dest/data/"
}

echo "==> [M5] Building release binary..."
cargo build --release --locked --manifest-path "$ROOT/Cargo.toml"

echo "==> [M5 Stage 1] Staging full-site crawl on M0 fixtures (isolated OG_CACHE_DIR)..."
S1_DIR="$TMP_ROOT/stage1"
mkdir -p "$S1_DIR/media" "$S1_DIR/og-cache"
S1_DB="sqlite://$S1_DIR/site.db"

DATABASE_URL="$S1_DB" \
MEDIA_DIR="$S1_DIR/media" \
OG_CACHE_DIR="$S1_DIR/og-cache" \
TEMPLATES_DIR="$ROOT/templates" \
STATIC_DIR="$ROOT/static" \
DATA_DIR="$ROOT/data" \
ASSETS_DIR="$ROOT/assets" \
"$BIN" import \
  --fixtures "$ROOT/baseline/fixtures/fixtures.json" \
  --media-dir "$ROOT/baseline/fixtures/media"

HOST=127.0.0.1 PORT=18085 \
DATABASE_URL="$S1_DB" \
SITE_URL="https://danielwirtz.com" \
MEDIA_DIR="$S1_DIR/media" \
OG_CACHE_DIR="$S1_DIR/og-cache" \
TEMPLATES_DIR="$ROOT/templates" \
STATIC_DIR="$ROOT/static" \
DATA_DIR="$ROOT/data" \
ASSETS_DIR="$ROOT/assets" \
"$BIN" serve >"$TMP_ROOT/stage1.log" 2>&1 &
SERVER_PID=$!
wait_for_server "http://127.0.0.1:18085/robots.txt"

M5_STAGE=stage1 \
BASE_URL="http://127.0.0.1:18085" \
EXPECTED_ORIGIN="https://danielwirtz.com" \
REPORT_PATH="$EVIDENCE_DIR/stage1-report.json" \
node "$ROOT/baseline/scripts/verify-m5.mjs"

kill "$SERVER_PID"
wait "$SERVER_PID" 2>/dev/null || true
SERVER_PID=""

echo "==> [M5 Stage 2] Clean personal release bundle (matches Dockerfile RELEASE_PROFILE=personal)..."
LIVE_BUNDLE="$TMP_ROOT/personal-bundle-live"
build_personal_release_bundle "$LIVE_BUNDLE"

S2_DIR="$TMP_ROOT/stage2-live"
mkdir -p "$S2_DIR/media" "$S2_DIR/og-cache"
S2_DB="sqlite://$S2_DIR/site.db"

DATABASE_URL="$S2_DB" \
MEDIA_DIR="$S2_DIR/media" \
OG_CACHE_DIR="$S2_DIR/og-cache" \
TEMPLATES_DIR="$ROOT/templates" \
STATIC_DIR="$LIVE_BUNDLE/static" \
DATA_DIR="$LIVE_BUNDLE/data" \
ASSETS_DIR="$ROOT/assets" \
"$BIN" create-admin --username alex --password alex-m5-secret-pass

HOST=127.0.0.1 PORT=18086 \
DATABASE_URL="$S2_DB" \
SITE_URL="https://personal.example" \
MEDIA_DIR="$S2_DIR/media" \
OG_CACHE_DIR="$S2_DIR/og-cache" \
TEMPLATES_DIR="$ROOT/templates" \
STATIC_DIR="$LIVE_BUNDLE/static" \
DATA_DIR="$LIVE_BUNDLE/data" \
ASSETS_DIR="$ROOT/assets" \
"$BIN" serve >"$TMP_ROOT/stage2-live.log" 2>&1 &
SERVER_PID=$!
wait_for_server "http://127.0.0.1:18086/robots.txt"

M5_STAGE=stage2_publish \
BASE_URL="http://127.0.0.1:18086" \
EXPECTED_ORIGIN="https://personal.example" \
LEGACY_STATIC_DIR="$ROOT/static" \
ADMIN_USER="alex" \
ADMIN_PASS="alex-m5-secret-pass" \
REPORT_PATH="$EVIDENCE_DIR/stage2-publish-report.json" \
node "$ROOT/baseline/scripts/verify-m5.mjs"

COVER_MEDIA_PATH="$(node -e 'console.log(JSON.parse(require("fs").readFileSync(process.argv[1],"utf8")).coverMediaPath)' "$EVIDENCE_DIR/stage2-publish-report.json")"

echo "==> [M5 Stage 2] Verifying CLI rejects backup on non-existent DB..."
if DATABASE_URL="sqlite://$TMP_ROOT/nonexistent/site.db" \
   MEDIA_DIR="$TMP_ROOT/nonexistent/media" \
   "$BIN" backup --out "$TMP_ROOT/should-fail-backup" 2>/dev/null; then
  echo "ERROR: backup succeeded on non-existent DB!" >&2
  exit 1
fi
if [[ -e "$TMP_ROOT/nonexistent/site.db" ]]; then
  echo "ERROR: backup created non-existent DB file!" >&2
  exit 1
fi

echo "==> [M5 Stage 2] Running online backup while server is live..."
BACKUP_OUT="$TMP_ROOT/backup-snap"
DATABASE_URL="$S2_DB" \
MEDIA_DIR="$S2_DIR/media" \
"$BIN" backup --out "$BACKUP_OUT"

echo "==> [M5 Stage 2] Verifying CLI rejects restore onto non-empty volume..."
if DATABASE_URL="$S2_DB" \
   MEDIA_DIR="$S2_DIR/media" \
   "$BIN" restore --from "$BACKUP_OUT" 2>/dev/null; then
  echo "ERROR: restore succeeded onto existing non-empty volume!" >&2
  exit 1
fi

kill "$SERVER_PID"
wait "$SERVER_PID" 2>/dev/null || true
SERVER_PID=""

echo "==> [M5 Stage 2] Restoring backup onto brand-new empty volume with fresh release bundle & clean OG cache..."
RESTORE_BUNDLE="$TMP_ROOT/personal-bundle-restored"
build_personal_release_bundle "$RESTORE_BUNDLE"

RESTORE_DIR="$TMP_ROOT/stage2-restored"
mkdir -p "$RESTORE_DIR/og-cache"
RESTORE_DB="sqlite://$RESTORE_DIR/site.db"

START_MS="$(node -e 'console.log(Date.now())')"
DATABASE_URL="$RESTORE_DB" \
MEDIA_DIR="$RESTORE_DIR/media" \
"$BIN" restore --from "$BACKUP_OUT"
END_MS="$(node -e 'console.log(Date.now())')"
RESTORE_MS=$((END_MS - START_MS))
echo "==> Restore completed in ${RESTORE_MS} ms"

HOST=127.0.0.1 PORT=18087 \
DATABASE_URL="$RESTORE_DB" \
SITE_URL="https://personal.example" \
MEDIA_DIR="$RESTORE_DIR/media" \
OG_CACHE_DIR="$RESTORE_DIR/og-cache" \
TEMPLATES_DIR="$ROOT/templates" \
STATIC_DIR="$RESTORE_BUNDLE/static" \
DATA_DIR="$RESTORE_BUNDLE/data" \
ASSETS_DIR="$ROOT/assets" \
"$BIN" serve >"$TMP_ROOT/stage2-restored.log" 2>&1 &
SERVER_PID=$!
wait_for_server "http://127.0.0.1:18087/robots.txt"

M5_STAGE=stage2_restored \
BASE_URL="http://127.0.0.1:18087" \
EXPECTED_ORIGIN="https://personal.example" \
ADMIN_USER="alex" \
ADMIN_PASS="alex-m5-secret-pass" \
EXPECTED_SLUG="my-first-independent-post" \
EXPECTED_COVER_MEDIA="$COVER_MEDIA_PATH" \
REPORT_PATH="$EVIDENCE_DIR/stage2-restored-report.json" \
node "$ROOT/baseline/scripts/verify-m5.mjs"

node -e '
const fs = require("fs");
const p = process.argv[1];
const d = JSON.parse(fs.readFileSync(p, "utf8"));
d.restoreDurationMs = Number(process.argv[2]);
fs.writeFileSync(p, JSON.stringify(d, null, 2));
' "$EVIDENCE_DIR/stage2-restored-report.json" "$RESTORE_MS"

echo "==> [M5] All Stage 1 & Stage 2 checks PASSED!"

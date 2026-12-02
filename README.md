# My Website

Chạy các lệnh từ thư mục gốc của repo. Hồ sơ và ảnh cá nhân nằm trong `personal-release/`.

- [Triển khai duythanh.site trên VPS Ubuntu 24.04](docs/trien-khai-vps.md)
- [Ma trận đối chứng của bản dựng ban đầu](baseline/matrix.md)

## Chạy với hồ sơ cá nhân

```bash
DATA_DIR=personal-release/data \
STATIC_OVERRIDE_DIR=personal-release/static \
cargo run --locked -- serve
```

Mặc định server lắng nghe tại `http://127.0.0.1:3100` và `SITE_URL` cũng tự lấy theo `http://<HOST>:<PORT>`. Khi triển khai công khai, hãy đặt rõ `SITE_URL=https://tenmiencuaban.com`.

## Quản trị nội dung

Đăng nhập tại `/admin` để viết bài, tạo trang độc lập và quản lý Books, Bookmarks, Tools, Photos.
Dùng **New page** để tạo trang như `/privacy`, xem trước bản nháp và xuất bản. Liên kết Privacy tự xuất hiện sau khi xuất bản trang này. Trang có nội dung nhập dạng khối phức tạp giữ nguyên phần thân khi chỉnh thông tin.
Trong từng danh mục, chọn **Add** để thêm hoặc **Edit** để sửa và xóa. Với Photos, tải ảnh lên hoặc nhập URL HTTPS rồi chọn tên chuyến đi. Với Bookmarks, bỏ chọn **Show on Bookmarks** để ẩn mà vẫn giữ bản ghi.

Admin ghi vào SQLite và thư mục media đang chạy. Lệnh import dành cho nhập hàng loạt: mặc định bỏ qua bản ghi đã có cùng `source_id`. Chỉ thêm `--overwrite-existing` khi muốn ghi đè bằng dữ liệu trong fixture. Import lại vẫn tạo mục đã xóa nếu mục đó còn trong fixture. Hồ sơ và ảnh đại diện vẫn nằm trong `personal-release/`.

## Local Quickstart

```bash

# 1. Import shared M0 fixtures into a fresh SQLite DB + local media store
cargo run --locked -- import \
  --fixtures baseline/fixtures/fixtures.json \
  --media-dir baseline/fixtures/media

# 2. Provision an admin account (Argon2id hash stored in SQLite)
cargo run --locked -- create-admin \
  --username admin \
  --password change-this-password

# 3. Start the server (default http://127.0.0.1:3100)
cargo run --locked -- serve
```

## Verification Checks

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked
```

End-to-end Playwright + `axe-core` and release benchmark scripts (run from repo root):

```bash
./baseline/scripts/run-m1-verify.sh
./baseline/scripts/run-m2-verify.sh
./baseline/scripts/run-m3-verify.sh
./baseline/scripts/run-m3-bench.sh
./baseline/scripts/run-m5-verify.sh
```

## Backup & Restore (Online SQLite `VACUUM INTO`)

```bash
# Backup while the server is running (writes site.db + media/ + SHA-256 manifest.json)
site-server backup --out /backups/2026-05-03

# Restore onto a clean volume (verifies all SHA-256 checksums + PRAGMA quick_check)
site-server restore --from /backups/2026-05-03
```

## Docker & Caddy Deployment

Ready-to-use files are included at the repository root:
- `Dockerfile` (multi-stage Rust 1.99.1 → `debian:bookworm-slim` non-root `appuser`, binary at `/usr/local/bin/site-server`)
- `docker-compose.yml` (`app` + `caddy`, read-only rootfs, persistent volume `/data`)
- `Caddyfile` (reads `{$SITE_ADDRESS::80}` and forwards `X-Real-IP {remote_host}` for trusted-proxy rate limiting)

```bash
# Configure SITE_ADDRESS (e.g. example.com or :80), SITE_URL (e.g. https://example.com),
# REVALIDATE_SECRET, BUTTONDOWN_API_KEY, and ADMIN_TOTP_KEY in .env
docker compose up -d --build
docker compose exec app site-server create-admin --username admin --password '<strong-password>'
```

## Environment Variables

- `HOST` (default `127.0.0.1`)
- `PORT` (default `3100`)
- `DATABASE_URL` (default `sqlite://var/site.db?mode=rwc`)
- `MEDIA_DIR` (default `var/media`)
- `OG_CACHE_DIR` (default `var/og-cache`)
- `STATIC_DIR` (default `static`)
- `STATIC_OVERRIDE_DIR` (optional overlay directory checked before `STATIC_DIR`, e.g. `personal-release/static`)
- `TEMPLATES_DIR` (default `templates`)
- `DATA_DIR` (default `data`)
- `SITE_PROFILE_PATH` (optional override for `data/site.json`; see `data/site.personal.example.json` for a clean personal profile & `features` toggles)
- `ASSETS_DIR` (default `assets`)
- `SITE_URL` (default `http://<HOST>:<PORT>`, e.g. `http://127.0.0.1:3100`; set to your public `https://...` URL in production, which also enables the `Secure` cookie flag)
- `REVALIDATE_SECRET` (optional bearer/`x-revalidate-secret` for `POST /api/revalidate`)
- `TRUSTED_PROXY_CIDRS` (default `127.0.0.1/32,::1/128`; comma-separated CIDRs or `none`)
- `BUTTONDOWN_API_KEY` & `BUTTONDOWN_API_URL` (for `POST /api/addSubscriber`). The newsletter page, signup forms, and endpoint stay disabled until a key is configured and the profile enables newsletter.
- `NEWSLETTER_PREVIEW_URL` (optional override for `/newsletter` preview iframe URL)
- `ADMIN_TOTP_KEY` (32-byte hex or passphrase used to encrypt TOTP secrets with `ChaCha20Poly1305`)
- `MEDIA_MAX_CONCURRENT` (default `2`, bounded `1..=16` semaphore permits for image processing)

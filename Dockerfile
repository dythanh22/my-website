# Multi-stage release build for my-website (strictly no Node/pnpm or baseline fixtures)
# Default RELEASE_PROFILE=personal packages ONLY neutral/personal data and static assets
# (zero legacy owner data, company logos, or legacy avatar/banner/favicons).
# Pass --build-arg RELEASE_PROFILE=staging only for M0 parity staging builds.
ARG RELEASE_PROFILE=personal

FROM rust:1.99.1-bookworm AS builder

WORKDIR /app
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY migrations ./migrations
COPY crates ./crates

RUN cargo build --release --locked --bin site-server

FROM debian:bookworm-slim AS assets-personal
WORKDIR /bundle
COPY static/css ./static/css
COPY static/fonts ./static/fonts
COPY static/js ./static/js
COPY static/lightswitch.mp3 ./static/lightswitch.mp3
COPY personal-release/static ./static
COPY personal-release/data ./data

FROM debian:bookworm-slim AS assets-staging
WORKDIR /bundle
COPY static ./static
COPY data ./data

FROM assets-${RELEASE_PROFILE} AS selected-assets

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --home-dir /app appuser

WORKDIR /app
COPY --from=builder /app/target/release/site-server /usr/local/bin/site-server
COPY templates ./templates
COPY assets ./assets
COPY --from=selected-assets /bundle/static ./static
COPY --from=selected-assets /bundle/data ./data

RUN mkdir -p /data/media /data/og-cache && chown -R appuser:appuser /app /data

USER appuser

ENV HOST=0.0.0.0 \
    PORT=3100 \
    DATABASE_URL=sqlite:///data/site.db?mode=rwc \
    MEDIA_DIR=/data/media \
    OG_CACHE_DIR=/data/og-cache \
    STATIC_DIR=/app/static \
    TEMPLATES_DIR=/app/templates \
    DATA_DIR=/app/data \
    ASSETS_DIR=/app/assets \
    RUST_LOG=site_server=info,tower_http=info

EXPOSE 3100

ENTRYPOINT ["/usr/local/bin/site-server"]
CMD ["serve"]

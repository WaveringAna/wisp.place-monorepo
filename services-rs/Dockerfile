# Build from the repository root with --target hosting or --target firehose.
# On amd64, --platform linux/arm64 cross-compiles these two without emulation.
FROM --platform=$BUILDPLATFORM rust:1.99-bookworm AS build
ARG BUILDARCH TARGETARCH
RUN case "$BUILDARCH-$TARGETARCH" in \
        amd64-amd64 | arm64-arm64) ;; \
        amd64-arm64) \
            apt-get update && apt-get install -y --no-install-recommends \
                gcc-aarch64-linux-gnu libc6-dev-arm64-cross \
            && rm -rf /var/lib/apt/lists/* \
            && rustup target add aarch64-unknown-linux-gnu ;; \
        *) echo "cannot build $TARGETARCH images on $BUILDARCH" >&2; exit 1 ;; \
    esac
WORKDIR /build
COPY cli-rs/Cargo.toml cli-rs/Cargo.toml
COPY cli-rs/crates/wispplace-core cli-rs/crates/wispplace-core
COPY cli-rs/crates/wispplace-gzip cli-rs/crates/wispplace-gzip
COPY cli-rs/crates/wispplace-lexicons cli-rs/crates/wispplace-lexicons
COPY services-rs services-rs
WORKDIR /build/services-rs
ARG CARGO_BUILD_JOBS=3
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/build/services-rs/target \
    release=target/release && \
    if [ "$BUILDARCH" != "$TARGETARCH" ]; then \
        export CARGO_BUILD_TARGET=aarch64-unknown-linux-gnu \
            CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc; \
        release=target/$CARGO_BUILD_TARGET/release; \
    fi && \
    cargo build --locked --release --workspace --bins && \
    mkdir /out && cp $release/hosting $release/firehose \
        $release/firehose-supervisor $release/firehose-watchdog /out/

FROM oven/bun:1.4.4 AS parity
WORKDIR /test
COPY package.json bun.lock tsconfig.json ./
COPY patches patches
COPY packages packages
COPY apps/main-app/package.json apps/main-app/package.json
COPY apps/dashboard/package.json apps/dashboard/package.json
COPY apps/labeler/package.json apps/labeler/package.json
COPY apps/preview-bot/package.json apps/preview-bot/package.json
COPY apps/webhook-service/package.json apps/webhook-service/package.json
COPY apps/hosting-service apps/hosting-service
COPY apps/firehose-service apps/firehose-service
RUN bun install --frozen-lockfile && \
    bun build --compile --minify apps/firehose-service/src/supervisor.ts --outfile bun-supervisor && \
    bun build --compile --minify apps/firehose-service/src/watchdog.ts --outfile bun-watchdog
COPY apps/main-app/src/lib/migrations.ts apps/main-app/src/lib/migration-runner.ts apps/main-app/src/lib/
COPY services-rs/tests services-rs/tests
COPY --from=build /out/ services-rs/target/release/
CMD ["bun", "--no-env-file", "services-rs/tests/compare.mjs"]

FROM parity AS benchmark
RUN apt-get update && apt-get install -y --no-install-recommends wrk util-linux \
    && rm -rf /var/lib/apt/lists/*
RUN NODE_ENV=production bun build --compile --minify apps/hosting-service/src/index.ts --outfile hosting
ENTRYPOINT ["bun", "--no-env-file", "services-rs/tests/bench.mjs"]

FROM debian:bookworm-slim AS runtime-amd64
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates wget \
    && rm -rf /var/lib/apt/lists/*

# Already has ca-certificates and wget, so nothing has to run on arm64.
FROM buildpack-deps:bookworm-curl AS runtime-arm64

FROM runtime-${TARGETARCH} AS runtime
ENV NODE_ENV=production
EXPOSE 3001

FROM runtime AS hosting
COPY --from=build /out/hosting /usr/local/bin/
# WORKDIR creates the directory without running a command on the target.
WORKDIR /cache/sites
WORKDIR /
ENV PORT=3001 CACHE_DIR=/cache/sites
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD wget -q -O /dev/null http://127.0.0.1:${PORT}/health || exit 1
CMD ["hosting"]

# Run with --init. The supervised process must not be PID 1.
FROM runtime AS firehose
COPY --from=build /out/firehose* /usr/local/bin/
ENV HEALTH_PORT=3001
CMD ["firehose"]

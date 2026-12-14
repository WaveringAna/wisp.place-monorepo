# Build stage
FROM oven/bun:1.4.4-alpine AS build

WORKDIR /app

# Copy workspace configuration
COPY package.json tsconfig.json bun.lock* ./
COPY patches ./patches

# Copy all workspace package.json files first (for dependency resolution)
COPY packages ./packages
COPY apps/main-app/package.json ./apps/main-app/package.json
COPY apps/dashboard/package.json ./apps/dashboard/package.json
COPY apps/hosting-service/package.json ./apps/hosting-service/package.json
COPY apps/firehose-service/package.json ./apps/firehose-service/package.json
COPY apps/webhook-service/package.json ./apps/webhook-service/package.json

# Install all dependencies (including workspaces)
RUN bun install --frozen-lockfile

# Copy source files
COPY apps/main-app ./apps/main-app
COPY apps/dashboard ./apps/dashboard

# Build the old editor's frontend (CSS + JS bundles, served under /dist)
RUN cd apps/main-app && bun run build

# Build the dashboard (served under /editor). Its gzip WebAssembly module is committed
# in src/gzip, so no Rust toolchain is needed. The server refuses to start without it.
RUN cd apps/dashboard && NODE_ENV=production bun run build

# Build compiled server (NODE_ENV must be set here: bun inlines process.env.NODE_ENV
# reads at build time, and without it they freeze as non-production in the binary)
RUN NODE_ENV=production bun build \
	--compile \
	--target bun \
	--minify \
	--outfile server \
	apps/main-app/src/index.ts

# Remove source files from public that don't need to be served
RUN find apps/main-app/public -name "*.tsx" -delete && \
    find apps/main-app/public -name "*.ts" -delete && \
    rm -rf apps/main-app/public/editor/.claude

# Final stage - slim image with just the compiled binary
FROM alpine:3.22

RUN apk add --no-cache libstdc++ libgcc ca-certificates

WORKDIR /app

# Copy compiled server (standalone binary - no node_modules needed)
COPY --from=build /app/server /app/server

# Copy public static assets (source files already stripped in build stage)
COPY --from=build /app/apps/main-app/public apps/main-app/public

# Copy built frontend assets: the old editor's bundles, and the dashboard, which the
# server reads from ./apps/dashboard/dist relative to its working directory
COPY --from=build /app/apps/main-app/dist apps/main-app/dist
COPY --from=build /app/apps/dashboard/dist apps/dashboard/dist

ENV NODE_ENV=production
ENV PORT=8000

EXPOSE 8000

CMD ["./server"]

#!/usr/bin/env sh
# Rebuild the dashboard's gzip: crates/wispplace-gzip-wasm for wasm32-unknown-unknown, copied to
# where the dashboard loads it. The module is committed, so building the dashboard needs no Rust
# toolchain; run this after changing wispplace-gzip, its flate2 version or the wasm profile, then
# `bun test apps/dashboard/src/gzip`, which holds the module to the same corpus as the crate.
# Needs: rustup target add wasm32-unknown-unknown
set -eu
root="$(cd "$(dirname "$0")/.." && pwd)"
out="$root/../apps/dashboard/src/gzip/wispplace-gzip.wasm"
cargo build --locked --manifest-path "$root/Cargo.toml" -p wispplace-gzip-wasm --target wasm32-unknown-unknown --profile wasm
mkdir -p "$(dirname "$out")"
cp "$root/target/wasm32-unknown-unknown/wasm/wispplace_gzip_wasm.wasm" "$out"
wc -c "$out"

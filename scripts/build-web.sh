#!/bin/sh
set -eu

dist=$(realpath -m -- "${1:?Use scripts/build-web.sh OUTPUT_DIRECTORY}")
cd "$(dirname "$0")/.."
target=$(realpath -m -- "${CARGO_TARGET_DIR:-target}")
test ! -e "$dist"
pending=$(mktemp -d -- "${dist}.XXXXXXXX")
trap 'rm -rf -- "$pending"' EXIT
cargo build --locked --release --target wasm32-unknown-unknown --manifest-path desktop/Cargo.toml --bin procraft
wasm-bindgen "$target/wasm32-unknown-unknown/release/procraft.wasm" \
    --target web --no-typescript --out-name procraft --out-dir "$pending"
cp index.html web/start.mjs assets/app-icon/procraft-256.png "$pending/"
mv -T -- "$pending" "$dist"

#!/usr/bin/env bash
# Builds the example for the web: Kuri Link's Dart bindings (kuri-link-ffi)
# for wasm32-unknown-unknown on the repository's own toolchain, their glue as
# an ES module, then the Flutter app, with nothing fetched from a CDN at run
# time. The page ends up in examples/web/build/web.
#
# wasm-bindgen (the CLI) must be the same version as the wasm-bindgen crate
# in Cargo.lock: cargo install wasm-bindgen-cli --version <that version>.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
target=${CARGO_TARGET_DIR:-$root/target}

cargo build --release --locked -p kuri-link-ffi --target wasm32-unknown-unknown \
  --manifest-path "$root/Cargo.toml"
wasm-bindgen --target web --no-typescript --out-dir "$here/web/pkg" \
  --out-name kuri_link_ffi "$target/wasm32-unknown-unknown/release/kuri_link_ffi.wasm"

cd "$here"
flutter pub get
flutter build web --release --no-web-resources-cdn --csp

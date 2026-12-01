#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
export PATH="$HOME/.cargo/bin:$PATH"

cargo build --manifest-path "$ROOT/Cargo.toml" --release --target wasm32-wasip2
cp "$ROOT/target/wasm32-wasip2/release/zed_threads_extension.wasm" "$ROOT/extension.wasm"

WASM="$ROOT/extension.wasm"
HEADER=$(od -An -tx1 -N8 "$WASM" | tr -d ' \n\r\t')
if [ "$HEADER" != "0061736d0d000100" ]; then
  echo "unexpected WASM component header: $HEADER" >&2
  exit 1
fi
if ! LC_ALL=C grep -Fqa "zed:api-version" "$WASM"; then
  echo "missing zed:api-version custom section" >&2
  exit 1
fi
SIZE=$(wc -c < "$WASM" | tr -d ' ')
echo "Verified $WASM ($SIZE bytes)"

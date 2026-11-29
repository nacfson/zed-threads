#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
export PATH="$HOME/.cargo/bin:$PATH"

cargo build --manifest-path "$ROOT/Cargo.toml" --release --target wasm32-wasip2
cp "$ROOT/target/wasm32-wasip2/release/zed_threads_extension.wasm" "$ROOT/extension.wasm"

python3 - "$ROOT/extension.wasm" <<'PY'
import sys
path = sys.argv[1]
data = open(path, "rb").read()
assert data[:8] == b"\x00asm\x0d\x00\x01\x00", f"unexpected WASM component header: {data[:8]!r}"
assert b"zed:api-version" in data, "missing zed:api-version custom section"
print(f"Verified {path} ({len(data)} bytes)")
PY

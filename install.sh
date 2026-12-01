#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "$0")" && pwd)
PREFIX="${ZED_THREADS_HOME:-$HOME/.local/share/zed-threads}"
BIN_DIR="${ZED_THREADS_BIN_DIR:-$HOME/.local/bin}"
EXPLICIT_CONFIG_DIR=""
EXPLICIT_DATA_DIR=""
BROKER_BIN=""
NO_RESTART_ZED=1

while [ $# -gt 0 ]; do
  case "$1" in
    --prefix)
      PREFIX="$2"
      shift 2
      ;;
    --bin-dir)
      BIN_DIR="$2"
      shift 2
      ;;
    --zed-config-dir)
      EXPLICIT_CONFIG_DIR="$2"
      shift 2
      ;;
    --zed-data-dir)
      EXPLICIT_DATA_DIR="$2"
      shift 2
      ;;
    --broker-bin)
      BROKER_BIN="$2"
      shift 2
      ;;
    --restart-zed)
      NO_RESTART_ZED=0
      shift
      ;;
    --no-restart-zed)
      NO_RESTART_ZED=1
      shift
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

export PATH="$HOME/.cargo/bin:$PATH"

if [ ! -f "$ROOT/extension.wasm" ]; then
  if command -v cargo >/dev/null 2>&1; then
    "$ROOT/scripts/build-wasm.sh"
  else
    echo "Missing $ROOT/extension.wasm and cargo is not installed." >&2
    exit 1
  fi
fi

if [ -z "$BROKER_BIN" ]; then
  if command -v cargo >/dev/null 2>&1; then
    cargo build --manifest-path "$ROOT/broker/Cargo.toml" --release
    BROKER_BIN="$ROOT/broker/target/release/zed-thread"
  elif [ -x "$ROOT/broker/target/release/zed-thread" ]; then
    BROKER_BIN="$ROOT/broker/target/release/zed-thread"
  else
    echo "Missing prebuilt zed-thread binary and cargo is not installed." >&2
    exit 1
  fi
fi

if [ ! -x "$BROKER_BIN" ]; then
  echo "Broker binary is not executable: $BROKER_BIN" >&2
  exit 1
fi

mkdir -p "$PREFIX/bin" "$BIN_DIR"
# Clean up legacy Python package if upgrading from v0.2.x.
rm -rf "$PREFIX/zed_threads"

# Stop any running broker before replacing the binary.
if [ -x "$PREFIX/bin/zed-thread" ]; then
  "$PREFIX/bin/zed-thread" daemon stop >/dev/null 2>&1 || true
fi

cp "$BROKER_BIN" "$PREFIX/bin/zed-thread.tmp"
chmod +x "$PREFIX/bin/zed-thread.tmp"
mv -f "$PREFIX/bin/zed-thread.tmp" "$PREFIX/bin/zed-thread"

cp "$ROOT/bin/zed-threads-launch" "$PREFIX/bin/zed-threads-launch"
chmod +x "$PREFIX/bin/zed-threads-launch"

# Multi-call symlink: invoking `zed` routes `zed thread ...` to the broker
# and passes all other arguments directly to the real Zed executable.
ln -sf zed-thread "$PREFIX/bin/zed"
cp "$ROOT/extension.toml" "$ROOT/extension.wasm" "$PREFIX/"

ln -sf "$PREFIX/bin/zed" "$BIN_DIR/zed"
ln -sf "$PREFIX/bin/zed-thread" "$BIN_DIR/zed-thread"

is_managed_shim() {
  local target="$1"
  if [ -L "$target" ]; then
    local link
    link=$(readlink "$target" 2>/dev/null || true)
    case "$link" in
      "$PREFIX"/*) return 0 ;;
    esac
  fi
  grep -q "zed-threads-shim" "$target" 2>/dev/null
}

if [ -d "$HOME/bin" ] && [ "$BIN_DIR" != "$HOME/bin" ] && [ -z "$EXPLICIT_CONFIG_DIR" ] && [ -z "$EXPLICIT_DATA_DIR" ]; then
  for name in zed zed-thread; do
    target="$HOME/bin/$name"
    if [ ! -e "$target" ] || is_managed_shim "$target"; then
      ln -sf "$PREFIX/bin/$name" "$target"
    fi
  done
fi

DATA_DIRS=()
if [ -n "$EXPLICIT_DATA_DIR" ]; then
  DATA_DIRS+=("$EXPLICIT_DATA_DIR")
else
  if [ "$(uname -s)" = "Darwin" ]; then
    DATA_DIRS+=("$HOME/Library/Application Support/Zed")
  else
    [ -d "$HOME/.local/share/zed" ] && DATA_DIRS+=("$HOME/.local/share/zed")
    [ -d "$HOME/.var/app/dev.zed.Zed" ] && DATA_DIRS+=("$HOME/.var/app/dev.zed.Zed/data/zed")
    if [ ${#DATA_DIRS[@]} -eq 0 ]; then
      DATA_DIRS+=("$HOME/.local/share/zed")
    fi
  fi
fi

CONFIG_DIRS=()
if [ -n "$EXPLICIT_CONFIG_DIR" ]; then
  CONFIG_DIRS+=("$EXPLICIT_CONFIG_DIR")
else
  if [ "$(uname -s)" = "Darwin" ]; then
    CONFIG_DIRS+=("$HOME/Library/Application Support/Zed")
  else
    [ -d "$HOME/.config/zed" ] && CONFIG_DIRS+=("$HOME/.config/zed")
    [ -d "$HOME/.var/app/dev.zed.Zed" ] && CONFIG_DIRS+=("$HOME/.var/app/dev.zed.Zed/config/zed")
    if [ ${#CONFIG_DIRS[@]} -eq 0 ]; then
      CONFIG_DIRS+=("$HOME/.config/zed")
    fi
  fi
fi

RESTART_ZED=0
WORKSPACES=()
if [ "$NO_RESTART_ZED" -eq 0 ] && pgrep -x zed-editor >/dev/null 2>&1; then
  for d in "${DATA_DIRS[@]}"; do
    while IFS= read -r ws; do
      [ -n "$ws" ] && WORKSPACES+=("$ws")
    done < <("$PREFIX/bin/zed-thread" zed-workspaces --zed-data-dir "$d" 2>/dev/null || true)
  done
  "$PREFIX/bin/zed-thread" daemon stop >/dev/null 2>&1 || true
  pkill -TERM -x zed-editor || true
  for _ in $(seq 30); do
    pgrep -x zed-editor >/dev/null 2>&1 || break
    sleep 0.2
  done
  RESTART_ZED=1
fi

for d in "${DATA_DIRS[@]}"; do
  ext_dir="$d/extensions/installed/zed-threads"
  mkdir -p "$ext_dir"
  cp "$ROOT/extension.toml" "$ROOT/extension.wasm" "$ext_dir/"
done

LAUNCHER="$PREFIX/bin/zed-threads-launch"
for c in "${CONFIG_DIRS[@]}"; do
  mkdir -p "$c"
  for d in "${DATA_DIRS[@]}"; do
    "$PREFIX/bin/zed-thread" install-config \
      --launcher-path "$LAUNCHER" \
      --zed-config-dir "$c" \
      --zed-data-dir "$d"
  done
done

if [ "$RESTART_ZED" -eq 1 ]; then
  if [ ${#WORKSPACES[@]} -gt 0 ]; then
    nohup "$PREFIX/bin/zed" "${WORKSPACES[@]}" >/dev/null 2>&1 &
  else
    nohup "$PREFIX/bin/zed" >/dev/null 2>&1 &
  fi
  for _ in $(seq 40); do
    if pgrep -x zed-editor >/dev/null 2>&1; then
      sleep 4
      break
    fi
    sleep 0.2
  done
fi

echo "Installed zed-threads to $PREFIX"
echo "CLI binaries linked in $BIN_DIR"

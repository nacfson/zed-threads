#!/usr/bin/env bash
set -euo pipefail

PREFIX="${ZED_THREADS_HOME:-$HOME/.local/share/zed-threads}"
BIN_DIR="${ZED_THREADS_BIN_DIR:-$HOME/.local/bin}"
EXPLICIT_CONFIG_DIR=""
EXPLICIT_DATA_DIR=""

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
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

DATA_DIRS=()
if [ -n "$EXPLICIT_DATA_DIR" ]; then
  DATA_DIRS+=("$EXPLICIT_DATA_DIR")
else
  DATA_DIRS+=("$HOME/.local/share/zed" "$HOME/.var/app/dev.zed.Zed/data/zed" "$HOME/Library/Application Support/Zed")
fi

CONFIG_DIRS=()
if [ -n "$EXPLICIT_CONFIG_DIR" ]; then
  CONFIG_DIRS+=("$EXPLICIT_CONFIG_DIR")
else
  CONFIG_DIRS+=("$HOME/.config/zed" "$HOME/.var/app/dev.zed.Zed/config/zed" "$HOME/Library/Application Support/Zed")
fi

if [ -x "$PREFIX/bin/zed-thread" ]; then
  "$PREFIX/bin/zed-thread" daemon stop >/dev/null 2>&1 || true
  for c in "${CONFIG_DIRS[@]}"; do
    for d in "${DATA_DIRS[@]}"; do
      "$PREFIX/bin/zed-thread" uninstall-config \
        --zed-config-dir "$c" \
        --zed-data-dir "$d" >/dev/null 2>&1 || true
    done
  done
fi

for d in "${DATA_DIRS[@]}"; do
  rm -rf "$d/extensions/installed/zed-threads"
done

is_managed_shim() {
  local target="$1"
  [ -L "$target" ] || return 1
  local link
  link=$(readlink "$target" 2>/dev/null || true)
  case "$link" in
    "$PREFIX"/*) return 0 ;;
  esac
  grep -q "zed-threads-shim" "$target" 2>/dev/null
}

SEARCH_BIN_DIRS=("$BIN_DIR")
if [ -z "$EXPLICIT_CONFIG_DIR" ] && [ -z "$EXPLICIT_DATA_DIR" ] && [ "$BIN_DIR" != "$HOME/bin" ]; then
  SEARCH_BIN_DIRS+=("$HOME/bin")
fi

for dir in "${SEARCH_BIN_DIRS[@]}"; do
  for name in zed zed-thread; do
    target="$dir/$name"
    if is_managed_shim "$target"; then
      rm -f "$target"
    fi
  done
done

rm -rf "$PREFIX"
echo "Uninstalled zed-threads."

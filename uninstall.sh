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

if [ -x "$PREFIX/bin/zed-thread" ]; then
  "$PREFIX/bin/zed-thread" daemon --stop >/dev/null 2>&1 || true
fi

for dir in "$BIN_DIR" "$HOME/bin"; do
  for name in zed zed-thread; do
    target="$dir/$name"
    if [ -L "$target" ] && grep -q "zed-threads-shim" "$target" 2>/dev/null; then
      rm -f "$target"
    fi
  done
done

DATA_DIRS=()
if [ -n "$EXPLICIT_DATA_DIR" ]; then
  DATA_DIRS+=("$EXPLICIT_DATA_DIR")
else
  DATA_DIRS+=("$HOME/.local/share/zed" "$HOME/.var/app/dev.zed.Zed/data/zed" "$HOME/Library/Application Support/Zed")
fi

for d in "${DATA_DIRS[@]}"; do
  rm -rf "$d/extensions/installed/zed-threads"
  idx_file="$d/extensions/index.json"
  if [ -f "$idx_file" ]; then
    python3 - "$idx_file" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
data = json.loads(p.read_text(encoding="utf-8"))
if "zed-threads" in data.get("extensions", {}):
    data["extensions"].pop("zed-threads", None)
    tmp = p.with_name(".index.json.tmp")
    tmp.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    tmp.replace(p)
PY
  fi
done

CONFIG_DIRS=()
if [ -n "$EXPLICIT_CONFIG_DIR" ]; then
  CONFIG_DIRS+=("$EXPLICIT_CONFIG_DIR")
else
  CONFIG_DIRS+=("$HOME/.config/zed" "$HOME/.var/app/dev.zed.Zed/config/zed" "$HOME/Library/Application Support/Zed")
fi

for c in "${CONFIG_DIRS[@]}"; do
  if [ -d "$PREFIX/zed_threads" ]; then
    PYTHONPATH="$PREFIX" python3 - "$c/settings.json" "$c/keymap.json" <<'PY'
import pathlib, sys
from zed_threads.jsonc import unmerge_zed_keymap, unmerge_zed_settings
unmerge_zed_settings(pathlib.Path(sys.argv[1]))
unmerge_zed_keymap(pathlib.Path(sys.argv[2]))
PY
  fi
done

rm -rf "$PREFIX"
echo "Uninstalled zed-threads."

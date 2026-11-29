#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "$0")" && pwd)
PREFIX="${ZED_THREADS_HOME:-$HOME/.local/share/zed-threads}"
BIN_DIR="${ZED_THREADS_BIN_DIR:-$HOME/.local/bin}"
EXPLICIT_CONFIG_DIR=""
EXPLICIT_DATA_DIR=""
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

if [ ! -f "$ROOT/extension.wasm" ]; then
  if command -v cargo >/dev/null 2>&1 || [ -x "$HOME/.cargo/bin/cargo" ]; then
    "$ROOT/scripts/build-wasm.sh"
  else
    echo "Missing $ROOT/extension.wasm and cargo is not installed." >&2
    exit 1
  fi
fi

mkdir -p "$PREFIX/bin" "$PREFIX/zed_threads" "$BIN_DIR"
rm -rf "$PREFIX/zed_threads"
cp -R "$ROOT/zed_threads" "$PREFIX/zed_threads"
cp "$ROOT/bin/zed" "$ROOT/bin/zed-thread" "$ROOT/bin/zed-threads-launch" "$PREFIX/bin/"
chmod +x "$PREFIX/bin/zed" "$PREFIX/bin/zed-thread" "$PREFIX/bin/zed-threads-launch"
cp "$ROOT/extension.toml" "$ROOT/extension.wasm" "$PREFIX/"

ln -sf "$PREFIX/bin/zed" "$BIN_DIR/zed"
ln -sf "$PREFIX/bin/zed-thread" "$BIN_DIR/zed-thread"

if [ -d "$HOME/bin" ] && [ "$BIN_DIR" != "$HOME/bin" ] && [ -z "$EXPLICIT_CONFIG_DIR" ] && [ -z "$EXPLICIT_DATA_DIR" ]; then
  for name in zed zed-thread; do
    target="$HOME/bin/$name"
    if [ ! -e "$target" ] || grep -q "zed-threads-shim" "$target" 2>/dev/null; then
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
    done < <(PYTHONPATH="$PREFIX" python3 - "$d" <<'PY'
import pathlib, sys
from zed_threads.jsonc import read_zed_open_workspaces
for p in read_zed_open_workspaces(pathlib.Path(sys.argv[1])):
    print(p)
PY
)
  done
  "$PREFIX/bin/zed-thread" daemon --stop >/dev/null 2>&1 || true
  pkill -TERM -x zed-editor || true
  for _ in $(seq 30); do
    pgrep -x zed-editor >/dev/null 2>&1 || break
    sleep 0.2
  done
  RESTART_ZED=1
fi

MANIFEST_JSON=$(cat <<'JSON'
{
  "manifest": {
    "id": "zed-threads",
    "name": "Zed Threads",
    "version": "0.2.0",
    "schema_version": 1,
    "description": "Create, attach, inspect, message, and delete live Zed Terminal Threads and Antigravity sessions from terminal commands and MCP tools.",
    "repository": "https://github.com/nacfson/zed-threads",
    "authors": ["nacfson"],
    "lib": {
      "kind": "Rust",
      "version": "0.7.0"
    },
    "themes": [],
    "icon_themes": [],
    "languages": [],
    "grammars": {},
    "language_servers": {},
    "context_servers": {
      "zed-threads": {}
    },
    "slash_commands": {
      "threads": {
        "description": "List, create, message, or delete managed Zed agent threads",
        "requires_argument": false
      }
    },
    "snippets": null,
    "capabilities": []
  },
  "dev": false
}
JSON
)

for d in "${DATA_DIRS[@]}"; do
  ext_dir="$d/extensions/installed/zed-threads"
  mkdir -p "$ext_dir"
  cp "$ROOT/extension.toml" "$ROOT/extension.wasm" "$ext_dir/"

  idx_file="$d/extensions/index.json"
  python3 - "$idx_file" "$MANIFEST_JSON" <<'PY'
import json, pathlib, sys
idx_path = pathlib.Path(sys.argv[1])
entry = json.loads(sys.argv[2])
if idx_path.exists():
    data = json.loads(idx_path.read_text(encoding="utf-8"))
else:
    data = {"extensions": {}, "themes": {}, "icon_themes": {}, "languages": {}}
data.setdefault("extensions", {})["zed-threads"] = entry
data.setdefault("themes", {})
data.setdefault("icon_themes", {})
data.setdefault("languages", {})
idx_path.parent.mkdir(parents=True, exist_ok=True)
tmp = idx_path.with_name(".index.json.tmp")
tmp.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
tmp.replace(idx_path)
PY

  PYTHONPATH="$PREFIX" python3 - "$d" <<'PY'
import pathlib, sys
from zed_threads.jsonc import configure_zed_terminal_threads
from zed_threads.prune import is_zed_running
configure_zed_terminal_threads(pathlib.Path(sys.argv[1]), zed_running=is_zed_running())
PY
done

LAUNCHER="$PREFIX/bin/zed-threads-launch"
for c in "${CONFIG_DIRS[@]}"; do
  mkdir -p "$c"
  PYTHONPATH="$PREFIX" python3 - "$c/settings.json" "$c/keymap.json" "$LAUNCHER" <<'PY'
import pathlib, sys
from zed_threads.jsonc import merge_zed_keymap, merge_zed_settings
merge_zed_settings(pathlib.Path(sys.argv[1]), sys.argv[3])
merge_zed_keymap(pathlib.Path(sys.argv[2]))
PY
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
echo "CLI shims linked in $BIN_DIR"

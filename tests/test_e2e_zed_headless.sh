#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
if ! command -v flatpak >/dev/null 2>&1 || ! flatpak info dev.zed.Zed >/dev/null 2>&1; then
  echo "SKIP: Flatpak dev.zed.Zed not installed."
  exit 0
fi
if ! command -v gnome-shell >/dev/null 2>&1 || ! command -v dbus-run-session >/dev/null 2>&1; then
  echo "SKIP: headless gnome-shell / dbus-run-session not installed."
  exit 0
fi

# Flatpak exposes $HOME (filesystems=home), not /tmp, so isolate inside ~/.cache.
mkdir -p "$HOME/.cache"
WORK=$(mktemp -d "$HOME/.cache/zed-threads-e2e-XXXXXX")
cleanup() {
  fusermount3 -u "$WORK/runtime/gvfs" 2>/dev/null || true
  sleep 0.5
  rm -rf "$WORK" 2>/dev/null || { sleep 2; rm -rf "$WORK" 2>/dev/null || true; }
}
trap cleanup EXIT

PREFIX="$WORK/prefix"
BIN_DIR="$WORK/bin"
CFG_DIR="$WORK/config/zed"
DATA_DIR="$WORK/data/zed"
PROJ_DIR="$WORK/project"
mkdir -p "$CFG_DIR" "$DATA_DIR" "$PROJ_DIR" "$WORK/runtime" "$WORK/state"
chmod 700 "$WORK/runtime"

"$REPO_ROOT/install.sh" \
  --prefix "$PREFIX" \
  --bin-dir "$BIN_DIR" \
  --zed-config-dir "$CFG_DIR" \
  --zed-data-dir "$DATA_DIR" \
  --no-restart-zed >/dev/null

test -x "$PREFIX/bin/zed-thread"
test -x "$PREFIX/bin/zed-threads-launch"
test -L "$BIN_DIR/zed"
test -L "$BIN_DIR/zed-thread"
test -f "$DATA_DIR/extensions/installed/zed-threads/extension.wasm"
test -f "$DATA_DIR/extensions/installed/zed-threads/extension.toml"
test -f "$DATA_DIR/extensions/index.json"
test -f "$CFG_DIR/settings.json"
"$BIN_DIR/zed-thread" --version >/dev/null

cat > "$PROJ_DIR/README.md" <<'EOF'
# E2E probe project
EOF

# Run isolated headless Wayland compositor and boot Flatpak Zed against isolated XDG dirs.
env \
  -u DISPLAY \
  -u WAYLAND_DISPLAY \
  XDG_CONFIG_HOME="$WORK/config" \
  XDG_DATA_HOME="$WORK/data" \
  XDG_CACHE_HOME="$WORK/cache" \
  XDG_STATE_HOME="$WORK/state" \
  XDG_RUNTIME_DIR="$WORK/runtime" \
  dbus-run-session -- bash -c '
    set -u
    work=$1
    proj=$2
    gnome-shell --headless --wayland --no-x11 --virtual-monitor 1280x800 > "$work/gnome.log" 2>&1 &
    gs_pid=$!
    for _ in $(seq 40); do
      if [ -e "$work/runtime/wayland-0" ]; then
        break
      fi
      sleep 0.25
    done
    export WAYLAND_DISPLAY=wayland-0
    flatpak run \
      --command=/app/libexec/zed-editor \
      dev.zed.Zed --user-data-dir "$work/data/zed" "$proj" > "$work/zed-stdout.log" 2>&1 &
    zed_pid=$!

    for _ in $(seq 60); do
      if [ -f "$work/data/zed/logs/Zed.log" ] && grep -qE "worktree diagnostics|Using GPU|set status on client" "$work/data/zed/logs/Zed.log" 2>/dev/null; then
        sleep 3
        break
      fi
      sleep 0.5
    done

    kill "$zed_pid" 2>/dev/null || true
    wait "$zed_pid" 2>/dev/null || true
    kill "$gs_pid" 2>/dev/null || true
    wait "$gs_pid" 2>/dev/null || true
  ' _ "$WORK" "$PROJ_DIR"

ZED_LOG="$DATA_DIR/logs/Zed.log"
if [ ! -f "$ZED_LOG" ]; then
  echo "FAIL: Zed.log was not created at $ZED_LOG" >&2
  cat "$WORK/zed-stdout.log" >&2 || true
  exit 1
fi

echo "=== Headless Zed.log ==="
cat "$ZED_LOG"

if ! grep -q "extensions updated. loading 1" "$ZED_LOG"; then
  echo "FAIL: Zed did not report loading zed-threads extension" >&2
  exit 1
fi
if grep -iE "zed-threads.*(error|failed|panicked)|failed to load extension.*zed-threads|did not contain a valid zed extension" "$ZED_LOG"; then
  echo "FAIL: Zed reported an error loading zed-threads extension" >&2
  exit 1
fi

echo "PASS: Isolated headless Flatpak Zed started cleanly with zed-threads extension and settings."

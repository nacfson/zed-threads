# zed-threads

Zed plugin, ACP v2 hub, MCP context server, and CLI wrapper for creating, driving, and deleting agent threads from terminal commands.

Stock Zed exposes no native CLI or extension API for deleting live entries in `sidebar_threads` while the editor is open. This repository pairs a Rust WebAssembly Zed plugin with a host session hub and a `zed` CLI shim so any terminal shell or active agent session can spawn, inspect, message, render, and delete worker threads anywhere.

## Install

```bash
git clone https://github.com/nacfson/zed-threads.git
cd zed-threads
./install.sh
```

`install.sh` ships a prebuilt `extension.wasm` component compiled for `wasm32-wasip2`, so target machines need only Python 3. It installs the Zed plugin, merges `agent_servers` and `context_servers` into Zed `settings.json`, binds `ctrl-alt-shift-t` in `keymap.json` to open a `zed-threads` tab, sets `zed-threads` as the default external agent in Zed's SQLite state, and links `zed` and `zed-thread` into `~/.local/bin`.

When Zed is already running, `install.sh` gracefully restarts Zed onto its open workspaces so the updated settings and default agent selection take effect right away. Pass `./install.sh --no-restart-zed` to skip restarting Zed during installation.

Ensure `~/.local/bin` precedes system Zed binaries on `PATH`. On Flatpak Zed hosts, [bin/zed-threads-launch](bin/zed-threads-launch) automatically crosses from the sandbox to the host via `flatpak-spawn --host`.

## Terminal commands

Any flag other than `thread` or `threads` forwards straight to the real Zed executable.

```bash
# Create a thread and open a 1-to-1 live tab in Zed's Agent Panel
TID=$(zed thread create -b shell -t "tests" --wait -p "pytest -q")

# Create a headless thread without triggering zed://agent
HID=$(zed thread create -b agy -t "bg-task" --no-open -p "Summarize git status")

# List active and completed threads
zed thread ls

# Send another turn to an existing thread
zed thread send "$TID" "git status -s"

# Read recent output
zed thread logs "$TID" -n 50

# Re-open or replay a thread transcript into a fresh Zed Agent Panel tab
zed thread open "$HID"

# Stop processes, release attached Zed terminals, mark [deleted], and remove the thread
zed thread delete "$TID"
```

Supported backends are `shell`, `agy`, `claude`, `codex`, `opencode`, and `acp`. Every worker process inherits `ZED_THREAD_ID` and `PATH` pointing at the `zed` shim, so an agent inside one thread can spawn and delete sibling or child threads with `zed thread create` and `zed thread delete`. Deleting a parent thread stops and removes all descendant threads recursively.

## Live Zed panel sync

When Zed is running, `zed thread create` triggers `zed://agent` automatically unless `--no-open` or `ZED_THREADS_NO_OPEN=1` is set. Zed spawns or reuses the `zed-threads` ACP bridge process, and the hub binds one dedicated ACP session to that CLI thread and updates its sidebar title via `session_info_update`.

- **Shell threads.** Live commands execute inside Zed-owned terminal cards via ACP `terminal/create`, mirror output into thread logs, and stay attached until `zed thread delete` sends `terminal/kill` and `terminal/release`.
- **Agent threads.** Backends such as `agy`, `claude`, `codex`, `opencode`, and `acp` stream user prompts, tool calls, and assistant replies directly into Zed's Agent Panel in real time.
- **Re-opening threads.** Running `zed thread open <id>` opens a new Agent Panel tab and replays the saved `.events.jsonl` transcript into that session.
- **Deletion markers.** Because Zed's extension host offers no live SQLite sidebar delete API, `zed thread delete` marks the bound session title with `[deleted] <title>` in Zed while terminating child processes and terminals.

## Zed plugin and ACP bridge

The Rust extension in [src/lib.rs](src/lib.rs) and the host ACP bridge expose three integration points.

- **MCP context server.** Exposes `thread_create`, `thread_list`, `thread_send`, `thread_logs`, and `thread_delete` tools to Zed native and external agents.
- **Slash command.** Adds `/threads` in the Agent Panel for listing, creating, messaging, inspecting logs, and deleting threads.
- **Keybinding and ACP bridge.** Registers `zed-threads` in `settings.json` and maps `ctrl-alt-shift-t` in `keymap.json` to launch a new `zed-threads` thread in the Agent Panel.

## Offline Zed SQLite cleanup

While Zed is closed, remove archived or deleted sidebar items and orphaned subagent rows from Zed's own databases with `prune`.

```bash
zed thread prune --dry-run
zed thread prune
```

`prune` checks whether Zed is running before modifying `sidebar_threads` or `threads.db` and deletes matching `parent_id` descendants together.

## Development and tests

```bash
./scripts/build-wasm.sh
ZED_THREADS_NO_OPEN=1 python3 -m unittest tests/test_unit.py tests/test_e2e_protocols.py -v
./tests/test_e2e_zed_headless.sh
```

## Uninstall

```bash
./uninstall.sh
```

# zed-threads

Zed plugin, ACP v2 hub, MCP context server, and CLI wrapper for creating, driving, and deleting agent threads from terminal commands.

Stock Zed exposes no native CLI or extension API for deleting live entries in `sidebar_threads` while the editor is open. This repository pairs a Rust WebAssembly Zed plugin with a host session hub and a `zed` CLI shim so any terminal shell or active agent session can spawn, inspect, message, and delete worker threads anywhere.

## Install

```bash
git clone https://github.com/nacfson/zed-threads.git
cd zed-threads
./install.sh
```

`install.sh` ships a prebuilt `extension.wasm` component compiled for `wasm32-wasip2`, so target machines need only Python 3. It installs the Zed plugin, merges `agent_servers` and `context_servers` into Zed `settings.json`, and links `zed` and `zed-thread` into `~/.local/bin`.

Ensure `~/.local/bin` precedes system Zed binaries on `PATH`. On Flatpak Zed hosts, [bin/zed-threads-launch](bin/zed-threads-launch) automatically crosses from the sandbox to the host via `flatpak-spawn --host`.

## Terminal commands

Any flag other than `thread` or `threads` forwards straight to the real Zed executable.

```bash
# Create a thread and capture its ID
TID=$(zed thread create -b shell -t "tests" --wait -p "pytest -q")

# List active and completed threads
zed thread ls

# Send another turn to an existing thread
zed thread send "$TID" "git status -s"

# Read recent output
zed thread logs "$TID" -n 50

# Stop processes, release attached Zed terminals, and delete the thread
zed thread delete "$TID"
```

Supported backends are `shell`, `agy`, `claude`, `codex`, `opencode`, and `acp`. Every worker process inherits `ZED_THREAD_ID` and `PATH` pointing at the `zed` shim, so an agent inside one thread can spawn and delete sibling or child threads with `zed thread create` and `zed thread delete`. Deleting a parent thread stops and removes all descendant threads recursively.

## Zed plugin and ACP bridge

The Rust extension in [src/lib.rs](src/lib.rs) registers two Zed capabilities.

- **MCP context server.** Exposes `thread_create`, `thread_list`, `thread_send`, `thread_logs`, and `thread_delete` tools to Zed native and external agents.
- **Slash command.** Adds `/threads` in the Agent Panel for quick listing, creation, messaging, log inspection, and deletion.
- **ACP bridge.** Registers the `zed-threads` external agent profile in `settings.json`. When active in Zed's Agent Panel, `shell` threads render live Zed-owned terminal cards via ACP `terminal/create` and remove them via `terminal/kill` and `terminal/release` on `zed thread delete`.

## Offline Zed SQLite cleanup

While Zed is closed, remove archived sidebar items or orphaned subagent rows from Zed's own databases:

```bash
zed thread prune --dry-run
zed thread prune
```

`prune` checks whether Zed is running before modifying `sidebar_threads` or `threads.db` and deletes matching `parent_id` descendants together.

## Development and tests

```bash
./scripts/build-wasm.sh
python3 -m unittest tests/test_unit.py -v
python3 -m unittest tests/test_e2e_protocols.py -v
./tests/test_e2e_zed_headless.sh
```

## Uninstall

```bash
./uninstall.sh
```

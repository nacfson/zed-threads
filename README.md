# zed-threads

Zed plugin, session hub, MCP context server, and CLI wrapper for creating, driving, attaching, and deleting native Zed Terminal Threads from terminal commands.

Stock Zed exposes no native CLI or extension API for spawning or deleting live entries in `sidebar_terminal_threads` from outside the editor. This repository pairs a Rust WebAssembly Zed plugin with an isolated `tmux` session hub and a `zed` CLI shim so any terminal shell or active agent session can open real interactive Antigravity or shell Terminal Threads in Zed and remove them cleanly on delete.

## Install

```bash
git clone https://github.com/nacfson/zed-threads.git
cd zed-threads
./install.sh
```

`install.sh` ships a prebuilt `extension.wasm` component compiled for `wasm32-wasip2`, so target machines need only Python 3 and `tmux`. It installs the Zed plugin, configures `agent.terminal_init_command` and `context_servers` in Zed `settings.json`, binds `ctrl-alt-shift-t` to `agent::NewTerminalThread` in `keymap.json`, and links `zed` and `zed-thread` into `~/.local/bin`.

By default `install.sh` leaves any running Zed process untouched so editor windows and terminals reload settings in place. Pass `--restart-zed` when running outside Zed to restart the editor and clean stale `sidebar_threads` entries offline.

Ensure `~/.local/bin` precedes system Zed binaries on `PATH`. On Flatpak Zed hosts, [bin/zed-threads-launch](bin/zed-threads-launch) automatically crosses from the sandbox to the host via `flatpak-spawn --host`.

## Terminal commands

Any flag other than `thread` or `threads` forwards straight to the real Zed executable.

```bash
# Create an interactive Antigravity session inside a live Zed Terminal Thread
TID=$(zed thread create -C ~/Projects/my-repo -t "antigravity")

# Create a stateful shell Terminal Thread and run an initial command
SID=$(zed thread create -b shell -t "tests" --wait -p "pytest -q")

# Create a headless worker without triggering a Zed UI tab
HID=$(zed thread create -b agy --no-open -p "Summarize git status")

# List managed threads
zed thread ls

# Send another turn to an existing thread
zed thread send "$SID" "git status -s"

# Read captured session output
zed thread logs "$TID" -n 50

# Attach from any terminal or open an unattached thread in Zed
zed thread attach "$HID"
zed thread open "$HID"

# Kill the session and close the live Zed Terminal Thread immediately
zed thread delete "$TID" "$SID"
```

When no `-b` flag is given, `zed thread create` defaults to `agy` if the `agy` CLI is installed and falls back to `shell` otherwise. Supported backends are `agy`, `shell`, `claude`, `codex`, `opencode`, and `acp`. Every session scrubs inherited parent-agent tokens such as `ANTIGRAVITY_*` and `CLAUDECODE` and exports `ZED_THREAD_ID`, so agents inside one thread can spawn and delete sibling or child threads recursively.

## Live Zed Terminal Threads

Each session runs inside a dedicated `tmux` server using `state_dir/tmux.sock` with the `tmux` status bar disabled so Zed renders a native Terminal Thread card.

- **Zero-click UI attach.** When Zed is running and `--no-open` or `ZED_THREADS_NO_OPEN=1` is not set, creating a thread focuses Zed if another window is active, sends `ctrl-alt-shift-t` to open a new Zed Terminal Thread, and claims `agent.terminal_init_command` to `exec` `zed-threads-launch attach` inside that tab.
- **Manual tabs stay clean.** Clicking `+` for a manual Terminal Thread in Zed sees an empty attach queue, receives a no-op `:` from `terminal-init`, and starts a normal user shell.
- **Live sidebar removal.** Running `zed thread delete` kills the underlying `tmux` session so the attached PTY exits with status `0`. Zed detects the clean exit, closes the Terminal Thread pane, and removes its row from `sidebar_terminal_threads` while the editor stays open.

## Zed plugin and MCP server

The Rust extension in [src/lib.rs](src/lib.rs) exposes two extension capabilities alongside the host hub.

- **MCP context server.** Exposes `thread_create`, `thread_list`, `thread_send`, `thread_logs`, and `thread_delete` tools to Zed agents.
- **Slash command.** Adds `/threads` in the Agent Panel for quick listing, creation, messaging, log inspection, and deletion.

## Focus behaviour (default: never steal focus)

`zed thread create` starts the session immediately but **does not** open the Zed
pane right away. The native Terminal Thread is bound the next time Zed is the
focused window and you have been idle for ~0.8s, so nothing drags your desktop
away from what you were doing.

```bash
zed thread create -C ~/repo -t task          # deferred bind (default)
zed thread open thr_... --defer              # queue an existing thread
zed thread create --now -C ~/repo -t task    # old behaviour: focus Zed immediately
```

Deferred threads show `defer` in `zed thread ls`; the hub logs
`bound deferred thread <id>` when the pane actually opens.
`ZED_THREADS_FOCUS_POLICY=now` restores the old default,
`ZED_THREADS_BIND_IDLE_MS` tunes the idle gate, and `ZED_THREADS_BIND_WATCH=0`
disables the watcher.

## Offline Zed SQLite cleanup

While Zed is closed, remove archived or legacy `sidebar_threads` entries, `sidebar_terminal_threads` rows, and orphaned `threads.db` subagents with `prune`.

```bash
zed thread prune --dry-run
zed thread prune
```

`prune` checks whether Zed is running before writing to Zed SQLite databases and deletes matching `parent_id` descendants together.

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

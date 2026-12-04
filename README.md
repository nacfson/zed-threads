# zed-threads

Local broker daemon, MCP server, Zed extension, and CLI for running background coding agents (`claude`, `codex`, `opencode`, `agy`, `shell`) across workspaces and git worktrees, attaching live from Zed Terminal Threads, and approving risky actions locally without stealing editor focus.

## Architecture

- **Single Rust binary (`zed-thread`)**: runs the local background broker daemon, the `zed` CLI passthrough shim (via symlink `zed -> zed-thread`), the `stdio` MCP proxy for Zed's extension, and local management commands.
- **No `tmux`, no Python, no ACP**: runs structured JSON streaming CLIs (`claude`, `codex`, `opencode`) directly and uses an embedded PTY (`portable-pty`) for interactive shells and non-probing TUIs.
  - **PTY driver limits**: the PTY driver is a raw byte relay, not a full terminal emulator. Interactive shells and standard TUIs (`nvim`, `top`) work, but TUIs that block waiting for terminal query replies (such as DA2 `ESC[>c`) will hang in the PTY driver and require a structured JSON CLI driver instead.
- **Focus-safe deferred auto-bind**: new sessions default to deferred UI binding (`ui_bind = pending`) and never invoke `zed <path>` or steal desktop focus. A background watcher inside the daemon waits until Zed is running, focused, unlocked, and idle (default `800ms`), then triggers `Ctrl+Alt+Shift+T` (`agent::NewTerminalThread`) and binds the new Terminal Thread via an ephemeral one-shot `terminal-init` claim ticket so manually opened terminals are never hijacked. Pass `--no-open` (or `open: false` / `ZED_THREADS_NO_OPEN=1`) to skip auto-binding, or pull any session manually with `zed thread attach <id>`.
- **Local-only security & approvals**: the daemon listens only on `127.0.0.1:<port>` (default `17321`) with a single owner-only password file (`broker.token`, `0600`) and `Host`/`Origin` checks. Remote agents (such as Hermes) connect over your own encrypted tunnel (dev-tunnel, Tailscale Serve, or SSH port-forward). Risky actions (`session.delete`, `workspace.remove_worktree`) pause with `pending_approval` and can **only** be allowed, rejected, or revised from your local terminal — never over HTTP/MCP.

## Install

Requires Rust (`cargo`) to build the native broker binary on macOS or Linux (native & Flatpak Zed). A prebuilt `extension.wasm` (`wasm32-wasip2`) is included.

```bash
git clone https://github.com/nacfson/zed-threads.git
cd zed-threads
./install.sh
```

`install.sh` builds `broker/Cargo.toml` in release mode, installs `zed-thread`, `zed` (symlink), and `zed-threads-launch` into `~/.local/share/zed-threads/bin`, links `zed` and `zed-thread` into `~/.local/bin`, installs the Zed WASM extension, and registers `context_servers.zed-threads`, `agent.terminal_init_command`, and the `ctrl-alt-shift-t` -> `agent::NewTerminalThread` keybinding in Zed's `settings.json` / `keymap.json` without restarting a running Zed window (pass `--restart-zed` to opt in).

Ensure `~/.local/bin` precedes system Zed binaries on `PATH`. On Flatpak Zed hosts, [bin/zed-threads-launch](bin/zed-threads-launch) automatically crosses to the host via `flatpak-spawn --host`.

## Connecting Remote Agents (e.g. Hermes)

1. Start the local broker daemon **from a logged-in desktop/GUI session** and print your local password:

```bash
zed-thread daemon start
zed-thread token show
```

> **Launch context note:** Start `zed-thread daemon start` from a local GUI/desktop terminal session rather than an SSH-born shell when running real authenticated agent turns (`claude`, `agy`, etc.). Keychain / desktop keyring credentials and OAuth sessions are typically unavailable from headless SSH contexts (for example, `claude auth status` reports `loggedIn: false` and `agy` prompts for OAuth login and times out).

2. Forward `127.0.0.1:17321` over an encrypted tunnel you control (for example SSH `ssh -R 17321:127.0.0.1:17321 ...`, Tailscale Serve, or VS Code/dev-tunnel).
3. Point Hermes (or any Streamable HTTP MCP client) at `http://127.0.0.1:17321/mcp` with header `Authorization: Bearer <password>`.
4. Rotate the password anytime with:

```bash
zed-thread token rotate
```

## Terminal commands

Any `zed` invocation other than `zed thread ...` or `zed threads ...` passes straight through to the real Zed executable.

```bash
# Manage workspaces and git worktrees
zed-thread workspace create --git-worktree --repo-path ~/Projects/my-repo --branch-slug feat-fix
zed-thread workspace list

# Create a background agent session (focus-safe deferred auto-bind by default; pass --no-open to skip)
SID=$(zed thread create -b claude -C ~/Projects/my-repo -t "fix-bug")
BG=$(zed thread create -b shell -C ~/Projects/my-repo --no-open)

# Open a session in a Zed Terminal Thread (focus-safe by default; --defer queues for watcher; --now activates Zed locally)
zed thread open "$SID"
zed thread open "$SID" --defer
zed thread open "$SID" --now

# Diagnose desktop focus, lock, idle time, and shortcut injection readiness (local, no daemon needed)
zed thread focus
zed thread focus --json

# Create a shell session and run an initial command
SH=$(zed thread create -b shell -C ~/Projects/my-repo --wait -p "cargo test")

# Send follow-up turns, steer, or interrupt
zed-thread turn send "$SID" "Add a regression test for the edge case"
zed-thread turn steer "$SID" "Keep changes minimal" --interrupt-active
zed-thread turn interrupt "$SID"

# Inspect sessions and recent output
zed thread ls
zed thread logs "$SID" -n 50

# Attach live from any Zed Terminal Thread (interactive stdin + resize for PTY sessions; Ctrl-] detaches; Ctrl-C interrupts JSON turns; session delete exits 0)
zed thread attach "$SID"

# Non-blocking snapshot (also used automatically by Zed's /threads attach slash command)
zed thread attach "$SID" --snapshot

# Review and resolve pending human approvals (local CLI only)
zed-thread approval list
zed-thread approval allow <approval_id>
zed-thread approval reject <approval_id> --note "Not ready yet"
zed-thread approval revise <approval_id> --note "Keep the branch, delete only the session"

# Delete a session (or trigger approval flow when called remotely)
zed thread delete "$SID"
```

Supported backends: `claude`, `codex`, `opencode`, `agy`, and `shell`. Every spawned process scrubs parent-agent tokens (`ANTIGRAVITY_*`, `CLAUDECODE`, `ZED_THREADS_STATE_DIR`) and exports `ZED_THREAD_ID`, allowing child sessions to coordinate cleanly without leaking broker internals.

> **`agy` backend note:** `agy` currently hangs under the PTY driver because its TUI blocks waiting for a DA2 terminal reply (`ESC[>c`). Migrating `agy` to the structured `json_cli` driver (`agy -p … --output-format stream-json`) is tracked and pending a captured `stream-json` sample from a logged-in shell.

## Zed extension & MCP tools

- **MCP tools** (exposed via `http://127.0.0.1:17321/mcp` and Zed's `stdio` proxy):
  - Workspaces: `workspace_create`, `workspace_list`, `workspace_remove`
  - Sessions & turns: `session_create`, `session_list`, `session_status`, `session_open`, `session_delete`, `turn_send`, `turn_steer`, `turn_interrupt`, `events_read`, `approval_list`
  - Legacy aliases: `thread_create`, `thread_list`, `thread_open`, `thread_send`, `thread_logs`, `thread_delete`
  - `approval_resolve` is intentionally **not** exposed as an MCP tool or HTTP endpoint.
- **Slash command (`/threads`)**: quick access to `ls`, `create`, `send`, `logs`, `attach` (snapshot), `approvals`, and `delete` inside Zed's Agent Panel.

## Offline Zed SQLite cleanup

While Zed is closed, clean archived or orphaned `sidebar_threads`, `sidebar_terminal_threads`, and `threads.db` subagents with:

```bash
zed thread prune --dry-run
zed thread prune
```

`prune` refuses to write while Zed is running.

## Development and tests

```bash
# Build and test the native broker
cargo test --manifest-path broker/Cargo.toml
cargo clippy --manifest-path broker/Cargo.toml --all-targets -- -D warnings

# Rebuild the Zed WASM extension
./scripts/build-wasm.sh

# Optional headless Flatpak Zed smoke test (when Flatpak Zed + gnome-shell are available)
./tests/test_e2e_zed_headless.sh
```

Note: `extension.wasm` embeds `rustc` and `CARGO_HOME` registry paths in panic/debug metadata, so rebuilding on a different Rust toolchain version or `CARGO_HOME` produces a minor byte-size difference even for identical `src/lib.rs`.

## Uninstall

```bash
./uninstall.sh
```

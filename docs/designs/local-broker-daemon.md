# Editor-Agnostic Local Broker Daemon

*   **Author:** nacfson
*   **Status:** Proposed
*   **Date:** 2026-12-01

--------------------------------------------------------------------------------

## Overview

This design specifies a standalone Rust **Local Broker Daemon** (`broker/`) inside [nacfson/zed-threads](https://github.com/nacfson/zed-threads) that decouples background coding-agent execution from any single editor or remote orchestrator. Remote agents—starting with [Hermes Agent](https://github.com/NousResearch/hermes-agent) over an encrypted dev-tunnel, Tailscale Serve, or SSH port-forward—and local CLI/Zed tools connect to one loopback HTTP/SSE MCP endpoint (`127.0.0.1:<port>`).

The daemon owns local workspaces and git worktrees, persistent coding-agent sessions, turn queues, append-only event/PTY logs with lossless cursors, and a local-only human approval queue (`Allow` / `Reject` / `Revise`). Stock Zed integrates passively via read-only SQLite discovery, pull-only terminal attach (`zed thread attach <id>`), the existing WASM `/threads` slash command, and offline SQLite `prune`—with zero window focus stealing and zero OS synthetic input.

## The Problem

Current local automation in `nacfson/zed-threads` (Python under `zed_threads/` plus a `wasm32-wasip2` Zed extension in [src/lib.rs](../../src/lib.rs)) is coupled to Zed workarounds and POSIX `tmux`, creating four operational problems for remote agents like Hermes:

1.  **Missing Zed runtime control API:** Stock Zed has no background RPC API. Every `zed` CLI `Open` request unconditionally calls `cx.activate(true)` and steals window focus; Zed's WASM extension API cannot open sidebar threads, read unsaved buffers, or run editor tasks; and Zed's `ThreadMetadataStore` caches `sidebar_threads` in memory rather than reacting to external SQLite writes (see [Zed Runtime Control RFC (#62759)](https://github.com/zed-industries/zed/discussions/62759) and [Zed Visual Extension RFC (#53403)](https://github.com/zed-industries/zed/discussions/53403)).
2.  **Focus stealing and OS synthetic input workarounds:** Existing automation in [zed_threads/hub.py](../../zed_threads/hub.py) and [zed_threads/zed_bin.py](../../zed_threads/zed_bin.py) relies on `/dev/uinput` (Linux) and Accessibility permissions (macOS) to inject synthetic keystrokes (`ctrl-alt-shift-t`), plus `tmux`-only session wrapping.
3.  **Fragile turn detection:** Driving interactive coding CLIs (`claude`, `codex`, `agy`, `opencode`) via `tmux` screen-scraping (`_wait_tui_settle` in [zed_threads/backends.py](../../zed_threads/backends.py)) cannot distinguish "still thinking" from "finished," loses structured tool-call events, and cannot cancel in-flight work cleanly.
4.  **No remote MCP endpoint or human approval gate:** Existing `zed-threads` exposes only a local Unix-socket RPC and stdio MCP server with no loopback Streamable HTTP/SSE endpoint for Hermes and no human approval queue for destructive broker actions.

The solution replaces the Python hub with a single standalone Rust daemon that runs coding-agent CLI commands directly in the background, stores structured state in SQLite, serves one authenticated loopback HTTP/SSE MCP endpoint, and integrates with Zed strictly through read-only discovery and pull-only terminal attach.

## Goals

*   **Standalone native daemon:** Ship one Rust binary (`broker/`) alongside the existing root `wasm32-wasip2` Zed extension (`extension.wasm`), managing workspaces, git worktrees, sessions, turn queues, bounded append-only logs, and human approvals across editor and client restarts.
*   **Zero focus stealing:** Never force window activation, switch tabs, or use `/dev/uinput`, macOS Accessibility, or foreground GUI scripting.
*   **Direct terminal execution (no ACP):** Run coding-agent CLIs directly via native headless JSON streaming modes (`claude`, `codex`, `opencode`) and a `portable-pty` fallback (`agy`, `shell`, interactive TUIs), without Agent Client Protocol (ACP) multiplexing or external ACP wrapper binaries.
*   **Structured `Workspace -> Session -> Turn -> Event` lifecycle:** Provide queued turns, explicit driver capability flags, lossless event/byte cursors, push completion notifications, and a streaming `zed thread attach <id>` command so users can observe live progress inside a Zed Terminal Thread.
*   **Simple, secure loopback control plane for Hermes:** Expose one official MCP Streamable HTTP/SSE server bound strictly to `127.0.0.1:<port>` (reached by Hermes over encrypted dev-tunnel, Tailscale Serve, or SSH port-forward) protected by one persisted owner-only bearer password and `Host`/`Origin` validation.
*   **Local-only approval governance:** Gate configured destructive broker actions with `Allow` / `Reject` / `Revise` and a configurable fail-closed TTL, where resolution is **only** performed locally via CLI (`zed-thread approval ...`) against SQLite—never exposed as an HTTP route or MCP tool to Hermes.
*   **Passive Zed integration & backward compatibility:** Provide read-only SQLite discovery of Zed workspaces and left-sidebar threads, offline SQLite `prune`, backward-compatible `zed thread` CLI subcommands (`create`, `ls`, `send`, `logs`, `status`, `attach`, `delete`, `prune`), `/threads` WASM slash commands, and `thread_*` MCP tool aliases on **macOS and Linux (native & Flatpak)** in Phase 1.

## Non-Goals

*   **Modifying or forking stock Zed:** Phase 1 targets stock Zed installations without custom patches.
*   **Agent Client Protocol (ACP) support:** Both editor ACP multiplexing and daemon-only ACP drivers (including legacy `-b acp`) are out of scope; coding CLIs are invoked directly.
*   **`Zed-MCP` consolidation in Phase 1:** `nacfson/Zed-MCP` is not mounted in this workspace and has no verified tool inventory; compatible tools will be added in a follow-up phase once inventoried.
*   **Native Windows support in Phase 1:** Phase 1 targets macOS and Linux (native and Flatpak) while using portable Rust crates (`portable-pty`, `dirs`, `rusqlite`) so Windows ConPTY/ACLs/Job-Objects/installer parity can follow in Phase 2.
*   **Direct unencrypted LAN HTTP or cloud relay servers:** All execution and state stay local on the workstation; remote access rides over user-managed encrypted tunnels (dev-tunnel, Tailscale Serve, SSH).
*   **In-turn agent tool interception or OS sandboxing:** Phase-1 governance gates broker-level API actions (not individual tool calls inside one-shot CLI turns), and child agents run under the same OS user account unless the user runs the broker inside a container/VM.
*   **Interactive TUI inside `attach` or MCP form elicitation:** Phase-1 `attach` is a streaming event formatter / raw PTY passthrough, and approvals use one canonical local CLI resolution flow.

## Open Questions

*   **Question 1 (`Zed-MCP` follow-up inventory):** Once `nacfson/Zed-MCP` is mounted or its tool list is provided, which tools fit within stock Zed's read-only/headless boundaries for Phase 2?

## Critical User Journeys (CUJs)

### CUJ 1: Remote Headless Task Delegation from Hermes in a Git Worktree

*   **Given:** The Local Broker Daemon is running on the developer's workstation (`127.0.0.1:17321`), an encrypted dev-tunnel / Tailscale Serve / SSH forward exposes port `17321` to Hermes, and Hermes has the persisted requester password in `~/.hermes/.env`.
*   **When:** Hermes calls `workspace_create` (git worktree within `allowed_workspace_roots`), starts a `claude` or `codex` session with a named profile preset, and calls `turn_send`.
*   **Then:** The broker creates the git worktree without activating any editor window, runs the CLI silently with scrubbed parent-agent environment variables, persists structured `SessionEvent` entries, and pushes completion via SSE/MCP with the final reply and exit code.

### CUJ 2: Passive Zed Discovery and Live Progress Observation

*   **Given:** Zed is running with open workspaces and native left-sidebar threads while the user works in another application.
*   **When:** Hermes calls `workspace_list` / `zed_threads_list`, starts a broker session targeting one of those workspaces, and the user later switches to Zed and runs `zed thread attach <id>` in a Zed Terminal Thread (or `/threads attach <id>` in Zed's Agent Panel).
*   **Then:** The broker discovers Zed workspaces and left-sidebar thread summaries read-only from Zed's SQLite DBs without stealing focus, runs the session in the background, streams live formatted progress (or raw PTY I/O) into the Zed Terminal Thread (`Ctrl-C` interrupts the active turn; deleting the session causes `attach` to exit with status `0` so Zed closes the tab), and `/threads attach <id>` returns immediately with a recent event snapshot plus the attach command.

### CUJ 3: Local-Only Human Governance (`Allow` / `Reject` / `Revise`)

*   **Given:** `policy.json` gates destructive broker actions (such as `session.delete` and `workspace.remove_worktree`) with a configurable fail-closed TTL (default 15 minutes), and Hermes invokes a gated MCP tool.
*   **When:** The broker inserts a `Pending` row into `broker.db` (`approvals` table), emits an `ApprovalRequested` event on the SSE stream, and returns immediately to Hermes with `{ "status": "pending_approval", "approval_id": "apr_..." }`.
*   **Then:**
    *   Hermes cannot resolve the approval (no `approval_resolve` MCP tool or HTTP route exists).
    *   If the user runs `zed-thread approval allow <id>` locally before TTL expiry, SQLite atomically transitions `Pending -> Allowed` and executes the action.
    *   If the user runs `zed-thread approval reject <id>` or the TTL expires unanswered, the action fails closed (`Rejected` / `TimedOut`) and emits `ApprovalResolved`.
    *   If the user runs `zed-thread approval revise <id> --note "..."`, the pending action is cancelled and the `revision_note` is emitted in `ApprovalResolved` for Hermes to act on.

### CUJ 4: Backward-Compatible `zed thread` CLI, `/threads` Slash Command, and Offline `prune`

*   **Given:** A user has installed the updated multi-call Rust binary (`zed` / `zed-thread` symlinks) and rebuilt Zed WASM extension (`extension.wasm`).
*   **When:** The user runs `zed thread create`, `ls`, `send`, `logs`, `status`, `attach`, `delete`, invokes `/threads` in Zed, or runs `zed thread prune` while Zed is closed.
*   **Then:** Preserved commands and `thread_*` MCP aliases route through the Rust broker daemon with backward-compatible JSON shapes; deprecated focus-stealing commands (`open`, `focus`, `terminal-init`, `-b acp`) print clear migration notices; and offline `prune` verifies Zed is not running before cleaning archived/orphaned rows from Zed's SQLite DBs.

## Technical Plan (Architecture)

### High-Level Architecture

Root [Cargo.toml](../../Cargo.toml) stays untouched as the `wasm32-wasip2` Zed extension crate (`src/lib.rs` -> `extension.wasm`). The entire native daemon, MCP server, Zed SQLite module, and multi-call CLI live in a single Rust crate at `broker/Cargo.toml` with five internal modules (`core`, `drivers`, `zed`, `mcp`, `cli`).

```text
+------------------------------------------------------------------------------+
|                            Northbound Clients                                |
|  Hermes (dev-tunnel / Tailscale Serve / SSH -L)  |  Local CLI (zed / zed-thread)
|  Zed WASM Extension (/threads + stdio MCP proxy) |  Zed Terminal Thread (attach)
+----------------------------+------------------------------+------------------+
                             |                              |
          Streamable HTTP/SSE (127.0.0.1:<port>)      Direct Local SQLite WAL
          1 persisted owner-only password             (approval allow/reject/revise)
                             |                              |
+----------------------------v------------------------------v------------------+
|                  Local Broker Daemon (broker/ — 1 Rust Binary)               |
|                                                                              |
|  +-----------------------+  +-----------------------+  +------------------+  |
|  | mcp/ (axum + rmcp)    |  | core/                 |  | zed/ (rusqlite)  |  |
|  | - POST/GET /mcp (SSE) |  | - broker.db (SQLite   |  | - Read-only WAL  |  |
|  | - Host/Origin guard   |  |   WAL: workspaces,    |  |   discovery      |  |
|  | - Bearer auth (1 key) |  |   sessions, turns,    |  |   (workspaces &  |  |
|  | - NO approval_resolve |  |   approvals)          |  |   sidebar threads|  |
|  | - Legacy thread_* map |  | - Turn queue          |  | - Process check  |  |
|  | - Stdio proxy subcmd  |  | - Bounded logs +      |  | - Offline prune  |  |
|  +-----------+-----------+  |   lossless cursors    |  | - JSONC install/ |  |
|              |              | - policy.json + TTL   |  |   uninstall cfg  |  |
|              +------------->+-----------+-----------+  +------------------+  |
|                                         |                                    |
|  +--------------------------------------v---------------------------------+  |
|  | drivers/ (Direct Terminal Commands — No ACP, No tmux)                  |  |
|  | - Headless JSON CLIs: claude (-p --output-format stream-json),         |  |
|  |   codex (exec --json), opencode (run --format json)                    |  |
|  | - portable-pty fallback: agy, shell, raw TUIs (byte cursor stream)     |  |
|  +------------------------------------------------------------------------+  |
+------------------------------------------------------------------------------+
```

### Core Data Model & Storage Layout

State lives under `$XDG_STATE_HOME/zed-threads` (Linux) or `~/Library/Application Support/zed-threads` (macOS), overridable via `ZED_THREADS_STATE_DIR`.

**On-disk layout (all files created with `0600` permissions; directory `0700`):**
*   `broker.db` — Single SQLite database in WAL mode (`PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;`) storing all stateful entities (`workspaces`, `sessions`, `turns`, `approvals`). Provides ACID crash recovery and atomic first-writer-wins governance updates with zero extra dependencies (`rusqlite` is already compiled for Zed discovery).
*   `broker.token` — Single persisted 256-bit random password (`0600`), preserved across daemon restarts until explicitly rotated via `zed-thread token rotate`.
*   `daemon.json` — Singleton metadata (`pid`, `bind_url`, `started_at`, `version`) guarded by an OS advisory file lock (`daemon.lock`) for stale-PID cleanup.
*   `config.json` — Optional broker config (`port` default `17321`, `allowed_workspace_roots`, named `profiles`, log size caps, concurrency caps, optional `on_approval_hook` shell command).
*   `policy.json` — Uniform governance policy (`default_ttl_secs` default `900`, `gated_actions` list defaulting to `["session.delete", "workspace.remove_worktree"]`).
*   `sessions/<session_id>.events.jsonl` — Append-only structured lifecycle/turn events (no raw PTY bytes duplicated here).
*   `sessions/<session_id>.pty.log` — Append-only raw PTY byte stream (PTY sessions only).

```rust
// Core domain entities stored in broker.db (SQLite WAL)

enum WorkspaceKind { Directory, GitWorktree }

struct Workspace {
    workspace_id: String,            // "ws_<ulid>"
    root_path: PathBuf,              // canonicalized path inside allowed_workspace_roots
    kind: WorkspaceKind,
    git_repo_root: Option<PathBuf>,
    git_branch: Option<String>,
    created_at: DateTime<Utc>,
}

// Read-only summary returned by Zed passive discovery (not stored as a managed Session)
struct DiscoveredThread {
    id: String,                      // Zed session_id or thread_id hex
    workspace_path: Option<String>,
    title: String,
    source: String,                  // "zed_sidebar" | "zed_terminal"
    updated_at: Option<DateTime<Utc>>,
}

enum DriverKind { ClaudeJson, CodexJson, OpenCodeJson, PtyShell, PtyTui }
enum SessionState { Idle, Running, Stopped, Failed }

struct SessionCapabilities {
    structured_turns: bool,          // true for JSON CLIs, false for PtyShell/PtyTui
    steer_mid_turn: bool,            // false for one-shot JSON CLIs, true for PtyTui/PtyShell
    interrupt: bool,                 // true (process-group cancel / Ctrl-C)
    attach_pty: bool,                // true for PtyShell/PtyTui, false for JSON CLIs
}

struct Session {
    session_id: String,              // "thr_<10-hex>" (preserves legacy prefix)
    workspace_id: String,
    parent_session_id: Option<String>,
    title: String,
    driver: DriverKind,
    driver_session_id: Option<String>, // CLI resume session ID
    profile_name: Option<String>,      // key into config.json profiles (no arbitrary remote flags)
    state: SessionState,
    capabilities: SessionCapabilities,
    next_event_seq: u64,
    earliest_event_seq: u64,           // advances if log cap truncates oldest events
    next_byte_offset: u64,
    earliest_byte_offset: u64,
    last_exit_code: Option<i32>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

enum TurnMode { Queue, Steer, Interrupt }
enum TurnStatus { Queued, Running, Completed, Cancelled, Failed }

struct Turn {
    turn_id: String,                 // "trn_<ulid>"
    session_id: String,
    mode: TurnMode,
    prompt: String,
    status: TurnStatus,
    exit_code: Option<i32>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
}

enum EventKind {
    TurnStarted, TextDelta, ToolCall, ToolResult,
    TurnCompleted, TurnFailed, SessionStateChanged,
    ApprovalRequested, ApprovalResolved,
}

struct SessionEvent {
    seq: u64,
    timestamp: DateTime<Utc>,
    session_id: String,
    turn_id: Option<String>,
    kind: EventKind,
    payload: serde_json::Value,
}

enum ApprovalStatus { Pending, Allowed, Rejected, Revised, TimedOut }

struct ApprovalRequest {
    approval_id: String,             // "apr_<ulid>"
    session_id: Option<String>,
    action: String,                  // e.g., "session.delete", "workspace.remove_worktree"
    summary: String,
    payload_json: String,            // serialized original request params
    status: ApprovalStatus,
    revision_note: Option<String>,
    expires_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    resolved_at: Option<DateTime<Utc>>,
}
```

### Component Design

#### 1. Northbound Control Plane (`broker/src/mcp/`)

*   **Single Loopback HTTP/SSE Server (`http.rs`):** `axum` binds strictly to `127.0.0.1:<port>` (default `17321`). Routes:
    *   `POST /mcp` and `GET /mcp` (Streamable HTTP + SSE notifications via `rmcp`, supporting `Mcp-Session-Id` and SSE `Last-Event-ID` reconnects).
    *   `GET /health` (unauthenticated minimal `{ "ok": true, "version": "..." }` for local auto-start probing).
    *   `GET /sessions/{id}/attach` (local CLI event/PTY streaming endpoint used by `zed thread attach <id>`).
*   **Security Middleware (`auth.rs`):**
    *   Validates `Host` header matches `127.0.0.1:<port>` or `localhost:<port>`, and rejects any non-empty `Origin` header (CORS disabled) to prevent browser DNS-rebinding attacks.
    *   Validates `Authorization: Bearer <token>` using constant-time comparison (`subtle`) against persisted `broker.token`.
    *   **Zero approval-resolution routes exist on HTTP or MCP.** Hermes reaches `127.0.0.1:<port>` through an encrypted dev-tunnel, Tailscale Serve, or SSH port-forward.
*   **Stdio MCP Proxy (`stdio.rs`):** `zed-thread mcp` forwards stdio JSON-RPC (supporting both newline-delimited JSON and legacy `Content-Length` framing) to `http://127.0.0.1:<port>/mcp`, auto-starting the daemon if not running.
*   **MCP Tool Surface (`tools.rs`):**
    *   **Primary tools:** `workspace_create`, `workspace_list`, `workspace_remove`, `session_create`, `session_list`, `session_status`, `session_delete`, `turn_send`, `turn_steer`, `turn_interrupt`, `events_read`, `approval_list`, `zed_threads_list`, `zed_prune`.
    *   **Backward-compatible aliases:** `thread_create`, `thread_list`, `thread_send`, `thread_logs`, `thread_delete` project `Session` into the legacy `ThreadRecord` JSON shape (`{"ok": true, "thread": {"thread_id", "backend", "state", "cwd", "parent_thread_id", "pid", "last_exit_code", ...}, "output": ...}`). Legacy `open`/`focus` flags on `thread_create` are accepted as no-ops (pull-only); `backend: "acp"` returns a clear deprecation error.

#### 2. Core State Engine & Governance (`broker/src/core/`)

*   **Workspace & Git Worktree Manager (`workspace.rs`):** Canonicalizes paths and verifies containment within `config.json`'s `allowed_workspace_roots` (defaulting to `$HOME/Projects` or user-configured roots). Serializes `git worktree add/remove` per repository via an in-memory mutex to prevent `.git` lock contention, generates collision-free branch names (`broker/<slug>-<shortid>`), refuses removing dirty worktrees unless `force: true` is passed, and prunes stale worktree refs.
*   **Turn Queue (`turn_queue.rs`):** Enforces bounded per-session queue depth (default 32). On one-shot JSON CLIs (`steer_mid_turn: false`), `TurnMode::Steer` queues guidance as the immediately next turn (or interrupts and starts a resumed turn when `interrupt_active: true`). `TurnMode::Interrupt` sends `SIGTERM` (then `SIGKILL` after 2s) to the child's POSIX process group (`killpg`), marks the active turn `Cancelled`, and preserves remaining queued turns unless `clear_queue: true`.
*   **Bounded Logs & Lossless Replay Handoff (`store.rs`):**
    *   Caps `.events.jsonl` and `.pty.log` at 50 MB per session (configurable). When exceeded, rotates/truncates the oldest half and updates `earliest_event_seq` / `earliest_byte_offset` in `broker.db`; `events_read` returns `truncated: true` when a requested cursor predates the watermark.
    *   Live subscribers follow a strict 3-step lossless handoff: (1) subscribe to bounded `tokio::sync::broadcast` (capacity 1024), (2) read `.events.jsonl` from `from_seq` and emit entries, (3) drain broadcast skipping `seq <= last_emitted`—and on `RecvError::Lagged`, re-read `.events.jsonl` from `last_emitted + 1`.
*   **Local-Only Approval Governance (`governance.rs`):**
    *   One `policy.json` governs broker API actions uniformly (`default_ttl_secs: 900`, default gated actions: `session.delete`, `workspace.remove_worktree`).
    *   When an HTTP/MCP caller invokes a gated action, the broker inserts a `Pending` row into `broker.db`, emits `ApprovalRequested` (and runs optional `config.json` `on_approval_hook` if configured), and returns `{ "status": "pending_approval", "approval_id": "apr_..." }` immediately without blocking HTTP workers.
    *   A background timer expires overdue `Pending` rows (`status = 'TimedOut'`, failing closed).
    *   **Resolution is local-only:** `zed-thread approval allow|reject|revise <id> [--note "..."]` executes an atomic SQLite transaction (`UPDATE approvals SET status = ?, revision_note = ?, resolved_at = ? WHERE approval_id = ? AND status = 'Pending'`), guaranteeing first-writer-wins against concurrent CLI calls or TTL expiry, and signals the daemon to execute (on `Allowed`) and emit `ApprovalResolved`.
*   **Environment Isolation (`env.rs`):** Strips `ANTIGRAVITY_*` (Antigravity parent-agent session tokens), `CLAUDECODE`, `CLAUDE_CODE_ENTRYPOINT`, `ZED_TERM`, `ZED_ENVIRONMENT`, and `ZED_FLATPAK_LIB_PATH`. Sets `ZED_THREAD_ID`, `BROKER_SESSION_ID`, `TERM=xterm-256color`, `COLORTERM=truecolor`, and prepends broker/local bin dirs to `PATH`. **Does not** export `ZED_THREADS_STATE_DIR` to child agent subprocesses.

#### 3. Southbound Drivers (`broker/src/drivers/`)

*   **Headless JSON CLI Drivers (`json_cli.rs`, `claude.rs`, `codex.rs`, `opencode.rs`):**
    *   Invokes locally installed CLIs directly (respecting `ZED_THREADS_<CLI>_BIN` overrides and local CLI logins) with provider-specific flags and resume IDs:
        *   `claude`: `claude -p <prompt> --output-format stream-json --verbose [--resume <driver_session_id>] [<profile_args...>]`
        *   `codex`: `codex exec --json [<profile_args...>] <prompt>` (and `codex exec resume <driver_session_id> --json <prompt>` on follow-up turns)
        *   `opencode`: `opencode run --format json [--session <driver_session_id>] [<profile_args...>] <prompt>`
    *   Spawns each child in its own POSIX process group (`setsid` / `setpgid`), parses NDJSON lines into normalized `SessionEvent` (`TextDelta`, `ToolCall`, `ToolResult`, `TurnCompleted`, `TurnFailed`), extracts `driver_session_id` into `broker.db`, and captures stderr lines as diagnostic events.
*   **`portable-pty` Fallback (`pty.rs`):**
    *   Handles `shell` (default user `$SHELL`) and non-probing interactive TUIs (not TUIs that block waiting for terminal query replies like DA2 `ESC[>c`). Note: `agy` supports headless flags (`-p`, `--output-format stream-json`, `--input-format stream-json`, `--conversation`, `--effort`, `--mode`) and is moving onto the structured `json_cli` driver once a logged-in `stream-json` schema sample is captured.
    *   Owns the PTY master FD directly inside the daemon (no `tmux` dependency), writes raw output bytes to `sessions/<id>.pty.log`, and broadcasts live byte chunks to attached clients.
    *   Advertises `structured_turns: false` for interactive PTY/TUI sessions (no fragile screen-scraping or cross-shell prompt-hook injection); discrete one-shot shell commands with exact exit codes can be run via `sh -c <cmd>` when requested.

#### 4. Passive Zed Module & Installer Config (`broker/src/zed/`)

No speculative multi-editor plugin trait or dummy `headless` adapter is built in Phase 1; headless operation is the daemon's native behavior, and Zed-specific code is isolated cleanly in `broker/src/zed/` so future editor modules (`vscode`, `orca`, `antigravity`) can follow the same module boundary when built.

*   **Read-Only SQLite Discovery (`sqlite.rs`):** Probes Linux native (`~/.local/share/zed`), Linux Flatpak (`~/.var/app/dev.zed.Zed/data/zed`), and macOS (`~/Library/Application Support/Zed`) for `db/*/db.sqlite` using standard WAL-safe read-only mode (`?mode=ro` + `PRAGMA query_only = ON` + `PRAGMA busy_timeout = 2000`; never `immutable=1`). Reads newline-delimited `workspaces.paths`, `sidebar_threads`, and `sidebar_terminal_threads` into `DiscoveredThread` summaries.
*   **Liveness Check (`mod.rs`):** Cross-platform process inspection (`sysinfo` checking `zed-editor` on Linux, `zed`/`Zed` on macOS) plus optional `zed --debug-state` (a state-inspection command that queries a running Zed instance without calling `cx.activate(true)`). Never calls `zed <path>` or `zed://agent` in background mode.
*   **Offline `prune` (`prune.rs`):** Ports [zed_threads/prune.py](../../zed_threads/prune.py) faithfully: aborts if Zed is running (unless `--dry-run`), supports `--thread-id` (repeatable), `--zed-data-dir`, `--all`, and `--dry-run`, checks `PRAGMA table_info(sidebar_threads)` for `agent_id`, filters `archived = 1 OR agent_id IN ('zed-threads', 'zed-exec', 'acp-probe')`, matches `session_id` / `hex(thread_id)` / `terminal_id`, deletes recursive `parent_id` orphaned descendants in `threads/threads.db`, and returns `PruneReport`.
*   **JSONC Config Helpers (`config.rs`):** Ports [zed_threads/jsonc.py](../../zed_threads/jsonc.py) settings/keymap merging and `extensions/index.json` updates into `zed-thread install-config` and `zed-thread uninstall-config` subcommands, removing all Python runtime dependencies from [install.sh](../../install.sh) and [uninstall.sh](../../uninstall.sh).

#### 5. Multi-Call CLI & Streaming Attach (`broker/src/cli/`)

*   **Multi-Call Binary (`main.rs`, `shim.rs`):** One compiled binary (`zed-thread`) symlinked as `zed` in `~/.local/bin`. Dispatches on `argv[0]`: when invoked as `zed` without `thread`/`threads` as `argv[1]`, resolves the real Zed executable (preserving [zed_threads/zed_bin.py](../../zed_threads/zed_bin.py) lookup order: `ZED_REAL_BIN` -> `PATH` skipping own canonical binary path -> well-known paths -> `flatpak run --command=/app/bin/zed dev.zed.Zed`) and `exec`s it directly within the `<15ms` budget.
*   **Streaming `attach` (`attach.rs`):**
    *   For JSON CLI sessions: connects to `GET /sessions/{id}/attach?from_seq=...`, replays recent events, formats live text deltas and tool calls to stdout, maps `Ctrl-C` to `turn_interrupt`, and exits cleanly with status `0` when the session is deleted (so Zed closes its Terminal Thread tab automatically).
    *   For PTY sessions: replays tail of `pty.log` and attaches raw bidirectional terminal I/O.
*   **Legacy CLI Compatibility & Deprecations:** Preserves global `--state-dir`, `list`/`rm` aliases, `daemon start|stop|status` plus legacy `daemon --stop`, and `ZED_THREADS_WORKTREE`, `ZED_THREADS_DEFAULT_BACKEND`, `ZED_THREADS_<CLI>_BIN`, `ZED_THREADS_NO_OPEN`, and `ZED_THREADS_ON_HOST`. Explicitly deprecates focus-stealing `zed thread open`, `focus`, `terminal-init`, and `-b acp` with actionable messages pointing to `zed thread attach <id>`.

## Alternatives Considered

### Alternative A: Multiplexing ACP Sessions With Editors (or Daemon-Only ACP Drivers)

*   **Pros:** ACP standardizes tool permission callbacks (`session/request_permission`) and cancellation (`session/cancel`) over JSON-RPC 2.0.
*   **Cons:** Editor ACP multiplexing requires arbitrating conflicting client capabilities and breaks on stock Zed background opening. Even daemon-only ACP requires installing and tracking separate external ACP wrapper binaries (`claude-agent-acp`, `codex-acp`) and adds another protocol layer when direct CLI commands already exist.
*   **Reason for Rejection:** Direct terminal CLI invocation (`claude`, `codex`, `opencode`) plus `portable-pty` fallback avoids external ACP adapter dependencies and matches the author's preference for running terminal commands directly.

### Alternative B: Dual-Token HTTP Auth or Separate Local IPC + HTTP Transports

*   **Pros:** Issuing separate `requester` and `operator` HTTP tokens allows remote approval resolution; a separate Unix socket avoids HTTP for local CLI calls.
*   **Cons:** Adds dual-credential lifecycle, role-checking middleware, and two transport stacks to maintain.
*   **Reason for Rejection:** Keeping approval resolution strictly local (CLI writing atomically to `broker.db`) prevents Hermes self-approval with **one** simple persisted password and **one** loopback HTTP/SSE transport.

### Alternative C: Public-Key MCP Over SSH (`ForceCommand`) Without HTTP

*   **Pros:** Zero open TCP ports, zero bearer passwords, and encryption handled entirely by `sshd`.
*   **Cons:** Incompatible with port-based dev-tunnels (`devtunnel host`), requires exposing `sshd` and placing an SSH private key on the Hermes host, and requires `ForceCommand` setup in `~/.ssh/authorized_keys` to prevent unrestricted shell access.
*   **Reason for Rejection:** Loopback HTTP/SSE (`127.0.0.1`) works directly with dev-tunnels, Tailscale Serve, and SSH port-forwards without giving Hermes an SSH login to the workstation.

### Alternative D: Loose JSON Files + Segmented Rolling Logs vs. Local SQLite (`broker.db`)

*   **Pros:** Loose JSON files per entity (as in legacy `zed_threads/model.py`) need no SQL schema.
*   **Cons:** Vulnerable to partial writes on crash, requires hand-rolled locking for first-writer-wins approvals, and duplicates locking logic when `rusqlite` is already linked for Zed DB inspection.
*   **Reason for Rejection:** A single SQLite WAL database (`broker.db`) provides ACID crash recovery and atomic `UPDATE ... WHERE status = 'Pending'` approval resolution with zero new dependencies.

### Alternative E: Python 3 or TypeScript (Node.js) Core Daemon

*   **Pros:** Python reuses existing `zed_threads/*.py` code immediately; TypeScript uses `@modelcontextprotocol/sdk`.
*   **Cons:** Both require an external runtime on target machines, add native PTY packaging friction (`pywinpty` / `node-pty`), and incur higher CLI startup latency for the `zed` PATH shim.
*   **Reason for Rejection:** Rust builds a single self-contained native binary with `rmcp`, `axum`, `portable-pty`, and `rusqlite`, meeting the `<15ms` shim budget without Python or Node runtimes.

### Alternative F: Opt-In Deferred-Bind Synthetic Input Watcher in Zed (or Custom Zed Fork)

*   **Pros:** Deferred-bind can auto-open a Zed Terminal Thread once the user focuses Zed and goes idle; a custom Zed fork could add a background Runtime Control RPC.
*   **Cons:** Synthetic input requires `/dev/uinput` / macOS Accessibility permissions and still risks input collisions; maintaining a custom Zed fork adds continuous rebase overhead.
*   **Reason for Rejection:** Strictly pull-only attach eliminates OS input permissions completely and works identically across Linux (including Flatpak) and macOS.

## Non-Functional Requirements

*   **Security & Privacy:**
    *   `broker.token` and `daemon.json` are created atomically with `0600` permissions inside a `0700` state directory; the token is never written to logs, stdout, or session events.
    *   HTTP/SSE binds strictly to `127.0.0.1:<port>`, validates `Host` and rejects non-empty `Origin` headers, and never exposes `approval_resolve` or admin mutation routes.
    *   Child agent subprocesses scrub parent-agent environment variables and do not receive `ZED_THREADS_STATE_DIR`.
    *   Workspace creation enforces `allowed_workspace_roots` after symlink canonicalization; remote sessions select named profile presets from `config.json` rather than injecting arbitrary raw CLI flags.
    *   Zed SQLite discovery uses WAL-safe read-only mode (`?mode=ro`, `PRAGMA query_only = ON`, `busy_timeout = 2000`) so it never mutates or acquires write locks on a running Zed instance.
*   **Performance & Resource Bounds:**
    *   `zed` PATH shim pass-through adds `<15ms` startup overhead via direct `exec`.
    *   Default resource caps: max 16 concurrent active sessions, max 32 queued turns per session, max 64 concurrent SSE/attach subscribers, 50 MB per-session log cap (`.events.jsonl` / `.pty.log`), and bounded 1024-event broadcast channels with file-replay fallback on lag.
*   **Rollout & Rollback:**
    *   Preserved `zed thread` CLI subcommands, `/threads` slash commands, and `thread_*` MCP tool aliases remain backward-compatible during migration; [install.sh](../../install.sh) and [uninstall.sh](../../uninstall.sh) leave running Zed instances untouched by default.

## Risks & Mitigations

*   **Daemon crash or binary upgrade terminates in-flight turns:** Because the broker directly owns child processes and `portable-pty` FDs, a crash or upgrade stops running turns. *Mitigation:* On startup, the daemon reconciles `broker.db` rows left in `Running` -> `Stopped` (and marks orphaned `Running` turns `Failed` with reason `daemon_restarted`); JSON CLI sessions retain `driver_session_id` and resume cleanly on the next turn. Detached per-session hosts remain a Future Improvement if zero-downtime upgrades become necessary.
*   **Same-OS-user trust boundary for spawned coding agents:** Spawned coding agents (`claude`, `codex`, `shell`) execute as the user's OS account and therefore have OS-level access to files owned by that user (including `broker.db` / `broker.token` if actively sought). *Mitigation:* Stop exporting `ZED_THREADS_STATE_DIR` to child env to prevent accidental discovery; document clearly that running untrusted agents requires OS-level isolation (container/VM/separate OS user).
*   **Static requester password exposure on compromised Hermes host:** If the Hermes server is compromised, `broker.token` remains valid until rotated. *Mitigation:* Blast radius is bounded—`broker.token` grants no SSH login, cannot call `approval_resolve` (local CLI only), and is constrained to `allowed_workspace_roots` and named profiles; `zed-thread token rotate` immediately revokes it.
*   **External CLI JSON-schema or flag drift:** Upstream updates to `claude`, `codex`, or `opencode` can change streaming JSON fields or resume flags. *Mitigation:* Isolate each CLI parser in its own small module with recorded fixture tests; log unrecognized JSON lines as raw text deltas rather than crashing the turn, and allow falling back to `portable-pty`.
*   **Unseen pending approvals timing out under pull-only Zed:** With no focus stealing or Zed visual panel, an operator might miss an `ApprovalRequested` event before the 15-minute TTL expires. *Mitigation:* Fail closed safely on timeout, emit `ApprovalRequested` on SSE, and support an optional user-configured `on_approval_hook` command in `config.json` (e.g., `notify-send` or webhook) without baking OS GUI backends into core.
*   **Rust toolchain requirement for `install.sh`:** Replacing Python with Rust requires either prebuilt binaries or a local compiler. *Mitigation:* Publish prebuilt Linux (`x86_64`, `aarch64`) and macOS (`arm64`, `x86_64`) release binaries via GitHub Releases; `install.sh` downloads the matching release binary by default and falls back to `cargo build --release` when building from a local checkout.

## Additional Resources

*   Existing codebase baseline: [zed_threads/hub.py](../../zed_threads/hub.py), [zed_threads/backends.py](../../zed_threads/backends.py), [zed_threads/mcp_server.py](../../zed_threads/mcp_server.py), [zed_threads/prune.py](../../zed_threads/prune.py), [zed_threads/jsonc.py](../../zed_threads/jsonc.py), [src/lib.rs](../../src/lib.rs)
*   [Upstream Zed Runtime Control API RFC (#62759)](https://github.com/zed-industries/zed/discussions/62759)
*   [Upstream Zed Visual Extension API RFC (#53403)](https://github.com/zed-industries/zed/discussions/53403)
*   [NousResearch Hermes Agent MCP Docs](https://hermes-agent.nousresearch.com/docs/user-guide/features/mcp)

## Future Improvements

*   **Phase 2 — Native Windows Parity:** Add Windows ConPTY tuning, Win32 Job Object process-tree cleanup, Windows ACLs for `broker.token`, Windows Zed `%LOCALAPPDATA%\Zed` discovery, PowerShell installer, and Windows launcher resolution in `src/lib.rs`.
*   **Phase 2 — `Zed-MCP` Inventory & Parity:** Inventory `nacfson/Zed-MCP` once available and map compatible tools into the broker or Zed module.
*   **Phase 2+ — Additional Editor Modules (`vscode`, `orca`, `antigravity`):** Extract a shared `EditorAdapter` trait once a second real editor integration is built (local VS Code extension RPC, `orca --json`, Antigravity local API), and wire `push_open_background` for Zed if upstream ships a Runtime Control RPC.
*   **Optional Short-Lived / Expiring Remote Tokens & Detached Session Hosts:** Add auto-expiring Hermes tokens and detached per-session host processes if unattended multi-day upgrades or stricter remote token rotation become necessary.

--------------------------------------------------------------------------------

## Detailed Implementation Plan

Work is organized into **6 sequential, buildable, and testable phases** inside `nacfson/zed-threads`. Root [Cargo.toml](../../Cargo.toml) remains the standalone `wasm32-wasip2` Zed extension crate (`scripts/build-wasm.sh` keeps building it directly), and all native Rust daemon/CLI code lives in a single crate at `broker/Cargo.toml` (`--manifest-path broker/Cargo.toml`). Legacy Python files stay intact through Phase 5 for parity verification and are removed only in Phase 6.

### Phase 1: Native Crate Scaffold, SQLite Store, Workspace/Worktree Engine & Governance

**Files:**
*   `broker/Cargo.toml` (`Create`) — Pin dependencies and features: `tokio = { version = "1", features = ["full"] }`, `axum = "0.8"`, `rmcp = { version = "0.1", features = ["server", "transport-streamable-http-server", "transport-io"] }`, `rusqlite = { version = "0.32", features = ["bundled"] }`, `portable-pty = "0.9"`, `clap = { version = "4", features = ["derive"] }`, `serde = { version = "1", features = ["derive"] }`, `serde_json = "1"`, `json5 = "0.4"` (JSONC parsing), `chrono = { version = "0.4", features = ["serde"] }`, `ulid = "1"`, `rand = "0.8"`, `subtle = "2"`, `sysinfo = "0.33"`, `dirs = "6"`, `zstd = "0.13"`, `reqwest = { version = "0.12", default-features = false, features = ["json", "stream", "rustls-tls"] }`, `thiserror = "2"`, `nix = { version = "0.29", features = ["signal", "process", "fs"] }`. Define `[[bin]] name = "zed-thread"`.
*   `broker/Cargo.lock` (`Create`) — Lockfile generated by Cargo for `broker/`.
*   `broker/src/lib.rs` (`Create`) — Module exports (`core`, `drivers`, `zed`, `mcp`, `cli`).
*   `broker/src/core/mod.rs` (`Create`) — Core broker facade wiring store, workspace registry, turn queue, and governance.
*   `broker/src/core/model.rs` (`Create`) — Serializable Rust structs/enums (`Workspace`, `DiscoveredThread`, `Session`, `SessionCapabilities`, `Turn`, `SessionEvent`, `EventKind`, `ApprovalRequest`, `ApprovalStatus`, `BrokerConfig`, `PolicyConfig`, plus legacy `ThreadRecord` compatibility serializer).
*   `broker/src/core/store.rs` (`Create`) — SQLite WAL initialization/migrations (`broker.db`), CRUD queries, startup crash-reconciliation (`Running -> Stopped`), bounded `.events.jsonl` and `.pty.log` writers (50 MB cap + watermark tracking), and 3-step `subscribe -> replay -> dedupe -> Lagged replay` cursor reader.
*   `broker/src/core/workspace.rs` (`Create`) — `allowed_workspace_roots` symlink-canonicalized validation, per-repo mutex around `git worktree add/list/remove`, collision-free branch naming, and dirty-tree safety checks.
*   `broker/src/core/turn_queue.rs` (`Create`) — Bounded per-session turn queue (`queue`, `steer`, `interrupt`) and state transitions.
*   `broker/src/core/governance.rs` (`Create`) — `policy.json` loader, action matcher, non-blocking `Pending` approval creation, background TTL fail-closed expiration loop, optional `on_approval_hook` trigger, and atomic local-SQLite `resolve_approval` (`UPDATE ... WHERE status = 'Pending'`).
*   `broker/src/core/env.rs` (`Create`) — Cross-platform state-dir resolution and parent-agent env scrubbing (injecting `ZED_THREAD_ID`, `BROKER_SESSION_ID`, `TERM`, `COLORTERM`, `PATH` prepending; omitting `ZED_THREADS_STATE_DIR`).
*   `broker/tests/core_tests.rs` (`Create`) — Named unit tests: `test_worktree_create_and_dirty_refusal`, `test_allowed_roots_rejects_escape`, `test_approval_first_writer_wins_race`, `test_approval_ttl_fail_closed`, `test_log_cap_truncation_watermark`, `test_replay_to_live_lagged_recovery`, `test_env_scrubbing_omits_state_dir`.

**Phase 1 Gate:** `cargo test --manifest-path broker/Cargo.toml --test core_tests` passes.

### Phase 2: Southbound Direct CLI Drivers & `portable-pty` Fallback

**Files:**
*   `broker/src/drivers/mod.rs` (`Create`) — `AgentDriver` trait (`run_turn`, `interrupt`, `capabilities`), binary resolution honoring `ZED_THREADS_<CLI>_BIN` and `ZED_THREADS_DEFAULT_BACKEND`.
*   `broker/src/drivers/json_cli.rs` (`Create`) — Shared POSIX process-group spawner (`setpgid`), NDJSON stdout reader, stderr capture, `SIGTERM`/`SIGKILL` group cancellation, and `driver_session_id` persistence.
*   `broker/src/drivers/claude.rs` (`Create`) — `claude -p --output-format stream-json --verbose [--resume <id>]` argv builder + JSON event normalizer.
*   `broker/src/drivers/codex.rs` (`Create`) — `codex exec --json` / `codex exec resume <id> --json` argv builder + JSON event normalizer.
*   `broker/src/drivers/opencode.rs` (`Create`) — `opencode run --format json [--session <id>]` argv builder + JSON event normalizer.
*   `broker/src/drivers/pty.rs` (`Create`) — `portable-pty` session runner for `agy`, `shell`, and raw TUIs (`structured_turns: false`), writing raw bytes to `.pty.log` and broadcasting chunks; discrete `sh -c` helper for exact exit-code shell runs.
*   `broker/tests/fixtures/{claude_stream.jsonl,codex_stream.jsonl,opencode_stream.jsonl}` (`Create`) — Recorded NDJSON fixtures for offline deterministic parser testing.
*   `broker/tests/driver_tests.rs` (`Create`) — Named tests: `test_claude_json_parser_and_resume_id`, `test_codex_json_parser_and_resume_id`, `test_opencode_json_parser_and_resume_id`, `test_unknown_json_line_degrades_to_text_delta`, `test_pty_shell_io_and_process_group_cleanup`, `test_interrupt_kills_child_process_group`.

**Phase 2 Gate:** `cargo test --manifest-path broker/Cargo.toml --test driver_tests` passes.

### Phase 3: Passive Zed SQLite Discovery, Offline `prune` & JSONC Config Helpers

**Files:**
*   `broker/src/zed/mod.rs` (`Create`) — Zed data-dir resolver (Linux native, Linux Flatpak, macOS), `is_zed_running()` via `sysinfo`, and optional `zed --debug-state` parser.
*   `broker/src/zed/sqlite.rs` (`Create`) — WAL-safe read-only SQLite queries (`?mode=ro`, `PRAGMA query_only = ON`, `busy_timeout = 2000`) over `db/*/db.sqlite` for `workspaces.paths`, `sidebar_threads`, and `sidebar_terminal_threads` returning `Workspace` and `DiscoveredThread` lists.
*   `broker/src/zed/prune.rs` (`Create`) — Port of `zed_threads/prune.py`: running-Zed guard, `PRAGMA table_info(sidebar_threads)` check, `LEGACY_AGENT_NAMES` (`zed-threads`, `zed-exec`, `acp-probe`), `hex(thread_id)` / `session_id` / `terminal_id` filtering, recursive `parent_id` orphan deletion in `threads/threads.db`, `--dry-run` / `--all` / `--thread-id` / `--zed-data-dir`, and `PruneReport`.
*   `broker/src/zed/config.rs` (`Create`) — Port of `zed_threads/jsonc.py` settings/keymap/index helpers: idempotent merge/unmerge of `context_servers["zed-threads"]` in Zed `settings.json` (with `.bak-zed-threads` backup), removal of legacy `ctrl-alt-shift-t` keybinding and `agent.terminal_init_command` on upgrade/uninstall, and atomic `extensions/index.json` patching.
*   `broker/tests/zed_tests.rs` (`Create`) — Named tests: `test_discover_workspaces_and_sidebar_threads_ro`, `test_sqlite_busy_retry_without_immutable`, `test_prune_refuses_when_zed_running`, `test_prune_dry_run_and_cascade_orphans`, `test_jsonc_merge_and_unmerge_settings_and_index`.

**Phase 3 Gate:** `cargo test --manifest-path broker/Cargo.toml --test zed_tests` passes.

### Phase 4: Loopback HTTP/SSE MCP Control Plane & Multi-Call CLI + Streaming `attach`

**Files:**
*   `broker/src/mcp/mod.rs` (`Create`) — Module wiring.
*   `broker/src/mcp/auth.rs` (`Create`) — Atomic `0600` `broker.token` creation/rotation, constant-time Bearer auth middleware (`subtle`), and `Host`/`Origin` DNS-rebinding guard.
*   `broker/src/mcp/http.rs` (`Create`) — `axum` loopback server (`127.0.0.1:<port>`) hosting `rmcp` Streamable HTTP/SSE (`/mcp`), `/health`, and `/sessions/{id}/attach` (with zero approval-resolution endpoints).
*   `broker/src/mcp/stdio.rs` (`Create`) — Thin stdio MCP proxy (`zed-thread mcp`) supporting newline-delimited and `Content-Length` framing against `http://127.0.0.1:<port>/mcp`.
*   `broker/src/mcp/tools.rs` (`Create`) — Concrete schemas and handlers for all 14 primary MCP tools (`workspace_create`, `workspace_list`, `workspace_remove`, `session_create`, `session_list`, `session_status`, `session_delete`, `turn_send`, `turn_steer`, `turn_interrupt`, `events_read`, `approval_list`, `zed_threads_list`, `zed_prune`) plus the 5 legacy `thread_*` aliases.
*   `broker/src/cli/mod.rs` (`Create`) — Subcommand dispatch (`daemon start|stop|status` + `--stop`, `workspace`, `session`, `turn`, `approval list|allow|reject|revise`, `token show|rotate`, `attach`, `mcp`, `install-config`, `uninstall-config`, and legacy `zed thread <create|ls|list|send|logs|status|attach|delete|rm|prune>` + deprecation handlers for `open`, `focus`, `terminal-init`).
*   `broker/src/cli/daemon.rs` (`Create`) — Advisory `daemon.lock` singleton enforcement, stale-PID cleanup, background spawn/auto-start, and graceful shutdown.
*   `broker/src/cli/shim.rs` (`Create`) — Multi-call `argv[0]` detection (`zed` vs `zed-thread`) and real-Zed locator + direct `exec` pass-through (canonical path check prevents recursion without marker grep).
*   `broker/src/cli/attach.rs` (`Create`) — Streaming stdout event formatter (`Ctrl-C` -> `turn_interrupt`, clean exit `0` on `session_delete`) for JSON sessions and raw bidirectional terminal passthrough for PTY sessions.
*   `broker/src/main.rs` (`Create`) — Entry point dispatching `shim.rs` before initializing `tokio` so non-`thread` `zed` pass-through stays under `<15ms`.
*   `broker/tests/e2e_broker.rs` (`Create`) — End-to-end integration tests: `test_http_rejects_missing_token_and_bad_origin`, `test_http_has_no_approval_resolve_route`, `test_worktree_mock_cli_turn_and_attach_replay`, `test_approval_local_cli_allow_reject_revise_and_ttl`, `test_legacy_thread_cli_and_mcp_parity`, `test_zero_focus_stealing_stub_zed_never_invoked`, `test_nested_child_session_cascade_delete`, `test_zed_shim_passthrough_latency_and_exit_code`.

**Phase 4 Gate:** `cargo test --manifest-path broker/Cargo.toml` (all unit + E2E tests) and `cargo clippy --manifest-path broker/Cargo.toml --all-targets -- -D warnings` pass.

### Phase 5: Zed WASM Extension, Shims, Installer Cutover & Headless Zed Verification

**Files:**
*   `src/lib.rs` (`Modify`) — Update `/threads` completions to `ls`, `create`, `send`, `logs`, `attach` (non-blocking snapshot + command hint), `approvals`, `delete` (removing deprecated `open`); keep `bin/zed-threads-launch` invocation, `ContextSettings.launcher_path`, and `ZED_THREADS_WORKTREE`.
*   `extension.toml` (`Modify`) — Bump extension `version` to `0.3.0` and update description to reflect the background broker + pull-only attach model.
*   `Cargo.toml` (`Modify`) — Bump `zed_threads_extension` crate version to `0.3.0` (keep root crate layout intact for `wasm32-wasip2`).
*   `Cargo.lock` (`Modify`) — Updated version entry from root `Cargo.toml`.
*   `extension.wasm` (`Modify`) — Rebuilt via `./scripts/build-wasm.sh`.
*   `scripts/build-wasm.sh` (`Modify`) — Keep `cargo build --manifest-path "$ROOT/Cargo.toml" --release --target wasm32-wasip2`; document `python3` header check as a dev-only build check (or replace with `od`/`grep`).
*   `bin/zed-threads-launch` (`Modify`) — Replace `python3` symlink fallback with pure POSIX `cd`/`pwd -P` resolution; preserve `flatpak-spawn --host` crossing and exec the installed `zed-thread` Rust binary.
*   `bin/zed` (`Delete`) — Replaced by symlink `~/.local/bin/zed -> ~/.local/share/zed-threads/bin/zed-thread` (multi-call binary).
*   `bin/zed-thread` (`Delete`) — Replaced by compiled native binary `zed-thread`.
*   `install.sh` (`Modify`) — Install/download (or locally build) `zed-thread` binary, install `extension.wasm`, create multi-call `zed` / `zed-thread` symlinks, call `zed-thread install-config` (replacing all `python3` / `zed_threads.jsonc` / `keymap.json` calls), remove `tmux` hard requirement, and leave running Zed untouched by default.
*   `uninstall.sh` (`Modify`) — Stop daemon via `zed-thread daemon stop`, call `zed-thread uninstall-config` (removing `$PREFIX/zed_threads` Python guard), and remove installed symlinks/files cleanly.
*   `tests/test_e2e_zed_headless.sh` (`Modify`) — Update to run the new Rust `install.sh` and verify headless Flatpak Zed loads `extension.wasm` cleanly with zero errors in `Zed.log`.
*   `README.md` (`Modify`) — Document the Rust broker architecture, single-password loopback HTTP + dev-tunnel/Tailscale Hermes setup, local-only approval CLI, pull-only Zed attach workflow, and deprecated legacy commands.

**Phase 5 Gate:** `./scripts/build-wasm.sh`, `cargo test --manifest-path broker/Cargo.toml`, and `./tests/test_e2e_zed_headless.sh` (on Wayland/Flatpak CI host) pass.

### Phase 6: Remove Legacy Python Implementation After Parity Verification

**Files:**
*   `zed_threads/__init__.py` (`Delete`)
*   `zed_threads/backends.py` (`Delete`)
*   `zed_threads/cli.py` (`Delete`)
*   `zed_threads/hub.py` (`Delete`)
*   `zed_threads/jsonc.py` (`Delete`)
*   `zed_threads/mcp_server.py` (`Delete`)
*   `zed_threads/model.py` (`Delete`)
*   `zed_threads/prune.py` (`Delete`)
*   `zed_threads/zed_bin.py` (`Delete`)
*   `tests/test_defer_bind.py` (`Delete`)
*   `tests/test_focus_state.py` (`Delete`)
*   `tests/test_unit.py` (`Delete`)
*   `tests/test_e2e_protocols.py` (`Delete`)

**Phase 6 Gate:** Clean install (`./install.sh`), full Rust test suite, WASM build, and uninstall (`./uninstall.sh`) succeed with zero Python files remaining in the repository.

### Verification Plan

*   **Compilation/Build:**
    *   `cargo build --manifest-path broker/Cargo.toml --release`
    *   `./scripts/build-wasm.sh`
*   **Unit & Integration Tests:**
    *   `cargo test --manifest-path broker/Cargo.toml`
*   **Static Analysis & Linting:**
    *   `cargo fmt --manifest-path broker/Cargo.toml --all -- --check`
    *   `cargo clippy --manifest-path broker/Cargo.toml --all-targets -- -D warnings`
*   **Test Coverage Requirement:**
    *   80%+ line coverage on `broker/src/core/` and `broker/src/zed/` verified via `cargo llvm-cov --manifest-path broker/Cargo.toml --ignore-filename-regex 'src/(cli|mcp/http|drivers/pty)\.rs' --fail-under-lines 80`.
*   **E2E/Integration:**
    *   `cargo test --manifest-path broker/Cargo.toml --test e2e_broker` verifying: (1) `401` on missing/wrong token, `403` on bad `Host`/`Origin`, and `404` confirming no HTTP approval-resolve route exists, (2) worktree creation + mock JSON CLI turn + live `attach` cursor replay, (3) local CLI `Allow`/`Reject`/`Revise` + TTL expiry fail-closed, (4) stub-`zed` assertion proving zero background `zed` invocations or focus stealing, (5) nested child-session cascade delete via `ZED_THREAD_ID`, and (6) `<15ms` `zed` shim pass-through preserving exit code.
    *   `./tests/test_e2e_zed_headless.sh` verifying clean WASM extension loading in Zed.

--------------------------------------------------------------------------------

<!-- Provenance: Indicates initial structural drafting via EGM. -->

*Drafted with EGM*

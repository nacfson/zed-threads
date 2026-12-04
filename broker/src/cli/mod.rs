pub mod attach;
pub mod daemon;
pub mod shim;

use crate::core::env::resolve_state_dir;
use crate::core::model::{ApprovalStatus, BrokerError, Result};
use crate::core::store::BrokerStore;
use crate::core::BrokerCore;
use crate::drivers::is_executable;
use crate::mcp::auth::{ensure_persisted_token, rotate_token};
use crate::mcp::stdio::run_stdio_proxy;
use crate::mcp::tools::BrokerRuntime;
use crate::zed::binder::BindWatchConfig;
use crate::zed::config::{
    merge_zed_keymap, merge_zed_settings, remove_from_extensions_index, shell_quote_posix,
    unmerge_zed_keymap, unmerge_zed_settings, update_extensions_index,
};
use crate::zed::desktop::{
    activate_zed_window, default_desktop_probe, default_key_injector, focus_diagnostic, BindGate,
};
use crate::zed::prune::{prune_zed_databases, PruneOptions};
use crate::zed::sqlite::discover_zed_workspaces;
use crate::zed::{default_zed_config_dirs, default_zed_data_dirs};
use clap::{Args, Parser, Subcommand};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "zed-thread",
    version,
    about = "Editor-agnostic local broker daemon & Zed CLI"
)]
pub struct Cli {
    #[arg(long, global = true)]
    pub state_dir: Option<PathBuf>,

    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: TopCommand,
}

#[derive(Subcommand)]
pub enum TopCommand {
    /// Manage the local broker daemon process.
    Daemon(DaemonArgs),
    /// Manage workspaces and git worktrees.
    Workspace(WorkspaceCmd),
    /// Manage coding-agent sessions.
    Session(SessionCmd),
    /// Send, steer, or interrupt turns on a session.
    Turn(TurnCmd),
    /// Read structured session events from a cursor.
    Events {
        session_id: String,
        #[arg(long, default_value_t = 1)]
        from_seq: u64,
        #[arg(long, default_value_t = 200)]
        limit: u64,
    },
    /// Inspect and locally resolve pending approval requests.
    Approval(ApprovalCmd),
    /// Alias for `approval list`.
    Approvals,
    /// Show or rotate the persisted owner-only bearer password.
    Token(TokenCmd),
    /// Run the thin stdio MCP proxy (used by Zed WASM extension).
    Mcp,
    /// Configure Zed settings.json and extensions/index.json (used by install.sh).
    InstallConfig {
        #[arg(long)]
        launcher_path: String,
        #[arg(long)]
        zed_config_dir: Option<PathBuf>,
        #[arg(long)]
        zed_data_dir: Option<PathBuf>,
        #[arg(long, default_value = env!("CARGO_PKG_VERSION"))]
        version: String,
    },
    /// Remove zed-threads entries from Zed settings.json, keymap.json, and extensions/index.json.
    UninstallConfig {
        #[arg(long)]
        zed_config_dir: Option<PathBuf>,
        #[arg(long)]
        zed_data_dir: Option<PathBuf>,
    },
    /// Print passively discovered Zed workspaces (used by install.sh --restart-zed).
    ZedWorkspaces {
        #[arg(long)]
        zed_data_dir: Option<PathBuf>,
    },

    // --- Backward-compatible legacy `zed thread ...` commands ---
    /// Create a managed session (legacy `zed thread create`).
    Create(CreateArgs),
    /// List managed sessions (legacy `zed thread ls`).
    #[command(alias = "list")]
    Ls(LsArgs),
    /// Send a prompt to an existing session (legacy `zed thread send`).
    Send(SendArgs),
    /// Read recent output from a session (legacy `zed thread logs`).
    Logs(LogsArgs),
    /// Inspect status of a session (legacy `zed thread status`).
    Status { thread_id: String },
    /// Attach live to a session (or output snapshot when --snapshot is passed).
    Attach {
        thread_id: String,
        #[arg(long, default_value_t = 1)]
        from_seq: u64,
        #[arg(long)]
        snapshot: bool,
    },
    /// Delete one or more sessions (legacy `zed thread delete`).
    #[command(alias = "rm")]
    Delete(DeleteArgs),
    /// Offline SQLite cleanup of archived/orphaned Zed threads.
    Prune(PruneArgs),
    /// Open a managed session in a Zed Terminal Thread (focus-safe by default; --now activates Zed).
    Open {
        thread_id: String,
        #[arg(long)]
        defer: bool,
        #[arg(long)]
        now: bool,
    },
    /// Diagnose desktop focus, screen lock, idle time, and shortcut injection readiness.
    Focus,
    #[command(name = "terminal-init", hide = true)]
    TerminalInit,
}

#[derive(Args)]
pub struct DaemonArgs {
    /// Legacy flag equivalent to `daemon stop`.
    #[arg(long)]
    pub stop: bool,
    #[command(subcommand)]
    pub sub: Option<DaemonSub>,
}

#[derive(Subcommand)]
pub enum DaemonSub {
    Start {
        #[arg(long)]
        foreground: bool,
        #[arg(long)]
        port: Option<u16>,
    },
    Stop,
    Status,
}

#[derive(Args)]
pub struct WorkspaceCmd {
    #[command(subcommand)]
    pub sub: WorkspaceSub,
}

#[derive(Subcommand)]
pub enum WorkspaceSub {
    Create {
        path: Option<PathBuf>,
        #[arg(long)]
        git_worktree: bool,
        #[arg(long)]
        repo_path: Option<PathBuf>,
        #[arg(long)]
        branch_slug: Option<String>,
        #[arg(long)]
        base_ref: Option<String>,
        #[arg(long)]
        target_dir: Option<PathBuf>,
    },
    List {
        #[arg(long)]
        no_zed: bool,
    },
    Remove {
        workspace_id: String,
        #[arg(short, long)]
        force: bool,
    },
}

#[derive(Args)]
pub struct SessionCmd {
    #[command(subcommand)]
    pub sub: SessionSub,
}

#[derive(Subcommand)]
pub enum SessionSub {
    Create(CreateArgs),
    List(LsArgs),
    Status {
        session_id: String,
    },
    Open {
        session_id: String,
        #[arg(long)]
        defer: bool,
        #[arg(long)]
        now: bool,
    },
    Delete(DeleteArgs),
}

#[derive(Args)]
pub struct TurnCmd {
    #[command(subcommand)]
    pub sub: TurnSub,
}

#[derive(Subcommand)]
pub enum TurnSub {
    Send {
        session_id: String,
        prompt: String,
        #[arg(long)]
        no_wait: bool,
    },
    Steer {
        session_id: String,
        prompt: String,
        #[arg(long)]
        interrupt_active: bool,
    },
    Interrupt {
        session_id: String,
        #[arg(long)]
        clear_queue: bool,
    },
}

#[derive(Args)]
pub struct ApprovalCmd {
    #[command(subcommand)]
    pub sub: ApprovalSub,
}

#[derive(Subcommand)]
pub enum ApprovalSub {
    List {
        #[arg(long)]
        status: Option<String>,
    },
    Allow {
        approval_id: String,
    },
    Reject {
        approval_id: String,
        #[arg(long)]
        note: Option<String>,
    },
    Revise {
        approval_id: String,
        #[arg(long)]
        note: String,
    },
}

#[derive(Args)]
pub struct TokenCmd {
    #[command(subcommand)]
    pub sub: TokenSub,
}

#[derive(Subcommand)]
pub enum TokenSub {
    Show,
    Rotate,
}

#[derive(Args)]
pub struct CreateArgs {
    #[arg(short = 'b', long)]
    pub backend: Option<String>,
    #[arg(short = 'C', long)]
    pub cwd: Option<PathBuf>,
    #[arg(long)]
    pub workspace_id: Option<String>,
    #[arg(short = 't', long)]
    pub title: Option<String>,
    #[arg(long)]
    pub profile: Option<String>,
    #[arg(short = 'p', long)]
    pub prompt: Option<String>,
    #[arg(long)]
    pub wait: bool,
    #[arg(short = 'o', long)]
    pub print_output: bool,
    /// Queue session for focus-safe deferred Zed Terminal Thread auto-bind (default).
    #[arg(long)]
    pub open: bool,
    /// Do not auto-bind this session to a Zed Terminal Thread.
    #[arg(long = "no-open")]
    pub no_open: bool,
    /// Accepted for backward compatibility (deferred auto-bind is the default).
    #[arg(long = "defer")]
    pub defer_ui: bool,
    #[arg(long = "now", hide = true)]
    pub open_now: bool,
    #[arg(long = "acp-cmd", hide = true)]
    pub acp_cmd: Option<String>,
}

#[derive(Args)]
pub struct LsArgs {
    #[arg(short = 'C', long)]
    pub cwd: Option<PathBuf>,
    #[arg(long)]
    pub state: Option<String>,
}

#[derive(Args)]
pub struct SendArgs {
    pub thread_id: String,
    pub prompt: String,
    #[arg(long)]
    pub no_wait: bool,
}

#[derive(Args)]
pub struct LogsArgs {
    pub thread_id: String,
    #[arg(short = 'n', long = "lines", default_value_t = 100)]
    pub lines: u64,
}

#[derive(Args)]
pub struct DeleteArgs {
    pub thread_ids: Vec<String>,
    #[arg(long)]
    pub no_cascade: bool,
    #[arg(short, long)]
    pub force: bool,
}

#[derive(Args)]
pub struct PruneArgs {
    #[arg(long)]
    pub dry_run: bool,
    #[arg(long)]
    pub all: bool,
    #[arg(long = "thread-id")]
    pub thread_ids: Vec<String>,
    #[arg(long = "zed-data-dir")]
    pub zed_data_dirs: Vec<PathBuf>,
}

async fn post_tool(base_url: &str, token: &str, tool: &str, args: Value) -> Result<Value> {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base_url}/api/tool/{tool}"))
        .bearer_auth(token)
        .json(&json!({ "arguments": args }))
        .send()
        .await
        .map_err(|e| BrokerError::Process(e.to_string()))?;
    let val: Value = resp
        .json()
        .await
        .map_err(|e| BrokerError::Process(e.to_string()))?;
    if !val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let msg = val
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("request failed");
        return Err(BrokerError::Process(msg.to_string()));
    }
    Ok(val)
}

pub async fn run_cli(raw_args: Vec<String>) -> i32 {
    let cli = match Cli::try_parse_from(raw_args) {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            return e.exit_code();
        }
    };
    let explicit_state_dir = cli.state_dir.clone();
    let state_dir = resolve_state_dir(explicit_state_dir.as_deref());
    let json_mode = cli.json;

    match dispatch(cli.command, explicit_state_dir.as_deref(), &state_dir, json_mode).await {
        Ok(code) => code,
        Err(err) => {
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "ok": false, "error": err.to_string() }))
                        .unwrap()
                );
            } else {
                eprintln!("{err}");
            }
            1
        }
    }
}

async fn dispatch(
    cmd: TopCommand,
    explicit_state_dir: Option<&Path>,
    state_dir: &Path,
    json_mode: bool,
) -> Result<i32> {
    match cmd {
        TopCommand::Daemon(d) => {
            if d.stop || matches!(d.sub, Some(DaemonSub::Stop)) {
                let stopped = daemon::stop_daemon(state_dir).await?;
                if json_mode {
                    println!("{}", json!({ "ok": true, "stopped": stopped }));
                } else if stopped {
                    println!("daemon stopped");
                } else {
                    println!("daemon not running");
                }
                return Ok(0);
            }
            match d.sub.unwrap_or(DaemonSub::Status) {
                DaemonSub::Start { foreground, port } => {
                    if foreground {
                        daemon::run_daemon_foreground(state_dir, port, None).await?;
                    } else {
                        let (url, _) = daemon::ensure_daemon_running(state_dir).await?;
                        if json_mode {
                            println!("{}", json!({ "ok": true, "bind_url": url }));
                        } else {
                            println!("daemon running at {url}");
                        }
                    }
                }
                DaemonSub::Stop => {
                    daemon::stop_daemon(state_dir).await?;
                }
                DaemonSub::Status => {
                    let running = daemon::ping_daemon(state_dir).await;
                    if json_mode {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "running": running.is_some(),
                                "daemon": running,
                            }))?
                        );
                    } else if let Some(info) = running {
                        println!("running pid={} url={}", info.pid, info.bind_url);
                    } else {
                        println!("stopped");
                    }
                }
            }
            Ok(0)
        }

        TopCommand::Token(t) => {
            match t.sub {
                TokenSub::Show => {
                    let tok = ensure_persisted_token(state_dir)?;
                    if json_mode {
                        println!("{}", json!({ "ok": true, "token": tok }));
                    } else {
                        println!("{tok}");
                    }
                }
                TokenSub::Rotate => {
                    let tok = rotate_token(state_dir)?;
                    if json_mode {
                        println!("{}", json!({ "ok": true, "rotated": true, "token": tok }));
                    } else {
                        println!("{tok}");
                    }
                }
            }
            Ok(0)
        }

        TopCommand::Mcp => {
            let (url, tok) = daemon::ensure_daemon_running(state_dir).await?;
            run_stdio_proxy(&url, &tok).await?;
            Ok(0)
        }

        TopCommand::InstallConfig {
            launcher_path,
            zed_config_dir,
            zed_data_dir,
            version,
        } => {
            let cfg_dirs = zed_config_dir
                .map(|d| vec![d])
                .unwrap_or_else(default_zed_config_dirs);
            let data_dirs = zed_data_dir
                .map(|d| vec![d])
                .unwrap_or_else(default_zed_data_dirs);
            for c in &cfg_dirs {
                merge_zed_settings(&c.join("settings.json"), &launcher_path, true)?;
                merge_zed_keymap(&c.join("keymap.json"))?;
            }
            for d in &data_dirs {
                update_extensions_index(&d.join("extensions/index.json"), &version)?;
            }
            if json_mode {
                println!("{}", json!({ "ok": true }));
            }
            Ok(0)
        }

        TopCommand::UninstallConfig {
            zed_config_dir,
            zed_data_dir,
        } => {
            let cfg_dirs = zed_config_dir
                .map(|d| vec![d])
                .unwrap_or_else(default_zed_config_dirs);
            let data_dirs = zed_data_dir
                .map(|d| vec![d])
                .unwrap_or_else(default_zed_data_dirs);
            for c in &cfg_dirs {
                let _ = unmerge_zed_settings(&c.join("settings.json"));
                let _ = unmerge_zed_keymap(&c.join("keymap.json"));
            }
            for d in &data_dirs {
                let _ = remove_from_extensions_index(&d.join("extensions/index.json"));
            }
            if json_mode {
                println!("{}", json!({ "ok": true }));
            }
            Ok(0)
        }

        TopCommand::ZedWorkspaces { zed_data_dir } => {
            let dirs = zed_data_dir
                .map(|d| vec![d])
                .unwrap_or_else(default_zed_data_dirs);
            let workspaces = discover_zed_workspaces(&dirs)?;
            if json_mode {
                println!("{}", serde_json::to_string_pretty(&workspaces)?);
            } else {
                for w in workspaces {
                    println!("{}", w.display());
                }
            }
            Ok(0)
        }

        TopCommand::Approval(a) => handle_approval(a.sub, state_dir, json_mode).await,
        TopCommand::Approvals => {
            handle_approval(ApprovalSub::List { status: None }, state_dir, json_mode).await
        }

        TopCommand::Workspace(w) => {
            let (url, tok) = daemon::ensure_daemon_running(state_dir).await?;
            match w.sub {
                WorkspaceSub::Create {
                    path,
                    git_worktree,
                    repo_path,
                    branch_slug,
                    base_ref,
                    target_dir,
                } => {
                    let res = post_tool(
                        &url,
                        &tok,
                        "workspace_create",
                        json!({
                            "path": path,
                            "git_worktree": git_worktree,
                            "repo_path": repo_path,
                            "branch_slug": branch_slug,
                            "base_ref": base_ref,
                            "target_dir": target_dir,
                        }),
                    )
                    .await?;
                    print_or_field(&res, json_mode, &["workspace", "workspace_id"]);
                }
                WorkspaceSub::List { no_zed } => {
                    let res = post_tool(
                        &url,
                        &tok,
                        "workspace_list",
                        json!({ "include_zed": !no_zed }),
                    )
                    .await?;
                    if json_mode {
                        println!("{}", serde_json::to_string_pretty(&res)?);
                    } else {
                        for ws in res["workspaces"].as_array().into_iter().flatten() {
                            println!(
                                "{}\t{}\t{}",
                                ws["workspace_id"].as_str().unwrap_or(""),
                                ws["kind"].as_str().unwrap_or(""),
                                ws["root_path"].as_str().unwrap_or("")
                            );
                        }
                    }
                }
                WorkspaceSub::Remove {
                    workspace_id,
                    force,
                } => {
                    let res = post_tool(
                        &url,
                        &tok,
                        "workspace_remove",
                        json!({ "workspace_id": workspace_id, "force": force }),
                    )
                    .await?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                }
            }
            Ok(0)
        }

        TopCommand::Session(s) => match s.sub {
            SessionSub::Create(args) => handle_create(args, state_dir, json_mode).await,
            SessionSub::List(args) => handle_ls(args, state_dir, json_mode).await,
            SessionSub::Status { session_id } => {
                handle_status(&session_id, state_dir, json_mode).await
            }
            SessionSub::Open {
                session_id,
                defer,
                now,
            } => handle_open(&session_id, defer, now, state_dir, json_mode).await,
            SessionSub::Delete(args) => handle_delete(args, state_dir, json_mode).await,
        },

        TopCommand::Turn(t) => {
            let (url, tok) = daemon::ensure_daemon_running(state_dir).await?;
            match t.sub {
                TurnSub::Send {
                    session_id,
                    prompt,
                    no_wait,
                } => {
                    let res = post_tool(
                        &url,
                        &tok,
                        "turn_send",
                        json!({ "session_id": session_id, "prompt": prompt, "wait": !no_wait }),
                    )
                    .await?;
                    print_turn_result(&res, json_mode);
                }
                TurnSub::Steer {
                    session_id,
                    prompt,
                    interrupt_active,
                } => {
                    let res = post_tool(
                        &url,
                        &tok,
                        "turn_steer",
                        json!({
                            "session_id": session_id,
                            "prompt": prompt,
                            "interrupt_active": interrupt_active,
                        }),
                    )
                    .await?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                }
                TurnSub::Interrupt {
                    session_id,
                    clear_queue,
                } => {
                    let res = post_tool(
                        &url,
                        &tok,
                        "turn_interrupt",
                        json!({ "session_id": session_id, "clear_queue": clear_queue }),
                    )
                    .await?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                }
            }
            Ok(0)
        }

        TopCommand::Events {
            session_id,
            from_seq,
            limit,
        } => {
            let (url, tok) = daemon::ensure_daemon_running(state_dir).await?;
            let res = post_tool(
                &url,
                &tok,
                "events_read",
                json!({ "session_id": session_id, "from_seq": from_seq, "limit": limit }),
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(0)
        }

        TopCommand::Create(args) => handle_create(args, state_dir, json_mode).await,
        TopCommand::Ls(args) => handle_ls(args, state_dir, json_mode).await,
        TopCommand::Send(args) => {
            let (url, tok) = daemon::ensure_daemon_running(state_dir).await?;
            let res = post_tool(
                &url,
                &tok,
                "thread_send",
                json!({
                    "thread_id": args.thread_id,
                    "prompt": args.prompt,
                    "wait": !args.no_wait,
                }),
            )
            .await?;
            print_turn_result(&res, json_mode);
            Ok(0)
        }
        TopCommand::Logs(args) => {
            let (url, tok) = daemon::ensure_daemon_running(state_dir).await?;
            let res = post_tool(
                &url,
                &tok,
                "thread_logs",
                json!({ "thread_id": args.thread_id, "tail_lines": args.lines }),
            )
            .await?;
            if json_mode {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                print!("{}", res["logs"].as_str().unwrap_or(""));
            }
            Ok(0)
        }
        TopCommand::Status { thread_id } => handle_status(&thread_id, state_dir, json_mode).await,
        TopCommand::Attach {
            thread_id,
            from_seq,
            snapshot,
        } => {
            let (url, tok) = daemon::ensure_daemon_running(state_dir).await?;
            // If invoked non-interactively from Zed's WASM slash command (`ZED_THREADS_SLASH_CMD=1`), force snapshot mode.
            let snap = snapshot || std::env::var("ZED_THREADS_SLASH_CMD").as_deref() == Ok("1");
            attach::run_attach(&url, &tok, &thread_id, from_seq, snap).await?;
            Ok(0)
        }
        TopCommand::Delete(args) => handle_delete(args, state_dir, json_mode).await,
        TopCommand::Prune(args) => {
            let dirs = if args.zed_data_dirs.is_empty() {
                None
            } else {
                Some(args.zed_data_dirs)
            };
            let report = prune_zed_databases(PruneOptions {
                zed_data_dirs: dirs,
                thread_ids: args.thread_ids,
                prune_all: args.all,
                dry_run: args.dry_run,
                check_running: true,
            })?;
            if json_mode {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                let mode = if report.dry_run { "dry-run" } else { "pruned" };
                println!(
                    "{mode}: sidebar_threads={} sidebar_terminal_threads={} threads_db={}",
                    report.sidebar_threads_deleted,
                    report.sidebar_terminal_threads_deleted,
                    report.threads_db_deleted
                );
            }
            Ok(0)
        }

        TopCommand::Open {
            thread_id,
            defer,
            now,
        } => handle_open(&thread_id, defer, now, state_dir, json_mode).await,
        TopCommand::Focus => handle_focus(state_dir, json_mode).await,
        TopCommand::TerminalInit => handle_terminal_init(explicit_state_dir, state_dir).await,
    }
}

async fn handle_approval(sub: ApprovalSub, state_dir: &Path, json_mode: bool) -> Result<i32> {
    match sub {
        ApprovalSub::List { status } => {
            let store = BrokerStore::open_without_reconcile(state_dir, 0)?;
            let filter = status.as_deref().map(ApprovalStatus::from_db).transpose()?;
            let _ = store.expire_overdue_approvals(chrono::Utc::now());
            let items = store.list_approvals(filter)?;
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "ok": true, "approvals": items }))?
                );
            } else if items.is_empty() {
                println!("(no approvals)");
            } else {
                for a in items {
                    println!(
                        "{}\t{}\t{}\t{}",
                        a.approval_id,
                        a.status.as_str(),
                        a.action,
                        a.summary
                    );
                }
            }
            Ok(0)
        }
        ApprovalSub::Allow { approval_id } => {
            let db_path = state_dir.join("broker.db");
            let resolved = BrokerStore::resolve_approval_on_db(
                &db_path,
                &approval_id,
                ApprovalStatus::Allowed,
                None,
            )?;
            // If daemon is not running, execute locally right away; if daemon is running,
            // its background loop claims and executes it within 250ms (killing live PTYs/processes).
            if daemon::ping_daemon(state_dir).await.is_none() {
                let rt = BrokerRuntime::open(state_dir, None)?;
                for claimed in rt.core.store.claim_unexecuted_allowed_approvals()? {
                    let _ = rt.execute_approved_action(&claimed).await?;
                }
            }
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "ok": true, "approval": resolved }))?
                );
            } else {
                println!("allowed {}", resolved.approval_id);
            }
            Ok(0)
        }
        ApprovalSub::Reject { approval_id, note } => {
            let db_path = state_dir.join("broker.db");
            let resolved = BrokerStore::resolve_approval_on_db(
                &db_path,
                &approval_id,
                ApprovalStatus::Rejected,
                note.as_deref(),
            )?;
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "ok": true, "approval": resolved }))?
                );
            } else {
                println!("rejected {}", resolved.approval_id);
            }
            Ok(0)
        }
        ApprovalSub::Revise { approval_id, note } => {
            let db_path = state_dir.join("broker.db");
            let resolved = BrokerStore::resolve_approval_on_db(
                &db_path,
                &approval_id,
                ApprovalStatus::Revised,
                Some(&note),
            )?;
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "ok": true, "approval": resolved }))?
                );
            } else {
                println!("revised {}", resolved.approval_id);
            }
            Ok(0)
        }
    }
}

async fn handle_create(args: CreateArgs, state_dir: &Path, json_mode: bool) -> Result<i32> {
    if args.acp_cmd.is_some() {
        return Err(BrokerError::Deprecated(
            "--acp-cmd / ACP backend is deprecated; use direct CLI backends (claude, codex, opencode, agy, shell)"
                .to_string(),
        ));
    }
    let (url, tok) = daemon::ensure_daemon_running(state_dir).await?;
    let cwd = args
        .cwd
        .or_else(|| {
            std::env::var("ZED_THREADS_WORKTREE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let parent = std::env::var("ZED_THREAD_ID")
        .ok()
        .filter(|s| !s.trim().is_empty());

    let env_no_open = std::env::var("ZED_THREADS_NO_OPEN")
        .ok()
        .map(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    let mut payload = json!({
        "backend": args.backend,
        "cwd": cwd,
        "workspace_id": args.workspace_id,
        "title": args.title,
        "profile": args.profile,
        "prompt": args.prompt,
        "parent_thread_id": parent,
        "wait": args.wait,
    });
    if let Some(obj) = payload.as_object_mut() {
        if args.no_open {
            obj.insert("no_open".into(), Value::Bool(true));
            obj.insert("open".into(), Value::Bool(false));
        } else if args.open || args.defer_ui {
            obj.insert("open".into(), Value::Bool(true));
        } else if env_no_open {
            obj.insert("no_open".into(), Value::Bool(true));
        }
    }

    let res = post_tool(&url, &tok, "thread_create", payload).await?;

    if json_mode {
        println!("{}", serde_json::to_string_pretty(&res)?);
    } else if args.print_output && !res["output"].as_str().unwrap_or("").is_empty() {
        print!("{}", res["output"].as_str().unwrap_or(""));
    } else {
        println!("{}", res["thread"]["thread_id"].as_str().unwrap_or(""));
    }
    Ok(0)
}

async fn handle_ls(args: LsArgs, state_dir: &Path, json_mode: bool) -> Result<i32> {
    let (url, tok) = daemon::ensure_daemon_running(state_dir).await?;
    let res = post_tool(
        &url,
        &tok,
        "thread_list",
        json!({ "cwd": args.cwd, "state": args.state }),
    )
    .await?;
    if json_mode {
        println!("{}", serde_json::to_string_pretty(&res)?);
    } else {
        for row in res["threads"].as_array().into_iter().flatten() {
            let parent = row["parent_thread_id"].as_str().unwrap_or("-");
            let ui_badge = if row["ui_bound"].as_bool() == Some(true) {
                "ui"
            } else if row["defer_ui"].as_bool() == Some(true) {
                "defer"
            } else {
                "-"
            };
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                row["thread_id"].as_str().unwrap_or(""),
                row["backend"].as_str().unwrap_or(""),
                row["state"].as_str().unwrap_or(""),
                ui_badge,
                parent,
                row["cwd"].as_str().unwrap_or(""),
                row["title"].as_str().unwrap_or(""),
            );
        }
    }
    Ok(0)
}

async fn handle_status(sid: &str, state_dir: &Path, json_mode: bool) -> Result<i32> {
    let (url, tok) = daemon::ensure_daemon_running(state_dir).await?;
    let res = post_tool(&url, &tok, "session_status", json!({ "session_id": sid })).await?;
    if json_mode {
        println!("{}", serde_json::to_string_pretty(&res["thread"])?);
    } else {
        let t = &res["thread"];
        println!(
            "{}  backend={}  state={}  pid={:?}  cwd={}",
            t["thread_id"].as_str().unwrap_or(""),
            t["backend"].as_str().unwrap_or(""),
            t["state"].as_str().unwrap_or(""),
            t["pid"].as_u64(),
            t["cwd"].as_str().unwrap_or(""),
        );
    }
    Ok(0)
}

async fn handle_delete(args: DeleteArgs, state_dir: &Path, json_mode: bool) -> Result<i32> {
    let (url, tok) = daemon::ensure_daemon_running(state_dir).await?;
    let mut results = Vec::new();
    for tid in args.thread_ids {
        let res = post_tool(
            &url,
            &tok,
            "session_delete",
            json!({ "session_id": tid, "cascade": !args.no_cascade }),
        )
        .await?;
        results.push(res);
    }
    if json_mode {
        println!("{}", serde_json::to_string_pretty(&results)?);
    } else {
        for r in results {
            if r["status"].as_str() == Some("pending_approval") {
                println!(
                    "pending approval: {} (run: zed-thread approval allow {})",
                    r["approval_id"].as_str().unwrap_or(""),
                    r["approval_id"].as_str().unwrap_or("")
                );
            } else if let Some(arr) = r["deleted"].as_array() {
                for id in arr {
                    println!("{}", id.as_str().unwrap_or(""));
                }
            }
        }
    }
    Ok(0)
}

async fn handle_open(
    sid: &str,
    defer: bool,
    now: bool,
    state_dir: &Path,
    json_mode: bool,
) -> Result<i32> {
    let (url, tok) = daemon::ensure_daemon_running(state_dir).await?;
    if now && !defer {
        let status = post_tool(&url, &tok, "session_status", json!({ "session_id": sid })).await?;
        let workspace_hint = status["session"]["cwd"].as_str().map(PathBuf::from);
        let probe = default_desktop_probe();
        let injector = default_key_injector();
        let snapshot = probe.snapshot().await;
        if !snapshot.focused_app.is_zed() {
            activate_zed_window(workspace_hint.as_deref(), injector.as_ref()).await?;
            tokio::time::sleep(Duration::from_millis(220)).await;
        }
    }

    let res = post_tool(
        &url,
        &tok,
        "session_open",
        json!({ "session_id": sid, "defer": defer }),
    )
    .await?;

    if json_mode {
        println!("{}", serde_json::to_string_pretty(&res)?);
    } else {
        let status = res["open"]["status"].as_str().unwrap_or("deferred");
        if let Some(reason) = res["open"]["reason"].as_str() {
            println!("{status} {sid} ({reason})");
        } else {
            println!("{status} {sid}");
        }
    }
    Ok(0)
}

async fn handle_focus(state_dir: &Path, json_mode: bool) -> Result<i32> {
    let cfg = BrokerCore::load_config(state_dir).unwrap_or_default();
    let watch_cfg = BindWatchConfig::from_config_and_env(&cfg);
    let probe = default_desktop_probe();
    let injector = default_key_injector();
    let diag = focus_diagnostic(
        probe.as_ref(),
        injector.as_ref(),
        watch_cfg.idle_floor_ms,
        watch_cfg.enabled,
    )
    .await;

    if !diag.capability.can_inject {
        if let Some(ref detail) = diag.capability.detail {
            eprintln!("warning: shortcut injection unavailable: {detail}");
        }
    }

    if json_mode {
        println!("{}", serde_json::to_string_pretty(&diag)?);
    } else {
        let idle_str = diag
            .snapshot
            .idle_ms
            .map(|ms| format!("{ms}ms"))
            .unwrap_or_else(|| "unknown".to_string());
        let gate_str = match diag.gate {
            BindGate::Ready => "ready".to_string(),
            BindGate::Skip(reason) => format!("skip ({})", reason.as_str()),
        };
        println!("platform: {}", diag.snapshot.platform);
        println!("zed_running: {}", diag.snapshot.zed_running);
        println!("focused_app: {}", diag.snapshot.focused_app.label());
        println!("screen_locked: {}", diag.snapshot.screen_locked);
        println!("idle: {idle_str} (floor {}ms)", diag.idle_floor_ms);
        println!(
            "injector: {} (can_inject={})",
            diag.capability.mechanism, diag.capability.can_inject
        );
        println!("bind_watch_enabled: {}", diag.bind_watch_enabled);
        println!("gate: {gate_str}");
    }
    Ok(0)
}

fn resolve_terminal_init_launcher() -> String {
    if let Ok(home) = std::env::var("ZED_THREADS_HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            let cand = Path::new(trimmed).join("bin").join("zed-threads-launch");
            if is_executable(&cand) {
                return cand.to_string_lossy().into_owned();
            }
        }
    }
    std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "zed-thread".to_string())
}

async fn handle_terminal_init(
    explicit_state_dir: Option<&Path>,
    resolved_state_dir: &Path,
) -> Result<i32> {
    let Some(info) = daemon::read_daemon_info(resolved_state_dir) else {
        println!(":");
        return Ok(0);
    };
    let Ok(raw_token) = std::fs::read_to_string(resolved_state_dir.join("broker.token")) else {
        println!(":");
        return Ok(0);
    };
    let token = raw_token.trim();
    if token.is_empty() {
        println!(":");
        return Ok(0);
    }

    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_millis(400))
        .build()
    else {
        println!(":");
        return Ok(0);
    };
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_string());
    let resp = match client
        .post(format!("{}/ui/claim", info.bind_url))
        .bearer_auth(token)
        .json(&json!({ "cwd": cwd }))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => {
            println!(":");
            return Ok(0);
        }
    };
    let Ok(val) = resp.json::<Value>().await else {
        println!(":");
        return Ok(0);
    };
    if val.get("claimed").and_then(Value::as_bool) != Some(true) {
        println!(":");
        return Ok(0);
    }
    let Some(sid) = val
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        println!(":");
        return Ok(0);
    };

    let launcher = resolve_terminal_init_launcher();
    let preserve_state_dir = explicit_state_dir.is_some()
        || std::env::var("ZED_THREADS_STATE_DIR")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
    if preserve_state_dir {
        println!(
            "exec {} --state-dir {} attach {}",
            shell_quote_posix(&launcher),
            shell_quote_posix(&resolved_state_dir.to_string_lossy()),
            shell_quote_posix(sid)
        );
    } else {
        println!(
            "exec {} attach {}",
            shell_quote_posix(&launcher),
            shell_quote_posix(sid)
        );
    }
    Ok(0)
}

fn print_or_field(res: &Value, json_mode: bool, path: &[&str]) {
    if json_mode {
        println!("{}", serde_json::to_string_pretty(res).unwrap());
    } else {
        let mut cur = res;
        for key in path {
            cur = &cur[*key];
        }
        println!("{}", cur.as_str().unwrap_or(""));
    }
}

fn print_turn_result(res: &Value, json_mode: bool) {
    if json_mode {
        println!("{}", serde_json::to_string_pretty(res).unwrap());
    } else if let Some(out) = res["output"].as_str().filter(|s| !s.is_empty()) {
        print!("{out}");
        if !out.ends_with('\n') {
            println!();
        }
    } else {
        println!(
            "{}",
            res["status"]
                .as_str()
                .or_else(|| res["session"]["state"].as_str())
                .unwrap_or("ok")
        );
    }
}

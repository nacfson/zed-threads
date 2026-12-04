use crate::core::env::resolve_bin_dir;
use crate::core::model::{
    new_session_id, ApprovalRequest, ApprovalStatus, BrokerError, DriverKind, EventKind,
    LegacyThreadRecord, Result, Session, SessionState, TurnMode, UiBindState,
};
use crate::core::BrokerCore;
use crate::drivers::json_cli::{run_json_cli_turn, ActiveCliRegistry};
use crate::drivers::pty::{run_discrete_shell_command, PtySessionManager};
use crate::drivers::{default_backend_name, resolve_cli_binary};
use crate::zed::binder::{BindWatchConfig, OpenPolicy, UiBinder};
use crate::zed::default_zed_data_dirs;
use crate::zed::desktop::{DesktopProbe, KeyInjector};
use crate::zed::prune::{prune_zed_databases, PruneOptions};
use crate::zed::sqlite::{discover_zed_threads, discover_zed_workspaces};
use chrono::Utc;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::ErrorData as McpError;
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct BrokerRuntime {
    pub core: BrokerCore,
    pub active_cli: ActiveCliRegistry,
    pub pty: PtySessionManager,
    pub ui: UiBinder,
    pub bin_dir: PathBuf,
    pub subscriber_count: Arc<AtomicUsize>,
    worker_locks: Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<Mutex<()>>>>>,
}

impl BrokerRuntime {
    pub fn open(state_dir: &Path, bin_dir: Option<PathBuf>) -> Result<Self> {
        let core = BrokerCore::open(state_dir)?;
        let ui = UiBinder::with_defaults(core.store.clone(), &core.config);
        Ok(Self {
            core,
            active_cli: ActiveCliRegistry::default(),
            pty: PtySessionManager::default(),
            ui,
            bin_dir: bin_dir.unwrap_or_else(resolve_bin_dir),
            subscriber_count: Arc::new(AtomicUsize::new(0)),
            worker_locks: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        })
    }

    pub fn open_with_ui(
        state_dir: &Path,
        bin_dir: Option<PathBuf>,
        probe: Arc<dyn DesktopProbe>,
        injector: Arc<dyn KeyInjector>,
        watch_cfg: BindWatchConfig,
    ) -> Result<Self> {
        let core = BrokerCore::open(state_dir)?;
        let ui = UiBinder::new(core.store.clone(), probe, injector, watch_cfg);
        Ok(Self {
            core,
            active_cli: ActiveCliRegistry::default(),
            pty: PtySessionManager::default(),
            ui,
            bin_dir: bin_dir.unwrap_or_else(resolve_bin_dir),
            subscriber_count: Arc::new(AtomicUsize::new(0)),
            worker_locks: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        })
    }

    fn session_worker_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        let mut map = self.worker_locks.lock().unwrap();
        map.entry(session_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub fn try_acquire_subscriber(&self) -> Result<SubscriberGuard> {
        let max = self.core.config.max_subscribers;
        let prev = self.subscriber_count.fetch_add(1, Ordering::SeqCst);
        if prev >= max {
            self.subscriber_count.fetch_sub(1, Ordering::SeqCst);
            return Err(BrokerError::CapacityExceeded(format!(
                "maximum concurrent subscribers ({max}) reached"
            )));
        }
        Ok(SubscriberGuard {
            counter: self.subscriber_count.clone(),
        })
    }

    /// Execute a locally-approved action after `zed-thread approval allow <id>` flips status to `allowed`.
    pub async fn execute_approved_action(&self, req: &ApprovalRequest) -> Result<Value> {
        let payload: Value = serde_json::from_str(&req.payload_json).unwrap_or(Value::Null);
        let result = match req.action.as_str() {
            "session.delete" => {
                let sid = payload
                    .get("session_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| BrokerError::InvalidArgument("missing session_id".into()))?;
                let cascade = payload
                    .get("cascade")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                self.delete_session_unchecked(sid, cascade)
            }
            "workspace.remove_worktree" => {
                let wid = payload
                    .get("workspace_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| BrokerError::InvalidArgument("missing workspace_id".into()))?;
                let force = payload
                    .get("force")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let ws = self.core.workspaces.remove_workspace(wid, force).await?;
                Ok(json!({ "ok": true, "removed_workspace": ws }))
            }
            other => Err(BrokerError::InvalidArgument(format!(
                "no executor registered for approved action '{other}'"
            ))),
        }?;
        self.core.governance.emit_resolved_event(req);
        Ok(result)
    }

    pub fn delete_session_unchecked(&self, session_id: &str, cascade: bool) -> Result<Value> {
        let mut to_delete = vec![session_id.to_string()];
        if cascade {
            let children = self.core.store.cascade_children(session_id)?;
            to_delete.extend(children);
        }
        let mut removed = Vec::new();
        for sid in to_delete {
            self.ui.cancel_session(&sid);
            let _ = self.core.turns.clear_queue(&sid);
            self.active_cli.interrupt(&sid);
            self.pty.kill(&sid);
            let _ = self.core.store.append_event(
                &sid,
                None,
                EventKind::SessionStateChanged,
                json!({ "state": "deleted" }),
            );
            if self.core.store.delete_session(&sid)? {
                removed.push(sid);
            }
        }
        if removed.is_empty() {
            return Err(BrokerError::NotFound(format!("session {session_id}")));
        }
        Ok(json!({ "ok": true, "deleted": removed }))
    }

    /// Invoke a named MCP/CLI tool. `bypass_governance` is only true for trusted local CLI calls
    /// when explicitly bypassing remote gating; all HTTP/MCP calls pass `bypass_governance = false`.
    pub async fn call_tool(
        &self,
        name: &str,
        args: &Value,
        bypass_governance: bool,
    ) -> Result<Value> {
        match name {
            // --- Primary Structured Tools ---
            "workspace_create" => self.tool_workspace_create(args).await,
            "workspace_list" => self.tool_workspace_list(args),
            "workspace_remove" => self.tool_workspace_remove(args, bypass_governance).await,
            "session_create" => self.tool_session_create(args, false).await,
            "session_list" => self.tool_session_list(args, false),
            "session_status" => self.tool_session_status(args),
            "session_open" => self.tool_session_open(args).await,
            "session_delete" => self.tool_session_delete(args, bypass_governance),
            "turn_send" => self.tool_turn_send(args, false).await,
            "turn_steer" => self.tool_turn_steer(args).await,
            "turn_interrupt" => self.tool_turn_interrupt(args),
            "events_read" => self.tool_events_read(args),
            "approval_list" => self.tool_approval_list(args),
            "zed_threads_list" => self.tool_zed_threads_list(args),
            "zed_prune" => self.tool_zed_prune(args),

            // --- Backward-Compatible Legacy `thread_*` Aliases ---
            "thread_create" => self.tool_session_create(args, true).await,
            "thread_list" => self.tool_session_list(args, true),
            "thread_open" => self.tool_session_open(args).await,
            "thread_send" => self.tool_turn_send(args, true).await,
            "thread_logs" => self.tool_thread_logs(args),
            "thread_delete" => self.tool_session_delete(args, bypass_governance),

            other => Err(BrokerError::NotFound(format!("unknown tool: {other}"))),
        }
    }

    async fn tool_workspace_create(&self, args: &Value) -> Result<Value> {
        let git_worktree = args
            .get("git_worktree")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ws = if git_worktree {
            let repo = args
                .get("repo_path")
                .or_else(|| args.get("path"))
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    BrokerError::InvalidArgument("repo_path or path is required".into())
                })?;
            let branch_slug = args.get("branch_slug").and_then(Value::as_str);
            let base_ref = args.get("base_ref").and_then(Value::as_str);
            let target_dir = args
                .get("target_dir")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            self.core
                .workspaces
                .create_git_worktree(
                    Path::new(repo),
                    branch_slug,
                    base_ref,
                    target_dir.as_deref(),
                )
                .await?
        } else {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| BrokerError::InvalidArgument("path is required".into()))?;
            self.core.workspaces.register_directory(Path::new(path))?
        };
        Ok(json!({ "ok": true, "workspace": ws }))
    }

    fn tool_workspace_list(&self, args: &Value) -> Result<Value> {
        let managed = self.core.workspaces.list()?;
        let include_zed = args
            .get("include_zed")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let zed_workspaces: Vec<String> = if include_zed {
            let dirs = default_zed_data_dirs();
            discover_zed_workspaces(&dirs)
                .unwrap_or_default()
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        } else {
            Vec::new()
        };
        Ok(json!({
            "ok": true,
            "workspaces": managed,
            "discovered_zed_workspaces": zed_workspaces,
        }))
    }

    async fn tool_workspace_remove(&self, args: &Value, bypass_governance: bool) -> Result<Value> {
        let wid = args
            .get("workspace_id")
            .and_then(Value::as_str)
            .ok_or_else(|| BrokerError::InvalidArgument("workspace_id is required".into()))?;
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let ws = self
            .core
            .store
            .get_workspace(wid)?
            .ok_or_else(|| BrokerError::NotFound(format!("workspace {wid}")))?;

        let action = if ws.kind == crate::core::model::WorkspaceKind::GitWorktree {
            "workspace.remove_worktree"
        } else {
            "workspace.remove"
        };
        if !bypass_governance && self.core.governance.is_gated(action) {
            let pending = self.core.governance.create_pending(
                action,
                None,
                format!("Remove workspace {} ({})", wid, ws.root_path.display()),
                json!({ "workspace_id": wid, "force": force }),
            )?;
            return Ok(json!({
                "ok": true,
                "status": "pending_approval",
                "approval_id": pending.approval_id,
                "expires_at": pending.expires_at,
                "summary": pending.summary,
            }));
        }

        let removed = self.core.workspaces.remove_workspace(wid, force).await?;
        Ok(json!({ "ok": true, "removed_workspace": removed }))
    }

    async fn tool_session_create(&self, args: &Value, legacy_shape: bool) -> Result<Value> {
        let active_count = self.core.store.count_active_sessions()?;
        if active_count >= self.core.config.max_concurrent_sessions {
            return Err(BrokerError::CapacityExceeded(format!(
                "max concurrent sessions ({}) reached",
                self.core.config.max_concurrent_sessions
            )));
        }

        let backend_name = args
            .get("backend")
            .or_else(|| args.get("driver"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(default_backend_name);
        let (driver, cli_name) = DriverKind::parse_user_backend(&backend_name)?;

        let profile_name = args
            .get("profile")
            .and_then(Value::as_str)
            .map(str::to_string);
        let profile_args = self.core.resolve_profile_args(profile_name.as_deref())?;

        // Resolve workspace by workspace_id or cwd.
        let ws = if let Some(wid) = args.get("workspace_id").and_then(Value::as_str) {
            self.core
                .store
                .get_workspace(wid)?
                .ok_or_else(|| BrokerError::NotFound(format!("workspace {wid}")))?
        } else {
            let cwd_str = args
                .get("cwd")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var("ZED_THREADS_WORKTREE")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .map(PathBuf::from)
                })
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            self.core.workspaces.register_directory(&cwd_str)?
        };

        let sid = new_session_id();
        let title = args
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| sid.clone());
        let parent_session_id = args
            .get("parent_session_id")
            .or_else(|| args.get("parent_thread_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string);

        let ui_bind = resolve_create_ui_bind(args);
        let now = Utc::now();
        let session = Session {
            session_id: sid.clone(),
            workspace_id: ws.workspace_id.clone(),
            cwd: ws.root_path.clone(),
            parent_session_id,
            title,
            driver,
            cli_name: cli_name.clone(),
            driver_session_id: None,
            profile_name,
            state: SessionState::Idle,
            ui_bind,
            capabilities: driver.capabilities(),
            pid: None,
            next_event_seq: 1,
            earliest_event_seq: 1,
            next_byte_offset: 0,
            earliest_byte_offset: 0,
            last_exit_code: None,
            created_at: now,
            updated_at: now,
        };
        self.core.store.insert_session(&session)?;

        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(false);
        let discrete_shell = args
            .get("discrete_shell")
            .and_then(Value::as_bool)
            .unwrap_or(driver == DriverKind::PtyShell && prompt.is_some() && wait);

        let mut output_text = String::new();
        if matches!(driver, DriverKind::PtyShell | DriverKind::PtyTui) && !discrete_shell {
            self.pty.spawn_session(
                self.core.store.clone(),
                &sid,
                cli_name.as_deref(),
                &ws.root_path,
                &self.bin_dir,
                prompt,
                &profile_args,
            )?;
        } else if let Some(prompt_text) = prompt {
            let turn_res = self
                .dispatch_turn(&sid, TurnMode::Queue, prompt_text, wait, discrete_shell)
                .await?;
            if let Some(t) = turn_res.get("output").and_then(Value::as_str) {
                output_text = t.to_string();
            }
        }

        let updated = self.core.store.get_session(&sid)?.unwrap_or(session);

        if legacy_shape {
            Ok(json!({
                "ok": true,
                "thread": LegacyThreadRecord::from(&updated),
                "session": updated,
                "output": output_text,
            }))
        } else {
            Ok(json!({
                "ok": true,
                "session": updated,
                "output": output_text,
            }))
        }
    }

    fn tool_session_list(&self, args: &Value, legacy_shape: bool) -> Result<Value> {
        let cwd = args.get("cwd").and_then(Value::as_str).map(PathBuf::from);
        let state = args
            .get("state")
            .and_then(Value::as_str)
            .map(SessionState::from_db)
            .transpose()?;
        let sessions = self.core.store.list_sessions(cwd.as_deref(), state)?;
        if legacy_shape {
            let threads: Vec<LegacyThreadRecord> =
                sessions.iter().map(LegacyThreadRecord::from).collect();
            Ok(json!({ "ok": true, "threads": threads, "sessions": sessions }))
        } else {
            Ok(json!({ "ok": true, "sessions": sessions }))
        }
    }

    fn tool_session_status(&self, args: &Value) -> Result<Value> {
        let sid = args
            .get("session_id")
            .or_else(|| args.get("thread_id"))
            .and_then(Value::as_str)
            .ok_or_else(|| BrokerError::InvalidArgument("session_id is required".into()))?;
        let session = self
            .core
            .store
            .get_session(sid)?
            .ok_or_else(|| BrokerError::NotFound(format!("session {sid}")))?;
        let turns = self.core.store.list_turns(sid)?;
        Ok(json!({
            "ok": true,
            "session": session,
            "thread": LegacyThreadRecord::from(&session),
            "turns": turns,
            "queued_turns": self.core.turns.queued_len(sid),
        }))
    }

    async fn tool_session_open(&self, args: &Value) -> Result<Value> {
        let sid = args
            .get("session_id")
            .or_else(|| args.get("thread_id"))
            .and_then(Value::as_str)
            .ok_or_else(|| BrokerError::InvalidArgument("session_id is required".into()))?;
        let defer = args.get("defer").and_then(Value::as_bool).unwrap_or(false);
        let policy = if defer {
            OpenPolicy::Defer
        } else {
            OpenPolicy::FocusSafeNow
        };
        let outcome = self.ui.open_session(sid, policy).await?;
        let session = self.core.store.get_session(sid)?;
        let thread = session.as_ref().map(LegacyThreadRecord::from);
        Ok(json!({
            "ok": true,
            "open": outcome,
            "session": session,
            "thread": thread,
        }))
    }

    fn tool_session_delete(&self, args: &Value, bypass_governance: bool) -> Result<Value> {
        let sid = args
            .get("session_id")
            .or_else(|| args.get("thread_id"))
            .and_then(Value::as_str)
            .ok_or_else(|| BrokerError::InvalidArgument("session_id is required".into()))?;
        let cascade = args.get("cascade").and_then(Value::as_bool).unwrap_or(true);
        let session = self
            .core
            .store
            .get_session(sid)?
            .ok_or_else(|| BrokerError::NotFound(format!("session {sid}")))?;

        if !bypass_governance && self.core.governance.is_gated("session.delete") {
            let pending = self.core.governance.create_pending(
                "session.delete",
                Some(sid.to_string()),
                format!("Delete session {} ({})", sid, session.title),
                json!({ "session_id": sid, "cascade": cascade }),
            )?;
            return Ok(json!({
                "ok": true,
                "status": "pending_approval",
                "approval_id": pending.approval_id,
                "expires_at": pending.expires_at,
                "summary": pending.summary,
            }));
        }

        self.delete_session_unchecked(sid, cascade)
    }

    async fn tool_turn_send(&self, args: &Value, legacy_shape: bool) -> Result<Value> {
        let sid = args
            .get("session_id")
            .or_else(|| args.get("thread_id"))
            .and_then(Value::as_str)
            .ok_or_else(|| BrokerError::InvalidArgument("session_id is required".into()))?;
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .ok_or_else(|| BrokerError::InvalidArgument("prompt is required".into()))?;
        let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(true);
        let discrete_shell = args
            .get("discrete_shell")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut res = self
            .dispatch_turn(sid, TurnMode::Queue, prompt, wait, discrete_shell)
            .await?;
        if legacy_shape {
            if let Some(session) = self.core.store.get_session(sid)? {
                res["thread"] = serde_json::to_value(LegacyThreadRecord::from(&session))?;
            }
        }
        Ok(res)
    }

    async fn tool_turn_steer(&self, args: &Value) -> Result<Value> {
        let sid = args
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(|| BrokerError::InvalidArgument("session_id is required".into()))?;
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .ok_or_else(|| BrokerError::InvalidArgument("prompt is required".into()))?;
        let interrupt_active = args
            .get("interrupt_active")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let session = self
            .core
            .store
            .get_session(sid)?
            .ok_or_else(|| BrokerError::NotFound(format!("session {sid}")))?;

        if matches!(session.driver, DriverKind::PtyShell | DriverKind::PtyTui) {
            if !self.pty.is_alive(sid) {
                let profile_args = self
                    .core
                    .resolve_profile_args(session.profile_name.as_deref())?;
                self.pty.spawn_session(
                    self.core.store.clone(),
                    sid,
                    session.cli_name.as_deref(),
                    &session.cwd,
                    &self.bin_dir,
                    None,
                    &profile_args,
                )?;
            }
            self.pty.send_line(sid, prompt)?;
            return Ok(json!({ "ok": true, "mode": "steer_pty", "session_id": sid }));
        }

        if interrupt_active {
            self.active_cli.interrupt(sid);
        }
        self.dispatch_turn(sid, TurnMode::Steer, prompt, false, false)
            .await
    }

    fn tool_turn_interrupt(&self, args: &Value) -> Result<Value> {
        let sid = args
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(|| BrokerError::InvalidArgument("session_id is required".into()))?;
        let clear_queue = args
            .get("clear_queue")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let session = self
            .core
            .store
            .get_session(sid)?
            .ok_or_else(|| BrokerError::NotFound(format!("session {sid}")))?;

        let interrupted = if matches!(session.driver, DriverKind::PtyShell | DriverKind::PtyTui) {
            self.pty.interrupt(sid).is_ok()
        } else {
            self.active_cli.interrupt(sid)
        };
        let cleared = if clear_queue {
            self.core.turns.clear_queue(sid)?
        } else {
            0
        };
        Ok(json!({
            "ok": true,
            "session_id": sid,
            "interrupted": interrupted,
            "cleared_turns": cleared,
        }))
    }

    async fn dispatch_turn(
        &self,
        session_id: &str,
        mode: TurnMode,
        prompt: &str,
        wait: bool,
        discrete_shell: bool,
    ) -> Result<Value> {
        let session = self
            .core
            .store
            .get_session(session_id)?
            .ok_or_else(|| BrokerError::NotFound(format!("session {session_id}")))?;

        if matches!(session.driver, DriverKind::PtyShell | DriverKind::PtyTui) && !discrete_shell {
            if session.driver == DriverKind::PtyShell && wait {
                // Synchronous shell turn uses discrete `sh -c` for exact exit code and structured output.
                let turn = self
                    .core
                    .turns
                    .enqueue(session_id, mode, prompt.to_string())?;
                let _ = self.core.turns.pop_next(session_id);
                let (rc, output) = run_discrete_shell_command(
                    &self.core.store,
                    session_id,
                    &turn.turn_id,
                    &session.cwd,
                    &self.bin_dir,
                    prompt,
                )
                .await?;
                let updated = self.core.store.get_session(session_id)?;
                return Ok(json!({
                    "ok": rc == 0,
                    "turn_id": turn.turn_id,
                    "exit_code": rc,
                    "output": output,
                    "session": updated,
                }));
            }

            if !self.pty.is_alive(session_id) {
                let profile_args = self
                    .core
                    .resolve_profile_args(session.profile_name.as_deref())?;
                self.pty.spawn_session(
                    self.core.store.clone(),
                    session_id,
                    session.cli_name.as_deref(),
                    &session.cwd,
                    &self.bin_dir,
                    None,
                    &profile_args,
                )?;
            }
            self.pty.send_line(session_id, prompt)?;
            return Ok(json!({
                "ok": true,
                "session_id": session_id,
                "mode": "pty_input",
                "output": "",
                "session": self.core.store.get_session(session_id)?,
            }));
        }

        let turn = self
            .core
            .turns
            .enqueue(session_id, mode, prompt.to_string())?;
        let turn_id = turn.turn_id.clone();

        if wait {
            let out = self
                .drain_session_queue(session_id, Some(&turn_id), discrete_shell)
                .await?;
            let updated = self.core.store.get_session(session_id)?;
            Ok(json!({
                "ok": out.0 == 0,
                "turn_id": turn_id,
                "exit_code": out.0,
                "output": out.1,
                "session": updated,
            }))
        } else {
            let rt = self.clone();
            let sid = session_id.to_string();
            tokio::spawn(async move {
                let _ = rt.drain_session_queue(&sid, None, discrete_shell).await;
            });
            Ok(json!({
                "ok": true,
                "turn_id": turn_id,
                "status": "queued",
                "output": "",
                "session": self.core.store.get_session(session_id)?,
            }))
        }
    }

    async fn drain_session_queue(
        &self,
        session_id: &str,
        wait_for_turn_id: Option<&str>,
        discrete_shell: bool,
    ) -> Result<(i32, String)> {
        let lock = self.session_worker_lock(session_id);
        let _guard = lock.lock().await;
        let mut target_result = (0, String::new());

        while let Some(turn) = self.core.turns.pop_next(session_id) {
            let Some(session) = self.core.store.get_session(session_id)? else {
                break;
            };
            let (rc, text) = if session.driver == DriverKind::PtyShell || discrete_shell {
                run_discrete_shell_command(
                    &self.core.store,
                    session_id,
                    &turn.turn_id,
                    &session.cwd,
                    &self.bin_dir,
                    &turn.prompt,
                )
                .await?
            } else {
                let cli_name = session
                    .cli_name
                    .as_deref()
                    .unwrap_or_else(|| session.driver.legacy_backend_name());
                let bin_path = resolve_cli_binary(cli_name).ok_or_else(|| {
                    BrokerError::NotFound(format!("CLI binary '{cli_name}' not found on PATH"))
                })?;
                let profile_args = self
                    .core
                    .resolve_profile_args(session.profile_name.as_deref())?;
                let outcome = run_json_cli_turn(
                    &self.core.store,
                    &self.active_cli,
                    session_id,
                    &turn.turn_id,
                    session.driver,
                    &bin_path,
                    &session.cwd,
                    &self.bin_dir,
                    &turn.prompt,
                    session.driver_session_id.as_deref(),
                    &profile_args,
                )
                .await?;
                (outcome.exit_code, outcome.output_text)
            };

            if wait_for_turn_id == Some(turn.turn_id.as_str()) {
                target_result = (rc, text);
            }
        }
        Ok(target_result)
    }

    fn tool_events_read(&self, args: &Value) -> Result<Value> {
        let sid = args
            .get("session_id")
            .or_else(|| args.get("thread_id"))
            .and_then(Value::as_str)
            .ok_or_else(|| BrokerError::InvalidArgument("session_id is required".into()))?;
        let from_seq = args.get("from_seq").and_then(Value::as_u64).unwrap_or(1);
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
        let page = self.core.store.read_events_from(sid, from_seq, limit)?;
        Ok(json!({
            "ok": true,
            "session_id": sid,
            "events": page.events,
            "next_seq": page.next_seq,
            "earliest_seq": page.earliest_seq,
            "truncated": page.truncated,
        }))
    }

    fn tool_thread_logs(&self, args: &Value) -> Result<Value> {
        let sid = args
            .get("thread_id")
            .or_else(|| args.get("session_id"))
            .and_then(Value::as_str)
            .ok_or_else(|| BrokerError::InvalidArgument("thread_id is required".into()))?;
        let tail = args
            .get("tail_lines")
            .or_else(|| args.get("tail"))
            .and_then(Value::as_u64)
            .unwrap_or(100) as usize;
        let session = self
            .core
            .store
            .get_session(sid)?
            .ok_or_else(|| BrokerError::NotFound(format!("session {sid}")))?;

        let raw = if matches!(session.driver, DriverKind::PtyShell | DriverKind::PtyTui) {
            let pty_page = self.core.store.read_pty_bytes_from(sid, 0, 0)?;
            if !pty_page.data.is_empty() {
                String::from_utf8_lossy(&pty_page.data).into_owned()
            } else {
                self.render_events_as_text(sid)?
            }
        } else {
            self.render_events_as_text(sid)?
        };

        let logs = if tail == 0 {
            raw
        } else {
            let lines: Vec<&str> = raw.split_inclusive('\n').collect();
            let start = lines.len().saturating_sub(tail);
            lines[start..].concat()
        };
        Ok(json!({ "ok": true, "thread_id": sid, "logs": logs }))
    }

    pub fn render_events_as_text(&self, session_id: &str) -> Result<String> {
        let page = self.core.store.read_events_from(session_id, 1, 0)?;
        let mut buf = String::new();
        for ev in page.events {
            match ev.kind {
                EventKind::TextDelta => {
                    if let Some(t) = ev.payload.get("text").and_then(Value::as_str) {
                        buf.push_str(t);
                    }
                }
                EventKind::ToolCall => {
                    let name = ev
                        .payload
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    buf.push_str(&format!("\n[tool] {name}\n"));
                }
                EventKind::TurnCompleted => {
                    if !buf.ends_with('\n') && !buf.is_empty() {
                        buf.push('\n');
                    }
                }
                EventKind::TurnFailed => {
                    let rc = ev
                        .payload
                        .get("exit_code")
                        .and_then(Value::as_i64)
                        .unwrap_or(1);
                    buf.push_str(&format!("\n[turn failed: exit {rc}]\n"));
                }
                _ => {}
            }
        }
        Ok(buf)
    }

    fn tool_approval_list(&self, args: &Value) -> Result<Value> {
        let status = args
            .get("status")
            .and_then(Value::as_str)
            .map(ApprovalStatus::from_db)
            .transpose()?;
        let approvals = self.core.governance.list(status)?;
        Ok(json!({ "ok": true, "approvals": approvals }))
    }

    fn tool_zed_threads_list(&self, args: &Value) -> Result<Value> {
        let dirs = if let Some(d) = args.get("zed_data_dir").and_then(Value::as_str) {
            vec![PathBuf::from(d)]
        } else {
            default_zed_data_dirs()
        };
        let threads = discover_zed_threads(&dirs)?;
        Ok(json!({ "ok": true, "threads": threads }))
    }

    fn tool_zed_prune(&self, args: &Value) -> Result<Value> {
        let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(true);
        let prune_all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
        let thread_ids: Vec<String> = args
            .get("thread_ids")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let zed_data_dirs = args
            .get("zed_data_dir")
            .and_then(Value::as_str)
            .map(|d| vec![PathBuf::from(d)]);

        let report = prune_zed_databases(PruneOptions {
            zed_data_dirs,
            thread_ids,
            prune_all,
            dry_run,
            check_running: true,
        })?;
        Ok(json!({ "ok": true, "report": report }))
    }
}

pub struct SubscriberGuard {
    counter: Arc<AtomicUsize>,
}

fn env_is_truthy(var: &str) -> bool {
    std::env::var(var)
        .ok()
        .map(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn resolve_create_ui_bind(args: &Value) -> UiBindState {
    if args.get("no_open").and_then(Value::as_bool) == Some(true) {
        return UiBindState::Unbound;
    }
    if let Some(open) = args.get("open").and_then(Value::as_bool) {
        return if open {
            UiBindState::Pending
        } else {
            UiBindState::Unbound
        };
    }
    if let Some(defer_ui) = args.get("defer_ui").and_then(Value::as_bool) {
        return if defer_ui {
            UiBindState::Pending
        } else {
            UiBindState::Unbound
        };
    }
    if env_is_truthy("ZED_THREADS_NO_OPEN") {
        return UiBindState::Unbound;
    }
    UiBindState::Pending
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

fn schema_obj(props: Value, required: &[&str]) -> Arc<Map<String, Value>> {
    let mut m = Map::new();
    m.insert("type".into(), json!("object"));
    m.insert("properties".into(), props);
    if !required.is_empty() {
        m.insert("required".into(), json!(required));
    }
    Arc::new(m)
}

pub fn mcp_tools_list() -> Vec<Tool> {
    vec![
        Tool::new(
            Cow::Borrowed("workspace_create"),
            Cow::Borrowed("Register a local directory or create an isolated git worktree workspace."),
            schema_obj(
                json!({
                    "path": { "type": "string" },
                    "repo_path": { "type": "string" },
                    "git_worktree": { "type": "boolean", "default": false },
                    "branch_slug": { "type": "string" },
                    "base_ref": { "type": "string" },
                    "target_dir": { "type": "string" }
                }),
                &[],
            ),
        ),
        Tool::new(
            Cow::Borrowed("workspace_list"),
            Cow::Borrowed("List managed broker workspaces and passively discovered Zed workspaces."),
            schema_obj(json!({ "include_zed": { "type": "boolean", "default": true } }), &[]),
        ),
        Tool::new(
            Cow::Borrowed("workspace_remove"),
            Cow::Borrowed("Remove a managed workspace or git worktree (subject to governance policy)."),
            schema_obj(
                json!({
                    "workspace_id": { "type": "string" },
                    "force": { "type": "boolean", "default": false }
                }),
                &["workspace_id"],
            ),
        ),
        Tool::new(
            Cow::Borrowed("session_create"),
            Cow::Borrowed("Create a background coding-agent or shell session without stealing editor focus (defers Zed Terminal Thread auto-bind unless opted out)."),
            schema_obj(
                json!({
                    "workspace_id": { "type": "string" },
                    "cwd": { "type": "string" },
                    "backend": { "type": "string", "enum": ["claude", "codex", "opencode", "agy", "shell"] },
                    "title": { "type": "string" },
                    "profile": { "type": "string" },
                    "prompt": { "type": "string" },
                    "wait": { "type": "boolean", "default": false },
                    "open": { "type": "boolean", "default": true },
                    "no_open": { "type": "boolean", "default": false }
                }),
                &[],
            ),
        ),
        Tool::new(
            Cow::Borrowed("session_open"),
            Cow::Borrowed("Focus-safely open a session in a Zed Terminal Thread now (when Zed is focused) or queue it for deferred auto-bind."),
            schema_obj(
                json!({
                    "session_id": { "type": "string" },
                    "defer": { "type": "boolean", "default": false }
                }),
                &["session_id"],
            ),
        ),
        Tool::new(
            Cow::Borrowed("session_list"),
            Cow::Borrowed("List managed broker sessions."),
            schema_obj(
                json!({
                    "cwd": { "type": "string" },
                    "state": { "type": "string" }
                }),
                &[],
            ),
        ),
        Tool::new(
            Cow::Borrowed("session_status"),
            Cow::Borrowed("Inspect a managed session, its capabilities, and turn history."),
            schema_obj(json!({ "session_id": { "type": "string" } }), &["session_id"]),
        ),
        Tool::new(
            Cow::Borrowed("session_delete"),
            Cow::Borrowed("Stop and delete a managed session (subject to governance policy)."),
            schema_obj(
                json!({
                    "session_id": { "type": "string" },
                    "cascade": { "type": "boolean", "default": true }
                }),
                &["session_id"],
            ),
        ),
        Tool::new(
            Cow::Borrowed("turn_send"),
            Cow::Borrowed("Queue or execute a prompt turn on an existing session."),
            schema_obj(
                json!({
                    "session_id": { "type": "string" },
                    "prompt": { "type": "string" },
                    "wait": { "type": "boolean", "default": true }
                }),
                &["session_id", "prompt"],
            ),
        ),
        Tool::new(
            Cow::Borrowed("turn_steer"),
            Cow::Borrowed("Send steering guidance to a session (queues next turn on JSON CLIs; direct input on PTYs)."),
            schema_obj(
                json!({
                    "session_id": { "type": "string" },
                    "prompt": { "type": "string" },
                    "interrupt_active": { "type": "boolean", "default": false }
                }),
                &["session_id", "prompt"],
            ),
        ),
        Tool::new(
            Cow::Borrowed("turn_interrupt"),
            Cow::Borrowed("Interrupt the active turn on a session."),
            schema_obj(
                json!({
                    "session_id": { "type": "string" },
                    "clear_queue": { "type": "boolean", "default": false }
                }),
                &["session_id"],
            ),
        ),
        Tool::new(
            Cow::Borrowed("events_read"),
            Cow::Borrowed("Read structured session events starting from a lossless sequence cursor."),
            schema_obj(
                json!({
                    "session_id": { "type": "string" },
                    "from_seq": { "type": "integer", "default": 1 },
                    "limit": { "type": "integer", "default": 200 }
                }),
                &["session_id"],
            ),
        ),
        Tool::new(
            Cow::Borrowed("approval_list"),
            Cow::Borrowed("List pending or historical approval requests (resolved locally via CLI only)."),
            schema_obj(json!({ "status": { "type": "string" } }), &[]),
        ),
        Tool::new(
            Cow::Borrowed("zed_threads_list"),
            Cow::Borrowed("Passively list Zed native left-sidebar threads read-only from SQLite."),
            schema_obj(json!({ "zed_data_dir": { "type": "string" } }), &[]),
        ),
        Tool::new(
            Cow::Borrowed("zed_prune"),
            Cow::Borrowed("Inspect (dry_run=true) or prune archived/orphaned Zed SQLite rows while Zed is closed."),
            schema_obj(
                json!({
                    "dry_run": { "type": "boolean", "default": true },
                    "all": { "type": "boolean", "default": false },
                    "thread_ids": { "type": "array", "items": { "type": "string" } },
                    "zed_data_dir": { "type": "string" }
                }),
                &[],
            ),
        ),
        // Backward-compatible legacy `thread_*` aliases
        Tool::new(
            Cow::Borrowed("thread_create"),
            Cow::Borrowed("Legacy alias for session_create."),
            schema_obj(
                json!({
                    "prompt": { "type": "string" },
                    "backend": { "type": "string", "enum": ["shell", "agy", "claude", "codex", "opencode"] },
                    "cwd": { "type": "string" },
                    "title": { "type": "string" },
                    "wait": { "type": "boolean", "default": false },
                    "open": { "type": "boolean", "default": true },
                    "no_open": { "type": "boolean", "default": false }
                }),
                &[],
            ),
        ),
        Tool::new(
            Cow::Borrowed("thread_open"),
            Cow::Borrowed("Legacy alias for session_open."),
            schema_obj(
                json!({
                    "thread_id": { "type": "string" },
                    "defer": { "type": "boolean", "default": false }
                }),
                &["thread_id"],
            ),
        ),
        Tool::new(
            Cow::Borrowed("thread_list"),
            Cow::Borrowed("Legacy alias for session_list."),
            schema_obj(
                json!({
                    "cwd": { "type": "string" },
                    "state": { "type": "string" }
                }),
                &[],
            ),
        ),
        Tool::new(
            Cow::Borrowed("thread_send"),
            Cow::Borrowed("Legacy alias for turn_send."),
            schema_obj(
                json!({
                    "thread_id": { "type": "string" },
                    "prompt": { "type": "string" },
                    "wait": { "type": "boolean", "default": true }
                }),
                &["thread_id", "prompt"],
            ),
        ),
        Tool::new(
            Cow::Borrowed("thread_logs"),
            Cow::Borrowed("Legacy alias to read recent output lines from a managed session."),
            schema_obj(
                json!({
                    "thread_id": { "type": "string" },
                    "tail_lines": { "type": "integer", "default": 100 }
                }),
                &["thread_id"],
            ),
        ),
        Tool::new(
            Cow::Borrowed("thread_delete"),
            Cow::Borrowed("Legacy alias for session_delete."),
            schema_obj(
                json!({
                    "thread_id": { "type": "string" },
                    "cascade": { "type": "boolean", "default": true }
                }),
                &["thread_id"],
            ),
        ),
    ]
}

#[derive(Clone)]
pub struct BrokerMcpHandler {
    pub runtime: BrokerRuntime,
}

impl ServerHandler for BrokerMcpHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new("zed-threads", env!("CARGO_PKG_VERSION")),
        )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(mcp_tools_list()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, McpError> {
        let args_val = Value::Object(request.arguments.unwrap_or_default());
        match self
            .runtime
            .call_tool(&request.name, &args_val, false)
            .await
        {
            Ok(data) => {
                let text = serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".into());
                Ok(CallToolResponse::Complete(CallToolResult::success(vec![
                    ContentBlock::text(text),
                ])))
            }
            Err(err) => {
                let text = serde_json::to_string_pretty(&json!({
                    "ok": false,
                    "error": err.to_string(),
                }))
                .unwrap_or_else(|_| err.to_string());
                Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                    ContentBlock::text(text),
                ])))
            }
        }
    }
}

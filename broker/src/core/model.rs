use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use thiserror::Error;

pub const DEFAULT_PORT: u16 = 17321;
pub const DEFAULT_TTL_SECS: u64 = 900;
pub const DEFAULT_MAX_CONCURRENT_SESSIONS: usize = 16;
pub const DEFAULT_MAX_QUEUED_TURNS: usize = 32;
pub const DEFAULT_MAX_SUBSCRIBERS: usize = 64;
pub const DEFAULT_MAX_LOG_BYTES: u64 = 50 * 1024 * 1024;
pub const DEFAULT_BIND_IDLE_MS: u64 = 800;
pub const BROADCAST_CAPACITY: usize = 1024;

#[derive(Debug, Error)]
pub enum BrokerError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("deprecated: {0}")]
    Deprecated(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("capacity exceeded: {0}")]
    CapacityExceeded(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("process error: {0}")]
    Process(String),
}

pub type Result<T> = std::result::Result<T, BrokerError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceKind {
    Directory,
    GitWorktree,
}

impl WorkspaceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Directory => "directory",
            Self::GitWorktree => "git_worktree",
        }
    }

    pub fn from_db(s: &str) -> Result<Self> {
        match s {
            "directory" => Ok(Self::Directory),
            "git_worktree" => Ok(Self::GitWorktree),
            other => Err(BrokerError::InvalidArgument(format!(
                "unknown workspace kind: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workspace {
    pub workspace_id: String,
    pub root_path: PathBuf,
    pub kind: WorkspaceKind,
    pub git_repo_root: Option<PathBuf>,
    pub git_branch: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredThread {
    pub id: String,
    pub workspace_path: Option<String>,
    pub title: String,
    pub source: String,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverKind {
    ClaudeJson,
    CodexJson,
    OpenCodeJson,
    PtyShell,
    PtyTui,
}

impl DriverKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ClaudeJson => "claude_json",
            Self::CodexJson => "codex_json",
            Self::OpenCodeJson => "opencode_json",
            Self::PtyShell => "pty_shell",
            Self::PtyTui => "pty_tui",
        }
    }

    pub fn legacy_backend_name(&self) -> &'static str {
        match self {
            Self::ClaudeJson => "claude",
            Self::CodexJson => "codex",
            Self::OpenCodeJson => "opencode",
            Self::PtyShell => "shell",
            Self::PtyTui => "agy",
        }
    }

    pub fn from_db(s: &str) -> Result<Self> {
        match s {
            "claude_json" | "claude" => Ok(Self::ClaudeJson),
            "codex_json" | "codex" => Ok(Self::CodexJson),
            "opencode_json" | "opencode" => Ok(Self::OpenCodeJson),
            "pty_shell" | "shell" => Ok(Self::PtyShell),
            "pty_tui" | "agy" => Ok(Self::PtyTui),
            other => Err(BrokerError::InvalidArgument(format!(
                "unknown driver kind: {other}"
            ))),
        }
    }

    pub fn parse_user_backend(name: &str) -> Result<(Self, Option<String>)> {
        match name.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude_json" => Ok((Self::ClaudeJson, Some("claude".to_string()))),
            "codex" | "codex_json" => Ok((Self::CodexJson, Some("codex".to_string()))),
            "opencode" | "opencode_json" => Ok((Self::OpenCodeJson, Some("opencode".to_string()))),
            "shell" | "pty_shell" => Ok((Self::PtyShell, None)),
            "agy" | "pty_tui" => Ok((Self::PtyTui, Some("agy".to_string()))),
            "acp" => Err(BrokerError::Deprecated(
                "backend 'acp' is deprecated and removed; run direct CLI backends (claude, codex, opencode, agy, shell)".to_string(),
            )),
            other => Err(BrokerError::InvalidArgument(format!(
                "unsupported backend: {other} (expected claude, codex, opencode, agy, or shell)"
            ))),
        }
    }

    pub fn capabilities(&self) -> SessionCapabilities {
        match self {
            Self::ClaudeJson | Self::CodexJson | Self::OpenCodeJson => SessionCapabilities {
                structured_turns: true,
                steer_mid_turn: false,
                interrupt: true,
                attach_pty: false,
            },
            Self::PtyShell | Self::PtyTui => SessionCapabilities {
                structured_turns: false,
                steer_mid_turn: true,
                interrupt: true,
                attach_pty: true,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Idle,
    Running,
    Stopped,
    Failed,
}

impl SessionState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }

    pub fn from_db(s: &str) -> Result<Self> {
        match s {
            "idle" => Ok(Self::Idle),
            "running" => Ok(Self::Running),
            "stopped" => Ok(Self::Stopped),
            "failed" => Ok(Self::Failed),
            other => Err(BrokerError::InvalidArgument(format!(
                "unknown session state: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCapabilities {
    pub structured_turns: bool,
    pub steer_mid_turn: bool,
    pub interrupt: bool,
    pub attach_pty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiBindState {
    #[default]
    Unbound,
    Pending,
    Bound,
}

impl UiBindState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Unbound => "unbound",
            Self::Pending => "pending",
            Self::Bound => "bound",
        }
    }

    pub fn from_db(s: &str) -> Result<Self> {
        match s {
            "unbound" => Ok(Self::Unbound),
            "pending" => Ok(Self::Pending),
            "bound" => Ok(Self::Bound),
            other => Err(BrokerError::InvalidArgument(format!(
                "unknown ui_bind state: {other}"
            ))),
        }
    }

    pub fn badge(&self) -> &'static str {
        match self {
            Self::Unbound => "-",
            Self::Pending => "defer",
            Self::Bound => "ui",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub session_id: String,
    pub workspace_id: String,
    pub cwd: PathBuf,
    pub parent_session_id: Option<String>,
    pub title: String,
    pub driver: DriverKind,
    pub cli_name: Option<String>,
    pub driver_session_id: Option<String>,
    pub profile_name: Option<String>,
    pub state: SessionState,
    #[serde(default)]
    pub ui_bind: UiBindState,
    pub capabilities: SessionCapabilities,
    pub pid: Option<u32>,
    pub next_event_seq: u64,
    pub earliest_event_seq: u64,
    pub next_byte_offset: u64,
    pub earliest_byte_offset: u64,
    pub last_exit_code: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Session {
    pub fn is_bindable_by_watcher(&self) -> bool {
        self.ui_bind == UiBindState::Pending
            && !matches!(self.state, SessionState::Stopped | SessionState::Failed)
    }
}

/// Backward-compatible projection matching legacy Python `ThreadRecord.to_dict()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyThreadRecord {
    pub thread_id: String,
    pub title: String,
    pub backend: String,
    pub cwd: String,
    pub state: String,
    pub pid: Option<u32>,
    pub pgid: Option<u32>,
    pub backend_session_id: Option<String>,
    pub parent_thread_id: Option<String>,
    pub ui_bound: bool,
    pub defer_ui: bool,
    pub created_at: String,
    pub updated_at: String,
    pub last_exit_code: Option<i32>,
}

impl From<&Session> for LegacyThreadRecord {
    fn from(s: &Session) -> Self {
        let backend = s
            .cli_name
            .clone()
            .unwrap_or_else(|| s.driver.legacy_backend_name().to_string());
        Self {
            thread_id: s.session_id.clone(),
            title: s.title.clone(),
            backend,
            cwd: s.cwd.to_string_lossy().into_owned(),
            state: s.state.as_str().to_string(),
            pid: s.pid,
            pgid: s.pid,
            backend_session_id: s.driver_session_id.clone(),
            parent_thread_id: s.parent_session_id.clone(),
            ui_bound: s.ui_bind == UiBindState::Bound,
            defer_ui: s.ui_bind == UiBindState::Pending,
            created_at: s.created_at.to_rfc3339(),
            updated_at: s.updated_at.to_rfc3339(),
            last_exit_code: s.last_exit_code,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnMode {
    Queue,
    Steer,
    Interrupt,
}

impl TurnMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Steer => "steer",
            Self::Interrupt => "interrupt",
        }
    }

    pub fn from_db(s: &str) -> Result<Self> {
        match s {
            "queue" => Ok(Self::Queue),
            "steer" => Ok(Self::Steer),
            "interrupt" => Ok(Self::Interrupt),
            other => Err(BrokerError::InvalidArgument(format!(
                "unknown turn mode: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Queued,
    Running,
    Completed,
    Cancelled,
    Failed,
}

impl TurnStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    pub fn from_db(s: &str) -> Result<Self> {
        match s {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "cancelled" => Ok(Self::Cancelled),
            "failed" => Ok(Self::Failed),
            other => Err(BrokerError::InvalidArgument(format!(
                "unknown turn status: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    pub turn_id: String,
    pub session_id: String,
    pub mode: TurnMode,
    pub prompt: String,
    pub status: TurnStatus,
    pub exit_code: Option<i32>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    TurnStarted,
    TextDelta,
    ToolCall,
    ToolResult,
    TurnCompleted,
    TurnFailed,
    SessionStateChanged,
    ApprovalRequested,
    ApprovalResolved,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEvent {
    pub seq: u64,
    pub timestamp: DateTime<Utc>,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub kind: EventKind,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventsPage {
    pub events: Vec<SessionEvent>,
    pub next_seq: u64,
    pub earliest_seq: u64,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PtyBytesPage {
    pub data: Vec<u8>,
    pub next_offset: u64,
    pub earliest_offset: u64,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Allowed,
    Rejected,
    Revised,
    TimedOut,
}

impl ApprovalStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Allowed => "allowed",
            Self::Rejected => "rejected",
            Self::Revised => "revised",
            Self::TimedOut => "timed_out",
        }
    }

    pub fn from_db(s: &str) -> Result<Self> {
        match s {
            "pending" => Ok(Self::Pending),
            "allowed" => Ok(Self::Allowed),
            "rejected" => Ok(Self::Rejected),
            "revised" => Ok(Self::Revised),
            "timed_out" => Ok(Self::TimedOut),
            other => Err(BrokerError::InvalidArgument(format!(
                "unknown approval status: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub approval_id: String,
    pub session_id: Option<String>,
    pub action: String,
    pub summary: String,
    pub payload_json: String,
    pub status: ApprovalStatus,
    pub revision_note: Option<String>,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrokerConfig {
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub allowed_workspace_roots: Vec<PathBuf>,
    #[serde(default)]
    pub profiles: HashMap<String, Vec<String>>,
    #[serde(default = "default_max_concurrent_sessions")]
    pub max_concurrent_sessions: usize,
    #[serde(default = "default_max_queued_turns")]
    pub max_queued_turns: usize,
    #[serde(default = "default_max_subscribers")]
    pub max_subscribers: usize,
    #[serde(default = "default_max_log_bytes")]
    pub max_log_bytes: u64,
    #[serde(default)]
    pub on_approval_hook: Option<String>,
    #[serde(default = "default_bind_watch_enabled")]
    pub bind_watch_enabled: bool,
    #[serde(default = "default_bind_idle_ms")]
    pub bind_idle_ms: u64,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}
fn default_max_concurrent_sessions() -> usize {
    DEFAULT_MAX_CONCURRENT_SESSIONS
}
fn default_max_queued_turns() -> usize {
    DEFAULT_MAX_QUEUED_TURNS
}
fn default_max_subscribers() -> usize {
    DEFAULT_MAX_SUBSCRIBERS
}
fn default_max_log_bytes() -> u64 {
    DEFAULT_MAX_LOG_BYTES
}
fn default_bind_watch_enabled() -> bool {
    true
}
fn default_bind_idle_ms() -> u64 {
    DEFAULT_BIND_IDLE_MS
}

impl Default for BrokerConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            allowed_workspace_roots: Vec::new(),
            profiles: HashMap::new(),
            max_concurrent_sessions: DEFAULT_MAX_CONCURRENT_SESSIONS,
            max_queued_turns: DEFAULT_MAX_QUEUED_TURNS,
            max_subscribers: DEFAULT_MAX_SUBSCRIBERS,
            max_log_bytes: DEFAULT_MAX_LOG_BYTES,
            on_approval_hook: None,
            bind_watch_enabled: true,
            bind_idle_ms: DEFAULT_BIND_IDLE_MS,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyConfig {
    #[serde(default = "default_ttl_secs")]
    pub default_ttl_secs: u64,
    #[serde(default = "default_gated_actions")]
    pub gated_actions: Vec<String>,
}

fn default_ttl_secs() -> u64 {
    DEFAULT_TTL_SECS
}

fn default_gated_actions() -> Vec<String> {
    vec![
        "session.delete".to_string(),
        "workspace.remove_worktree".to_string(),
    ]
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            default_ttl_secs: DEFAULT_TTL_SECS,
            gated_actions: default_gated_actions(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub pid: u32,
    pub bind_url: String,
    pub started_at: DateTime<Utc>,
    pub version: String,
}

pub fn new_workspace_id() -> String {
    format!("ws_{}", ulid::Ulid::new().to_string().to_lowercase())
}

pub fn new_session_id() -> String {
    let raw = ulid::Ulid::new().to_string().to_lowercase();
    format!("thr_{}", &raw[raw.len().saturating_sub(10)..])
}

pub fn new_turn_id() -> String {
    format!("trn_{}", ulid::Ulid::new().to_string().to_lowercase())
}

pub fn new_approval_id() -> String {
    format!("apr_{}", ulid::Ulid::new().to_string().to_lowercase())
}

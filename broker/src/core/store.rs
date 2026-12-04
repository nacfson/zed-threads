use crate::core::env::{set_owner_only_dir, set_owner_only_file};
use crate::core::model::{
    ApprovalRequest, ApprovalStatus, BrokerError, DriverKind, EventKind, EventsPage, PtyBytesPage,
    Result, Session, SessionEvent, SessionState, Turn, TurnMode, TurnStatus, UiBindState,
    Workspace, WorkspaceKind, BROADCAST_CAPACITY, DEFAULT_MAX_LOG_BYTES,
};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS workspaces (
    workspace_id TEXT PRIMARY KEY,
    root_path TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    git_repo_root TEXT,
    git_branch TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
    cwd TEXT NOT NULL,
    parent_session_id TEXT,
    title TEXT NOT NULL,
    driver TEXT NOT NULL,
    cli_name TEXT,
    driver_session_id TEXT,
    profile_name TEXT,
    state TEXT NOT NULL,
    pid INTEGER,
    next_event_seq INTEGER NOT NULL DEFAULT 1,
    earliest_event_seq INTEGER NOT NULL DEFAULT 1,
    next_byte_offset INTEGER NOT NULL DEFAULT 0,
    earliest_byte_offset INTEGER NOT NULL DEFAULT 0,
    last_exit_code INTEGER,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    ui_bind TEXT NOT NULL DEFAULT 'unbound'
);

CREATE TABLE IF NOT EXISTS turns (
    turn_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    mode TEXT NOT NULL,
    prompt TEXT NOT NULL,
    status TEXT NOT NULL,
    exit_code INTEGER,
    started_at TEXT,
    finished_at TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS approvals (
    approval_id TEXT PRIMARY KEY,
    session_id TEXT,
    action TEXT NOT NULL,
    summary TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    status TEXT NOT NULL,
    revision_note TEXT,
    expires_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    resolved_at TEXT,
    executed INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_turns_session_created ON turns(session_id, created_at);
CREATE INDEX IF NOT EXISTS idx_approvals_status_expires ON approvals(status, expires_at);
"#;

fn parse_dt(s: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| BrokerError::InvalidArgument(format!("invalid timestamp '{s}': {e}")))
}

fn migrate_schema(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(sessions)")?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);

    if !cols.iter().any(|c| c == "ui_bind") {
        conn.execute(
            "ALTER TABLE sessions ADD COLUMN ui_bind TEXT NOT NULL DEFAULT 'unbound'",
            [],
        )?;
    }
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_sessions_ui_bind ON sessions(ui_bind)",
        [],
    )?;
    Ok(())
}

fn open_db(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open(db_path)?;
    let _ = set_owner_only_file(db_path);
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )?;
    conn.execute_batch(SCHEMA_SQL)?;
    migrate_schema(&conn)?;
    Ok(conn)
}

#[derive(Clone)]
pub struct BrokerStore {
    state_dir: PathBuf,
    sessions_dir: PathBuf,
    db_path: PathBuf,
    conn: Arc<Mutex<Connection>>,
    max_log_bytes: u64,
    event_channels: Arc<Mutex<HashMap<String, broadcast::Sender<SessionEvent>>>>,
    global_events: broadcast::Sender<SessionEvent>,
    pty_channels: Arc<Mutex<HashMap<String, broadcast::Sender<Vec<u8>>>>>,
    log_lock: Arc<Mutex<()>>,
}

impl BrokerStore {
    pub fn open(state_dir: &Path, max_log_bytes: u64) -> Result<Self> {
        let store = Self::open_without_reconcile(state_dir, max_log_bytes)?;
        store.reconcile_on_startup()?;
        Ok(store)
    }

    /// Open the store without reconciling running sessions/turns (safe for read-only CLI helpers
    /// invoked while a live daemon owns active subprocesses).
    pub fn open_without_reconcile(state_dir: &Path, max_log_bytes: u64) -> Result<Self> {
        fs::create_dir_all(state_dir)?;
        let _ = set_owner_only_dir(state_dir);
        let sessions_dir = state_dir.join("sessions");
        fs::create_dir_all(&sessions_dir)?;
        let _ = set_owner_only_dir(&sessions_dir);

        let db_path = state_dir.join("broker.db");
        let conn = open_db(&db_path)?;
        let (global_events, _) = broadcast::channel(BROADCAST_CAPACITY);

        Ok(Self {
            state_dir: state_dir.to_path_buf(),
            sessions_dir,
            db_path,
            conn: Arc::new(Mutex::new(conn)),
            max_log_bytes: if max_log_bytes == 0 {
                DEFAULT_MAX_LOG_BYTES
            } else {
                max_log_bytes
            },
            event_channels: Arc::new(Mutex::new(HashMap::new())),
            global_events,
            pty_channels: Arc::new(Mutex::new(HashMap::new())),
            log_lock: Arc::new(Mutex::new(())),
        })
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn events_log_path(&self, session_id: &str) -> PathBuf {
        self.sessions_dir.join(format!("{session_id}.events.jsonl"))
    }

    pub fn pty_log_path(&self, session_id: &str) -> PathBuf {
        self.sessions_dir.join(format!("{session_id}.pty.log"))
    }

    /// Reconcile stale Running sessions/turns (and orphaned PTY pids) after a daemon crash or restart.
    pub fn reconcile_on_startup(&self) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let (stale_sessions, stale_turns) = {
            let conn = self.conn.lock().unwrap();
            let mut s_stmt = conn.prepare(
                "SELECT session_id, pid FROM sessions
                 WHERE state = 'running' OR (state = 'idle' AND pid IS NOT NULL)",
            )?;
            let stale_sessions: Vec<(String, Option<u32>)> = s_stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<i64>>(1)?.map(|v| v as u32),
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(s_stmt);

            let mut t_stmt =
                conn.prepare("SELECT turn_id, session_id FROM turns WHERE status = 'running'")?;
            let stale_turns: Vec<(String, String)> = t_stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(t_stmt);

            conn.execute(
                "UPDATE sessions SET state = 'stopped', pid = NULL, updated_at = ?1
                 WHERE state = 'running' OR (state = 'idle' AND pid IS NOT NULL)",
                params![now],
            )?;
            conn.execute(
                "UPDATE turns SET status = 'failed', finished_at = ?1 WHERE status = 'running'",
                params![now],
            )?;
            (stale_sessions, stale_turns)
        };

        // Collect all orphaned PIDs from stale sessions and (as fallback) `turn_started` events.
        let mut pids_to_reap = std::collections::HashSet::new();
        for (_sid, pid_opt) in &stale_sessions {
            if let Some(pid) = pid_opt {
                if *pid > 1 && *pid != std::process::id() {
                    pids_to_reap.insert(*pid);
                }
            }
        }
        for (turn_id, session_id) in &stale_turns {
            if let Some(pid) = self.find_turn_started_pid(session_id, turn_id) {
                if pid > 1 && pid != std::process::id() {
                    pids_to_reap.insert(pid);
                }
            }
        }

        for pid in pids_to_reap {
            crate::drivers::kill_process_group(pid);
        }

        // Emit reconciliation events so cursor-based clients (attach, SSE) learn the turn/session died.
        for (turn_id, session_id) in stale_turns {
            let _ = self.append_event(
                &session_id,
                Some(turn_id),
                EventKind::TurnFailed,
                serde_json::json!({
                    "reason": "daemon_restarted",
                    "reconciled": true,
                }),
            );
        }
        for (session_id, _pid) in stale_sessions {
            let _ = self.append_event(
                &session_id,
                None,
                EventKind::SessionStateChanged,
                serde_json::json!({
                    "state": "stopped",
                    "reason": "daemon_restarted",
                    "reconciled": true,
                }),
            );
        }

        Ok(())
    }

    fn find_turn_started_pid(&self, session_id: &str, turn_id: &str) -> Option<u32> {
        let path = self.events_log_path(session_id);
        let file = fs::File::open(path).ok()?;
        let mut found = None;
        for line in BufReader::new(file)
            .lines()
            .map_while(std::result::Result::ok)
        {
            if let Ok(ev) = serde_json::from_str::<SessionEvent>(&line) {
                if ev.kind == EventKind::TurnStarted && ev.turn_id.as_deref() == Some(turn_id) {
                    if let Some(pid) = ev.payload.get("pid").and_then(|v| v.as_u64()) {
                        found = Some(pid as u32);
                    }
                }
            }
        }
        found
    }

    // --- Workspaces ---

    pub fn upsert_workspace(&self, ws: &Workspace) -> Result<Workspace> {
        let conn = self.conn.lock().unwrap();
        let root_str = ws.root_path.to_string_lossy().into_owned();
        let existing: Option<Workspace> = conn
            .query_row(
                "SELECT workspace_id, root_path, kind, git_repo_root, git_branch, created_at
                 FROM workspaces WHERE root_path = ?1",
                params![root_str],
                Self::row_to_workspace,
            )
            .optional()?;
        if let Some(found) = existing {
            return Ok(found);
        }
        conn.execute(
            "INSERT INTO workspaces (workspace_id, root_path, kind, git_repo_root, git_branch, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                ws.workspace_id,
                ws.root_path.to_string_lossy().as_ref(),
                ws.kind.as_str(),
                ws.git_repo_root.as_ref().map(|p| p.to_string_lossy().into_owned()),
                ws.git_branch,
                ws.created_at.to_rfc3339(),
            ],
        )?;
        Ok(ws.clone())
    }

    pub fn get_workspace(&self, workspace_id: &str) -> Result<Option<Workspace>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT workspace_id, root_path, kind, git_repo_root, git_branch, created_at
             FROM workspaces WHERE workspace_id = ?1",
            params![workspace_id],
            Self::row_to_workspace,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn find_workspace_by_path(&self, root_path: &Path) -> Result<Option<Workspace>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT workspace_id, root_path, kind, git_repo_root, git_branch, created_at
             FROM workspaces WHERE root_path = ?1",
            params![root_path.to_string_lossy().as_ref()],
            Self::row_to_workspace,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_workspaces(&self) -> Result<Vec<Workspace>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT workspace_id, root_path, kind, git_repo_root, git_branch, created_at
             FROM workspaces ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map([], Self::row_to_workspace)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_workspace(&self, workspace_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let deleted = conn.execute(
            "DELETE FROM workspaces WHERE workspace_id = ?1",
            params![workspace_id],
        )?;
        Ok(deleted > 0)
    }

    fn row_to_workspace(row: &rusqlite::Row<'_>) -> rusqlite::Result<Workspace> {
        let kind_s: String = row.get(2)?;
        let created_s: String = row.get(5)?;
        Ok(Workspace {
            workspace_id: row.get(0)?,
            root_path: PathBuf::from(row.get::<_, String>(1)?),
            kind: WorkspaceKind::from_db(&kind_s).unwrap_or(WorkspaceKind::Directory),
            git_repo_root: row.get::<_, Option<String>>(3)?.map(PathBuf::from),
            git_branch: row.get(4)?,
            created_at: parse_dt(&created_s).unwrap_or_else(|_| Utc::now()),
        })
    }

    // --- Sessions ---

    pub fn insert_session(&self, s: &Session) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions (
                session_id, workspace_id, cwd, parent_session_id, title, driver, cli_name,
                driver_session_id, profile_name, state, pid, next_event_seq, earliest_event_seq,
                next_byte_offset, earliest_byte_offset, last_exit_code, created_at, updated_at,
                ui_bind
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
            params![
                s.session_id,
                s.workspace_id,
                s.cwd.to_string_lossy().as_ref(),
                s.parent_session_id,
                s.title,
                s.driver.as_str(),
                s.cli_name,
                s.driver_session_id,
                s.profile_name,
                s.state.as_str(),
                s.pid.map(i64::from),
                s.next_event_seq as i64,
                s.earliest_event_seq as i64,
                s.next_byte_offset as i64,
                s.earliest_byte_offset as i64,
                s.last_exit_code,
                s.created_at.to_rfc3339(),
                s.updated_at.to_rfc3339(),
                s.ui_bind.as_str(),
            ],
        )?;
        Ok(())
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<Session>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT session_id, workspace_id, cwd, parent_session_id, title, driver, cli_name,
                    driver_session_id, profile_name, state, pid, next_event_seq, earliest_event_seq,
                    next_byte_offset, earliest_byte_offset, last_exit_code, created_at, updated_at,
                    ui_bind
             FROM sessions WHERE session_id = ?1",
            params![session_id],
            Self::row_to_session,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_sessions(
        &self,
        cwd_filter: Option<&Path>,
        state_filter: Option<SessionState>,
    ) -> Result<Vec<Session>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT session_id, workspace_id, cwd, parent_session_id, title, driver, cli_name,
                    driver_session_id, profile_name, state, pid, next_event_seq, earliest_event_seq,
                    next_byte_offset, earliest_byte_offset, last_exit_code, created_at, updated_at,
                    ui_bind
             FROM sessions ORDER BY created_at ASC",
        )?;
        let all = stmt
            .query_map([], Self::row_to_session)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let norm_cwd = cwd_filter.map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
        Ok(all
            .into_iter()
            .filter(|s| {
                if let Some(ref wanted) = norm_cwd {
                    let sc = fs::canonicalize(&s.cwd).unwrap_or_else(|_| s.cwd.clone());
                    if &sc != wanted {
                        return false;
                    }
                }
                if let Some(st) = state_filter {
                    if s.state != st {
                        return false;
                    }
                }
                true
            })
            .collect())
    }

    pub fn update_session_ui_bind(
        &self,
        session_id: &str,
        ui_bind: UiBindState,
    ) -> Result<Session> {
        let now = Utc::now().to_rfc3339();
        {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "UPDATE sessions SET ui_bind = ?1, updated_at = ?2 WHERE session_id = ?3",
                params![ui_bind.as_str(), now, session_id],
            )?;
        }
        self.get_session(session_id)?
            .ok_or_else(|| BrokerError::NotFound(format!("session {session_id}")))
    }

    pub fn list_pending_ui_sessions(&self) -> Result<Vec<Session>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT session_id, workspace_id, cwd, parent_session_id, title, driver, cli_name,
                    driver_session_id, profile_name, state, pid, next_event_seq, earliest_event_seq,
                    next_byte_offset, earliest_byte_offset, last_exit_code, created_at, updated_at,
                    ui_bind
             FROM sessions
             WHERE ui_bind = 'pending' AND state NOT IN ('stopped', 'failed')
             ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map([], Self::row_to_session)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn count_active_sessions(&self) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sessions WHERE state IN ('idle', 'running')",
            [],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    pub fn update_session_state(
        &self,
        session_id: &str,
        state: SessionState,
        pid: Option<u32>,
        last_exit_code: Option<i32>,
    ) -> Result<Session> {
        let now = Utc::now();
        {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "UPDATE sessions
                 SET state = ?1, pid = ?2, last_exit_code = COALESCE(?3, last_exit_code), updated_at = ?4
                 WHERE session_id = ?5",
                params![
                    state.as_str(),
                    pid.map(i64::from),
                    last_exit_code,
                    now.to_rfc3339(),
                    session_id,
                ],
            )?;
        }
        self.get_session(session_id)?
            .ok_or_else(|| BrokerError::NotFound(format!("session {session_id}")))
    }

    pub fn update_driver_session_id(
        &self,
        session_id: &str,
        driver_session_id: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET driver_session_id = ?1, updated_at = ?2 WHERE session_id = ?3",
            params![driver_session_id, Utc::now().to_rfc3339(), session_id],
        )?;
        Ok(())
    }

    pub fn cascade_children(&self, session_id: &str) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT session_id, parent_session_id FROM sessions")?;
        let pairs: Vec<(String, Option<String>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut by_parent: HashMap<String, Vec<String>> = HashMap::new();
        for (sid, pid) in pairs {
            if let Some(p) = pid {
                by_parent.entry(p).or_default().push(sid);
            }
        }
        let mut out = Vec::new();
        let mut queue = by_parent.remove(session_id).unwrap_or_default();
        let mut seen = std::collections::HashSet::from([session_id.to_string()]);
        while let Some(child) = queue.pop() {
            if seen.insert(child.clone()) {
                out.push(child.clone());
                if let Some(grandchildren) = by_parent.remove(&child) {
                    queue.extend(grandchildren);
                }
            }
        }
        Ok(out)
    }

    pub fn delete_session(&self, session_id: &str) -> Result<bool> {
        let deleted = {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "DELETE FROM sessions WHERE session_id = ?1",
                params![session_id],
            )?
        };
        let _ = fs::remove_file(self.events_log_path(session_id));
        let _ = fs::remove_file(self.pty_log_path(session_id));
        self.event_channels.lock().unwrap().remove(session_id);
        self.pty_channels.lock().unwrap().remove(session_id);
        Ok(deleted > 0)
    }

    fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
        let driver_s: String = row.get(5)?;
        let driver = DriverKind::from_db(&driver_s).unwrap_or(DriverKind::PtyShell);
        let state_s: String = row.get(9)?;
        let created_s: String = row.get(16)?;
        let updated_s: String = row.get(17)?;
        let ui_bind_s: String = row.get(18)?;
        Ok(Session {
            session_id: row.get(0)?,
            workspace_id: row.get(1)?,
            cwd: PathBuf::from(row.get::<_, String>(2)?),
            parent_session_id: row.get(3)?,
            title: row.get(4)?,
            driver,
            cli_name: row.get(6)?,
            driver_session_id: row.get(7)?,
            profile_name: row.get(8)?,
            state: SessionState::from_db(&state_s).unwrap_or(SessionState::Idle),
            ui_bind: UiBindState::from_db(&ui_bind_s).unwrap_or(UiBindState::Unbound),
            capabilities: driver.capabilities(),
            pid: row.get::<_, Option<i64>>(10)?.map(|v| v as u32),
            next_event_seq: row.get::<_, i64>(11)?.max(1) as u64,
            earliest_event_seq: row.get::<_, i64>(12)?.max(1) as u64,
            next_byte_offset: row.get::<_, i64>(13)?.max(0) as u64,
            earliest_byte_offset: row.get::<_, i64>(14)?.max(0) as u64,
            last_exit_code: row.get(15)?,
            created_at: parse_dt(&created_s).unwrap_or_else(|_| Utc::now()),
            updated_at: parse_dt(&updated_s).unwrap_or_else(|_| Utc::now()),
        })
    }

    // --- Turns ---

    pub fn insert_turn(&self, t: &Turn) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO turns (turn_id, session_id, mode, prompt, status, exit_code, started_at, finished_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                t.turn_id,
                t.session_id,
                t.mode.as_str(),
                t.prompt,
                t.status.as_str(),
                t.exit_code,
                t.started_at.map(|d| d.to_rfc3339()),
                t.finished_at.map(|d| d.to_rfc3339()),
                t.created_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn update_turn_status(
        &self,
        turn_id: &str,
        status: TurnStatus,
        exit_code: Option<i32>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let started = if status == TurnStatus::Running {
            Some(now.clone())
        } else {
            None
        };
        let finished = matches!(
            status,
            TurnStatus::Completed | TurnStatus::Cancelled | TurnStatus::Failed
        )
        .then_some(now);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE turns
             SET status = ?1,
                 exit_code = COALESCE(?2, exit_code),
                 started_at = COALESCE(started_at, ?3),
                 finished_at = COALESCE(?4, finished_at)
             WHERE turn_id = ?5",
            params![status.as_str(), exit_code, started, finished, turn_id],
        )?;
        Ok(())
    }

    pub fn list_turns(&self, session_id: &str) -> Result<Vec<Turn>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT turn_id, session_id, mode, prompt, status, exit_code, started_at, finished_at, created_at
             FROM turns WHERE session_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map(params![session_id], Self::row_to_turn)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn row_to_turn(row: &rusqlite::Row<'_>) -> rusqlite::Result<Turn> {
        let mode_s: String = row.get(2)?;
        let status_s: String = row.get(4)?;
        let started_s: Option<String> = row.get(6)?;
        let finished_s: Option<String> = row.get(7)?;
        let created_s: String = row.get(8)?;
        Ok(Turn {
            turn_id: row.get(0)?,
            session_id: row.get(1)?,
            mode: TurnMode::from_db(&mode_s).unwrap_or(TurnMode::Queue),
            prompt: row.get(3)?,
            status: TurnStatus::from_db(&status_s).unwrap_or(TurnStatus::Queued),
            exit_code: row.get(5)?,
            started_at: started_s.and_then(|s| parse_dt(&s).ok()),
            finished_at: finished_s.and_then(|s| parse_dt(&s).ok()),
            created_at: parse_dt(&created_s).unwrap_or_else(|_| Utc::now()),
        })
    }

    // --- Approvals ---

    pub fn insert_approval(&self, req: &ApprovalRequest) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO approvals (
                approval_id, session_id, action, summary, payload_json, status,
                revision_note, expires_at, created_at, resolved_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                req.approval_id,
                req.session_id,
                req.action,
                req.summary,
                req.payload_json,
                req.status.as_str(),
                req.revision_note,
                req.expires_at.to_rfc3339(),
                req.created_at.to_rfc3339(),
                req.resolved_at.map(|d| d.to_rfc3339()),
            ],
        )?;
        Ok(())
    }

    pub fn get_approval(&self, approval_id: &str) -> Result<Option<ApprovalRequest>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT approval_id, session_id, action, summary, payload_json, status,
                    revision_note, expires_at, created_at, resolved_at
             FROM approvals WHERE approval_id = ?1",
            params![approval_id],
            Self::row_to_approval,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_approvals(
        &self,
        status_filter: Option<ApprovalStatus>,
    ) -> Result<Vec<ApprovalRequest>> {
        let conn = self.conn.lock().unwrap();
        let rows = if let Some(st) = status_filter {
            let mut stmt = conn.prepare(
                "SELECT approval_id, session_id, action, summary, payload_json, status,
                        revision_note, expires_at, created_at, resolved_at
                 FROM approvals WHERE status = ?1 ORDER BY created_at DESC",
            )?;
            let mapped = stmt
                .query_map(params![st.as_str()], Self::row_to_approval)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            mapped
        } else {
            let mut stmt = conn.prepare(
                "SELECT approval_id, session_id, action, summary, payload_json, status,
                        revision_note, expires_at, created_at, resolved_at
                 FROM approvals ORDER BY created_at DESC",
            )?;
            let mapped = stmt
                .query_map([], Self::row_to_approval)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            mapped
        };
        Ok(rows)
    }

    /// Atomic first-writer-wins approval resolution directly on `broker.db`.
    pub fn resolve_approval_atomic(
        &self,
        approval_id: &str,
        decision: ApprovalStatus,
        revision_note: Option<&str>,
    ) -> Result<ApprovalRequest> {
        Self::resolve_approval_on_db(&self.db_path, approval_id, decision, revision_note)
    }

    /// Standalone local-CLI helper: resolves an approval atomically in SQLite WAL without needing HTTP.
    pub fn resolve_approval_on_db(
        db_path: &Path,
        approval_id: &str,
        decision: ApprovalStatus,
        revision_note: Option<&str>,
    ) -> Result<ApprovalRequest> {
        if !matches!(
            decision,
            ApprovalStatus::Allowed | ApprovalStatus::Rejected | ApprovalStatus::Revised
        ) {
            return Err(BrokerError::InvalidArgument(
                "decision must be allowed, rejected, or revised".to_string(),
            ));
        }
        let conn = open_db(db_path)?;
        let now = Utc::now().to_rfc3339();
        let updated = conn.execute(
            "UPDATE approvals
             SET status = ?1, revision_note = ?2, resolved_at = ?3
             WHERE approval_id = ?4 AND status = 'pending'",
            params![decision.as_str(), revision_note, now, approval_id],
        )?;
        let row: Option<ApprovalRequest> = conn
            .query_row(
                "SELECT approval_id, session_id, action, summary, payload_json, status,
                        revision_note, expires_at, created_at, resolved_at
                 FROM approvals WHERE approval_id = ?1",
                params![approval_id],
                Self::row_to_approval,
            )
            .optional()?;
        match (updated, row) {
            (0, None) => Err(BrokerError::NotFound(format!("approval {approval_id}"))),
            (0, Some(existing)) => Err(BrokerError::Conflict(format!(
                "approval {approval_id} already resolved as {}",
                existing.status.as_str()
            ))),
            (_, Some(resolved)) => Ok(resolved),
            (_, None) => Err(BrokerError::NotFound(format!("approval {approval_id}"))),
        }
    }

    pub fn expire_overdue_approvals(&self, now: DateTime<Utc>) -> Result<Vec<ApprovalRequest>> {
        let now_s = now.to_rfc3339();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT approval_id, session_id, action, summary, payload_json, status,
                    revision_note, expires_at, created_at, resolved_at
             FROM approvals WHERE status = 'pending' AND expires_at <= ?1",
        )?;
        let due = stmt
            .query_map(params![now_s], Self::row_to_approval)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);

        let mut expired = Vec::new();
        for mut req in due {
            let changed = conn.execute(
                "UPDATE approvals SET status = 'timed_out', resolved_at = ?1
                 WHERE approval_id = ?2 AND status = 'pending'",
                params![now_s, req.approval_id],
            )?;
            if changed > 0 {
                req.status = ApprovalStatus::TimedOut;
                req.resolved_at = Some(now);
                expired.push(req);
            }
        }
        Ok(expired)
    }

    /// Atomically claim locally-approved (`status = 'allowed'`, `executed = 0`) requests for execution.
    pub fn claim_unexecuted_allowed_approvals(&self) -> Result<Vec<ApprovalRequest>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT approval_id, session_id, action, summary, payload_json, status,
                    revision_note, expires_at, created_at, resolved_at
             FROM approvals WHERE status = 'allowed' AND executed = 0",
        )?;
        let rows = stmt
            .query_map([], Self::row_to_approval)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(stmt);

        let mut claimed = Vec::new();
        for req in rows {
            let changed = conn.execute(
                "UPDATE approvals SET executed = 1 WHERE approval_id = ?1 AND status = 'allowed' AND executed = 0",
                params![req.approval_id],
            )?;
            if changed > 0 {
                claimed.push(req);
            }
        }
        Ok(claimed)
    }

    fn row_to_approval(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApprovalRequest> {
        let status_s: String = row.get(5)?;
        let expires_s: String = row.get(7)?;
        let created_s: String = row.get(8)?;
        let resolved_s: Option<String> = row.get(9)?;
        Ok(ApprovalRequest {
            approval_id: row.get(0)?,
            session_id: row.get(1)?,
            action: row.get(2)?,
            summary: row.get(3)?,
            payload_json: row.get(4)?,
            status: ApprovalStatus::from_db(&status_s).unwrap_or(ApprovalStatus::Pending),
            revision_note: row.get(6)?,
            expires_at: parse_dt(&expires_s).unwrap_or_else(|_| Utc::now()),
            created_at: parse_dt(&created_s).unwrap_or_else(|_| Utc::now()),
            resolved_at: resolved_s.and_then(|s| parse_dt(&s).ok()),
        })
    }

    // --- Append-only structured events & bounded log truncation ---

    pub fn append_event(
        &self,
        session_id: &str,
        turn_id: Option<String>,
        kind: EventKind,
        payload: serde_json::Value,
    ) -> Result<SessionEvent> {
        let _guard = self.log_lock.lock().unwrap();
        let seq = {
            let conn = self.conn.lock().unwrap();
            let current: i64 = conn
                .query_row(
                    "SELECT next_event_seq FROM sessions WHERE session_id = ?1",
                    params![session_id],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or_else(|| BrokerError::NotFound(format!("session {session_id}")))?;
            conn.execute(
                "UPDATE sessions SET next_event_seq = ?1, updated_at = ?2 WHERE session_id = ?3",
                params![current + 1, Utc::now().to_rfc3339(), session_id],
            )?;
            current as u64
        };

        let event = SessionEvent {
            seq,
            timestamp: Utc::now(),
            session_id: session_id.to_string(),
            turn_id,
            kind,
            payload,
        };

        let path = self.events_log_path(session_id);
        let line = serde_json::to_string(&event)? + "\n";
        {
            let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
            let _ = set_owner_only_file(&path);
            file.write_all(line.as_bytes())?;
        }

        self.maybe_truncate_events_log(session_id, &path)?;

        let tx = self.get_or_create_event_channel(session_id);
        let _ = tx.send(event.clone());
        let _ = self.global_events.send(event.clone());
        Ok(event)
    }

    pub fn publish_global_event(&self, event: SessionEvent) {
        let _ = self.global_events.send(event);
    }

    fn maybe_truncate_events_log(&self, session_id: &str, path: &Path) -> Result<()> {
        let meta = fs::metadata(path)?;
        if meta.len() <= self.max_log_bytes {
            return Ok(());
        }
        let content = fs::read(path)?;
        let cut = content.len() / 2;
        let next_nl = content[cut..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|p| cut + p + 1)
            .unwrap_or(content.len());
        let kept = &content[next_nl..];
        let earliest_seq = kept
            .split(|&b| b == b'\n')
            .find(|line| !line.is_empty())
            .and_then(|line| serde_json::from_slice::<SessionEvent>(line).ok())
            .map(|ev| ev.seq);

        let tmp = path.with_extension("jsonl.tmp");
        fs::write(&tmp, kept)?;
        let _ = set_owner_only_file(&tmp);
        fs::rename(&tmp, path)?;

        if let Some(earliest) = earliest_seq {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "UPDATE sessions SET earliest_event_seq = ?1 WHERE session_id = ?2",
                params![earliest as i64, session_id],
            )?;
        }
        Ok(())
    }

    pub fn read_events_from(
        &self,
        session_id: &str,
        from_seq: u64,
        limit: usize,
    ) -> Result<EventsPage> {
        let _guard = self.log_lock.lock().unwrap();
        let session = self
            .get_session(session_id)?
            .ok_or_else(|| BrokerError::NotFound(format!("session {session_id}")))?;
        let truncated = from_seq > 0 && from_seq < session.earliest_event_seq;
        let path = self.events_log_path(session_id);
        let mut events = Vec::new();
        if path.exists() {
            let file = fs::File::open(&path)?;
            for line in BufReader::new(file).lines() {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(ev) = serde_json::from_str::<SessionEvent>(&line) {
                    if ev.seq >= from_seq {
                        events.push(ev);
                        if limit > 0 && events.len() >= limit {
                            break;
                        }
                    }
                }
            }
        }
        let next_seq = events
            .last()
            .map(|e| e.seq + 1)
            .unwrap_or_else(|| session.next_event_seq.max(from_seq));
        Ok(EventsPage {
            events,
            next_seq,
            earliest_seq: session.earliest_event_seq,
            truncated,
        })
    }

    pub fn subscribe_events(&self, session_id: &str) -> broadcast::Receiver<SessionEvent> {
        self.get_or_create_event_channel(session_id).subscribe()
    }

    pub fn subscribe_global_events(&self) -> broadcast::Receiver<SessionEvent> {
        self.global_events.subscribe()
    }

    fn get_or_create_event_channel(&self, session_id: &str) -> broadcast::Sender<SessionEvent> {
        let mut map = self.event_channels.lock().unwrap();
        map.entry(session_id.to_string())
            .or_insert_with(|| broadcast::channel(BROADCAST_CAPACITY).0)
            .clone()
    }

    // --- Append-only PTY byte log & live stream ---

    pub fn append_pty_bytes(&self, session_id: &str, bytes: &[u8]) -> Result<u64> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let _guard = self.log_lock.lock().unwrap();
        let path = self.pty_log_path(session_id);
        {
            let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
            let _ = set_owner_only_file(&path);
            file.write_all(bytes)?;
        }
        let next_offset = {
            let conn = self.conn.lock().unwrap();
            let current: i64 = conn
                .query_row(
                    "SELECT next_byte_offset FROM sessions WHERE session_id = ?1",
                    params![session_id],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or_else(|| BrokerError::NotFound(format!("session {session_id}")))?;
            let next = current + bytes.len() as i64;
            conn.execute(
                "UPDATE sessions SET next_byte_offset = ?1, updated_at = ?2 WHERE session_id = ?3",
                params![next, Utc::now().to_rfc3339(), session_id],
            )?;
            next as u64
        };

        self.maybe_truncate_pty_log(session_id, &path)?;
        let tx = self.get_or_create_pty_channel(session_id);
        let _ = tx.send(bytes.to_vec());
        Ok(next_offset)
    }

    fn maybe_truncate_pty_log(&self, session_id: &str, path: &Path) -> Result<()> {
        let meta = fs::metadata(path)?;
        if meta.len() <= self.max_log_bytes {
            return Ok(());
        }
        let content = fs::read(path)?;
        let drop_bytes = content.len() / 2;
        let kept = &content[drop_bytes..];
        let tmp = path.with_extension("log.tmp");
        fs::write(&tmp, kept)?;
        let _ = set_owner_only_file(&tmp);
        fs::rename(&tmp, path)?;

        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET earliest_byte_offset = earliest_byte_offset + ?1 WHERE session_id = ?2",
            params![drop_bytes as i64, session_id],
        )?;
        Ok(())
    }

    pub fn read_pty_bytes_from(
        &self,
        session_id: &str,
        from_offset: u64,
        max_bytes: usize,
    ) -> Result<PtyBytesPage> {
        let _guard = self.log_lock.lock().unwrap();
        let session = self
            .get_session(session_id)?
            .ok_or_else(|| BrokerError::NotFound(format!("session {session_id}")))?;
        let truncated = from_offset < session.earliest_byte_offset;
        let effective_from = from_offset.max(session.earliest_byte_offset);
        let file_offset = effective_from.saturating_sub(session.earliest_byte_offset);

        let path = self.pty_log_path(session_id);
        let mut data = Vec::new();
        if path.exists() {
            let mut file = fs::File::open(&path)?;
            let len = file.metadata()?.len();
            if file_offset < len {
                file.seek(SeekFrom::Start(file_offset))?;
                if max_bytes > 0 {
                    file.take(max_bytes as u64).read_to_end(&mut data)?;
                } else {
                    file.read_to_end(&mut data)?;
                }
            }
        }
        let next_offset = effective_from + data.len() as u64;
        Ok(PtyBytesPage {
            data,
            next_offset,
            earliest_offset: session.earliest_byte_offset,
            truncated,
        })
    }

    pub fn subscribe_pty(&self, session_id: &str) -> broadcast::Receiver<Vec<u8>> {
        self.get_or_create_pty_channel(session_id).subscribe()
    }

    fn get_or_create_pty_channel(&self, session_id: &str) -> broadcast::Sender<Vec<u8>> {
        let mut map = self.pty_channels.lock().unwrap();
        map.entry(session_id.to_string())
            .or_insert_with(|| broadcast::channel(BROADCAST_CAPACITY).0)
            .clone()
    }
}

/// Lossless 3-step cursor stream: subscribe first -> replay file -> deduplicate & recover on Lagged.
pub struct LosslessEventCursor {
    store: BrokerStore,
    session_id: String,
    rx: broadcast::Receiver<SessionEvent>,
    backlog: std::collections::VecDeque<SessionEvent>,
    last_emitted: u64,
    pub truncated: bool,
}

impl LosslessEventCursor {
    pub fn open(store: BrokerStore, session_id: &str, from_seq: u64) -> Result<Self> {
        // Step 1: Subscribe to live broadcast before reading disk to avoid race gaps.
        let rx = store.subscribe_events(session_id);
        // Step 2: Replay from append-only file.
        let page = store.read_events_from(session_id, from_seq, 0)?;
        let last_emitted = from_seq.saturating_sub(1);
        Ok(Self {
            store,
            session_id: session_id.to_string(),
            rx,
            backlog: page.events.into(),
            last_emitted,
            truncated: page.truncated,
        })
    }

    pub async fn next_event(&mut self) -> Result<Option<SessionEvent>> {
        if let Some(ev) = self.backlog.pop_front() {
            if ev.seq > self.last_emitted {
                self.last_emitted = ev.seq;
                return Ok(Some(ev));
            }
        }
        loop {
            match self.rx.recv().await {
                Ok(ev) => {
                    if ev.seq <= self.last_emitted {
                        continue;
                    }
                    if ev.seq > self.last_emitted + 1 {
                        // Fill any gap from disk before yielding live event.
                        let page = self.store.read_events_from(
                            &self.session_id,
                            self.last_emitted + 1,
                            0,
                        )?;
                        for missed in page.events {
                            if missed.seq > self.last_emitted {
                                self.backlog.push_back(missed);
                            }
                        }
                        if let Some(first) = self.backlog.pop_front() {
                            self.last_emitted = first.seq;
                            return Ok(Some(first));
                        }
                    }
                    self.last_emitted = ev.seq;
                    return Ok(Some(ev));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // Recover cleanly by re-reading missed events from disk.
                    let page =
                        self.store
                            .read_events_from(&self.session_id, self.last_emitted + 1, 0)?;
                    for missed in page.events {
                        if missed.seq > self.last_emitted {
                            self.backlog.push_back(missed);
                        }
                    }
                    if let Some(first) = self.backlog.pop_front() {
                        self.last_emitted = first.seq;
                        return Ok(Some(first));
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(None),
            }
        }
    }
}

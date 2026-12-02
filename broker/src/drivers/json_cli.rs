use crate::core::env::clean_agent_env;
use crate::core::model::{BrokerError, DriverKind, EventKind, Result, SessionState, TurnStatus};
use crate::core::store::BrokerStore;
use crate::drivers::{claude, codex, kill_process_group, opencode};
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub enum NormalizedLine {
    SessionId(String),
    TextDelta(String),
    ToolCall {
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        name: Option<String>,
        output: serde_json::Value,
    },
    ResultSummary {
        text: Option<String>,
        session_id: Option<String>,
    },
    Ignore,
}

pub fn parse_driver_line(driver: DriverKind, raw_line: &str) -> Vec<NormalizedLine> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let val: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => {
            // Gracefully degrade unrecognized / non-JSON lines to raw text deltas.
            return vec![NormalizedLine::TextDelta(format!("{trimmed}\n"))];
        }
    };
    let parsed = match driver {
        DriverKind::ClaudeJson => claude::parse_event(&val),
        DriverKind::CodexJson => codex::parse_event(&val),
        DriverKind::OpenCodeJson => opencode::parse_event(&val),
        _ => Vec::new(),
    };
    if parsed.is_empty() {
        // Unrecognized JSON event type degrades safely instead of failing the turn.
        vec![NormalizedLine::TextDelta(format!("{trimmed}\n"))]
    } else {
        parsed
    }
}

/// Tracks active JSON CLI subprocess PIDs per session so `interrupt` can cancel process groups.
#[derive(Clone, Default)]
pub struct ActiveCliRegistry {
    pids: Arc<Mutex<HashMap<String, u32>>>,
}

impl ActiveCliRegistry {
    pub fn register(&self, session_id: &str, pid: u32) {
        self.pids
            .lock()
            .unwrap()
            .insert(session_id.to_string(), pid);
    }

    pub fn unregister(&self, session_id: &str) {
        self.pids.lock().unwrap().remove(session_id);
    }

    pub fn active_pid(&self, session_id: &str) -> Option<u32> {
        self.pids.lock().unwrap().get(session_id).copied()
    }

    pub fn interrupt(&self, session_id: &str) -> bool {
        if let Some(pid) = self.pids.lock().unwrap().get(session_id).copied() {
            kill_process_group(pid);
            true
        } else {
            false
        }
    }
}

pub struct TurnOutcome {
    pub exit_code: i32,
    pub output_text: String,
    pub driver_session_id: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub async fn run_json_cli_turn(
    store: &BrokerStore,
    active_registry: &ActiveCliRegistry,
    session_id: &str,
    turn_id: &str,
    driver: DriverKind,
    bin_path: &Path,
    cwd: &Path,
    bin_dir: &Path,
    prompt: &str,
    resume_id: Option<&str>,
    profile_args: &[String],
) -> Result<TurnOutcome> {
    let argv =
        crate::drivers::build_driver_argv(driver, bin_path, prompt, resume_id, profile_args)?;
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| BrokerError::InvalidArgument("empty driver argv".to_string()))?;

    let env_map = clean_agent_env(session_id, bin_dir);

    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env_map)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Place the child in its own process group so interrupt/delete kills grandchildren too.
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            nix::unistd::setsid().map_err(std::io::Error::other)?;
            Ok(())
        });
    }

    let mut child = cmd.spawn().map_err(|e| {
        BrokerError::Process(format!("failed to spawn '{}': {e}", bin_path.display()))
    })?;
    let pid = child.id().unwrap_or(0);
    active_registry.register(session_id, pid);

    store.update_session_state(session_id, SessionState::Running, Some(pid), None)?;
    store.update_turn_status(turn_id, TurnStatus::Running, None)?;
    store.append_event(
        session_id,
        Some(turn_id.to_string()),
        EventKind::TurnStarted,
        json!({ "driver": driver.as_str(), "pid": pid, "prompt": prompt }),
    )?;

    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");

    let store_err = store.clone();
    let sid_err = session_id.to_string();
    let tid_err = turn_id.to_string();
    let stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if !line.trim().is_empty() {
                let _ = store_err.append_event(
                    &sid_err,
                    Some(tid_err.clone()),
                    EventKind::TextDelta,
                    json!({ "text": format!("[stderr] {line}\n"), "stream": "stderr" }),
                );
            }
        }
    });

    let mut collected_text = String::new();
    let mut captured_session_id = resume_id.map(str::to_string);
    let mut stdout_lines = BufReader::new(stdout).lines();

    while let Ok(Some(line)) = stdout_lines.next_line().await {
        for item in parse_driver_line(driver, &line) {
            match item {
                NormalizedLine::SessionId(id) => {
                    captured_session_id = Some(id.clone());
                    let _ = store.update_driver_session_id(session_id, &id);
                }
                NormalizedLine::TextDelta(text) => {
                    collected_text.push_str(&text);
                    let _ = store.append_event(
                        session_id,
                        Some(turn_id.to_string()),
                        EventKind::TextDelta,
                        json!({ "text": text }),
                    );
                }
                NormalizedLine::ToolCall { name, input } => {
                    let _ = store.append_event(
                        session_id,
                        Some(turn_id.to_string()),
                        EventKind::ToolCall,
                        json!({ "name": name, "input": input }),
                    );
                }
                NormalizedLine::ToolResult { name, output } => {
                    let _ = store.append_event(
                        session_id,
                        Some(turn_id.to_string()),
                        EventKind::ToolResult,
                        json!({ "name": name, "output": output }),
                    );
                }
                NormalizedLine::ResultSummary {
                    text,
                    session_id: rsid,
                } => {
                    if let Some(id) = rsid {
                        captured_session_id = Some(id.clone());
                        let _ = store.update_driver_session_id(session_id, &id);
                    }
                    if let Some(t) = text {
                        if collected_text.is_empty() && !t.is_empty() {
                            collected_text.push_str(&t);
                            let _ = store.append_event(
                                session_id,
                                Some(turn_id.to_string()),
                                EventKind::TextDelta,
                                json!({ "text": t }),
                            );
                        }
                    }
                }
                NormalizedLine::Ignore => {}
            }
        }
    }

    let _ = stderr_task.await;
    let status = child.wait().await?;
    active_registry.unregister(session_id);

    let exit_code = status.code().unwrap_or(1);
    if exit_code == 0 {
        store.update_turn_status(turn_id, TurnStatus::Completed, Some(0))?;
        store.update_session_state(session_id, SessionState::Idle, None, Some(0))?;
        store.append_event(
            session_id,
            Some(turn_id.to_string()),
            EventKind::TurnCompleted,
            json!({
                "exit_code": 0,
                "text": collected_text,
                "driver_session_id": captured_session_id,
            }),
        )?;
    } else {
        store.update_turn_status(turn_id, TurnStatus::Failed, Some(exit_code))?;
        store.update_session_state(session_id, SessionState::Failed, None, Some(exit_code))?;
        store.append_event(
            session_id,
            Some(turn_id.to_string()),
            EventKind::TurnFailed,
            json!({
                "exit_code": exit_code,
                "text": collected_text,
            }),
        )?;
    }

    Ok(TurnOutcome {
        exit_code,
        output_text: collected_text,
        driver_session_id: captured_session_id,
    })
}

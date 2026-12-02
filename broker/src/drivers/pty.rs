use crate::core::env::clean_agent_env;
use crate::core::model::{BrokerError, EventKind, Result, SessionState, TurnStatus};
use crate::core::store::BrokerStore;
use crate::drivers::{kill_process_group, resolve_cli_binary};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use serde_json::json;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::process::Command;

struct LivePty {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    pid: Option<u32>,
}

#[derive(Clone, Default)]
pub struct PtySessionManager {
    sessions: Arc<Mutex<HashMap<String, Arc<Mutex<LivePty>>>>>,
}

impl PtySessionManager {
    pub fn is_alive(&self, session_id: &str) -> bool {
        self.sessions.lock().unwrap().contains_key(session_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_session(
        &self,
        store: BrokerStore,
        session_id: &str,
        cli_name: Option<&str>,
        cwd: &Path,
        bin_dir: &Path,
        initial_prompt: Option<&str>,
        profile_args: &[String],
    ) -> Result<Option<u32>> {
        if self.is_alive(session_id) {
            return Ok(self
                .sessions
                .lock()
                .unwrap()
                .get(session_id)
                .and_then(|p| p.lock().unwrap().pid));
        }

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 40,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| BrokerError::Process(format!("openpty failed: {e}")))?;

        let mut cmd = if let Some(cli) = cli_name {
            let bin = resolve_cli_binary(cli).ok_or_else(|| {
                BrokerError::NotFound(format!("CLI binary '{cli}' not found on PATH"))
            })?;
            let mut cb = CommandBuilder::new(bin);
            if cli == "agy" {
                if let Some(p) = initial_prompt.filter(|s| !s.trim().is_empty()) {
                    cb.arg("-i");
                    cb.arg(p);
                }
            } else if let Some(p) = initial_prompt.filter(|s| !s.trim().is_empty()) {
                cb.arg(p);
            }
            for a in profile_args {
                cb.arg(a);
            }
            cb
        } else {
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
            let mut cb = CommandBuilder::new(shell);
            cb.arg("-i");
            cb
        };

        cmd.cwd(cwd);
        cmd.env_clear();
        for (k, v) in clean_agent_env(session_id, bin_dir) {
            cmd.env(k, v);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| BrokerError::Process(format!("pty spawn failed: {e}")))?;
        let pid = child.process_id();
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| BrokerError::Process(format!("pty clone_reader failed: {e}")))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| BrokerError::Process(format!("pty take_writer failed: {e}")))?;

        let live = Arc::new(Mutex::new(LivePty {
            master: pair.master,
            writer,
            pid,
        }));
        self.sessions
            .lock()
            .unwrap()
            .insert(session_id.to_string(), live.clone());

        let _ = store.update_session_state(session_id, SessionState::Idle, pid, None);

        // If shell backend has an initial prompt, feed it directly.
        if cli_name.is_none() {
            if let Some(p) = initial_prompt.filter(|s| !s.trim().is_empty()) {
                let mut guard = live.lock().unwrap();
                let _ = guard.writer.write_all(p.as_bytes());
                let _ = guard.writer.write_all(b"\n");
                let _ = guard.writer.flush();
            }
        }

        let sessions_ref = self.sessions.clone();
        let sid = session_id.to_string();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let _ = store.append_pty_bytes(&sid, &buf[..n]);
                    }
                    Err(_) => break,
                }
            }
            let exit_code = child.wait().ok().map(|s| s.exit_code() as i32);
            sessions_ref.lock().unwrap().remove(&sid);
            let _ = store.update_session_state(&sid, SessionState::Stopped, None, exit_code);
            let _ = store.append_event(
                &sid,
                None,
                EventKind::SessionStateChanged,
                json!({ "state": "stopped", "exit_code": exit_code }),
            );
        });

        Ok(pid)
    }

    pub fn write_input(&self, session_id: &str, bytes: &[u8]) -> Result<()> {
        let live = self
            .sessions
            .lock()
            .unwrap()
            .get(session_id)
            .cloned()
            .ok_or_else(|| BrokerError::NotFound(format!("live PTY session {session_id}")))?;
        let mut guard = live.lock().unwrap();
        guard.writer.write_all(bytes)?;
        guard.writer.flush()?;
        Ok(())
    }

    pub fn send_line(&self, session_id: &str, text: &str) -> Result<()> {
        let mut payload = text.as_bytes().to_vec();
        payload.push(b'\n');
        self.write_input(session_id, &payload)
    }

    pub fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<()> {
        let live = self
            .sessions
            .lock()
            .unwrap()
            .get(session_id)
            .cloned()
            .ok_or_else(|| BrokerError::NotFound(format!("live PTY session {session_id}")))?;
        let guard = live.lock().unwrap();
        guard
            .master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| BrokerError::Process(format!("pty resize failed: {e}")))
    }

    pub fn interrupt(&self, session_id: &str) -> Result<()> {
        self.write_input(session_id, &[0x03])
    }

    pub fn kill(&self, session_id: &str) {
        if let Some(live) = self.sessions.lock().unwrap().remove(session_id) {
            let pid = live.lock().unwrap().pid;
            if let Some(p) = pid {
                kill_process_group(p);
            }
        }
    }

    pub fn kill_all(&self) {
        let keys: Vec<String> = self.sessions.lock().unwrap().keys().cloned().collect();
        for sid in keys {
            self.kill(&sid);
        }
    }
}

/// Run a discrete non-interactive shell command (`sh -c <cmd>`) with exact exit code capture.
pub async fn run_discrete_shell_command(
    store: &BrokerStore,
    session_id: &str,
    turn_id: &str,
    cwd: &Path,
    bin_dir: &Path,
    command_str: &str,
) -> Result<(i32, String)> {
    let env_map = clean_agent_env(session_id, bin_dir);
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(command_str)
        .current_dir(cwd)
        .env_clear()
        .envs(env_map)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            nix::unistd::setsid().map_err(std::io::Error::other)?;
            Ok(())
        });
    }

    let child = cmd.spawn()?;
    let pid = child.id().unwrap_or(0);
    store.update_session_state(session_id, SessionState::Running, Some(pid), None)?;
    store.update_turn_status(turn_id, TurnStatus::Running, None)?;
    store.append_event(
        session_id,
        Some(turn_id.to_string()),
        EventKind::TurnStarted,
        json!({ "driver": "pty_shell_discrete", "pid": pid, "prompt": command_str }),
    )?;

    let out = child.wait_with_output().await?;
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.stderr.is_empty() {
        combined.push_str(&String::from_utf8_lossy(&out.stderr));
    }
    if !combined.is_empty() {
        let _ = store.append_pty_bytes(session_id, combined.as_bytes());
        let _ = store.append_event(
            session_id,
            Some(turn_id.to_string()),
            EventKind::TextDelta,
            json!({ "text": combined }),
        );
    }
    let exit_code = out.status.code().unwrap_or(1);
    if exit_code == 0 {
        store.update_turn_status(turn_id, TurnStatus::Completed, Some(0))?;
        store.update_session_state(session_id, SessionState::Idle, None, Some(0))?;
        store.append_event(
            session_id,
            Some(turn_id.to_string()),
            EventKind::TurnCompleted,
            json!({ "exit_code": 0, "text": combined }),
        )?;
    } else {
        store.update_turn_status(turn_id, TurnStatus::Failed, Some(exit_code))?;
        store.update_session_state(session_id, SessionState::Failed, None, Some(exit_code))?;
        store.append_event(
            session_id,
            Some(turn_id.to_string()),
            EventKind::TurnFailed,
            json!({ "exit_code": exit_code, "text": combined }),
        )?;
    }
    Ok((exit_code, combined))
}

pub mod claude;
pub mod codex;
pub mod json_cli;
pub mod opencode;
pub mod pty;

use crate::core::model::{BrokerError, DriverKind, Result};
use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use std::env;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub fn resolve_cli_binary(name: &str) -> Option<PathBuf> {
    let env_key = format!("ZED_THREADS_{}_BIN", name.to_ascii_uppercase());
    if let Ok(override_path) = env::var(&env_key) {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if is_executable(&p) {
                return Some(p);
            }
        }
    }
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let cand = dir.join(name);
            if is_executable(&cand) {
                return Some(cand);
            }
        }
    }
    if let Some(home) = dirs::home_dir() {
        for sub in [home.join(".local/bin"), home.join("bin")] {
            let cand = sub.join(name);
            if is_executable(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

pub fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

pub fn default_backend_name() -> String {
    if let Ok(override_b) = env::var("ZED_THREADS_DEFAULT_BACKEND") {
        let trimmed = override_b.trim().to_ascii_lowercase();
        if matches!(
            trimmed.as_str(),
            "claude" | "codex" | "opencode" | "agy" | "shell"
        ) {
            return trimmed;
        }
    }
    if resolve_cli_binary("agy").is_some() {
        "agy".to_string()
    } else {
        "shell".to_string()
    }
}

pub fn kill_process_group(pid: u32) {
    if pid <= 1 || pid == std::process::id() {
        return;
    }
    let raw_pid = pid as i32;
    let pgid = Pid::from_raw(raw_pid);
    let neg_pgid = Pid::from_raw(-raw_pid);

    if killpg(pgid, Signal::SIGTERM).is_err() {
        let _ = nix::sys::signal::kill(pgid, Signal::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        // Check if process group or process still exists (signal 0).
        let group_alive = nix::sys::signal::kill(neg_pgid, None).is_ok();
        let proc_alive = nix::sys::signal::kill(pgid, None).is_ok();
        if !group_alive && !proc_alive {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if killpg(pgid, Signal::SIGKILL).is_err() {
        let _ = nix::sys::signal::kill(pgid, Signal::SIGKILL);
    }
}

pub fn build_driver_argv(
    driver: DriverKind,
    bin: &Path,
    prompt: &str,
    resume_id: Option<&str>,
    profile_args: &[String],
) -> Result<Vec<String>> {
    match driver {
        DriverKind::ClaudeJson => Ok(claude::build_argv(bin, prompt, resume_id, profile_args)),
        DriverKind::CodexJson => Ok(codex::build_argv(bin, prompt, resume_id, profile_args)),
        DriverKind::OpenCodeJson => Ok(opencode::build_argv(bin, prompt, resume_id, profile_args)),
        DriverKind::PtyShell | DriverKind::PtyTui => Err(BrokerError::InvalidArgument(
            "build_driver_argv is only for structured JSON CLI drivers".to_string(),
        )),
    }
}

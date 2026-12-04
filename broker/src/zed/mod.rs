pub mod binder;
pub mod config;
pub mod desktop;
#[cfg(target_os = "linux")]
pub mod linux_desktop;
#[cfg(target_os = "macos")]
pub mod macos_desktop;
pub mod prune;
pub mod sqlite;

use std::path::PathBuf;
use std::process::Command;
use sysinfo::{ProcessesToUpdate, System};

pub const LEGACY_AGENT_NAMES: &[&str] = &["zed-threads", "zed-exec", "acp-probe"];

pub fn default_zed_data_dirs() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let candidates = [
        home.join(".local/share/zed"),
        home.join(".var/app/dev.zed.Zed/data/zed"),
        home.join("Library/Application Support/Zed"),
    ];
    candidates.into_iter().filter(|p| p.exists()).collect()
}

pub fn default_zed_config_dirs() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let candidates = [
        home.join(".config/zed"),
        home.join(".var/app/dev.zed.Zed/config/zed"),
        home.join("Library/Application Support/Zed"),
    ];
    candidates.into_iter().filter(|p| p.exists()).collect()
}

/// Cross-platform OS process liveness check for Zed (never uses `pgrep`).
pub fn is_zed_running() -> bool {
    let Ok(mut sys) = System::new() else {
        return false;
    };
    sys.refresh_processes(ProcessesToUpdate::All, true);
    let wanted: &[&str] = if cfg!(target_os = "macos") {
        &["zed", "Zed"]
    } else {
        &["zed-editor"]
    };
    sys.processes().values().any(|proc| {
        let name = proc.name().to_string_lossy();
        wanted.iter().any(|w| name == *w)
    })
}

/// Optional read-only state probe using `zed --debug-state` (does not activate Zed).
pub fn query_debug_state(zed_cmd: &[String]) -> Option<serde_json::Value> {
    let (prog, args) = zed_cmd.split_first()?;
    let out = Command::new(prog)
        .args(args)
        .arg("--debug-state")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

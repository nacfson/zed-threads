use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};

/// Environment variables scrubbed from spawned child agent subprocesses.
/// Includes `ZED_THREADS_STATE_DIR` so child agents are not pointed at broker secrets/DB.
const SCRUB_EXACT: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "ZED_TERM",
    "ZED_ENVIRONMENT",
    "ZED_FLATPAK_LIB_PATH",
    "ZED_THREADS_STATE_DIR",
];

pub fn resolve_state_dir(override_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = override_dir {
        return expand_tilde(dir);
    }
    if let Ok(env_dir) = env::var("ZED_THREADS_STATE_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return expand_tilde(Path::new(trimmed));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(data_dir) = dirs::data_dir() {
            return data_dir.join("zed-threads");
        }
    }
    if let Ok(xdg) = env::var("XDG_STATE_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return expand_tilde(Path::new(trimmed)).join("zed-threads");
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("state")
        .join("zed-threads")
}

pub fn resolve_bin_dir() -> PathBuf {
    if let Ok(env_bin) = env::var("ZED_THREADS_BIN_DIR") {
        let trimmed = env_bin.trim();
        if !trimmed.is_empty() {
            return expand_tilde(Path::new(trimmed));
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(parent) = exe.parent() {
            return parent.to_path_buf();
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("bin")
}

pub fn expand_tilde(path: &Path) -> PathBuf {
    if let Some(s) = path.to_str() {
        if s == "~" {
            if let Some(h) = dirs::home_dir() {
                return h;
            }
        } else if let Some(rest) = s.strip_prefix("~/") {
            if let Some(h) = dirs::home_dir() {
                return h.join(rest);
            }
        }
    }
    path.to_path_buf()
}

/// Build an isolated environment for a spawned coding agent subprocess.
/// Preserves local CLI auth/logins while scrubbing parent-agent tokens and broker state paths.
pub fn clean_agent_env(session_id: &str, bin_dir: &Path) -> HashMap<String, String> {
    let base: Vec<(String, String)> = env::vars().collect();
    clean_agent_env_from(base, session_id, bin_dir)
}

pub fn clean_agent_env_from<I>(vars: I, session_id: &str, bin_dir: &Path) -> HashMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut out = HashMap::new();
    for (k, v) in vars {
        if k.starts_with("ANTIGRAVITY_") || SCRUB_EXACT.contains(&k.as_str()) {
            continue;
        }
        out.insert(k, v);
    }

    out.insert("ZED_THREAD_ID".to_string(), session_id.to_string());
    out.insert("BROKER_SESSION_ID".to_string(), session_id.to_string());
    out.insert("TERM".to_string(), "xterm-256color".to_string());
    out.insert("COLORTERM".to_string(), "truecolor".to_string());

    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let extra_bins = [
        bin_dir.to_string_lossy().into_owned(),
        home.join(".local")
            .join("bin")
            .to_string_lossy()
            .into_owned(),
        home.join("bin").to_string_lossy().into_owned(),
    ];

    let existing_path = out.get("PATH").cloned().unwrap_or_default();
    let sep = if cfg!(windows) { ';' } else { ':' };
    let mut deduped: Vec<String> = Vec::new();
    for p in extra_bins
        .into_iter()
        .chain(existing_path.split(sep).map(|s| s.to_string()))
    {
        if !p.is_empty() && !deduped.contains(&p) {
            deduped.push(p);
        }
    }
    out.insert("PATH".to_string(), deduped.join(&sep.to_string()));
    out
}

#[cfg(unix)]
pub fn set_owner_only_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
pub fn set_owner_only_dir(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn set_owner_only_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
pub fn set_owner_only_file(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Atomically write an owner-only (`0600`) file using a sibling temporary file + rename.
pub fn write_owner_only_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        let _ = set_owner_only_dir(parent);
    }
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        ulid::Ulid::new()
    ));
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(content)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp, content)?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

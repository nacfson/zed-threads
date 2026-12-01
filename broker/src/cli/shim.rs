use crate::drivers::is_executable;
use std::env;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Locate the real Zed executable, skipping our own multi-call binary via canonical path comparison.
pub fn find_real_zed_command() -> std::result::Result<Vec<String>, String> {
    if let Ok(override_bin) = env::var("ZED_REAL_BIN") {
        let trimmed = override_bin.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if is_executable(&p) {
                return Ok(vec![p.to_string_lossy().into_owned()]);
            }
        }
    }

    let self_canonical = env::current_exe()
        .ok()
        .and_then(|p| fs::canonicalize(p).ok());

    let is_self = |cand: &Path| -> bool {
        let Ok(real) = fs::canonicalize(cand) else {
            return false;
        };
        if let Some(ref me) = self_canonical {
            if &real == me {
                return true;
            }
        }
        // Also guard against legacy Python shell shims carrying the marker.
        if let Ok(bytes) = fs::read(&real) {
            let head = &bytes[..bytes.len().min(512)];
            if head
                .windows(b"zed-threads-shim".len())
                .any(|w| w == b"zed-threads-shim")
            {
                return true;
            }
        }
        false
    };

    if let Ok(path_var) = env::var("PATH") {
        for name in ["zed", "zeditor"] {
            for dir in env::split_paths(&path_var) {
                let cand = dir.join(name);
                if is_executable(&cand) && !is_self(&cand) {
                    return Ok(vec![cand.to_string_lossy().into_owned()]);
                }
            }
        }
    }

    let mut well_known = vec![
        PathBuf::from("/usr/bin/zeditor"),
        PathBuf::from("/usr/local/bin/zed"),
        PathBuf::from("/Applications/Zed.app/Contents/MacOS/cli"),
    ];
    if let Some(home) = dirs::home_dir() {
        well_known.insert(0, home.join(".local/zed.app/bin/zed"));
    }
    for cand in well_known {
        if is_executable(&cand) && !is_self(&cand) {
            return Ok(vec![cand.to_string_lossy().into_owned()]);
        }
    }

    if let Ok(out) = Command::new("flatpak")
        .args(["info", "dev.zed.Zed"])
        .output()
    {
        if out.status.success() {
            return Ok(vec![
                "flatpak".into(),
                "run".into(),
                "--command=/app/bin/zed".into(),
                "dev.zed.Zed".into(),
            ]);
        }
    }

    Err("Could not locate a real Zed binary or Flatpak dev.zed.Zed installation".to_string())
}

/// Fast-path check executed BEFORE initializing tokio so non-`thread` `zed` pass-through stays <15ms.
/// Returns `Some(filtered_args)` if we should continue into the broker CLI, or `exec`s real Zed directly.
pub fn maybe_dispatch_zed_shim() -> Vec<String> {
    let args: Vec<String> = env::args().collect();
    let argv0_name = args
        .first()
        .and_then(|s| Path::new(s).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("zed-thread");

    if argv0_name == "zed" {
        match args.get(1).map(String::as_str) {
            Some("thread") | Some("threads") => {
                // Rewrite `zed thread ...` -> `zed-thread ...`
                let mut rewritten = Vec::with_capacity(args.len().saturating_sub(1));
                rewritten.push("zed-thread".to_string());
                rewritten.extend(args.into_iter().skip(2));
                return rewritten;
            }
            _ => {
                let passthrough: Vec<String> = args.into_iter().skip(1).collect();
                exec_real_zed(&passthrough);
            }
        }
    }

    // Legacy internal alias `_exec-real-zed`
    if args.get(1).map(String::as_str) == Some("_exec-real-zed") {
        let passthrough: Vec<String> = args.into_iter().skip(2).collect();
        exec_real_zed(&passthrough);
    }

    args
}

pub fn exec_real_zed(passthrough_args: &[String]) -> ! {
    match find_real_zed_command() {
        Ok(cmd) => {
            let (prog, prefix) = cmd.split_first().expect("non-empty zed command");
            let err = Command::new(prog)
                .args(prefix)
                .args(passthrough_args)
                .exec();
            eprintln!("zed-threads: failed to exec real Zed '{}': {err}", prog);
            std::process::exit(127);
        }
        Err(msg) => {
            eprintln!("zed-threads: {msg}");
            std::process::exit(127);
        }
    }
}

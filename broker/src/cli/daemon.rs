use crate::core::env::{set_owner_only_dir, write_owner_only_file};
use crate::core::model::{BrokerError, DaemonInfo, Result};
use crate::mcp::auth::{ensure_persisted_token, AuthState};
use crate::mcp::http::build_router;
use crate::mcp::tools::BrokerRuntime;
use chrono::Utc;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use std::fs::{self, OpenOptions};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

pub fn daemon_info_path(state_dir: &Path) -> PathBuf {
    state_dir.join("daemon.json")
}

pub fn daemon_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join("daemon.lock")
}

pub fn read_daemon_info(state_dir: &Path) -> Option<DaemonInfo> {
    let raw = fs::read_to_string(daemon_info_path(state_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

pub async fn ping_daemon(state_dir: &Path) -> Option<DaemonInfo> {
    let info = read_daemon_info(state_dir)?;
    let url = format!("{}/health", info.bind_url);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(800))
        .build()
        .ok()?;
    let resp = client.get(&url).send().await.ok()?;
    if resp.status().is_success() {
        Some(info)
    } else {
        None
    }
}

/// Ensure the background daemon is running and return `(bind_url, bearer_token)`.
pub async fn ensure_daemon_running(state_dir: &Path) -> Result<(String, String)> {
    if let Some(info) = ping_daemon(state_dir).await {
        let token = ensure_persisted_token(state_dir)?;
        return Ok((info.bind_url, token));
    }

    fs::create_dir_all(state_dir)?;
    let _ = set_owner_only_dir(state_dir);

    let exe = std::env::current_exe()?;
    let log_file = state_dir.join("daemon.log");
    let log_out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_file)?;
    let log_err = log_out.try_clone()?;

    let mut cmd = Command::new(&exe);
    cmd.arg("--state-dir")
        .arg(state_dir)
        .args(["daemon", "start", "--foreground"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err));

    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            nix::unistd::setsid().map_err(std::io::Error::other)?;
            Ok(())
        });
    }

    let _child = cmd.spawn().map_err(|e| {
        BrokerError::Process(format!(
            "failed to auto-start daemon '{}': {e}",
            exe.display()
        ))
    })?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(info) = ping_daemon(state_dir).await {
            let token = ensure_persisted_token(state_dir)?;
            return Ok((info.bind_url, token));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    Err(BrokerError::Process(format!(
        "daemon failed to start within 5s (inspect {})",
        log_file.display()
    )))
}

/// Stop a running daemon locally via OS `SIGTERM` using PID from `daemon.json` (no HTTP stop route).
pub async fn stop_daemon(state_dir: &Path) -> Result<bool> {
    let Some(info) = read_daemon_info(state_dir) else {
        return Ok(false);
    };
    let pid = Pid::from_raw(info.pid as i32);
    let _ = kill(pid, Signal::SIGTERM);

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if kill(pid, None).is_err() {
            let _ = fs::remove_file(daemon_info_path(state_dir));
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = kill(pid, Signal::SIGKILL);
    let _ = fs::remove_file(daemon_info_path(state_dir));
    Ok(true)
}

/// Run the broker daemon in the foreground until `SIGTERM`/`SIGINT`.
pub async fn run_daemon_foreground(
    state_dir: &Path,
    port_override: Option<u16>,
    bin_dir: Option<PathBuf>,
) -> Result<()> {
    fs::create_dir_all(state_dir)?;
    let _ = set_owner_only_dir(state_dir);

    // Acquire singleton advisory lock.
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(daemon_lock_path(state_dir))?;
    lock_file.try_lock().map_err(|_| {
        BrokerError::Conflict(format!(
            "another broker daemon is already running for state_dir '{}'",
            state_dir.display()
        ))
    })?;

    let runtime = BrokerRuntime::open(state_dir, bin_dir)?;
    if let Some(warn) = runtime.ui.startup_capability_warning().await {
        eprintln!("{warn}");
    }
    let token = ensure_persisted_token(state_dir)?;
    let desired_port = port_override.unwrap_or(runtime.core.config.port);

    let bind_addr = SocketAddr::from(([127, 0, 0, 1], desired_port));
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| BrokerError::Process(format!("failed to bind {bind_addr}: {e}")))?;
    let actual_port = listener.local_addr()?.port();
    let bind_url = format!("http://127.0.0.1:{actual_port}");

    let info = DaemonInfo {
        pid: std::process::id(),
        bind_url: bind_url.clone(),
        started_at: Utc::now(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    };
    write_owner_only_file(
        &daemon_info_path(state_dir),
        (serde_json::to_string_pretty(&info)? + "\n").as_bytes(),
    )?;

    let auth = AuthState::new(state_dir.to_path_buf(), actual_port, token);
    let router = build_router(runtime.clone(), auth);

    let bg_rt = runtime.clone();
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let ui_stop_rx = stop_rx.clone();
    let ui_binder = runtime.ui.clone();
    let ui_task = tokio::spawn(async move {
        ui_binder.run_watch_loop(ui_stop_rx).await;
    });
    let bg_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let _ = bg_rt.core.governance.expire_overdue();
                    if let Ok(claimed) = bg_rt.core.store.claim_unexecuted_allowed_approvals() {
                        for req in claimed {
                            let _ = bg_rt.execute_approved_action(&req).await;
                        }
                    }
                }
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
            }
        }
    });

    let server = axum::serve(listener, router).with_graceful_shutdown(async move {
        shutdown_signal().await;
    });

    let serve_res = server.await;
    let _ = stop_tx.send(true);
    let _ = bg_task.await;
    let _ = ui_task.await;
    runtime.pty.kill_all();
    let _ = fs::remove_file(daemon_info_path(state_dir));
    drop(lock_file);

    serve_res.map_err(|e| BrokerError::Process(format!("http server error: {e}")))
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let mut sigint = signal(SignalKind::interrupt()).expect("SIGINT handler");
        tokio::select! {
            _ = sigterm.recv() => {}
            _ = sigint.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

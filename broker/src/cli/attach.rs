use crate::core::model::{BrokerError, EventKind, Result, SessionEvent};
use base64::Engine as _;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::io::{self, IsTerminal, Read, Write};

const DETACH_BYTE: u8 = 0x1d; // Ctrl-]

enum StdinEvent {
    Bytes(Vec<u8>),
    Detach,
}

#[cfg(unix)]
struct RawModeGuard {
    orig: nix::sys::termios::Termios,
}

#[cfg(unix)]
impl RawModeGuard {
    fn enter() -> Option<Self> {
        let stdin = io::stdin();
        if !stdin.is_terminal() {
            return None;
        }
        let orig = nix::sys::termios::tcgetattr(&stdin).ok()?;
        let mut raw = orig.clone();
        nix::sys::termios::cfmakeraw(&mut raw);
        nix::sys::termios::tcsetattr(&stdin, nix::sys::termios::SetArg::TCSANOW, &raw).ok()?;
        Some(Self { orig })
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let stdin = io::stdin();
        let _ =
            nix::sys::termios::tcsetattr(&stdin, nix::sys::termios::SetArg::TCSANOW, &self.orig);
    }
}

#[cfg(unix)]
fn query_terminal_size() -> Option<(u16, u16)> {
    let mut ws: nix::libc::winsize = unsafe { std::mem::zeroed() };
    for fd in [nix::libc::STDOUT_FILENO, nix::libc::STDIN_FILENO] {
        let rc = unsafe { nix::libc::ioctl(fd, nix::libc::TIOCGWINSZ, &mut ws) };
        if rc == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
            return Some((ws.ws_col, ws.ws_row));
        }
    }
    None
}

async fn send_pty_resize(client: &reqwest::Client, base_url: &str, token: &str, session_id: &str) {
    #[cfg(unix)]
    if let Some((cols, rows)) = query_terminal_size() {
        let _ = client
            .post(format!("{base_url}/sessions/{session_id}/pty-resize"))
            .bearer_auth(token)
            .json(&json!({ "cols": cols, "rows": rows }))
            .send()
            .await;
    }
    #[cfg(not(unix))]
    {
        let _ = (client, base_url, token, session_id);
    }
}

/// Stream live progress for a broker session inside a terminal or Zed Terminal Thread.
/// - For JSON CLI sessions: formats text deltas, tool calls, and turn boundaries; `Ctrl-C` interrupts the active turn.
/// - For PTY sessions: replays and streams raw bytes, forwards stdin to `/sessions/{id}/pty-input`
///   (entering raw mode and syncing terminal size when attached to a TTY; `Ctrl-]` detaches cleanly),
///   and exits with status 0 when the session is deleted.
pub async fn run_attach(
    base_url: &str,
    token: &str,
    session_id: &str,
    from_seq: u64,
    snapshot_only: bool,
) -> Result<()> {
    let client = reqwest::Client::new();

    if snapshot_only {
        // Non-blocking snapshot used by Zed's `/threads attach <id>` slash command (no TTY).
        let resp = client
            .post(format!("{base_url}/api/tool/thread_logs"))
            .bearer_auth(token)
            .json(&json!({ "arguments": { "thread_id": session_id, "tail_lines": 40 } }))
            .send()
            .await
            .map_err(|e| BrokerError::Process(e.to_string()))?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| BrokerError::Process(e.to_string()))?;
        let logs = val.get("logs").and_then(Value::as_str).unwrap_or("");
        println!("Session {session_id} — attach live in a Zed Terminal Thread with:");
        println!("  zed thread attach {session_id}\n");
        if !logs.is_empty() {
            println!("--- Recent Output ---\n{logs}");
        }
        return Ok(());
    }

    let url = format!("{base_url}/sessions/{session_id}/attach?from_seq={from_seq}&bind=1");
    let resp = client
        .get(&url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| BrokerError::Process(format!("attach request failed: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(BrokerError::Process(format!(
            "attach failed ({status}): {body}"
        )));
    }

    let is_pty = resp
        .headers()
        .get("x-broker-session-mode")
        .and_then(|v| v.to_str().ok())
        == Some("pty");

    // Enter raw mode BEFORE emitting any replayed PTY bytes (such as terminal capability queries)
    // so terminal replies (e.g., DA2) are delivered immediately without line buffering or local echo.
    #[cfg(unix)]
    let raw_guard = if is_pty { RawModeGuard::enter() } else { None };
    #[cfg(unix)]
    let stdin_is_tty = raw_guard.is_some();
    #[cfg(not(unix))]
    let stdin_is_tty = false;

    // Set terminal title so Zed Terminal Thread displays the session ID cleanly.
    let _ = write!(io::stdout(), "\x1b]0;[{session_id}]\x07");
    let _ = io::stdout().flush();

    // For PTY sessions, sync initial terminal size and start forwarding stdin -> /pty-input.
    let mut detach_rx: Option<tokio::sync::oneshot::Receiver<()>> = None;
    let mut input_task: Option<tokio::task::JoinHandle<()>> = None;
    if is_pty {
        send_pty_resize(&client, base_url, token, session_id).await;

        let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::channel::<StdinEvent>(64);
        let (d_tx, d_rx) = tokio::sync::oneshot::channel::<()>();
        detach_rx = Some(d_rx);

        std::thread::spawn(move || {
            let mut stdin = io::stdin();
            let mut buf = [0u8; 4096];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = &buf[..n];
                        if stdin_is_tty {
                            if let Some(pos) = chunk.iter().position(|&b| b == DETACH_BYTE) {
                                if pos > 0
                                    && stdin_tx
                                        .blocking_send(StdinEvent::Bytes(chunk[..pos].to_vec()))
                                        .is_err()
                                {
                                    break;
                                }
                                let _ = stdin_tx.blocking_send(StdinEvent::Detach);
                                break;
                            }
                        }
                        if stdin_tx
                            .blocking_send(StdinEvent::Bytes(chunk.to_vec()))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });

        let post_client = client.clone();
        let post_url = format!("{base_url}/sessions/{session_id}/pty-input");
        let post_token = token.to_string();
        input_task = Some(tokio::spawn(async move {
            let mut d_tx = Some(d_tx);
            while let Some(ev) = stdin_rx.recv().await {
                match ev {
                    StdinEvent::Bytes(bytes) => {
                        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        let _ = post_client
                            .post(&post_url)
                            .bearer_auth(&post_token)
                            .json(&json!({ "data_b64": encoded }))
                            .send()
                            .await;
                    }
                    StdinEvent::Detach => {
                        if let Some(tx) = d_tx.take() {
                            let _ = tx.send(());
                        }
                        break;
                    }
                }
            }
        }));
    }

    #[cfg(unix)]
    let mut sigwinch = if is_pty && stdin_is_tty {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()).ok()
    } else {
        None
    };

    let mut stream = resp.bytes_stream();
    let mut line_buf = String::new();
    let mut current_event_type = String::new();

    let base_url_int = base_url.to_string();
    let token_int = token.to_string();
    let sid_int = session_id.to_string();
    let mut detached = false;

    loop {
        #[cfg(unix)]
        let winch_fut = async {
            match sigwinch.as_mut() {
                Some(sig) => sig.recv().await,
                None => std::future::pending().await,
            }
        };
        #[cfg(not(unix))]
        let winch_fut = std::future::pending::<Option<()>>();

        let detach_fut = async {
            match detach_rx.as_mut() {
                Some(rx) => rx.await,
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            chunk_opt = stream.next() => {
                let Some(chunk_res) = chunk_opt else {
                    break;
                };
                let bytes = chunk_res.map_err(|e| BrokerError::Process(e.to_string()))?;
                line_buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(pos) = line_buf.find('\n') {
                    let line = line_buf[..pos].trim_end_matches('\r').to_string();
                    line_buf.drain(..=pos);

                    if line.is_empty() {
                        current_event_type.clear();
                        continue;
                    }
                    if let Some(ev_name) = line.strip_prefix("event:") {
                        current_event_type = ev_name.trim().to_string();
                        continue;
                    }
                    if let Some(data) = line.strip_prefix("data:") {
                        let data = data.trim();
                        if current_event_type == "pty" {
                            if let Ok(v) = serde_json::from_str::<Value>(data) {
                                if let Some(arr) = v.get("bytes").and_then(Value::as_array) {
                                    let raw: Vec<u8> = arr
                                        .iter()
                                        .filter_map(|x| x.as_u64().map(|b| b as u8))
                                        .collect();
                                    let _ = io::stdout().write_all(&raw);
                                    let _ = io::stdout().flush();
                                }
                            }
                        } else if let Ok(ev) = serde_json::from_str::<SessionEvent>(data) {
                            render_session_event(&ev);
                            if ev.kind == EventKind::SessionStateChanged
                                && ev.payload.get("state").and_then(Value::as_str) == Some("deleted")
                            {
                                if let Some(t) = input_task.take() {
                                    t.abort();
                                }
                                return Ok(());
                            }
                        }
                    }
                }
            }
            res = detach_fut => {
                match res {
                    Ok(()) => {
                        detached = true;
                        break;
                    }
                    Err(_) => {
                        // Stdin reached EOF (e.g. piped input); keep streaming output until session ends.
                        detach_rx = None;
                    }
                }
            }
            _ = winch_fut => {
                send_pty_resize(&client, base_url, token, session_id).await;
            }
            _ = tokio::signal::ctrl_c() => {
                // Map Ctrl-C (when not in raw TTY mode) to `turn_interrupt` cleanly.
                let _ = client
                    .post(format!("{base_url_int}/api/tool/turn_interrupt"))
                    .bearer_auth(&token_int)
                    .json(&json!({ "arguments": { "session_id": sid_int } }))
                    .send()
                    .await;
                #[cfg(unix)]
                drop(raw_guard);
                eprintln!("\n[zed-threads] interrupted active turn on {sid_int}; press Ctrl-C again or detach.");
                if let Some(t) = input_task.take() {
                    t.abort();
                }
                return Ok(());
            }
        }
    }

    if let Some(t) = input_task.take() {
        t.abort();
    }
    #[cfg(unix)]
    drop(raw_guard);
    if detached {
        eprintln!("\n[zed-threads] detached from {session_id}");
    }

    Ok(())
}

pub fn render_session_event(ev: &SessionEvent) {
    let mut out = io::stdout();
    match ev.kind {
        EventKind::TurnStarted => {
            let prompt = ev
                .payload
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or("");
            let _ = writeln!(out, "\n>>> {prompt}");
        }
        EventKind::TextDelta => {
            if let Some(text) = ev.payload.get("text").and_then(Value::as_str) {
                let _ = write!(out, "{text}");
            }
        }
        EventKind::ToolCall => {
            let name = ev
                .payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let _ = writeln!(out, "\n[tool] {name}");
        }
        EventKind::ToolResult => {
            let name = ev
                .payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let _ = writeln!(out, "[tool-result] {name}");
        }
        EventKind::TurnCompleted => {
            let _ = writeln!(out, "\n[done]");
        }
        EventKind::TurnFailed => {
            let rc = ev
                .payload
                .get("exit_code")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            let _ = writeln!(out, "\n[failed: exit {rc}]");
        }
        EventKind::ApprovalRequested => {
            let aid = ev
                .payload
                .get("approval_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let summary = ev
                .payload
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("");
            let _ = writeln!(
                out,
                "\n[approval required: {aid}] {summary}\n  run locally: zed-thread approval allow {aid}"
            );
        }
        EventKind::ApprovalResolved => {
            let aid = ev
                .payload
                .get("approval_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let status = ev
                .payload
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("");
            let _ = writeln!(out, "\n[approval {aid}: {status}]");
        }
        EventKind::SessionStateChanged => {}
    }
    let _ = out.flush();
}

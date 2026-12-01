use crate::core::model::{BrokerError, EventKind, Result, SessionEvent};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::io::{self, Write};

/// Stream live progress for a broker session inside a terminal or Zed Terminal Thread.
/// - For JSON CLI sessions: formats text deltas, tool calls, and turn boundaries; `Ctrl-C` interrupts the active turn.
/// - For PTY sessions: replays and streams raw bytes; exits cleanly with status 0 when the session is deleted.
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

    // Set terminal title so Zed Terminal Thread displays the session ID cleanly.
    let _ = write!(io::stdout(), "\x1b]0;[{session_id}]\x07");
    let _ = io::stdout().flush();

    let url = format!("{base_url}/sessions/{session_id}/attach?from_seq={from_seq}");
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

    let mut stream = resp.bytes_stream();
    let mut line_buf = String::new();
    let mut current_event_type = String::new();

    let base_url_int = base_url.to_string();
    let token_int = token.to_string();
    let sid_int = session_id.to_string();

    loop {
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
                                return Ok(());
                            }
                        }
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                // Map Ctrl-C to `turn_interrupt` cleanly.
                let _ = client
                    .post(format!("{base_url_int}/api/tool/turn_interrupt"))
                    .bearer_auth(&token_int)
                    .json(&json!({ "arguments": { "session_id": sid_int } }))
                    .send()
                    .await;
                eprintln!("\n[zed-threads] interrupted active turn on {sid_int}; press Ctrl-C again or detach.");
                break;
            }
        }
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

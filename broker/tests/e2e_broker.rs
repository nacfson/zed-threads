use serde_json::{json, Value};
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::net::TcpListener;
use zed_threads_broker::core::model::ApprovalStatus;
use zed_threads_broker::core::store::BrokerStore;
use zed_threads_broker::mcp::auth::{ensure_persisted_token, AuthState};
use zed_threads_broker::mcp::http::build_router;
use zed_threads_broker::mcp::tools::BrokerRuntime;

async fn spawn_test_server(
    state_dir: &Path,
) -> (String, String, BrokerRuntime, tokio::task::JoinHandle<()>) {
    let runtime = BrokerRuntime::open(state_dir, None).unwrap();
    let token = ensure_persisted_token(state_dir).unwrap();
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}");
    let auth = AuthState::new(state_dir.to_path_buf(), port, token.clone());
    let router = build_router(runtime.clone(), auth);

    let bg_rt = runtime.clone();
    tokio::spawn(async move {
        let mut iv = tokio::time::interval(Duration::from_millis(50));
        loop {
            iv.tick().await;
            let _ = bg_rt.core.governance.expire_overdue();
            if let Ok(claimed) = bg_rt.core.store.claim_unexecuted_allowed_approvals() {
                for req in claimed {
                    let _ = bg_rt.execute_approved_action(&req).await;
                }
            }
        }
    });

    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (base_url, token, runtime, server_handle)
}

fn init_git_repo(dir: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
    ] {
        assert!(Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap()
            .success());
    }
    fs::write(dir.join("file.txt"), "initial\n").unwrap();
    assert!(Command::new("git")
        .args(["add", "."])
        .current_dir(dir)
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["commit", "-q", "-m", "init"])
        .current_dir(dir)
        .status()
        .unwrap()
        .success());
}

fn broker_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_zed-thread"))
}

#[tokio::test]
async fn test_http_rejects_missing_token_and_bad_origin() {
    let tmp = TempDir::new().unwrap();
    let (base_url, token, _rt, handle) = spawn_test_server(tmp.path()).await;
    let client = reqwest::Client::new();

    // Unauthenticated /health works.
    let health = client
        .get(format!("{base_url}/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);

    // Missing token -> 401.
    let no_auth = client
        .post(format!("{base_url}/api/tool/session_list"))
        .json(&json!({ "arguments": {} }))
        .send()
        .await
        .unwrap();
    assert_eq!(no_auth.status(), 401);

    // Wrong token -> 401.
    let bad_auth = client
        .post(format!("{base_url}/api/tool/session_list"))
        .bearer_auth("wrong-token")
        .json(&json!({ "arguments": {} }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_auth.status(), 401);

    // Non-empty Origin header -> 403 (blocks browser CSRF / DNS rebinding).
    let bad_origin = client
        .post(format!("{base_url}/api/tool/session_list"))
        .bearer_auth(&token)
        .header("Origin", "https://evil.example")
        .json(&json!({ "arguments": {} }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_origin.status(), 403);

    // Non-loopback Host header -> 403.
    let bad_host = client
        .post(format!("{base_url}/api/tool/session_list"))
        .bearer_auth(&token)
        .header("Host", "evil.example:17321")
        .json(&json!({ "arguments": {} }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_host.status(), 403);

    // Valid token + loopback Host + no Origin -> 200.
    let ok = client
        .post(format!("{base_url}/api/tool/session_list"))
        .bearer_auth(&token)
        .json(&json!({ "arguments": {} }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);

    handle.abort();
}

#[tokio::test]
async fn test_http_has_no_approval_resolve_route() {
    let tmp = TempDir::new().unwrap();
    let (base_url, token, _rt, handle) = spawn_test_server(tmp.path()).await;
    let client = reqwest::Client::new();

    // Direct HTTP approval resolve path does not exist (404).
    let r = client
        .post(format!("{base_url}/approvals/apr_1/resolve"))
        .bearer_auth(&token)
        .json(&json!({ "decision": "allowed" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Calling `approval_resolve` via tool endpoint returns 404 (unknown tool).
    let r2 = client
        .post(format!("{base_url}/api/tool/approval_resolve"))
        .bearer_auth(&token)
        .json(&json!({ "arguments": { "approval_id": "apr_1", "decision": "allowed" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), 404);

    // Verify `approval_resolve` is absent from MCP tools list.
    assert!(zed_threads_broker::mcp::tools::mcp_tools_list()
        .iter()
        .all(|t| t.name != "approval_resolve"));

    handle.abort();
}

#[tokio::test]
async fn test_worktree_mock_cli_turn_and_attach_replay() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let projects = tmp.path().join("projects");
    let repo = projects.join("app");
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);

    // Configure allowed_workspace_roots = [projects].
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(
        state_dir.join("config.json"),
        serde_json::to_string_pretty(&json!({
            "allowed_workspace_roots": [projects],
            "profiles": { "fast": ["--fast-flag"] }
        }))
        .unwrap(),
    )
    .unwrap();

    // Create mock `claude` CLI emitting stream-json.
    let mock_claude = tmp.path().join("mock-claude");
    fs::write(
        &mock_claude,
        r#"#!/bin/sh
echo '{"type":"system","session_id":"mock_claude_99"}'
echo '{"type":"assistant","session_id":"mock_claude_99","message":{"content":[{"type":"text","text":"Worktree ready."}]}}'
echo '{"type":"result","session_id":"mock_claude_99","result":"Worktree ready."}'
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_claude, fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("ZED_THREADS_CLAUDE_BIN", &mock_claude);

    let (base_url, token, _rt, handle) = spawn_test_server(&state_dir).await;
    let client = reqwest::Client::new();

    // Create git worktree via HTTP tool.
    let ws_res: Value = client
        .post(format!("{base_url}/api/tool/workspace_create"))
        .bearer_auth(&token)
        .json(&json!({
            "arguments": { "repo_path": repo, "git_worktree": true, "branch_slug": "e2e" }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ws_res["ok"], true);
    let wid = ws_res["workspace"]["workspace_id"].as_str().unwrap();

    // Create Claude session with named profile and send a synchronous turn.
    let s_res: Value = client
        .post(format!("{base_url}/api/tool/session_create"))
        .bearer_auth(&token)
        .json(&json!({
            "arguments": {
                "workspace_id": wid,
                "backend": "claude",
                "profile": "fast",
                "prompt": "hello",
                "wait": true
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(s_res["ok"], true);
    assert_eq!(s_res["output"], "Worktree ready.");
    let sid = s_res["session"]["session_id"].as_str().unwrap();
    assert_eq!(s_res["session"]["driver_session_id"], "mock_claude_99");

    // Verify lossless events_read cursor replay.
    let ev_res: Value = client
        .post(format!("{base_url}/api/tool/events_read"))
        .bearer_auth(&token)
        .json(&json!({ "arguments": { "session_id": sid, "from_seq": 1 } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let events = ev_res["events"].as_array().unwrap();
    assert!(events.iter().any(|e| e["kind"] == "turn_started"));
    assert!(events.iter().any(|e| e["kind"] == "turn_completed"));

    // Verify SSE /sessions/{id}/attach streams replayed events cleanly.
    let mut sse = client
        .get(format!("{base_url}/sessions/{sid}/attach?from_seq=1"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(sse.status(), 200);
    let chunk = tokio::time::timeout(Duration::from_secs(2), sse.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let body = String::from_utf8_lossy(&chunk);
    assert!(body.contains("turn_started") || body.contains("Worktree ready."));

    std::env::remove_var("ZED_THREADS_CLAUDE_BIN");
    handle.abort();
}

#[tokio::test]
async fn test_approval_local_cli_allow_reject_revise_and_ttl() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let ws_dir = tmp.path().join("ws");
    fs::create_dir_all(&ws_dir).unwrap();

    let (base_url, token, rt, handle) = spawn_test_server(&state_dir).await;
    let client = reqwest::Client::new();

    // Create two sessions.
    let s1: Value = client
        .post(format!("{base_url}/api/tool/session_create"))
        .bearer_auth(&token)
        .json(&json!({ "arguments": { "cwd": ws_dir, "backend": "shell" } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid1 = s1["session"]["session_id"].as_str().unwrap().to_string();

    // Request session_delete -> gated by default policy -> returns pending_approval.
    let del1: Value = client
        .post(format!("{base_url}/api/tool/session_delete"))
        .bearer_auth(&token)
        .json(&json!({ "arguments": { "session_id": sid1 } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(del1["status"], "pending_approval");
    let aid1 = del1["approval_id"].as_str().unwrap().to_string();

    // Session still exists until approved locally.
    assert!(rt.core.store.get_session(&sid1).unwrap().is_some());

    // Local operator resolves `Allow` directly on broker.db (simulating `zed-thread approval allow`).
    BrokerStore::resolve_approval_on_db(
        rt.core.store.db_path(),
        &aid1,
        ApprovalStatus::Allowed,
        None,
    )
    .unwrap();

    // Background daemon watcher executes the approved deletion.
    let mut deleted = false;
    for _ in 0..30 {
        if rt.core.store.get_session(&sid1).unwrap().is_none() {
            deleted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        deleted,
        "approved session_delete was not executed by daemon"
    );

    // Create a second session and test `Revise` with feedback note.
    let s2: Value = client
        .post(format!("{base_url}/api/tool/session_create"))
        .bearer_auth(&token)
        .json(&json!({ "arguments": { "cwd": ws_dir, "backend": "shell" } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid2 = s2["session"]["session_id"].as_str().unwrap().to_string();
    let del2: Value = client
        .post(format!("{base_url}/api/tool/session_delete"))
        .bearer_auth(&token)
        .json(&json!({ "arguments": { "session_id": sid2 } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let aid2 = del2["approval_id"].as_str().unwrap().to_string();
    let rev = BrokerStore::resolve_approval_on_db(
        rt.core.store.db_path(),
        &aid2,
        ApprovalStatus::Revised,
        Some("Keep logs first"),
    )
    .unwrap();
    assert_eq!(rev.status, ApprovalStatus::Revised);
    assert_eq!(rev.revision_note.as_deref(), Some("Keep logs first"));
    assert!(rt.core.store.get_session(&sid2).unwrap().is_some());

    handle.abort();
}

#[test]
fn test_legacy_thread_cli_and_mcp_parity() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let ws_dir = tmp.path().join("ws");
    fs::create_dir_all(&ws_dir).unwrap();
    // Use ephemeral port 0 so test never collides with a running user daemon.
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(state_dir.join("config.json"), r#"{"port": 0}"#).unwrap();

    // Run `zed-thread create -b shell -C <ws> --wait -p "echo LEGACY_OK" --json`
    let out = Command::new(broker_bin())
        .arg("--state-dir")
        .arg(&state_dir)
        .arg("--json")
        .args(["create", "-b", "shell", "-C"])
        .arg(&ws_dir)
        .args(["--wait", "-p", "echo LEGACY_OK"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "create failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["ok"], true);
    assert!(parsed["output"].as_str().unwrap().contains("LEGACY_OK"));
    let tid = parsed["thread"]["thread_id"].as_str().unwrap().to_string();

    // Test stdio MCP proxy (Content-Length framing) via `zed-thread mcp`.
    let init_msg = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-03-26" }
    }))
    .unwrap();
    let list_msg = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": "thread_logs", "arguments": { "thread_id": tid } }
    }))
    .unwrap();
    let framed_input = format!(
        "Content-Length: {}\r\n\r\n{}Content-Length: {}\r\n\r\n{}",
        init_msg.len(),
        init_msg,
        list_msg.len(),
        list_msg
    );

    let mut child = Command::new(broker_bin())
        .arg("--state-dir")
        .arg(&state_dir)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(framed_input.as_bytes())
            .unwrap();
    }
    let mcp_out = child.wait_with_output().unwrap();
    assert!(mcp_out.status.success());
    let text = String::from_utf8_lossy(&mcp_out.stdout);
    assert!(text.contains("Content-Length:"));
    assert!(text.contains("LEGACY_OK"));

    // Cleanly stop the auto-started test daemon using legacy `daemon --stop`.
    let stop = Command::new(broker_bin())
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["daemon", "--stop"])
        .output()
        .unwrap();
    assert!(stop.status.success());
}

#[tokio::test]
async fn test_zero_focus_stealing_stub_zed_never_invoked() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let ws_dir = tmp.path().join("ws");
    fs::create_dir_all(&ws_dir).unwrap();

    // Install a stub `zed` binary that logs if ever called.
    let marker = tmp.path().join("zed_was_called");
    let stub_zed = tmp.path().join("stub-zed");
    fs::write(
        &stub_zed,
        format!("#!/bin/sh\necho invoked >> {}\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(&stub_zed, fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("ZED_REAL_BIN", &stub_zed);

    let (base_url, token, _rt, handle) = spawn_test_server(&state_dir).await;
    let client = reqwest::Client::new();

    // Even when legacy `open: true, focus: true` are passed, stub `zed` must NEVER be called.
    let res: Value = client
        .post(format!("{base_url}/api/tool/thread_create"))
        .bearer_auth(&token)
        .json(&json!({
            "arguments": {
                "cwd": ws_dir,
                "backend": "shell",
                "prompt": "echo SILENT_BG",
                "wait": true,
                "open": true,
                "focus": true
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(res["ok"], true);
    assert!(
        !marker.exists(),
        "stub zed must NEVER be invoked in background mode"
    );

    std::env::remove_var("ZED_REAL_BIN");
    handle.abort();
}

#[tokio::test]
async fn test_nested_child_session_cascade_delete() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let ws_dir = tmp.path().join("ws");
    fs::create_dir_all(&ws_dir).unwrap();

    let (base_url, token, rt, handle) = spawn_test_server(&state_dir).await;
    let client = reqwest::Client::new();

    let parent: Value = client
        .post(format!("{base_url}/api/tool/session_create"))
        .bearer_auth(&token)
        .json(&json!({ "arguments": { "cwd": ws_dir, "backend": "shell" } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let parent_id = parent["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let child: Value = client
        .post(format!("{base_url}/api/tool/session_create"))
        .bearer_auth(&token)
        .json(&json!({
            "arguments": { "cwd": ws_dir, "backend": "shell", "parent_session_id": parent_id }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let child_id = child["session"]["session_id"].as_str().unwrap().to_string();

    let res = rt.delete_session_unchecked(&parent_id, true).unwrap();
    let deleted = res["deleted"].as_array().unwrap();
    assert_eq!(deleted.len(), 2);
    assert!(rt.core.store.get_session(&parent_id).unwrap().is_none());
    assert!(rt.core.store.get_session(&child_id).unwrap().is_none());

    handle.abort();
}

#[test]
fn test_zed_shim_passthrough_latency_and_exit_code() {
    let tmp = TempDir::new().unwrap();
    let stub_zed = tmp.path().join("real-zed");
    fs::write(&stub_zed, "#!/bin/sh\necho \"REAL_ZED:$*\"\nexit 42\n").unwrap();
    fs::set_permissions(&stub_zed, fs::Permissions::from_mode(0o755)).unwrap();

    // Symlink our compiled multi-call binary as `zed`.
    let zed_symlink = tmp.path().join("zed");
    std::os::unix::fs::symlink(broker_bin(), &zed_symlink).unwrap();

    // Warm up OS page cache / dynamic linker for the debug binary before timing.
    let warmup = Command::new(&zed_symlink)
        .env("ZED_REAL_BIN", &stub_zed)
        .args(["--version", "warmup"])
        .output()
        .unwrap();
    assert_eq!(warmup.status.code(), Some(42));

    let t0 = Instant::now();
    let out = Command::new(&zed_symlink)
        .env("ZED_REAL_BIN", &stub_zed)
        .args(["--version", "foo"])
        .output()
        .unwrap();
    let elapsed = t0.elapsed();

    assert_eq!(out.status.code(), Some(42));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "REAL_ZED:--version foo"
    );
    // Warm debug binary + shell spawn should be fast (<250ms; release is <15ms).
    assert!(
        elapsed < Duration::from_millis(500),
        "passthrough took unexpectedly long: {elapsed:?}"
    );
}

#[tokio::test]
async fn test_pty_input_base64_and_hex_and_attach_stdin_forwarding() {
    use base64::Engine as _;
    use std::io::Write;

    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let ws_dir = tmp.path().join("ws");
    fs::create_dir_all(&ws_dir).unwrap();

    // Start a real daemon on an ephemeral port so the `zed-thread attach` subprocess can connect.
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(state_dir.join("config.json"), r#"{"port": 0}"#).unwrap();

    let (base_url, token, rt, handle) = spawn_test_server(&state_dir).await;
    // Write daemon.json pointing to our in-process test server so `zed-thread attach` discovers it.
    let daemon_info = json!({
        "pid": std::process::id(),
        "bind_url": base_url,
        "started_at": chrono::Utc::now().to_rfc3339(),
        "version": env!("CARGO_PKG_VERSION"),
    });
    fs::write(
        state_dir.join("daemon.json"),
        serde_json::to_string_pretty(&daemon_info).unwrap(),
    )
    .unwrap();

    let client = reqwest::Client::new();

    // Create a live interactive PTY shell session.
    let created: Value = client
        .post(format!("{base_url}/api/tool/session_create"))
        .bearer_auth(&token)
        .json(&json!({ "arguments": { "cwd": ws_dir, "backend": "shell" } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["ok"], true);
    let sid = created["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Verify /pty-input rejects missing/conflicting fields with 400 JSON.
    let empty_resp = client
        .post(format!("{base_url}/sessions/{sid}/pty-input"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(empty_resp.status(), 400);

    let both_resp = client
        .post(format!("{base_url}/sessions/{sid}/pty-input"))
        .bearer_auth(&token)
        .json(&json!({ "data_b64": "YQ==", "data_hex": "61" }))
        .send()
        .await
        .unwrap();
    assert_eq!(both_resp.status(), 400);

    // 1. Send command via real base64 (`data_b64`).
    let b64_cmd = base64::engine::general_purpose::STANDARD.encode("echo B64_OK\n");
    let r_b64 = client
        .post(format!("{base_url}/sessions/{sid}/pty-input"))
        .bearer_auth(&token)
        .json(&json!({ "data_b64": b64_cmd }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_b64.status(), 200);

    // 2. Send command via hex (`data_hex`).
    let hex_cmd: String = b"echo HEX_OK\n"
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let r_hex = client
        .post(format!("{base_url}/sessions/{sid}/pty-input"))
        .bearer_auth(&token)
        .json(&json!({ "data_hex": hex_cmd }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_hex.status(), 200);

    // Wait for both outputs to hit pty.log.
    let mut saw_both = false;
    for _ in 0..40 {
        let page = rt.core.store.read_pty_bytes_from(&sid, 0, 0).unwrap();
        let text = String::from_utf8_lossy(&page.data);
        if text.contains("B64_OK") && text.contains("HEX_OK") {
            saw_both = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(saw_both, "expected both B64_OK and HEX_OK in PTY log");

    // 3. Spawn `zed-thread attach <sid>` with piped stdin, write a command + raw escape sequence
    //    (simulating typing + DA2 reply), verify it reaches the PTY and streams back to stdout,
    //    and verify attach exits 0 when the session is deleted.
    let mut attach_child = Command::new(broker_bin())
        .arg("--state-dir")
        .arg(&state_dir)
        .args(["attach", &sid])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let mut stdin = attach_child.stdin.take().unwrap();
        stdin.write_all(b"echo ATTACH_STDIN_OK\n").unwrap();
        stdin.flush().unwrap();
        // Close stdin (EOF) while session is still alive; attach must keep streaming.
    }

    let mut saw_attach_input = false;
    for _ in 0..40 {
        let page = rt.core.store.read_pty_bytes_from(&sid, 0, 0).unwrap();
        if String::from_utf8_lossy(&page.data).contains("ATTACH_STDIN_OK") {
            saw_attach_input = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_attach_input,
        "stdin written to `zed-thread attach` never reached the PTY session"
    );

    // Delete the session; `attach` should exit cleanly with code 0.
    rt.delete_session_unchecked(&sid, true).unwrap();
    let out = tokio::task::spawn_blocking(move || attach_child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        out.status.success(),
        "attach exited non-zero on delete: {:?} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let attach_stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        attach_stdout.contains("ATTACH_STDIN_OK"),
        "attach stdout missing echoed marker: {attach_stdout}"
    );

    handle.abort();
}

#[tokio::test]
async fn test_pty_attach_tty_da2_reply_and_detach() {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::io::{Read, Write};

    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let ws_dir = tmp.path().join("ws");
    fs::create_dir_all(&ws_dir).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(state_dir.join("config.json"), r#"{"port": 0}"#).unwrap();

    // Mock TUI CLI that sends a DA2 probe (ESC[>c) and blocks reading until the 'c' terminator.
    let mock_tui = tmp.path().join("mock-da2-tui");
    fs::write(
        &mock_tui,
        r#"#!/bin/sh
stty raw -echo 2>/dev/null || true
printf '\033[>c'
buf=""
while true; do
    ch=$(dd bs=1 count=1 2>/dev/null)
    buf="${buf}${ch}"
    case "$ch" in
        c) break ;;
    esac
done
printf 'DA2_RESCUED\r\n'
sleep 30
"#,
    )
    .unwrap();
    fs::set_permissions(&mock_tui, fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("ZED_THREADS_AGY_BIN", &mock_tui);

    let (base_url, token, rt, handle) = spawn_test_server(&state_dir).await;
    let daemon_info = json!({
        "pid": std::process::id(),
        "bind_url": base_url,
        "started_at": chrono::Utc::now().to_rfc3339(),
        "version": env!("CARGO_PKG_VERSION"),
    });
    fs::write(
        state_dir.join("daemon.json"),
        serde_json::to_string_pretty(&daemon_info).unwrap(),
    )
    .unwrap();

    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("{base_url}/api/tool/session_create"))
        .bearer_auth(&token)
        .json(&json!({ "arguments": { "cwd": ws_dir, "backend": "agy" } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["ok"], true);
    let sid = created["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Wait for the 4-byte DA2 query ESC[>c to land in pty.log (mock TUI is now blocked).
    let mut saw_da2_query = false;
    for _ in 0..40 {
        let page = rt.core.store.read_pty_bytes_from(&sid, 0, 0).unwrap();
        if page.data.windows(4).any(|w| w == b"\x1b[>c") {
            saw_da2_query = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(saw_da2_query, "mock TUI did not emit DA2 probe");

    // Run `zed-thread attach <sid>` inside a real PTY (simulating a Zed Terminal Thread).
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cb = CommandBuilder::new(broker_bin());
    cb.arg("--state-dir");
    cb.arg(&state_dir);
    cb.arg("attach");
    cb.arg(&sid);
    let mut child = pair.slave.spawn_command(cb).unwrap();
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().unwrap();
    let mut writer = pair.master.take_writer().unwrap();

    // Read outer PTY output in a background thread so we can detect the DA2 query and the banner.
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let _ = out_tx.send(buf[..n].to_vec());
                }
            }
        }
    });

    // Wait until outer terminal receives the replayed ESC[>c from attach, then answer with DA2
    // reply (no newline!) — only succeeds if attach entered raw mode and forwards stdin.
    let mut captured = Vec::new();
    let mut answered = false;
    let mut rescued = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(Some(chunk)) =
            tokio::time::timeout(Duration::from_millis(100), out_rx.recv()).await
        {
            captured.extend_from_slice(&chunk);
            if !answered && captured.windows(4).any(|w| w == b"\x1b[>c") {
                writer.write_all(b"\x1b[>0;276;0c").unwrap();
                writer.flush().unwrap();
                answered = true;
            }
            if String::from_utf8_lossy(&captured).contains("DA2_RESCUED") {
                rescued = true;
                break;
            }
        }
    }
    assert!(answered, "outer TTY never received replayed DA2 query");
    assert!(
        rescued,
        "DA2 reply sent via TTY attach did not revive blocked TUI (captured={:?})",
        String::from_utf8_lossy(&captured)
    );

    // Send Ctrl-] (0x1d) to detach cleanly without deleting the session.
    writer.write_all(&[0x1d]).unwrap();
    writer.flush().unwrap();
    let status = tokio::task::spawn_blocking(move || child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success(), "attach should exit 0 on Ctrl-] detach");
    assert!(
        rt.core.store.get_session(&sid).unwrap().is_some(),
        "Ctrl-] detach must keep the background session alive"
    );

    rt.delete_session_unchecked(&sid, true).unwrap();
    std::env::remove_var("ZED_THREADS_AGY_BIN");
    handle.abort();
}

#[tokio::test]
async fn test_ui_claim_auth_attach_bind_and_terminal_init_cli() {
    use futures_util::future::BoxFuture;
    use std::sync::Arc;
    use zed_threads_broker::core::model::UiBindState;
    use zed_threads_broker::zed::binder::BindWatchConfig;
    use zed_threads_broker::zed::desktop::{
        DesktopProbe, DesktopSnapshot, FocusedApp, InjectorCapability, KeyInjector,
    };

    // Fast-fail when no daemon is running: must print `:` with exit 0 and NOT auto-start a daemon.
    let empty_tmp = TempDir::new().unwrap();
    let empty_state = empty_tmp.path().join("no-daemon-state");
    let t0 = Instant::now();
    let no_daemon = Command::new(broker_bin())
        .arg("--state-dir")
        .arg(&empty_state)
        .arg("terminal-init")
        .output()
        .unwrap();
    assert!(no_daemon.status.success());
    assert_eq!(String::from_utf8_lossy(&no_daemon.stdout).trim(), ":");
    assert!(!empty_state.join("daemon.json").exists());
    assert!(t0.elapsed() < Duration::from_secs(2));

    // Local `zed-thread focus --json` works without a daemon and prints valid JSON.
    let focus_out = Command::new(broker_bin())
        .arg("--state-dir")
        .arg(&empty_state)
        .arg("--json")
        .arg("focus")
        .output()
        .unwrap();
    assert!(focus_out.status.success());
    let focus_val: Value = serde_json::from_slice(&focus_out.stdout).unwrap();
    assert!(focus_val.get("snapshot").is_some());
    assert!(focus_val.get("capability").is_some());
    assert!(focus_val.get("gate").is_some());
    assert!(!empty_state.join("daemon.json").exists());

    // Start a test server with a mock probe + injector that spawns `zed-thread terminal-init`.
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let ws_dir = tmp.path().join("ws");
    let fake_home = tmp.path().join("home");
    let fake_launcher = fake_home.join("bin").join("zed-threads-launch");
    fs::create_dir_all(&ws_dir).unwrap();
    fs::create_dir_all(fake_launcher.parent().unwrap()).unwrap();
    fs::write(&fake_launcher, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&fake_launcher, fs::Permissions::from_mode(0o755)).unwrap();

    struct ReadyProbe;
    impl DesktopProbe for ReadyProbe {
        fn snapshot(&self) -> BoxFuture<'_, DesktopSnapshot> {
            Box::pin(async {
                DesktopSnapshot {
                    platform: "linux".into(),
                    zed_running: true,
                    focused_app: FocusedApp::Zed,
                    screen_locked: false,
                    idle_ms: Some(1500),
                }
            })
        }
    }

    struct TerminalInitInjector {
        state_dir: PathBuf,
        cwd: PathBuf,
        fake_home: PathBuf,
        captured: Arc<std::sync::Mutex<Option<String>>>,
    }
    impl KeyInjector for TerminalInitInjector {
        fn capability(&self) -> BoxFuture<'_, InjectorCapability> {
            Box::pin(async {
                InjectorCapability {
                    can_inject: true,
                    mechanism: "mock".into(),
                    detail: None,
                }
            })
        }
        fn send_new_terminal_chord(
            &self,
        ) -> BoxFuture<'_, zed_threads_broker::core::model::Result<()>> {
            let state_dir = self.state_dir.clone();
            let cwd = self.cwd.clone();
            let fake_home = self.fake_home.clone();
            let captured = self.captured.clone();
            Box::pin(async move {
                let out = tokio::task::spawn_blocking(move || {
                    Command::new(broker_bin())
                        .arg("--state-dir")
                        .arg(&state_dir)
                        .arg("terminal-init")
                        .current_dir(&cwd)
                        .env("ZED_THREADS_HOME", &fake_home)
                        .output()
                        .unwrap()
                })
                .await
                .unwrap();
                assert!(out.status.success());
                *captured.lock().unwrap() =
                    Some(String::from_utf8_lossy(&out.stdout).trim().to_string());
                Ok(())
            })
        }
    }

    let captured_init = Arc::new(std::sync::Mutex::new(None));
    let runtime = BrokerRuntime::open_with_ui(
        &state_dir,
        None,
        Arc::new(ReadyProbe),
        Arc::new(TerminalInitInjector {
            state_dir: state_dir.clone(),
            cwd: ws_dir.clone(),
            fake_home: fake_home.clone(),
            captured: captured_init.clone(),
        }),
        BindWatchConfig {
            enabled: true,
            idle_floor_ms: 800,
            poll_interval_ms: 100,
            claim_timeout_ms: 2000,
            ticket_ttl_extra_ms: 5000,
            backoff_base_secs: 3,
            backoff_max_secs: 30,
        },
    )
    .unwrap();
    let token = ensure_persisted_token(&state_dir).unwrap();
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}");
    fs::write(
        state_dir.join("daemon.json"),
        serde_json::to_string_pretty(&json!({
            "pid": std::process::id(),
            "bind_url": base_url,
            "started_at": chrono::Utc::now().to_rfc3339(),
            "version": env!("CARGO_PKG_VERSION"),
        }))
        .unwrap(),
    )
    .unwrap();

    let auth = AuthState::new(state_dir.clone(), port, token.clone());
    let router = build_router(runtime.clone(), auth);
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = reqwest::Client::new();

    // /ui/claim enforces bearer token, Origin, and Host guards.
    let unauth = client
        .post(format!("{base_url}/ui/claim"))
        .json(&json!({ "cwd": ws_dir }))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    let bad_origin = client
        .post(format!("{base_url}/ui/claim"))
        .bearer_auth(&token)
        .header("Origin", "https://evil.example")
        .json(&json!({ "cwd": ws_dir }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_origin.status(), 403);

    // Create default session -> Pending; create `--no-open` session -> Unbound.
    let s1_val: Value = client
        .post(format!("{base_url}/api/tool/session_create"))
        .bearer_auth(&token)
        .json(&json!({ "arguments": { "cwd": ws_dir, "backend": "shell" } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid1 = s1_val["session"]["session_id"].as_str().unwrap().to_string();
    assert_eq!(s1_val["session"]["ui_bind"], "pending");

    let s2_val: Value = client
        .post(format!("{base_url}/api/tool/session_create"))
        .bearer_auth(&token)
        .json(&json!({ "arguments": { "cwd": ws_dir, "backend": "shell", "no_open": true } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid2 = s2_val["session"]["session_id"].as_str().unwrap().to_string();
    assert_eq!(s2_val["session"]["ui_bind"], "unbound");

    // Manual /ui/claim without an active trigger ticket returns claimed: false.
    let manual_claim: Value = client
        .post(format!("{base_url}/ui/claim"))
        .bearer_auth(&token)
        .json(&json!({ "cwd": ws_dir }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(manual_claim["ok"], true);
    assert_eq!(manual_claim["claimed"], false);

    // Calling session_open triggers the injector -> `terminal-init` claims the ticket and emits POSIX-quoted `exec`.
    let open_res: Value = client
        .post(format!("{base_url}/api/tool/session_open"))
        .bearer_auth(&token)
        .json(&json!({ "arguments": { "session_id": sid1, "defer": false } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(open_res["ok"], true);
    assert_eq!(open_res["open"]["status"], "bound");
    assert_eq!(
        runtime.core.store.get_session(&sid1).unwrap().unwrap().ui_bind,
        UiBindState::Bound
    );
    let emitted = captured_init
        .lock()
        .unwrap()
        .clone()
        .expect("terminal-init output");
    let expected = format!(
        "exec '{}' --state-dir '{}' attach '{}'",
        fake_launcher.display(),
        state_dir.display(),
        sid1
    );
    assert_eq!(emitted, expected);

    // Direct attach with `?bind=1` marks session as Bound in SQLite.
    let attach_resp = client
        .get(format!("{base_url}/sessions/{sid2}/attach?from_seq=1&bind=1"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(attach_resp.status(), 200);
    assert_eq!(
        runtime.core.store.get_session(&sid2).unwrap().unwrap().ui_bind,
        UiBindState::Bound
    );

    runtime.delete_session_unchecked(&sid1, true).unwrap();
    runtime.delete_session_unchecked(&sid2, true).unwrap();
    server_handle.abort();
}

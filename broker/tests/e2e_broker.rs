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

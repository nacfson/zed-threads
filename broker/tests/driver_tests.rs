use chrono::Utc;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use tempfile::TempDir;
use zed_threads_broker::core::model::{
    new_session_id, new_turn_id, DriverKind, EventKind, Session, SessionState, Turn, TurnMode,
    TurnStatus, UiBindState,
};
use zed_threads_broker::core::store::BrokerStore;
use zed_threads_broker::core::workspace::WorkspaceManager;
use zed_threads_broker::drivers::json_cli::{
    parse_driver_line, run_json_cli_turn, ActiveCliRegistry, NormalizedLine,
};
use zed_threads_broker::drivers::pty::PtySessionManager;
use zed_threads_broker::drivers::{claude, codex, opencode};

fn make_session(store: &BrokerStore, ws_id: &str, cwd: &Path, driver: DriverKind) -> Session {
    let now = Utc::now();
    let s = Session {
        session_id: new_session_id(),
        workspace_id: ws_id.to_string(),
        cwd: cwd.to_path_buf(),
        parent_session_id: None,
        title: "driver-test".to_string(),
        driver,
        cli_name: None,
        driver_session_id: None,
        profile_name: None,
        state: SessionState::Idle,
        ui_bind: UiBindState::Unbound,
        capabilities: driver.capabilities(),
        pid: None,
        next_event_seq: 1,
        earliest_event_seq: 1,
        next_byte_offset: 0,
        earliest_byte_offset: 0,
        last_exit_code: None,
        created_at: now,
        updated_at: now,
    };
    store.insert_session(&s).unwrap();
    s
}

#[test]
fn test_claude_json_parser_and_resume_id() {
    let fixture = include_str!("fixtures/claude_stream.jsonl");
    let mut session_id = None;
    let mut texts = String::new();
    let mut tool_calls = 0;
    let mut tool_results = 0;

    for line in fixture.lines() {
        for item in parse_driver_line(DriverKind::ClaudeJson, line) {
            match item {
                NormalizedLine::SessionId(id) => session_id = Some(id),
                NormalizedLine::TextDelta(t) => texts.push_str(&t),
                NormalizedLine::ToolCall { .. } => tool_calls += 1,
                NormalizedLine::ToolResult { .. } => tool_results += 1,
                _ => {}
            }
        }
    }

    assert_eq!(session_id.as_deref(), Some("claude_sess_001"));
    assert_eq!(texts, "Checking repo status. Done.");
    assert_eq!(tool_calls, 1);
    assert_eq!(tool_results, 1);

    let argv = claude::build_argv(
        Path::new("/usr/bin/claude"),
        "next step",
        Some("claude_sess_001"),
        &["--model".into(), "sonnet".into()],
    );
    assert_eq!(
        argv,
        vec![
            "/usr/bin/claude",
            "-p",
            "next step",
            "--output-format",
            "stream-json",
            "--verbose",
            "--resume",
            "claude_sess_001",
            "--model",
            "sonnet",
        ]
    );
}

#[test]
fn test_codex_json_parser_and_resume_id() {
    let fixture = include_str!("fixtures/codex_stream.jsonl");
    let mut session_id = None;
    let mut texts = String::new();
    let mut tool_calls = 0;
    let mut tool_results = 0;

    for line in fixture.lines() {
        for item in parse_driver_line(DriverKind::CodexJson, line) {
            match item {
                NormalizedLine::SessionId(id) => session_id = Some(id),
                NormalizedLine::TextDelta(t) => texts.push_str(&t),
                NormalizedLine::ToolCall { .. } => tool_calls += 1,
                NormalizedLine::ToolResult { .. } => tool_results += 1,
                _ => {}
            }
        }
    }

    assert_eq!(session_id.as_deref(), Some("codex_thr_002"));
    assert_eq!(texts, "All 3 tests passed.");
    assert_eq!(tool_calls, 1);
    assert_eq!(tool_results, 1);

    let argv = codex::build_argv(
        Path::new("/usr/bin/codex"),
        "follow up",
        Some("codex_thr_002"),
        &[],
    );
    assert_eq!(
        argv,
        vec![
            "/usr/bin/codex",
            "exec",
            "resume",
            "codex_thr_002",
            "--json",
            "follow up"
        ]
    );
}

#[test]
fn test_opencode_json_parser_and_resume_id() {
    let fixture = include_str!("fixtures/opencode_stream.jsonl");
    let mut session_id = None;
    let mut texts = String::new();
    let mut tool_calls = 0;
    let mut tool_results = 0;

    for line in fixture.lines() {
        for item in parse_driver_line(DriverKind::OpenCodeJson, line) {
            match item {
                NormalizedLine::SessionId(id) => session_id = Some(id),
                NormalizedLine::TextDelta(t) => texts.push_str(&t),
                NormalizedLine::ToolCall { .. } => tool_calls += 1,
                NormalizedLine::ToolResult { .. } => tool_results += 1,
                _ => {}
            }
        }
    }

    assert_eq!(session_id.as_deref(), Some("oc_sess_003"));
    assert_eq!(texts, "Read Cargo.toml successfully.");
    assert_eq!(tool_calls, 1);
    assert_eq!(tool_results, 1);

    let argv = opencode::build_argv(
        Path::new("/usr/bin/opencode"),
        "continue",
        Some("oc_sess_003"),
        &[],
    );
    assert_eq!(
        argv,
        vec![
            "/usr/bin/opencode",
            "run",
            "--format",
            "json",
            "--session",
            "oc_sess_003",
            "continue"
        ]
    );
}

#[test]
fn test_unknown_json_line_degrades_to_text_delta() {
    let items = parse_driver_line(
        DriverKind::ClaudeJson,
        r#"{"type":"brand_new_event","v":1}"#,
    );
    assert_eq!(items.len(), 1);
    assert!(matches!(&items[0], NormalizedLine::TextDelta(s) if s.contains("brand_new_event")));

    let raw_items = parse_driver_line(DriverKind::CodexJson, "plain diagnostic line");
    assert_eq!(
        raw_items,
        vec![NormalizedLine::TextDelta(
            "plain diagnostic line\n".to_string()
        )]
    );
}

#[test]
fn test_pty_shell_io_and_process_group_cleanup() {
    let tmp = TempDir::new().unwrap();
    let ws_dir = tmp.path().join("ws");
    fs::create_dir_all(&ws_dir).unwrap();
    let store = BrokerStore::open(&tmp.path().join("state"), 1024 * 1024).unwrap();
    let mgr = WorkspaceManager::new(store.clone(), vec![]);
    let ws = mgr.register_directory(&ws_dir).unwrap();
    let session = make_session(
        &store,
        &ws.workspace_id,
        &ws.root_path,
        DriverKind::PtyShell,
    );

    let pty = PtySessionManager::default();
    let pid = pty
        .spawn_session(
            store.clone(),
            &session.session_id,
            None,
            &ws.root_path,
            tmp.path(),
            Some("echo PTY_MARKER_42"),
            &[],
        )
        .unwrap();
    assert!(pid.is_some());

    // Poll briefly until PTY output reaches pty.log.
    let mut found = false;
    for _ in 0..40 {
        let page = store
            .read_pty_bytes_from(&session.session_id, 0, 0)
            .unwrap();
        if String::from_utf8_lossy(&page.data).contains("PTY_MARKER_42") {
            found = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(found, "PTY output was not captured into pty.log");

    pty.kill(&session.session_id);
    assert!(!pty.is_alive(&session.session_id));
}

#[tokio::test]
async fn test_interrupt_kills_child_process_group() {
    let tmp = TempDir::new().unwrap();
    let ws_dir = tmp.path().join("ws");
    fs::create_dir_all(&ws_dir).unwrap();

    // Create a mock CLI script that spawns a sleeping grandchild and prints its PID.
    let mock_bin = tmp.path().join("mock-claude");
    let grandchild_pid_file = tmp.path().join("grandchild.pid");
    let script = format!(
        "#!/bin/sh\nsleep 60 &\necho $! > {}\necho '{{\"type\":\"system\",\"session_id\":\"s_int\"}}'\nsleep 60\n",
        grandchild_pid_file.display()
    );
    fs::write(&mock_bin, script).unwrap();
    fs::set_permissions(&mock_bin, fs::Permissions::from_mode(0o755)).unwrap();

    let store = BrokerStore::open(&tmp.path().join("state"), 1024 * 1024).unwrap();
    let mgr = WorkspaceManager::new(store.clone(), vec![]);
    let ws = mgr.register_directory(&ws_dir).unwrap();
    let session = make_session(
        &store,
        &ws.workspace_id,
        &ws.root_path,
        DriverKind::ClaudeJson,
    );

    let turn = Turn {
        turn_id: new_turn_id(),
        session_id: session.session_id.clone(),
        mode: TurnMode::Queue,
        prompt: "hang".to_string(),
        status: TurnStatus::Queued,
        exit_code: None,
        started_at: None,
        finished_at: None,
        created_at: Utc::now(),
    };
    store.insert_turn(&turn).unwrap();

    let active = ActiveCliRegistry::default();
    let store_bg = store.clone();
    let active_bg = active.clone();
    let sid = session.session_id.clone();
    let tid = turn.turn_id.clone();
    let cwd = ws.root_path.clone();
    let bin_dir = tmp.path().to_path_buf();
    let mock_bin_clone = mock_bin.clone();

    let handle = tokio::spawn(async move {
        run_json_cli_turn(
            &store_bg,
            &active_bg,
            &sid,
            &tid,
            DriverKind::ClaudeJson,
            &mock_bin_clone,
            &cwd,
            &bin_dir,
            "hang",
            None,
            &[],
        )
        .await
    });

    // Wait for grandchild PID file to appear.
    let mut gc_pid: Option<i32> = None;
    for _ in 0..40 {
        if let Ok(text) = fs::read_to_string(&grandchild_pid_file) {
            if let Ok(p) = text.trim().parse::<i32>() {
                gc_pid = Some(p);
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let gc_pid = gc_pid.expect("mock CLI did not spawn grandchild");

    // Interrupt process group.
    assert!(active.interrupt(&session.session_id));
    let outcome = handle.await.unwrap().unwrap();
    assert_ne!(outcome.exit_code, 0);

    // Confirm grandchild is also dead (process group kill worked).
    let mut gc_dead = false;
    for _ in 0..20 {
        if nix::sys::signal::kill(nix::unistd::Pid::from_raw(gc_pid), None).is_err() {
            gc_dead = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        gc_dead,
        "grandchild process {gc_pid} survived process-group interrupt"
    );

    let page = store.read_events_from(&session.session_id, 1, 0).unwrap();
    assert!(page.events.iter().any(|e| e.kind == EventKind::TurnFailed));
}

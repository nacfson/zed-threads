use chrono::{Duration, Utc};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;
use zed_threads_broker::core::env::clean_agent_env_from;
use zed_threads_broker::core::governance::GovernanceBroker;
use zed_threads_broker::core::model::{
    new_session_id, ApprovalRequest, ApprovalStatus, BrokerError, DriverKind, EventKind,
    PolicyConfig, Session, SessionState, UiBindState, BROADCAST_CAPACITY,
};
use zed_threads_broker::core::store::{BrokerStore, LosslessEventCursor};
use zed_threads_broker::core::workspace::WorkspaceManager;

fn init_git_repo(dir: &Path) {
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["config", "user.email", "test@example.com"])
        .current_dir(dir)
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["config", "user.name", "Test User"])
        .current_dir(dir)
        .status()
        .unwrap()
        .success());
    fs::write(dir.join("README.md"), "hello\n").unwrap();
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

fn make_session(store: &BrokerStore, ws_id: &str, cwd: &Path) -> Session {
    let now = Utc::now();
    let driver = DriverKind::ClaudeJson;
    let s = Session {
        session_id: new_session_id(),
        workspace_id: ws_id.to_string(),
        cwd: cwd.to_path_buf(),
        parent_session_id: None,
        title: "test".to_string(),
        driver,
        cli_name: Some("claude".to_string()),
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

#[tokio::test]
async fn test_worktree_create_and_dirty_refusal() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let projects = tmp.path().join("projects");
    let repo = projects.join("demo");
    fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);

    let store = BrokerStore::open(&state_dir, 1024 * 1024).unwrap();
    let mgr = WorkspaceManager::new(store.clone(), vec![projects.clone()]);

    let wt = mgr
        .create_git_worktree(&repo, Some("Fix Auth"), None, None)
        .await
        .unwrap();
    assert!(wt.root_path.is_dir());
    assert!(wt
        .git_branch
        .as_deref()
        .unwrap()
        .starts_with("broker/fix-auth-"));

    // Dirty the worktree and verify non-forced remove refuses with Conflict.
    fs::write(wt.root_path.join("dirty.txt"), "uncommitted").unwrap();
    let err = mgr
        .remove_workspace(&wt.workspace_id, false)
        .await
        .unwrap_err();
    assert!(
        matches!(err, BrokerError::Conflict(_)),
        "unexpected error: {err:?}"
    );
    assert!(wt.root_path.exists());

    // Forced remove succeeds and cleans up worktree directory.
    mgr.remove_workspace(&wt.workspace_id, true).await.unwrap();
    assert!(!wt.root_path.exists());
    assert!(store.get_workspace(&wt.workspace_id).unwrap().is_none());
}

#[test]
fn test_allowed_roots_rejects_escape() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let allowed = tmp.path().join("allowed");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&allowed).unwrap();
    fs::create_dir_all(&outside).unwrap();

    let store = BrokerStore::open(&state_dir, 1024 * 1024).unwrap();
    let mgr = WorkspaceManager::new(store, vec![allowed.clone()]);

    // Direct outside path rejected.
    let err = mgr.register_directory(&outside).unwrap_err();
    assert!(matches!(err, BrokerError::PermissionDenied(_)));

    // Symlink inside allowed pointing outside is also rejected after canonicalization.
    #[cfg(unix)]
    {
        let link = allowed.join("escape_link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let err = mgr.register_directory(&link).unwrap_err();
        assert!(matches!(err, BrokerError::PermissionDenied(_)));
    }

    // Valid subdirectory inside allowed succeeds.
    let inside = allowed.join("repo");
    fs::create_dir_all(&inside).unwrap();
    let ws = mgr.register_directory(&inside).unwrap();
    assert_eq!(ws.root_path, fs::canonicalize(&inside).unwrap());
}

#[test]
fn test_approval_first_writer_wins_race() {
    let tmp = TempDir::new().unwrap();
    let store = BrokerStore::open(tmp.path(), 1024 * 1024).unwrap();
    let gov = GovernanceBroker::new(store.clone(), PolicyConfig::default(), None);

    let req = gov
        .create_pending(
            "session.delete",
            None,
            "Delete thr_1".to_string(),
            json!({"session_id": "thr_1"}),
        )
        .unwrap();

    let db_path = store.db_path().to_path_buf();
    let aid1 = req.approval_id.clone();
    let aid2 = req.approval_id.clone();
    let db1 = db_path.clone();
    let db2 = db_path.clone();

    let t1 = std::thread::spawn(move || {
        BrokerStore::resolve_approval_on_db(&db1, &aid1, ApprovalStatus::Allowed, None)
    });
    let t2 = std::thread::spawn(move || {
        BrokerStore::resolve_approval_on_db(&db2, &aid2, ApprovalStatus::Rejected, None)
    });

    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();
    let successes = [r1.is_ok(), r2.is_ok()].into_iter().filter(|&b| b).count();
    let conflicts = [
        matches!(r1, Err(BrokerError::Conflict(_))),
        matches!(r2, Err(BrokerError::Conflict(_))),
    ]
    .into_iter()
    .filter(|&b| b)
    .count();
    assert_eq!(successes, 1, "exactly one concurrent resolver must win");
    assert_eq!(
        conflicts, 1,
        "losing concurrent resolver must receive Conflict"
    );
}

#[test]
fn test_approval_ttl_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let store = BrokerStore::open(tmp.path(), 1024 * 1024).unwrap();
    let gov = GovernanceBroker::new(store.clone(), PolicyConfig::default(), None);

    // Insert an already-expired pending approval directly to test deterministic expiry.
    let now = Utc::now();
    let expired_req = ApprovalRequest {
        approval_id: "apr_expired_test".to_string(),
        session_id: None,
        action: "session.delete".to_string(),
        summary: "Expired delete".to_string(),
        payload_json: "{}".to_string(),
        status: ApprovalStatus::Pending,
        revision_note: None,
        expires_at: now - Duration::seconds(5),
        created_at: now - Duration::seconds(60),
        resolved_at: None,
    };
    store.insert_approval(&expired_req).unwrap();

    let expired = gov.expire_overdue().unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].status, ApprovalStatus::TimedOut);

    // Subsequent local allow attempt must fail with Conflict (fail-closed).
    let err = store
        .resolve_approval_atomic("apr_expired_test", ApprovalStatus::Allowed, None)
        .unwrap_err();
    assert!(matches!(err, BrokerError::Conflict(_)));
}

#[test]
fn test_log_cap_truncation_watermark() {
    let tmp = TempDir::new().unwrap();
    let ws_dir = tmp.path().join("ws");
    fs::create_dir_all(&ws_dir).unwrap();
    // Small 1024-byte cap to trigger rotation quickly.
    let store = BrokerStore::open(&tmp.path().join("state"), 1024).unwrap();
    let mgr = WorkspaceManager::new(store.clone(), vec![]);
    let ws = mgr.register_directory(&ws_dir).unwrap();
    let session = make_session(&store, &ws.workspace_id, &ws.root_path);

    for i in 0..30 {
        store
            .append_event(
                &session.session_id,
                None,
                EventKind::TextDelta,
                json!({"text": format!("line-{i:02}-{}", "x".repeat(60))}),
            )
            .unwrap();
    }

    let page = store.read_events_from(&session.session_id, 1, 0).unwrap();
    assert!(
        page.truncated,
        "requesting seq=1 after cap rotation must report truncated=true"
    );
    assert!(page.earliest_seq > 1);
    assert!(!page.events.is_empty());
    assert_eq!(page.events[0].seq, page.earliest_seq);
}

#[tokio::test]
async fn test_replay_to_live_lagged_recovery() {
    let tmp = TempDir::new().unwrap();
    let ws_dir = tmp.path().join("ws");
    fs::create_dir_all(&ws_dir).unwrap();
    let store = BrokerStore::open(&tmp.path().join("state"), 10 * 1024 * 1024).unwrap();
    let mgr = WorkspaceManager::new(store.clone(), vec![]);
    let ws = mgr.register_directory(&ws_dir).unwrap();
    let session = make_session(&store, &ws.workspace_id, &ws.root_path);

    // Emit initial events before subscribing.
    for i in 1..=5 {
        store
            .append_event(
                &session.session_id,
                None,
                EventKind::TextDelta,
                json!({"i": i}),
            )
            .unwrap();
    }

    let mut cursor = LosslessEventCursor::open(store.clone(), &session.session_id, 1).unwrap();

    // Overflow broadcast channel (> BROADCAST_CAPACITY) to force RecvError::Lagged.
    let total = (BROADCAST_CAPACITY as u64) + 50;
    for i in 6..=total {
        store
            .append_event(
                &session.session_id,
                None,
                EventKind::TextDelta,
                json!({"i": i}),
            )
            .unwrap();
    }

    // Consume all events and verify zero drops and zero duplicates.
    let mut seen = Vec::with_capacity(total as usize);
    for _ in 0..total {
        let ev = cursor.next_event().await.unwrap().unwrap();
        seen.push(ev.seq);
    }
    let expected: Vec<u64> = (1..=total).collect();
    assert_eq!(
        seen, expected,
        "cursor must recover from Lagged without drops or duplicates"
    );
}

#[test]
fn test_env_scrubbing_omits_state_dir() {
    let input = vec![
        ("PATH".to_string(), "/usr/bin:/bin".to_string()),
        ("HOME".to_string(), "/home/tester".to_string()),
        ("ANTIGRAVITY_TOKEN".to_string(), "secret".to_string()),
        ("ANTIGRAVITY_SESSION".to_string(), "abc".to_string()),
        ("CLAUDECODE".to_string(), "1".to_string()),
        ("CLAUDE_CODE_ENTRYPOINT".to_string(), "cli".to_string()),
        ("ZED_TERM".to_string(), "true".to_string()),
        ("ZED_ENVIRONMENT".to_string(), "worktree-shell".to_string()),
        ("ZED_FLATPAK_LIB_PATH".to_string(), "/app/lib".to_string()),
        (
            "ZED_THREADS_STATE_DIR".to_string(),
            "/home/tester/.local/state/zed-threads".to_string(),
        ),
        ("OPENAI_API_KEY".to_string(), "keep-local-auth".to_string()),
    ];

    let env = clean_agent_env_from(input, "thr_abc1234567", Path::new("/opt/broker/bin"));
    assert!(!env.contains_key("ANTIGRAVITY_TOKEN"));
    assert!(!env.contains_key("ANTIGRAVITY_SESSION"));
    assert!(!env.contains_key("CLAUDECODE"));
    assert!(!env.contains_key("CLAUDE_CODE_ENTRYPOINT"));
    assert!(!env.contains_key("ZED_TERM"));
    assert!(!env.contains_key("ZED_ENVIRONMENT"));
    assert!(!env.contains_key("ZED_FLATPAK_LIB_PATH"));
    assert!(
        !env.contains_key("ZED_THREADS_STATE_DIR"),
        "child agents must not receive ZED_THREADS_STATE_DIR"
    );
    assert_eq!(
        env.get("ZED_THREAD_ID").map(String::as_str),
        Some("thr_abc1234567")
    );
    assert_eq!(
        env.get("BROKER_SESSION_ID").map(String::as_str),
        Some("thr_abc1234567")
    );
    assert_eq!(env.get("TERM").map(String::as_str), Some("xterm-256color"));
    assert_eq!(env.get("COLORTERM").map(String::as_str), Some("truecolor"));
    assert_eq!(
        env.get("OPENAI_API_KEY").map(String::as_str),
        Some("keep-local-auth")
    );
    assert!(env.get("PATH").unwrap().starts_with("/opt/broker/bin:"));
}

#[test]
fn test_startup_reconciliation_reaps_orphan_and_emits_events() {
    use std::os::unix::process::CommandExt;
    use zed_threads_broker::core::model::{new_turn_id, Turn, TurnMode, TurnStatus};

    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let ws_dir = tmp.path().join("ws");
    fs::create_dir_all(&ws_dir).unwrap();

    let store = BrokerStore::open(&state_dir, 1024 * 1024).unwrap();
    let mgr = WorkspaceManager::new(store.clone(), vec![]);
    let ws = mgr.register_directory(&ws_dir).unwrap();
    let session = make_session(&store, &ws.workspace_id, &ws.root_path);

    // Spawn a detached child in its own session/process group (simulating an orphaned agent).
    let gc_pid_file = tmp.path().join("orphan_gc.pid");
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(format!(
        "sleep 60 & echo $! > {}; sleep 60",
        gc_pid_file.display()
    ));
    unsafe {
        cmd.pre_exec(|| {
            nix::unistd::setsid().map_err(std::io::Error::other)?;
            Ok(())
        });
    }
    let mut child = cmd.spawn().unwrap();
    let child_pid = child.id();

    // Wait for grandchild PID to be written.
    let mut gc_pid: Option<i32> = None;
    for _ in 0..40 {
        if let Ok(text) = fs::read_to_string(&gc_pid_file) {
            if let Ok(p) = text.trim().parse::<i32>() {
                gc_pid = Some(p);
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let gc_pid = gc_pid.expect("orphan child did not spawn grandchild");

    // Record running session + running turn + turn_started event (simulating crash mid-turn).
    let turn = Turn {
        turn_id: new_turn_id(),
        session_id: session.session_id.clone(),
        mode: TurnMode::Queue,
        prompt: "orphan turn".to_string(),
        status: TurnStatus::Running,
        exit_code: None,
        started_at: Some(Utc::now()),
        finished_at: None,
        created_at: Utc::now(),
    };
    store.insert_turn(&turn).unwrap();
    store
        .update_session_state(
            &session.session_id,
            SessionState::Running,
            Some(child_pid),
            None,
        )
        .unwrap();
    store
        .append_event(
            &session.session_id,
            Some(turn.turn_id.clone()),
            EventKind::TurnStarted,
            json!({ "driver": "claude_json", "pid": child_pid, "prompt": "orphan turn" }),
        )
        .unwrap();

    // Non-reconciling open (e.g. `zed-thread approval list`) must leave running state untouched.
    let ro_store = BrokerStore::open_without_reconcile(&state_dir, 1024 * 1024).unwrap();
    assert_eq!(
        ro_store
            .get_session(&session.session_id)
            .unwrap()
            .unwrap()
            .state,
        SessionState::Running
    );
    drop(ro_store);
    drop(store);

    // Re-opening via BrokerStore::open simulates daemon restart and runs reconciliation.
    let restarted = BrokerStore::open(&state_dir, 1024 * 1024).unwrap();
    let _ = child.wait();

    // Verify grandchild was reaped via process group kill.
    let mut gc_dead = false;
    for _ in 0..20 {
        if nix::sys::signal::kill(nix::unistd::Pid::from_raw(gc_pid), None).is_err() {
            gc_dead = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        gc_dead,
        "orphaned grandchild {gc_pid} survived startup reconciliation"
    );

    // Verify DB state updated.
    let s = restarted.get_session(&session.session_id).unwrap().unwrap();
    assert_eq!(s.state, SessionState::Stopped);
    assert_eq!(s.pid, None);

    let turns = restarted.list_turns(&session.session_id).unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, TurnStatus::Failed);
    assert!(turns[0].finished_at.is_some());

    // Verify reconciliation events were appended for cursor-based clients.
    let page = restarted
        .read_events_from(&session.session_id, 1, 0)
        .unwrap();
    assert!(
        page.events.iter().any(|e| {
            e.kind == EventKind::TurnFailed
                && e.turn_id.as_deref() == Some(turn.turn_id.as_str())
                && e.payload.get("reconciled") == Some(&json!(true))
        }),
        "expected reconciled turn_failed event in {:?}",
        page.events
    );
    assert!(
        page.events.iter().any(|e| {
            e.kind == EventKind::SessionStateChanged
                && e.payload.get("state") == Some(&json!("stopped"))
                && e.payload.get("reconciled") == Some(&json!(true))
        }),
        "expected reconciled session_state_changed event in {:?}",
        page.events
    );
}

#[test]
fn test_sqlite_migration_adds_ui_bind_idempotently() {
    use rusqlite::Connection;
    use zed_threads_broker::core::model::LegacyThreadRecord;

    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).unwrap();
    let db_path = state_dir.join("broker.db");

    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE workspaces (
            workspace_id TEXT PRIMARY KEY,
            root_path TEXT NOT NULL UNIQUE,
            kind TEXT NOT NULL,
            git_repo_root TEXT,
            git_branch TEXT,
            created_at TEXT NOT NULL
        );
        CREATE TABLE sessions (
            session_id TEXT PRIMARY KEY,
            workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
            cwd TEXT NOT NULL,
            parent_session_id TEXT,
            title TEXT NOT NULL,
            driver TEXT NOT NULL,
            cli_name TEXT,
            driver_session_id TEXT,
            profile_name TEXT,
            state TEXT NOT NULL,
            pid INTEGER,
            next_event_seq INTEGER NOT NULL DEFAULT 1,
            earliest_event_seq INTEGER NOT NULL DEFAULT 1,
            next_byte_offset INTEGER NOT NULL DEFAULT 0,
            earliest_byte_offset INTEGER NOT NULL DEFAULT 0,
            last_exit_code INTEGER,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        INSERT INTO workspaces VALUES ('ws_legacy', '/tmp/legacy', 'directory', NULL, NULL, '2026-01-01T00:00:00Z');
        INSERT INTO sessions VALUES (
            'thr_legacy001', 'ws_legacy', '/tmp/legacy', NULL, 'legacy-session',
            'claude_json', 'claude', NULL, NULL, 'idle', NULL, 1, 1, 0, 0, NULL,
            '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
        );",
    )
    .unwrap();
    drop(conn);

    let store = BrokerStore::open(&state_dir, 1024 * 1024).unwrap();
    let migrated = store.get_session("thr_legacy001").unwrap().unwrap();
    assert_eq!(migrated.title, "legacy-session");
    assert_eq!(migrated.ui_bind, UiBindState::Unbound);
    let legacy = LegacyThreadRecord::from(&migrated);
    assert!(!legacy.ui_bound);
    assert!(!legacy.defer_ui);

    let pending = store
        .update_session_ui_bind("thr_legacy001", UiBindState::Pending)
        .unwrap();
    assert_eq!(pending.ui_bind, UiBindState::Pending);
    assert_eq!(pending.ui_bind.badge(), "defer");
    let legacy_pending = LegacyThreadRecord::from(&pending);
    assert!(!legacy_pending.ui_bound);
    assert!(legacy_pending.defer_ui);
    assert_eq!(store.list_pending_ui_sessions().unwrap().len(), 1);

    store
        .update_session_state("thr_legacy001", SessionState::Stopped, None, Some(0))
        .unwrap();
    assert!(
        store.list_pending_ui_sessions().unwrap().is_empty(),
        "stopped sessions must not be returned for background auto-bind"
    );

    let bound = store
        .update_session_ui_bind("thr_legacy001", UiBindState::Bound)
        .unwrap();
    assert_eq!(bound.ui_bind.badge(), "ui");
    let legacy_bound = LegacyThreadRecord::from(&bound);
    assert!(legacy_bound.ui_bound);
    assert!(!legacy_bound.defer_ui);

    drop(store);
    let reopened = BrokerStore::open(&state_dir, 1024 * 1024).unwrap();
    assert_eq!(
        reopened
            .get_session("thr_legacy001")
            .unwrap()
            .unwrap()
            .ui_bind,
        UiBindState::Bound
    );
}

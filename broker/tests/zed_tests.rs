use rusqlite::Connection;
use std::fs;
use tempfile::TempDir;
use zed_threads_broker::core::model::BrokerError;
use zed_threads_broker::zed::config::{
    merge_zed_keymap, merge_zed_settings, remove_from_extensions_index, terminal_init_command_for,
    unmerge_zed_keymap, unmerge_zed_settings, update_extensions_index,
};
use zed_threads_broker::zed::prune::{prune_zed_databases_with_running, PruneOptions};
use zed_threads_broker::zed::sqlite::{
    discover_zed_threads, discover_zed_workspaces, open_readonly_wal_safe,
};

#[test]
fn test_discover_workspaces_and_sidebar_threads_ro() {
    let tmp = TempDir::new().unwrap();
    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();

    let zed_data = tmp.path().join("zed-data");
    let db_dir = zed_data.join("db").join("0-stable");
    fs::create_dir_all(&db_dir).unwrap();
    let db_path = db_dir.join("db.sqlite");

    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE workspaces (workspace_id INTEGER PRIMARY KEY, paths TEXT);
         CREATE TABLE sidebar_threads (thread_id BLOB PRIMARY KEY, session_id TEXT, agent_id TEXT, title TEXT, archived INTEGER DEFAULT 0);
         CREATE TABLE sidebar_terminal_threads (terminal_id TEXT PRIMARY KEY, title TEXT);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO workspaces VALUES (1, ?1)",
        [format!("{}\n{}", repo_a.display(), repo_b.display())],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sidebar_threads VALUES (X'01', 'native-1', 'native', 'Fix login', 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sidebar_threads VALUES (X'02', 'archived-1', 'native', 'Old task', 1)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sidebar_terminal_threads VALUES ('term-1', 'Build shell')",
        [],
    )
    .unwrap();

    // Keep WAL writer connection open while reading concurrently in WAL-safe RO mode.
    let workspaces = discover_zed_workspaces(std::slice::from_ref(&zed_data)).unwrap();
    assert_eq!(workspaces, vec![repo_a, repo_b]);

    let threads = discover_zed_threads(&[zed_data]).unwrap();
    assert_eq!(threads.len(), 2);
    assert!(threads
        .iter()
        .any(|t| t.id == "native-1" && t.title == "Fix login" && t.source == "zed_sidebar"));
    assert!(threads
        .iter()
        .any(|t| t.id == "term-1" && t.title == "Build shell" && t.source == "zed_terminal"));
    drop(conn);
}

#[test]
fn test_sqlite_busy_retry_without_immutable() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("db.sqlite");
    let writer = Connection::open(&db_path).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE workspaces (workspace_id INTEGER PRIMARY KEY, paths TEXT);
             INSERT INTO workspaces VALUES (1, '/tmp');",
        )
        .unwrap();

    // Open a WAL transaction and commit from another thread after a short delay.
    let db_clone = db_path.clone();
    let handle = std::thread::spawn(move || {
        let w = Connection::open(&db_clone).unwrap();
        w.execute_batch("BEGIN IMMEDIATE; UPDATE workspaces SET paths = '/tmp/updated';")
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(80));
        w.execute_batch("COMMIT;").unwrap();
    });

    std::thread::sleep(std::time::Duration::from_millis(20));
    let reader = open_readonly_wal_safe(&db_path).unwrap();
    let paths: String = reader
        .query_row(
            "SELECT paths FROM workspaces WHERE workspace_id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    handle.join().unwrap();
    assert!(paths == "/tmp" || paths == "/tmp/updated");

    // Verify WAL update is visible (would be stale if immutable=1 had been used).
    let after: String = reader
        .query_row(
            "SELECT paths FROM workspaces WHERE workspace_id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(after, "/tmp/updated");
}

#[test]
fn test_prune_refuses_when_zed_running() {
    let tmp = TempDir::new().unwrap();
    let err = prune_zed_databases_with_running(
        PruneOptions {
            zed_data_dirs: Some(vec![tmp.path().to_path_buf()]),
            dry_run: false,
            check_running: true,
            ..Default::default()
        },
        || true,
    )
    .unwrap_err();
    assert!(matches!(err, BrokerError::Conflict(_)));

    // Dry-run is allowed even when Zed is running.
    let report = prune_zed_databases_with_running(
        PruneOptions {
            zed_data_dirs: Some(vec![tmp.path().to_path_buf()]),
            dry_run: true,
            check_running: true,
            ..Default::default()
        },
        || true,
    )
    .unwrap();
    assert!(report.dry_run);
}

#[test]
fn test_prune_dry_run_and_cascade_orphans() {
    let tmp = TempDir::new().unwrap();
    let zed_data = tmp.path().join("zed-data");
    let db_dir = zed_data.join("db").join("0-stable");
    let threads_dir = zed_data.join("threads");
    fs::create_dir_all(&db_dir).unwrap();
    fs::create_dir_all(&threads_dir).unwrap();

    let db_path = db_dir.join("db.sqlite");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE sidebar_threads (thread_id BLOB PRIMARY KEY, session_id TEXT, agent_id TEXT, archived INTEGER DEFAULT 0);
         INSERT INTO sidebar_threads VALUES (X'01', 'keep-s', 'native', 0);
         INSERT INTO sidebar_threads VALUES (X'02', 'arch-s', 'native', 1);
         INSERT INTO sidebar_threads VALUES (X'03', 'legacy-s', 'zed-threads', 0);",
    )
    .unwrap();
    drop(conn);

    let threads_db = threads_dir.join("threads.db");
    let tconn = Connection::open(&threads_db).unwrap();
    tconn
        .execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, parent_id TEXT);
             INSERT INTO threads VALUES ('root-1', NULL);
             INSERT INTO threads VALUES ('child-1', 'root-1');
             INSERT INTO threads VALUES ('orphan-1', 'deleted-parent');",
        )
        .unwrap();
    drop(tconn);

    // Dry-run counts without deleting.
    let dry = prune_zed_databases_with_running(
        PruneOptions {
            zed_data_dirs: Some(vec![zed_data.clone()]),
            dry_run: true,
            check_running: true,
            ..Default::default()
        },
        || false,
    )
    .unwrap();
    assert_eq!(dry.sidebar_threads_deleted, 2);
    assert_eq!(dry.threads_db_deleted, 1);
    assert_eq!(dry.matched_thread_ids, vec!["orphan-1"]);

    // Actual prune deletes archived + legacy sidebar rows and orphaned thread.
    let live = prune_zed_databases_with_running(
        PruneOptions {
            zed_data_dirs: Some(vec![zed_data.clone()]),
            dry_run: false,
            check_running: true,
            ..Default::default()
        },
        || false,
    )
    .unwrap();
    assert_eq!(live.sidebar_threads_deleted, 2);
    assert_eq!(live.threads_db_deleted, 1);

    // Targeting root-1 cascades to child-1.
    let targeted = prune_zed_databases_with_running(
        PruneOptions {
            zed_data_dirs: Some(vec![zed_data]),
            thread_ids: vec!["root-1".to_string()],
            dry_run: false,
            check_running: true,
            ..Default::default()
        },
        || false,
    )
    .unwrap();
    assert_eq!(targeted.threads_db_deleted, 2);
    assert_eq!(targeted.matched_thread_ids, vec!["child-1", "root-1"]);
}

#[test]
fn test_jsonc_merge_and_unmerge_settings_and_index() {
    let tmp = TempDir::new().unwrap();
    let settings_path = tmp.path().join("settings.json");
    let keymap_path = tmp.path().join("keymap.json");
    let index_path = tmp.path().join("extensions").join("index.json");

    fs::write(
        &settings_path,
        r#"{
  // User comment
  "theme": "One Dark",
  "agent": {
    "terminal_init_command": "eval \"$(/old/zed-threads-launch terminal-init)\"",
  },
  "agent_servers": {
    "zed-threads": { "command": "/old/zed-threads-launch" },
  },
}
"#,
    )
    .unwrap();

    fs::write(
        &keymap_path,
        r#"[
  { "bindings": { "ctrl-alt-shift-t": ["agent::NewExternalAgentThread", { "agent": "zed-threads" }] } },
  { "bindings": { "ctrl-k": "workspace::ToggleLeftDock" } },
]
"#,
    )
    .unwrap();

    #[cfg(unix)]
    let (settings_ino_before, keymap_ino_before) = {
        use std::os::unix::fs::MetadataExt;
        (
            fs::metadata(&settings_path).unwrap().ino(),
            fs::metadata(&keymap_path).unwrap().ino(),
        )
    };

    let merged = merge_zed_settings(&settings_path, "/opt/bin/zed-threads-launch", true).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            fs::metadata(&settings_path).unwrap().ino(),
            settings_ino_before,
            "merge_zed_settings must preserve inode so Zed inotify hot-reload stays attached"
        );
    }
    assert!(tmp.path().join("settings.json.bak-zed-threads").exists());
    assert_eq!(merged["theme"], "One Dark");
    assert!(merged.get("agent_servers").is_none());
    assert_eq!(
        merged["agent"]["terminal_init_command"],
        terminal_init_command_for("/opt/bin/zed-threads-launch")
    );
    assert_eq!(
        merged["context_servers"]["zed-threads"]["settings"]["launcher_path"],
        "/opt/bin/zed-threads-launch"
    );

    let merged_km = merge_zed_keymap(&keymap_path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            fs::metadata(&keymap_path).unwrap().ino(),
            keymap_ino_before,
            "merge_zed_keymap must preserve inode so Zed inotify hot-reload stays attached"
        );
    }
    let arr = merged_km.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["bindings"]["ctrl-alt-shift-t"], "agent::NewTerminalThread");
    assert_eq!(arr[1]["bindings"]["ctrl-k"], "workspace::ToggleLeftDock");

    // Merging keymap a second time is idempotent.
    let merged_km_again = merge_zed_keymap(&keymap_path).unwrap();
    assert_eq!(merged_km_again.as_array().unwrap().len(), 2);

    assert!(unmerge_zed_keymap(&keymap_path).unwrap());
    let km: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&keymap_path).unwrap()).unwrap();
    assert_eq!(km.as_array().unwrap().len(), 1);
    assert_eq!(km[0]["bindings"]["ctrl-k"], "workspace::ToggleLeftDock");

    update_extensions_index(&index_path, "0.3.0").unwrap();
    let idx: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&index_path).unwrap()).unwrap();
    assert_eq!(
        idx["extensions"]["zed-threads"]["manifest"]["version"],
        "0.3.0"
    );

    assert!(remove_from_extensions_index(&index_path).unwrap());
    assert!(unmerge_zed_settings(&settings_path).unwrap());
    let after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert!(after.get("context_servers").is_none());
    assert!(after.get("agent").is_none());
    assert_eq!(after["theme"], "One Dark");
}

#[test]
fn test_shell_quote_posix_and_bind_gate_rules() {
    use zed_threads_broker::zed::config::shell_quote_posix;
    use zed_threads_broker::zed::desktop::{
        evaluate_bind_gate, BindGate, DesktopSnapshot, FocusedApp, InjectorCapability, SkipReason,
    };

    assert_eq!(shell_quote_posix("/opt/bin/zed"), "'/opt/bin/zed'");
    assert_eq!(
        shell_quote_posix("/tmp/it's a path"),
        "'/tmp/it'\\''s a path'"
    );

    let ready_snap = DesktopSnapshot {
        platform: "linux".into(),
        zed_running: true,
        focused_app: FocusedApp::Zed,
        screen_locked: false,
        idle_ms: Some(1200),
    };
    let ok_cap = InjectorCapability {
        can_inject: true,
        mechanism: "uinput".into(),
        detail: None,
    };

    assert_eq!(
        evaluate_bind_gate(&ready_snap, &ok_cap, 800, false),
        BindGate::Ready
    );

    let mut not_running = ready_snap.clone();
    not_running.zed_running = false;
    assert_eq!(
        evaluate_bind_gate(&not_running, &ok_cap, 800, false),
        BindGate::Skip(SkipReason::ZedNotRunning)
    );

    let mut other_app = ready_snap.clone();
    other_app.focused_app = FocusedApp::Other("Firefox".into());
    assert_eq!(
        evaluate_bind_gate(&other_app, &ok_cap, 800, false),
        BindGate::Skip(SkipReason::FocusNotZed)
    );

    let mut unknown_app = ready_snap.clone();
    unknown_app.focused_app = FocusedApp::Unknown;
    assert_eq!(
        evaluate_bind_gate(&unknown_app, &ok_cap, 800, false),
        BindGate::Skip(SkipReason::FocusNotZed)
    );

    let mut locked = ready_snap.clone();
    locked.screen_locked = true;
    assert_eq!(
        evaluate_bind_gate(&locked, &ok_cap, 800, false),
        BindGate::Skip(SkipReason::ScreenLocked)
    );

    let mut typing = ready_snap.clone();
    typing.idle_ms = Some(200);
    assert_eq!(
        evaluate_bind_gate(&typing, &ok_cap, 800, false),
        BindGate::Skip(SkipReason::UserActive)
    );
    assert_eq!(
        evaluate_bind_gate(&typing, &ok_cap, 800, true),
        BindGate::Ready
    );

    let no_cap = InjectorCapability {
        can_inject: false,
        mechanism: "none".into(),
        detail: Some("no uinput".into()),
    };
    assert_eq!(
        evaluate_bind_gate(&ready_snap, &no_cap, 800, false),
        BindGate::Skip(SkipReason::CannotInjectKeys)
    );
}

#[tokio::test]
async fn test_ui_binder_deferred_lifecycle_no_hijack_and_backoff() {
    use chrono::Utc;
    use futures_util::future::BoxFuture;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use zed_threads_broker::core::model::{
        new_session_id, DriverKind, Session, SessionState, UiBindState,
    };
    use zed_threads_broker::core::store::BrokerStore;
    use zed_threads_broker::core::workspace::WorkspaceManager;
    use zed_threads_broker::zed::binder::{
        BindAttemptOutcome, BindWatchConfig, OpenOutcome, OpenPolicy, UiBinder,
    };
    use zed_threads_broker::zed::desktop::{
        DesktopProbe, DesktopSnapshot, FocusedApp, InjectorCapability, KeyInjector, SkipReason,
    };

    struct MockProbe(Mutex<DesktopSnapshot>);
    impl DesktopProbe for MockProbe {
        fn snapshot(&self) -> BoxFuture<'_, DesktopSnapshot> {
            let snap = self.0.lock().unwrap().clone();
            Box::pin(async move { snap })
        }
    }

    type ChordHook = Box<dyn Fn() + Send + Sync>;
    struct MockInjector {
        can_inject: bool,
        calls: AtomicUsize,
        on_chord: Mutex<Option<ChordHook>>,
    }
    impl KeyInjector for MockInjector {
        fn capability(&self) -> BoxFuture<'_, InjectorCapability> {
            let can = self.can_inject;
            Box::pin(async move {
                InjectorCapability {
                    can_inject: can,
                    mechanism: "mock".into(),
                    detail: None,
                }
            })
        }
        fn send_new_terminal_chord(&self) -> BoxFuture<'_, zed_threads_broker::core::model::Result<()>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(cb) = self.on_chord.lock().unwrap().as_ref() {
                cb();
            }
            Box::pin(async { Ok(()) })
        }
    }

    let tmp = TempDir::new().unwrap();
    let ws_a = tmp.path().join("repo-a");
    let ws_b = tmp.path().join("repo-b");
    fs::create_dir_all(&ws_a).unwrap();
    fs::create_dir_all(&ws_b).unwrap();

    let store = BrokerStore::open(&tmp.path().join("state"), 1024 * 1024).unwrap();
    let ws_mgr = WorkspaceManager::new(store.clone(), vec![]);
    let rec_a = ws_mgr.register_directory(&ws_a).unwrap();
    let rec_b = ws_mgr.register_directory(&ws_b).unwrap();

    let make_pending = |ws_id: &str, cwd: &PathBuf, title: &str| {
        let now = Utc::now();
        let s = Session {
            session_id: new_session_id(),
            workspace_id: ws_id.to_string(),
            cwd: cwd.clone(),
            parent_session_id: None,
            title: title.to_string(),
            driver: DriverKind::PtyShell,
            cli_name: None,
            driver_session_id: None,
            profile_name: None,
            state: SessionState::Idle,
            ui_bind: UiBindState::Pending,
            capabilities: DriverKind::PtyShell.capabilities(),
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
    };

    let s1 = make_pending(&rec_a.workspace_id, &rec_a.root_path, "first");

    let probe = Arc::new(MockProbe(Mutex::new(DesktopSnapshot {
        platform: "linux".into(),
        zed_running: true,
        focused_app: FocusedApp::Other("Browser".into()),
        screen_locked: false,
        idle_ms: Some(1500),
    })));
    let injector = Arc::new(MockInjector {
        can_inject: true,
        calls: AtomicUsize::new(0),
        on_chord: Mutex::new(None),
    });

    let cfg = BindWatchConfig {
        enabled: true,
        idle_floor_ms: 800,
        poll_interval_ms: 50,
        claim_timeout_ms: 120,
        ticket_ttl_extra_ms: 500,
        backoff_base_secs: 60,
        backoff_max_secs: 60,
    };
    let binder = UiBinder::new(store.clone(), probe.clone(), injector.clone(), cfg);

    // Manual terminal-init with no active ticket must NEVER hijack pending sessions.
    let manual = binder.claim_terminal_init(&ws_a);
    assert!(!manual.claimed);
    assert_eq!(
        store.get_session(&s1.session_id).unwrap().unwrap().ui_bind,
        UiBindState::Pending
    );

    assert_eq!(
        binder.defer_bind_once().await,
        BindAttemptOutcome::Skipped {
            reason: SkipReason::FocusNotZed
        }
    );
    assert_eq!(injector.calls.load(Ordering::SeqCst), 0);

    // Zed focused but user actively typing -> skipped.
    {
        let mut p = probe.0.lock().unwrap();
        p.focused_app = FocusedApp::Zed;
        p.idle_ms = Some(100);
    }
    assert_eq!(
        binder.defer_bind_once().await,
        BindAttemptOutcome::Skipped {
            reason: SkipReason::UserActive
        }
    );

    // Zed focused and idle, but terminal never claims -> timeout enters backoff and cleans ticket.
    probe.0.lock().unwrap().idle_ms = Some(1500);
    assert_eq!(
        binder.defer_bind_once().await,
        BindAttemptOutcome::BackoffWait {
            session_id: s1.session_id.clone(),
            attempts: 1
        }
    );
    assert_eq!(injector.calls.load(Ordering::SeqCst), 1);
    assert!(!binder.claim_terminal_init(&ws_a).claimed);
    assert_eq!(
        binder.defer_bind_once().await,
        BindAttemptOutcome::Skipped {
            reason: SkipReason::AllInBackoff
        }
    );

    // Wire injector to simulate Zed's terminal-init claiming the ticket.
    {
        let b = binder.clone();
        let cwd = ws_a.clone();
        *injector.on_chord.lock().unwrap() = Some(Box::new(move || {
            let outcome = b.claim_terminal_init(&cwd);
            assert!(outcome.claimed);
        }));
    }

    // Explicit FocusSafeNow open resets backoff and bypasses the idle floor while Zed is focused.
    probe.0.lock().unwrap().idle_ms = Some(50);
    let opened = binder
        .open_session(&s1.session_id, OpenPolicy::FocusSafeNow)
        .await
        .unwrap();
    assert_eq!(
        opened,
        OpenOutcome::Bound {
            session_id: s1.session_id.clone()
        }
    );
    assert_eq!(
        store.get_session(&s1.session_id).unwrap().unwrap().ui_bind,
        UiBindState::Bound
    );

    // Bound session stays bound (no re-open loop after Ctrl-] detach).
    probe.0.lock().unwrap().idle_ms = Some(2000);
    assert_eq!(
        binder.defer_bind_once().await,
        BindAttemptOutcome::Skipped {
            reason: SkipReason::NoCandidate
        }
    );

    // Second session bound via mark_bound (simulating GET /sessions/{id}/attach?bind=1).
    let s2 = make_pending(&rec_b.workspace_id, &rec_b.root_path, "second");
    binder.mark_bound(&s2.session_id);
    assert_eq!(
        store.get_session(&s2.session_id).unwrap().unwrap().ui_bind,
        UiBindState::Bound
    );
    assert_eq!(
        binder.defer_bind_once().await,
        BindAttemptOutcome::Skipped {
            reason: SkipReason::NoCandidate
        }
    );
}

#[tokio::test]
async fn test_ui_binder_cross_session_cwd_matching_and_no_backoff_penalty() {
    use chrono::Utc;
    use futures_util::future::BoxFuture;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use zed_threads_broker::core::model::{
        new_session_id, DriverKind, Session, SessionState, UiBindState,
    };
    use zed_threads_broker::core::store::BrokerStore;
    use zed_threads_broker::core::workspace::WorkspaceManager;
    use zed_threads_broker::zed::binder::{BindAttemptOutcome, BindWatchConfig, UiBinder};
    use zed_threads_broker::zed::desktop::{
        DesktopProbe, DesktopSnapshot, FocusedApp, InjectorCapability, KeyInjector,
    };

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

    type Hook = Box<dyn Fn() + Send + Sync>;
    struct HookInjector(Mutex<Option<Hook>>);
    impl KeyInjector for HookInjector {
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
            if let Some(cb) = self.0.lock().unwrap().as_ref() {
                cb();
            }
            Box::pin(async { Ok(()) })
        }
    }

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("repo");
    let nested = root.join("packages").join("app");
    let unrelated = tmp.path().join("other");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir_all(&unrelated).unwrap();

    let store = BrokerStore::open(&tmp.path().join("state"), 1024 * 1024).unwrap();
    let ws_mgr = WorkspaceManager::new(store.clone(), vec![]);
    let ws_root = ws_mgr.register_directory(&root).unwrap();
    let ws_nested = ws_mgr.register_directory(&nested).unwrap();

    let insert_pending = |ws_id: &str, cwd: &PathBuf, title: &str| {
        let now = Utc::now();
        let s = Session {
            session_id: new_session_id(),
            workspace_id: ws_id.to_string(),
            cwd: cwd.clone(),
            parent_session_id: None,
            title: title.to_string(),
            driver: DriverKind::PtyShell,
            cli_name: None,
            driver_session_id: None,
            profile_name: None,
            state: SessionState::Idle,
            ui_bind: UiBindState::Pending,
            capabilities: DriverKind::PtyShell.capabilities(),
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
    };

    let s1 = insert_pending(&ws_root.workspace_id, &ws_root.root_path, "root-session");
    let s2 = insert_pending(&ws_nested.workspace_id, &ws_nested.root_path, "nested-session");

    let injector = Arc::new(HookInjector(Mutex::new(None)));
    let binder = UiBinder::new(
        store.clone(),
        Arc::new(ReadyProbe),
        injector.clone(),
        BindWatchConfig {
            enabled: true,
            idle_floor_ms: 800,
            poll_interval_ms: 50,
            claim_timeout_ms: 500,
            ticket_ttl_extra_ms: 2000,
            backoff_base_secs: 60,
            backoff_max_secs: 60,
        },
    );

    // During S1's trigger, S2 becomes bound via mark_bound (cross-session wakeup).
    // S1 must NOT receive backoff penalty and must bind on the very next defer_bind_once.
    {
        let b = binder.clone();
        let s2_id = s2.session_id.clone();
        *injector.0.lock().unwrap() = Some(Box::new(move || {
            b.mark_bound(&s2_id);
        }));
    }
    let first = binder.defer_bind_once().await;
    assert_eq!(
        first,
        BindAttemptOutcome::Bound {
            session_id: s2.session_id.clone()
        }
    );
    assert_eq!(
        store.get_session(&s1.session_id).unwrap().unwrap().ui_bind,
        UiBindState::Pending
    );

    // Next tick immediately binds S1 via FIFO fallback from an unrelated cwd (no backoff delay).
    {
        let b = binder.clone();
        let cwd = unrelated.clone();
        *injector.0.lock().unwrap() = Some(Box::new(move || {
            let claimed = b.claim_terminal_init(&cwd);
            assert!(claimed.claimed);
        }));
    }
    let second = binder.defer_bind_once().await;
    assert_eq!(
        second,
        BindAttemptOutcome::Bound {
            session_id: s1.session_id.clone()
        }
    );
    assert_eq!(
        store.get_session(&s1.session_id).unwrap().unwrap().ui_bind,
        UiBindState::Bound
    );
}

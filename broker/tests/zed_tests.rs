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

    let merged = merge_zed_settings(&settings_path, "/opt/bin/zed-threads-launch", true).unwrap();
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

use crate::core::model::{DiscoveredThread, Result};
use rusqlite::{Connection, OpenFlags};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Open a Zed SQLite database in strict WAL-safe read-only mode (never uses `immutable=1`).
pub fn open_readonly_wal_safe(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA busy_timeout = 2000;",
    )?;
    Ok(conn)
}

/// Find all per-channel `db/*/db.sqlite` files under a Zed data directory.
pub fn find_channel_dbs(zed_data_dir: &Path) -> Vec<PathBuf> {
    let db_root = zed_data_dir.join("db");
    let Ok(entries) = fs::read_dir(&db_root) else {
        return Vec::new();
    };
    let mut dbs = Vec::new();
    for entry in entries.flatten() {
        let cand = entry.path().join("db.sqlite");
        if cand.is_file() {
            dbs.push(cand);
        }
    }
    dbs.sort();
    dbs
}

/// Passively discover existing workspace directories recorded in Zed's SQLite `workspaces` table.
pub fn discover_zed_workspaces(zed_data_dirs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    for data_dir in zed_data_dirs {
        for db_path in find_channel_dbs(data_dir) {
            let Ok(conn) = open_readonly_wal_safe(&db_path) else {
                continue;
            };
            let has_tbl: bool = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='workspaces'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                > 0;
            if !has_tbl {
                continue;
            }
            let Ok(mut stmt) = conn.prepare("SELECT paths FROM workspaces") else {
                continue;
            };
            let rows = stmt.query_map([], |r| r.get::<_, Option<String>>(0)).ok();
            if let Some(iter) = rows {
                for raw in iter.flatten().flatten() {
                    for line in raw.lines() {
                        let p = line.trim();
                        if p.is_empty() {
                            continue;
                        }
                        let pb = PathBuf::from(p);
                        if pb.is_dir() && seen.insert(pb.clone()) {
                            out.push(pb);
                        }
                    }
                }
            }
        }
    }

    Ok(out)
}

/// Passively discover Zed's left-sidebar native threads and terminal threads read-only.
pub fn discover_zed_threads(zed_data_dirs: &[PathBuf]) -> Result<Vec<DiscoveredThread>> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for data_dir in zed_data_dirs {
        for db_path in find_channel_dbs(data_dir) {
            let Ok(conn) = open_readonly_wal_safe(&db_path) else {
                continue;
            };
            let tables = list_tables(&conn);

            if tables.contains("sidebar_threads") {
                let cols = table_columns(&conn, "sidebar_threads");
                let id_expr = if cols.contains("session_id") && cols.contains("thread_id") {
                    "COALESCE(NULLIF(session_id, ''), hex(thread_id))"
                } else if cols.contains("session_id") {
                    "session_id"
                } else {
                    "hex(thread_id)"
                };
                let title_expr = if cols.contains("title") {
                    "COALESCE(title, '')"
                } else {
                    "''"
                };
                let ws_expr = if cols.contains("worktree_paths") {
                    "worktree_paths"
                } else if cols.contains("paths") {
                    "paths"
                } else {
                    "NULL"
                };
                let where_clause = if cols.contains("archived") {
                    "WHERE COALESCE(archived, 0) = 0"
                } else {
                    ""
                };
                let sql = format!(
                    "SELECT {id_expr}, {title_expr}, {ws_expr} FROM sidebar_threads {where_clause}"
                );
                if let Ok(mut stmt) = conn.prepare(&sql) {
                    if let Ok(iter) = stmt.query_map([], |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    }) {
                        for (id_opt, title_opt, ws_opt) in iter.flatten() {
                            let Some(id) = id_opt.filter(|s| !s.trim().is_empty()) else {
                                continue;
                            };
                            if !seen.insert(format!("sidebar:{id}")) {
                                continue;
                            }
                            let first_ws = ws_opt.and_then(|raw| {
                                raw.lines()
                                    .map(str::trim)
                                    .find(|l| !l.is_empty())
                                    .map(str::to_string)
                            });
                            out.push(DiscoveredThread {
                                id: id.clone(),
                                workspace_path: first_ws,
                                title: title_opt.filter(|t| !t.trim().is_empty()).unwrap_or(id),
                                source: "zed_sidebar".to_string(),
                                updated_at: None,
                            });
                        }
                    }
                }
            }

            if tables.contains("sidebar_terminal_threads") {
                let cols = table_columns(&conn, "sidebar_terminal_threads");
                if cols.contains("terminal_id") {
                    let title_expr = if cols.contains("title") {
                        "COALESCE(title, terminal_id)"
                    } else {
                        "terminal_id"
                    };
                    let sql =
                        format!("SELECT terminal_id, {title_expr} FROM sidebar_terminal_threads");
                    if let Ok(mut stmt) = conn.prepare(&sql) {
                        if let Ok(iter) = stmt.query_map([], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                        }) {
                            for (tid, title_opt) in iter.flatten() {
                                if !seen.insert(format!("terminal:{tid}")) {
                                    continue;
                                }
                                out.push(DiscoveredThread {
                                    id: tid.clone(),
                                    workspace_path: None,
                                    title: title_opt.unwrap_or(tid),
                                    source: "zed_terminal".to_string(),
                                    updated_at: None,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(out)
}

pub fn list_tables(conn: &Connection) -> HashSet<String> {
    let Ok(mut stmt) = conn.prepare("SELECT name FROM sqlite_master WHERE type='table'") else {
        return HashSet::new();
    };
    stmt.query_map([], |r| r.get::<_, String>(0))
        .ok()
        .map(|iter| iter.flatten().collect())
        .unwrap_or_default()
}

pub fn table_columns(conn: &Connection, table: &str) -> HashSet<String> {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return HashSet::new();
    };
    stmt.query_map([], |r| r.get::<_, String>(1))
        .ok()
        .map(|iter| iter.flatten().collect())
        .unwrap_or_default()
}

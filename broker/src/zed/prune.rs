use crate::core::model::{BrokerError, Result};
use crate::zed::sqlite::{find_channel_dbs, list_tables, open_readonly_wal_safe, table_columns};
use crate::zed::{default_zed_data_dirs, is_zed_running, LEGACY_AGENT_NAMES};
use rusqlite::{params_from_iter, Connection};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PruneReport {
    pub dry_run: bool,
    pub zed_data_dirs: Vec<String>,
    pub sidebar_threads_deleted: usize,
    pub sidebar_terminal_threads_deleted: usize,
    pub threads_db_deleted: usize,
    pub matched_thread_ids: Vec<String>,
}

pub struct PruneOptions {
    pub zed_data_dirs: Option<Vec<PathBuf>>,
    pub thread_ids: Vec<String>,
    pub prune_all: bool,
    pub dry_run: bool,
    pub check_running: bool,
}

impl Default for PruneOptions {
    fn default() -> Self {
        Self {
            zed_data_dirs: None,
            thread_ids: Vec::new(),
            prune_all: false,
            dry_run: false,
            check_running: true,
        }
    }
}

pub fn prune_zed_databases(opts: PruneOptions) -> Result<PruneReport> {
    prune_zed_databases_with_running(opts, is_zed_running)
}

pub fn prune_zed_databases_with_running<F>(opts: PruneOptions, check_fn: F) -> Result<PruneReport>
where
    F: Fn() -> bool,
{
    if !opts.dry_run && opts.check_running && check_fn() {
        return Err(BrokerError::Conflict(
            "Zed is currently running; close Zed before pruning its SQLite databases or pass --dry-run"
                .to_string(),
        ));
    }

    let dirs = opts.zed_data_dirs.unwrap_or_else(default_zed_data_dirs);
    let target_ids: Vec<String> = {
        let mut s: Vec<String> = opts
            .thread_ids
            .into_iter()
            .filter(|id| !id.trim().is_empty())
            .collect();
        s.sort();
        s.dedup();
        s
    };

    let mut sidebar_deleted = 0usize;
    let mut terminal_deleted = 0usize;
    let mut threads_deleted = 0usize;
    let mut matched_ids: Vec<String> = Vec::new();

    for data_dir in &dirs {
        for db_path in find_channel_dbs(data_dir) {
            let conn = if opts.dry_run {
                open_readonly_wal_safe(&db_path)?
            } else {
                let c = Connection::open(&db_path)?;
                c.execute_batch("PRAGMA busy_timeout = 2000;")?;
                c
            };

            let tables = list_tables(&conn);

            if tables.contains("sidebar_threads") {
                let cols = table_columns(&conn, "sidebar_threads");
                let (where_clause, args): (String, Vec<String>) = if !target_ids.is_empty() {
                    let ph = placeholders(target_ids.len());
                    let mut a = target_ids.clone();
                    a.extend(target_ids.clone());
                    (
                        format!("session_id IN ({ph}) OR hex(thread_id) IN ({ph})"),
                        a,
                    )
                } else if opts.prune_all {
                    ("1=1".to_string(), Vec::new())
                } else if cols.contains("agent_id") {
                    let ph = placeholders(LEGACY_AGENT_NAMES.len());
                    let a = LEGACY_AGENT_NAMES.iter().map(|s| s.to_string()).collect();
                    if cols.contains("archived") {
                        (format!("archived = 1 OR agent_id IN ({ph})"), a)
                    } else {
                        (format!("agent_id IN ({ph})"), a)
                    }
                } else if cols.contains("archived") {
                    ("archived = 1".to_string(), Vec::new())
                } else {
                    ("0=1".to_string(), Vec::new())
                };

                let count_sql =
                    format!("SELECT COUNT(*) FROM sidebar_threads WHERE {where_clause}");
                let count: i64 =
                    conn.query_row(&count_sql, params_from_iter(args.iter()), |r| r.get(0))?;
                sidebar_deleted += count.max(0) as usize;
                if !opts.dry_run && count > 0 {
                    let del_sql = format!("DELETE FROM sidebar_threads WHERE {where_clause}");
                    conn.execute(&del_sql, params_from_iter(args.iter()))?;
                }
            }

            if tables.contains("sidebar_terminal_threads") {
                let (t_where, t_args): (Option<String>, Vec<String>) = if !target_ids.is_empty() {
                    let ph = placeholders(target_ids.len());
                    (Some(format!("terminal_id IN ({ph})")), target_ids.clone())
                } else if opts.prune_all {
                    (Some("1=1".to_string()), Vec::new())
                } else {
                    (None, Vec::new())
                };
                if let Some(where_clause) = t_where {
                    let count_sql = format!(
                        "SELECT COUNT(*) FROM sidebar_terminal_threads WHERE {where_clause}"
                    );
                    let count: i64 =
                        conn.query_row(&count_sql, params_from_iter(t_args.iter()), |r| r.get(0))?;
                    terminal_deleted += count.max(0) as usize;
                    if !opts.dry_run && count > 0 {
                        let del_sql =
                            format!("DELETE FROM sidebar_terminal_threads WHERE {where_clause}");
                        conn.execute(&del_sql, params_from_iter(t_args.iter()))?;
                    }
                }
            }
        }

        let threads_db = data_dir.join("threads").join("threads.db");
        if threads_db.is_file() {
            let conn = if opts.dry_run {
                open_readonly_wal_safe(&threads_db)?
            } else {
                let c = Connection::open(&threads_db)?;
                c.execute_batch("PRAGMA busy_timeout = 2000;")?;
                c
            };
            let tables = list_tables(&conn);
            if !tables.contains("threads") {
                continue;
            }
            let mut stmt = conn.prepare("SELECT id, parent_id FROM threads")?;
            let rows: Vec<(String, Option<String>)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(stmt);

            let mut all_ids: HashSet<String> = HashSet::new();
            let mut children_by_parent: HashMap<String, Vec<String>> = HashMap::new();
            for (tid, pid) in &rows {
                all_ids.insert(tid.clone());
                if let Some(p) = pid {
                    children_by_parent
                        .entry(p.clone())
                        .or_default()
                        .push(tid.clone());
                }
            }

            let mut to_delete: Vec<String> = if opts.prune_all {
                all_ids.iter().cloned().collect()
            } else if !target_ids.is_empty() {
                let mut queue: VecDeque<String> = target_ids
                    .iter()
                    .filter(|id| all_ids.contains(*id))
                    .cloned()
                    .collect();
                let mut seen: HashSet<String> = queue.iter().cloned().collect();
                while let Some(cur) = queue.pop_front() {
                    if let Some(children) = children_by_parent.get(&cur) {
                        for child in children {
                            if seen.insert(child.clone()) {
                                queue.push_back(child.clone());
                            }
                        }
                    }
                }
                seen.into_iter().collect()
            } else {
                // Orphaned subagent rows whose parent was already deleted.
                rows.iter()
                    .filter_map(|(tid, pid)| {
                        pid.as_ref()
                            .filter(|p| !all_ids.contains(*p))
                            .map(|_| tid.clone())
                    })
                    .collect()
            };
            to_delete.sort();

            threads_deleted += to_delete.len();
            matched_ids.extend(to_delete.clone());

            if !opts.dry_run && !to_delete.is_empty() {
                let ph = placeholders(to_delete.len());
                let del_sql = format!("DELETE FROM threads WHERE id IN ({ph})");
                conn.execute(&del_sql, params_from_iter(to_delete.iter()))?;
            }
        }
    }

    Ok(PruneReport {
        dry_run: opts.dry_run,
        zed_data_dirs: dirs
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        sidebar_threads_deleted: sidebar_deleted,
        sidebar_terminal_threads_deleted: terminal_deleted,
        threads_db_deleted: threads_deleted,
        matched_thread_ids: matched_ids,
    })
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}

use crate::core::env::expand_tilde;
use crate::core::model::{new_workspace_id, BrokerError, Result, Workspace, WorkspaceKind};
use crate::core::store::BrokerStore;
use chrono::Utc;
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct WorkspaceManager {
    store: BrokerStore,
    allowed_roots: Vec<PathBuf>,
    repo_locks: Arc<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>>,
}

impl WorkspaceManager {
    pub fn new(store: BrokerStore, allowed_roots: Vec<PathBuf>) -> Self {
        let canonical_roots = allowed_roots
            .into_iter()
            .map(|p| {
                let expanded = expand_tilde(&p);
                fs::canonicalize(&expanded).unwrap_or(expanded)
            })
            .collect();
        Self {
            store,
            allowed_roots: canonical_roots,
            repo_locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn canonicalize_for_check(path: &Path) -> Result<PathBuf> {
        let expanded = expand_tilde(path);
        if expanded.exists() {
            return Ok(fs::canonicalize(&expanded)?);
        }
        // Walk up to the nearest existing ancestor, canonicalize it, and normalize remaining segments.
        let mut suffix: Vec<std::ffi::OsString> = Vec::new();
        let mut cur = expanded.as_path();
        while !cur.exists() {
            let name = cur.file_name().ok_or_else(|| {
                BrokerError::InvalidArgument(format!("invalid path: {}", path.display()))
            })?;
            suffix.push(name.to_os_string());
            cur = cur.parent().ok_or_else(|| {
                BrokerError::InvalidArgument(format!("invalid path: {}", path.display()))
            })?;
        }
        let mut resolved = fs::canonicalize(cur)?;
        for seg in suffix.into_iter().rev() {
            let seg_path = Path::new(&seg);
            if matches!(seg_path.components().next(), Some(Component::ParentDir)) {
                return Err(BrokerError::PermissionDenied(format!(
                    "path traversal rejected: {}",
                    path.display()
                )));
            }
            resolved.push(seg);
        }
        Ok(resolved)
    }

    pub fn validate_allowed_root(&self, path: &Path) -> Result<PathBuf> {
        let canonical = Self::canonicalize_for_check(path)?;
        if self.allowed_roots.is_empty() {
            return Ok(canonical);
        }
        if self
            .allowed_roots
            .iter()
            .any(|root| canonical.starts_with(root))
        {
            Ok(canonical)
        } else {
            Err(BrokerError::PermissionDenied(format!(
                "path '{}' is outside allowed_workspace_roots",
                canonical.display()
            )))
        }
    }

    fn repo_lock(&self, repo_root: &Path) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.repo_locks.lock().unwrap();
        locks
            .entry(repo_root.to_path_buf())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn register_directory(&self, path: &Path) -> Result<Workspace> {
        let canonical = self.validate_allowed_root(path)?;
        if !canonical.is_dir() {
            return Err(BrokerError::InvalidArgument(format!(
                "workspace path is not an existing directory: {}",
                canonical.display()
            )));
        }
        let ws = Workspace {
            workspace_id: new_workspace_id(),
            root_path: canonical,
            kind: WorkspaceKind::Directory,
            git_repo_root: None,
            git_branch: None,
            created_at: Utc::now(),
        };
        self.store.upsert_workspace(&ws)
    }

    pub async fn create_git_worktree(
        &self,
        repo_path: &Path,
        branch_slug: Option<&str>,
        base_ref: Option<&str>,
        target_dir: Option<&Path>,
    ) -> Result<Workspace> {
        let canonical_repo = self.validate_allowed_root(repo_path)?;
        let git_root = git_top_level(&canonical_repo)?;
        let git_root = self.validate_allowed_root(&git_root)?;

        let lock = self.repo_lock(&git_root);
        let _guard = lock.lock().await;

        let short_id = {
            let u = ulid::Ulid::new().to_string().to_lowercase();
            u[u.len() - 6..].to_string()
        };
        let clean_slug = sanitize_branch_slug(branch_slug.unwrap_or("task"));
        let branch = format!("broker/{clean_slug}-{short_id}");

        let worktree_path = if let Some(explicit) = target_dir {
            self.validate_allowed_root(explicit)?
        } else {
            let repo_name = git_root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("repo");
            let parent = git_root.parent().unwrap_or(&git_root);
            let candidate = parent
                .join(format!(".{repo_name}-worktrees"))
                .join(format!("{clean_slug}-{short_id}"));
            self.validate_allowed_root(&candidate)?
        };

        if let Some(parent) = worktree_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&git_root)
            .arg("worktree")
            .arg("add")
            .arg("-b")
            .arg(&branch)
            .arg(&worktree_path);
        if let Some(base) = base_ref {
            cmd.arg(base);
        }
        let out = cmd.output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(BrokerError::Process(format!(
                "git worktree add failed: {}",
                stderr.trim()
            )));
        }

        let canonical_wt = fs::canonicalize(&worktree_path).unwrap_or(worktree_path);
        let ws = Workspace {
            workspace_id: new_workspace_id(),
            root_path: canonical_wt,
            kind: WorkspaceKind::GitWorktree,
            git_repo_root: Some(git_root),
            git_branch: Some(branch),
            created_at: Utc::now(),
        };
        self.store.upsert_workspace(&ws)
    }

    pub async fn remove_workspace(&self, workspace_id: &str, force: bool) -> Result<Workspace> {
        let ws = self
            .store
            .get_workspace(workspace_id)?
            .ok_or_else(|| BrokerError::NotFound(format!("workspace {workspace_id}")))?;

        if ws.kind == WorkspaceKind::GitWorktree {
            if let Some(ref repo_root) = ws.git_repo_root {
                let lock = self.repo_lock(repo_root);
                let _guard = lock.lock().await;

                if ws.root_path.exists() {
                    if !force && is_git_dirty(&ws.root_path)? {
                        return Err(BrokerError::Conflict(format!(
                            "worktree '{}' has uncommitted changes; pass force=true to remove",
                            ws.root_path.display()
                        )));
                    }
                    let mut cmd = Command::new("git");
                    cmd.arg("-C").arg(repo_root).arg("worktree").arg("remove");
                    if force {
                        cmd.arg("--force");
                    }
                    cmd.arg(&ws.root_path);
                    let out = cmd.output()?;
                    if !out.status.success() {
                        let stderr = String::from_utf8_lossy(&out.stderr);
                        return Err(BrokerError::Process(format!(
                            "git worktree remove failed: {}",
                            stderr.trim()
                        )));
                    }
                } else {
                    let _ = Command::new("git")
                        .arg("-C")
                        .arg(repo_root)
                        .args(["worktree", "prune"])
                        .output();
                }
            }
        }

        self.store.delete_workspace(workspace_id)?;
        Ok(ws)
    }

    pub fn list(&self) -> Result<Vec<Workspace>> {
        self.store.list_workspaces()
    }
}

fn sanitize_branch_slug(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "task".to_string()
    } else {
        trimmed.chars().take(32).collect()
    }
}

fn git_top_level(path: &Path) -> Result<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--show-toplevel"])
        .output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(BrokerError::InvalidArgument(format!(
            "'{}' is not a git repository: {}",
            path.display(),
            stderr.trim()
        )));
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(PathBuf::from(s))
}

fn is_git_dirty(worktree: &Path) -> Result<bool> {
    let out = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["status", "--porcelain"])
        .output()?;
    if !out.status.success() {
        return Ok(false);
    }
    Ok(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

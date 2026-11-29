from __future__ import annotations

import os
import pathlib
import platform
import sqlite3
import subprocess
from dataclasses import dataclass
from typing import Iterable

from .jsonc import LEGACY_AGENT_NAMES


@dataclass
class PruneReport:
    dry_run: bool
    zed_data_dirs: list[str]
    sidebar_threads_deleted: int
    sidebar_terminal_threads_deleted: int
    threads_db_deleted: int
    matched_thread_ids: list[str]

    def to_dict(self) -> dict:
        return {
            "dry_run": self.dry_run,
            "zed_data_dirs": self.zed_data_dirs,
            "sidebar_threads_deleted": self.sidebar_threads_deleted,
            "sidebar_terminal_threads_deleted": self.sidebar_terminal_threads_deleted,
            "threads_db_deleted": self.threads_db_deleted,
            "matched_thread_ids": self.matched_thread_ids,
        }


def is_zed_running() -> bool:
    proc_names = ["zed-editor"] if platform.system() == "Linux" else ["zed", "Zed"]
    for name in proc_names:
        res = subprocess.run(["pgrep", "-x", name], capture_output=True, text=True, check=False)
        if res.returncode == 0 and res.stdout.strip():
            return True
    return False


def default_zed_data_dirs() -> list[pathlib.Path]:
    home = pathlib.Path.home()
    candidates = [
        home / ".local" / "share" / "zed",
        home / ".var" / "app" / "dev.zed.Zed" / "data" / "zed",
        home / "Library" / "Application Support" / "Zed",
    ]
    return [p for p in candidates if p.exists()]


def decompress_zstd_blob(blob: bytes) -> bytes:
    try:
        from compression import zstd  # Python 3.14+ stdlib

        return zstd.decompress(blob)
    except Exception:
        res = subprocess.run(["zstd", "-dc"], input=blob, capture_output=True, check=True)
        return res.stdout


def prune_zed_databases(
    *,
    zed_data_dirs: Iterable[pathlib.Path] | None = None,
    thread_ids: list[str] | None = None,
    prune_all: bool = False,
    dry_run: bool = False,
    check_running: bool = True,
) -> PruneReport:
    if not dry_run and check_running and is_zed_running():
        raise RuntimeError(
            "Zed is currently running; close Zed before pruning its SQLite databases or pass --dry-run"
        )

    dirs = list(zed_data_dirs) if zed_data_dirs is not None else default_zed_data_dirs()
    target_ids = set(thread_ids or [])
    sidebar_deleted = 0
    terminal_deleted = 0
    threads_deleted = 0
    matched_ids: list[str] = []

    for data_dir in dirs:
        for db_path in sorted(data_dir.glob("db/*/db.sqlite")):
            if not db_path.exists():
                continue
            conn = sqlite3.connect(f"file:{db_path}?mode=ro" if dry_run else str(db_path), uri=dry_run)
            try:
                tables = {
                    r[0]
                    for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'").fetchall()
                }
                if "sidebar_threads" in tables:
                    st_cols = {r[1] for r in conn.execute("PRAGMA table_info(sidebar_threads)").fetchall()}
                    if target_ids:
                        placeholders = ",".join("?" for _ in target_ids)
                        params = tuple(target_ids)
                        where = f"session_id IN ({placeholders}) OR hex(thread_id) IN ({placeholders})"
                        args: tuple[str, ...] = params + params
                    elif prune_all:
                        where = "1=1"
                        args = ()
                    elif "agent_id" in st_cols:
                        agent_ph = ",".join("?" for _ in LEGACY_AGENT_NAMES)
                        where = f"archived = 1 OR agent_id IN ({agent_ph})"
                        args = tuple(LEGACY_AGENT_NAMES)
                    else:
                        where = "archived = 1"
                        args = ()

                    count = conn.execute(f"SELECT COUNT(*) FROM sidebar_threads WHERE {where}", args).fetchone()[0]
                    sidebar_deleted += int(count)
                    if not dry_run and count:
                        conn.execute(f"DELETE FROM sidebar_threads WHERE {where}", args)

                if "sidebar_terminal_threads" in tables:
                    if target_ids:
                        placeholders = ",".join("?" for _ in target_ids)
                        t_where = f"terminal_id IN ({placeholders})"
                        t_args: tuple[str, ...] = tuple(target_ids)
                    elif prune_all:
                        t_where = "1=1"
                        t_args = ()
                    else:
                        t_where = ""
                        t_args = ()
                    if t_where:
                        t_count = conn.execute(
                            f"SELECT COUNT(*) FROM sidebar_terminal_threads WHERE {t_where}",
                            t_args,
                        ).fetchone()[0]
                        terminal_deleted += int(t_count)
                        if not dry_run and t_count:
                            conn.execute(f"DELETE FROM sidebar_terminal_threads WHERE {t_where}", t_args)

                if not dry_run:
                    conn.commit()
            finally:
                conn.close()

        threads_db = data_dir / "threads" / "threads.db"
        if threads_db.exists():
            conn = sqlite3.connect(
                f"file:{threads_db}?mode=ro" if dry_run else str(threads_db),
                uri=dry_run,
            )
            try:
                has_table = conn.execute(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='threads'"
                ).fetchone()
                if not has_table:
                    continue
                rows = conn.execute("SELECT id, parent_id FROM threads").fetchall()
                children_by_parent: dict[str | None, list[str]] = {}
                all_ids: set[str] = set()
                for tid, pid in rows:
                    all_ids.add(tid)
                    children_by_parent.setdefault(pid, []).append(tid)

                if prune_all:
                    to_delete = sorted(all_ids)
                elif target_ids:
                    queue = [tid for tid in target_ids if tid in all_ids]
                    seen = set(queue)
                    while queue:
                        cur = queue.pop(0)
                        for child in children_by_parent.get(cur, []):
                            if child not in seen:
                                seen.add(child)
                                queue.append(child)
                    to_delete = sorted(seen)
                else:
                    # Orphaned subagent rows whose parent was already deleted.
                    to_delete = sorted(
                        tid for tid, pid in rows if pid is not None and pid not in all_ids
                    )

                matched_ids.extend(to_delete)
                threads_deleted += len(to_delete)
                if not dry_run and to_delete:
                    placeholders = ",".join("?" for _ in to_delete)
                    conn.execute(f"DELETE FROM threads WHERE id IN ({placeholders})", tuple(to_delete))
                    conn.commit()
            finally:
                conn.close()

    return PruneReport(
        dry_run=dry_run,
        zed_data_dirs=[str(d) for d in dirs],
        sidebar_threads_deleted=sidebar_deleted,
        sidebar_terminal_threads_deleted=terminal_deleted,
        threads_db_deleted=threads_deleted,
        matched_thread_ids=matched_ids,
    )

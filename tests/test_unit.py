from __future__ import annotations

import json
import os
import pathlib
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import unittest

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT))

from zed_threads.cli import find_real_zed_command
from zed_threads.jsonc import (
    configure_zed_selected_agent,
    merge_zed_keymap,
    merge_zed_settings,
    strip_jsonc,
    unmerge_zed_keymap,
    unmerge_zed_settings,
)
from zed_threads.model import ThreadRegistry, ThreadState
from zed_threads.prune import prune_zed_databases


def _compress_zstd(data: bytes) -> bytes:
    try:
        from compression import zstd

        return zstd.compress(data)
    except Exception:
        res = subprocess.run(["zstd", "-c"], input=data, capture_output=True, check=True)
        return res.stdout


class UnitTests(unittest.TestCase):
    def test_registry_persistence_and_cascade(self) -> None:
        with tempfile.TemporaryDirectory(prefix="zt-reg-") as tmp:
            reg = ThreadRegistry(pathlib.Path(tmp))
            parent = reg.create(title="parent", backend="shell", cwd=tmp)
            child = reg.create(title="child", backend="shell", cwd=tmp, parent_thread_id=parent.thread_id)
            grand = reg.create(title="grand", backend="shell", cwd=tmp, parent_thread_id=child.thread_id)

            self.assertEqual(reg.cascade_children(parent.thread_id), [child.thread_id, grand.thread_id])
            reg.update(parent.thread_id, state=ThreadState.RUNNING.value)
            reg.append_log(child.thread_id, "hello\nworld\n")
            self.assertEqual(reg.read_logs(child.thread_id, tail=1), "world\n")

            reloaded = ThreadRegistry(pathlib.Path(tmp))
            self.assertIsNotNone(reloaded.get(grand.thread_id))

            removed = reloaded.remove([parent.thread_id, child.thread_id, grand.thread_id])
            self.assertEqual(len(removed), 3)
            self.assertEqual(reloaded.list(), [])

    def test_jsonc_merge_preserves_existing_settings(self) -> None:
        with tempfile.TemporaryDirectory(prefix="zt-jsonc-") as tmp:
            cfg = pathlib.Path(tmp) / "settings.json"
            cfg.write_text(
                """// user comment
{
  "vim_mode": true,
  "agent_servers": {
    "antigravity": {
      "type": "custom",
      "command": "/home/user/bin/agy-acp",
      "args": [],
    },
    "zed-exec": {
      "type": "custom",
      "command": "/opt/zed-threads/bin/zed-threads-launch",
      "args": ["acp"],
    },
  },
}
""",
                encoding="utf-8",
            )
            parsed = json.loads(strip_jsonc(cfg.read_text(encoding="utf-8")))
            self.assertTrue(parsed["vim_mode"])

            merged = merge_zed_settings(
                cfg,
                "/opt/zed-threads/bin/zed-threads-launch",
            )
            self.assertTrue(merged["vim_mode"])
            self.assertIn("antigravity", merged["agent_servers"])
            self.assertNotIn("zed-exec", merged["agent_servers"])
            self.assertEqual(merged["agent_servers"]["zed-threads"]["args"], ["acp"])
            self.assertEqual(
                merged["context_servers"]["zed-threads"]["settings"]["launcher_path"],
                "/opt/zed-threads/bin/zed-threads-launch",
            )
            self.assertTrue(cfg.with_name("settings.json.bak-zed-threads").exists())

            keymap = pathlib.Path(tmp) / "keymap.json"
            merge_zed_keymap(keymap)
            self.assertEqual(len(json.loads(keymap.read_text(encoding="utf-8"))), 1)
            self.assertTrue(unmerge_zed_keymap(keymap))
            self.assertEqual(json.loads(keymap.read_text(encoding="utf-8")), [])

            self.assertTrue(unmerge_zed_settings(cfg))
            after = json.loads(cfg.read_text(encoding="utf-8"))
            self.assertNotIn("zed-threads", after["agent_servers"])
            self.assertNotIn("context_servers", after)
            self.assertIn("antigravity", after["agent_servers"])

    def test_configure_selected_agent_reads_and_updates_sqlite(self) -> None:
        with tempfile.TemporaryDirectory(prefix="zt-sel-") as tmp:
            data_dir = pathlib.Path(tmp) / "zed"
            (data_dir / "db" / "0-stable").mkdir(parents=True)
            db_path = data_dir / "db" / "0-stable" / "db.sqlite"
            conn = sqlite3.connect(db_path)
            conn.execute("CREATE TABLE kv_store (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
            conn.execute(
                "CREATE TABLE scoped_kv_store (namespace TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (namespace, key))"
            )
            conn.execute(
                "INSERT INTO kv_store VALUES ('agent_panel__last_used_external_agent', '{\"agent\":{\"custom\":{\"name\":\"zed-exec\"}}}')"
            )
            conn.execute(
                "INSERT INTO scoped_kv_store VALUES ('agent_panel', '2', '{\"selected_agent\":{\"custom\":{\"name\":\"zed-exec\"}},\"last_created_entry_kind\":\"Terminal\",\"last_active_thread\":{\"session_id\":\"s1\",\"agent_type\":{\"custom\":{\"name\":\"zed-exec\"}}},\"new_draft_thread_id\":\"d1\"}')"
            )
            conn.commit()
            conn.close()

            aliases = configure_zed_selected_agent(data_dir, zed_running=True)
            self.assertEqual(aliases, ["zed-exec"])

            configure_zed_selected_agent(data_dir, zed_running=False)
            conn = sqlite3.connect(db_path)
            kv_val = json.loads(
                conn.execute(
                    "SELECT value FROM kv_store WHERE key = 'agent_panel__last_used_external_agent'"
                ).fetchone()[0]
            )
            scoped_val = json.loads(
                conn.execute(
                    "SELECT value FROM scoped_kv_store WHERE namespace = 'agent_panel' AND key = '2'"
                ).fetchone()[0]
            )
            conn.close()
            self.assertEqual(kv_val["agent"]["custom"]["name"], "zed-threads")
            self.assertEqual(scoped_val["selected_agent"]["custom"]["name"], "zed-threads")
            self.assertEqual(scoped_val["last_created_entry_kind"], "Thread")
            self.assertIsNone(scoped_val["last_active_thread"])
            self.assertIsNone(scoped_val["new_draft_thread_id"])

    def test_shim_skips_itself_and_resolves_real_zed(self) -> None:
        with tempfile.TemporaryDirectory(prefix="zt-shim-") as tmp:
            fake_bin = pathlib.Path(tmp) / "bin"
            fake_bin.mkdir()
            fake_zed = fake_bin / "zed"
            fake_zed.write_text("#!/bin/sh\necho REAL_ZED \"$@\"\n", encoding="utf-8")
            fake_zed.chmod(0o755)

            env = os.environ.copy()
            env["PATH"] = f"{REPO_ROOT / 'bin'}:{fake_bin}:{env.get('PATH', '')}"
            env.pop("ZED_REAL_BIN", None)
            out = subprocess.run(
                [str(REPO_ROOT / "bin" / "zed"), "--version"],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(out.stdout.strip(), "REAL_ZED --version")

    def test_prune_running_guard_and_offline_cascade(self) -> None:
        with tempfile.TemporaryDirectory(prefix="zt-prune-") as tmp:
            data_dir = pathlib.Path(tmp) / "zed"
            (data_dir / "db" / "0-stable").mkdir(parents=True)
            (data_dir / "threads").mkdir(parents=True)

            db_path = data_dir / "db" / "0-stable" / "db.sqlite"
            conn = sqlite3.connect(db_path)
            conn.execute(
                "CREATE TABLE sidebar_threads (thread_id BLOB PRIMARY KEY, session_id TEXT, archived INTEGER DEFAULT 0)"
            )
            conn.execute("INSERT INTO sidebar_threads VALUES (X'01', 'keep-s', 0)")
            conn.execute("INSERT INTO sidebar_threads VALUES (X'02', 'arch-s', 1)")
            conn.commit()
            conn.close()

            threads_db = data_dir / "threads" / "threads.db"
            tconn = sqlite3.connect(threads_db)
            tconn.execute(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, summary TEXT NOT NULL, updated_at TEXT NOT NULL, data_type TEXT NOT NULL, data BLOB NOT NULL, parent_id TEXT)"
            )
            blob = _compress_zstd(b'{"messages": []}')
            tconn.execute("INSERT INTO threads VALUES ('p1', 'parent', '2026-01-01', 'zstd', ?, NULL)", (blob,))
            tconn.execute("INSERT INTO threads VALUES ('c1', 'child', '2026-01-01', 'zstd', ?, 'p1')", (blob,))
            tconn.execute("INSERT INTO threads VALUES ('k1', 'keep', '2026-01-01', 'zstd', ?, NULL)", (blob,))
            tconn.commit()
            tconn.close()

            # Dry run always works; real write raises when running guard trips.
            dry = prune_zed_databases(zed_data_dirs=[data_dir], thread_ids=["p1"], dry_run=True)
            self.assertEqual(dry.matched_thread_ids, ["c1", "p1"])

            import zed_threads.prune as prune_mod

            orig = prune_mod.is_zed_running
            prune_mod.is_zed_running = lambda: True
            try:
                with self.assertRaises(RuntimeError):
                    prune_zed_databases(zed_data_dirs=[data_dir], thread_ids=["p1"], dry_run=False)
            finally:
                prune_mod.is_zed_running = orig

            res = prune_zed_databases(
                zed_data_dirs=[data_dir],
                thread_ids=["p1", "arch-s"],
                dry_run=False,
                check_running=False,
            )
            self.assertEqual(res.sidebar_threads_deleted, 1)
            self.assertEqual(res.threads_db_deleted, 2)

            conn = sqlite3.connect(db_path)
            self.assertEqual(conn.execute("SELECT session_id FROM sidebar_threads").fetchall(), [("keep-s",)])
            conn.close()

            tconn = sqlite3.connect(threads_db)
            self.assertEqual(tconn.execute("SELECT id FROM threads").fetchall(), [("k1",)])
            tconn.close()


if __name__ == "__main__":
    unittest.main()

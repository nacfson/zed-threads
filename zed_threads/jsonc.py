from __future__ import annotations

import json
import os
import pathlib
import shlex
import sqlite3
from typing import Any

KEYBIND_COMBO = "ctrl-alt-shift-t"
KEYBIND_ACTION = "agent::NewTerminalThread"
LEGACY_KEYBIND_ACTION = ["agent::NewExternalAgentThread", {"agent": "zed-threads"}]
LEGACY_AGENT_NAMES = ("zed-threads", "zed-exec", "acp-probe")


def terminal_init_command_for(launcher_path: str) -> str:
    return f'eval "$({shlex.quote(launcher_path)} terminal-init)"'


def strip_jsonc(text: str) -> str:
    """Remove // comments, /* */ comments, and trailing commas from JSONC text."""
    out: list[str] = []
    i = 0
    n = len(text)
    in_string = False
    escape = False

    while i < n:
        ch = text[i]
        if in_string:
            out.append(ch)
            if escape:
                escape = False
            elif ch == "\\":
                escape = True
            elif ch == '"':
                in_string = False
            i += 1
            continue

        if ch == '"':
            in_string = True
            out.append(ch)
            i += 1
            continue

        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            i += 2
            while i < n and text[i] not in ("\n", "\r"):
                i += 1
            continue

        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            i += 2
            while i + 1 < n and not (text[i] == "*" and text[i + 1] == "/"):
                i += 1
            i += 2
            continue

        out.append(ch)
        i += 1

    no_comments = "".join(out)
    cleaned: list[str] = []
    in_string = False
    escape = False
    m = len(no_comments)
    i = 0
    while i < m:
        ch = no_comments[i]
        if in_string:
            cleaned.append(ch)
            if escape:
                escape = False
            elif ch == "\\":
                escape = True
            elif ch == '"':
                in_string = False
            i += 1
            continue

        if ch == '"':
            in_string = True
            cleaned.append(ch)
            i += 1
            continue

        if ch == ",":
            j = i + 1
            while j < m and no_comments[j] in " \t\r\n":
                j += 1
            if j < m and no_comments[j] in ("}", "]"):
                i += 1
                continue

        cleaned.append(ch)
        i += 1

    return "".join(cleaned)


def load_jsonc(path: pathlib.Path) -> Any:
    if not path.exists():
        return {}
    raw = path.read_text(encoding="utf-8")
    if not raw.strip():
        return {}
    return json.loads(strip_jsonc(raw))


def _strip_legacy_agent_servers(data: dict[str, Any]) -> bool:
    changed = False
    agent_servers = data.get("agent_servers")
    if isinstance(agent_servers, dict):
        for key in list(agent_servers):
            val = agent_servers.get(key)
            if key in LEGACY_AGENT_NAMES or (
                isinstance(val, dict) and str(val.get("command", "")).endswith("zed-threads-launch")
            ):
                agent_servers.pop(key, None)
                changed = True
        if not agent_servers:
            data.pop("agent_servers", None)
    return changed


def merge_zed_settings(
    path: pathlib.Path,
    launcher_path: str,
    *,
    backup: bool = True,
) -> dict[str, Any]:
    raw = load_jsonc(path)
    data: dict[str, Any] = raw if isinstance(raw, dict) else {}
    if backup and path.exists():
        bak = path.with_name(f"{path.name}.bak-zed-threads")
        if not bak.exists():
            bak.write_text(path.read_text(encoding="utf-8"), encoding="utf-8")

    _strip_legacy_agent_servers(data)

    agent = data.setdefault("agent", {})
    if not isinstance(agent, dict):
        agent = {}
        data["agent"] = agent
    agent["terminal_init_command"] = terminal_init_command_for(launcher_path)

    context_servers = data.setdefault("context_servers", {})
    if not isinstance(context_servers, dict):
        context_servers = {}
        data["context_servers"] = context_servers
    context_servers["zed-threads"] = {
        "settings": {
            "launcher_path": launcher_path,
        }
    }

    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    return data


def unmerge_zed_settings(path: pathlib.Path) -> bool:
    if not path.exists():
        return False
    raw = load_jsonc(path)
    if not isinstance(raw, dict):
        return False
    data = raw
    changed = _strip_legacy_agent_servers(data)

    agent = data.get("agent")
    if isinstance(agent, dict) and "zed-threads-launch" in str(agent.get("terminal_init_command", "")):
        agent.pop("terminal_init_command", None)
        if not agent:
            data.pop("agent", None)
        changed = True

    context_servers = data.get("context_servers")
    if isinstance(context_servers, dict) and "zed-threads" in context_servers:
        context_servers.pop("zed-threads", None)
        if not context_servers:
            data.pop("context_servers", None)
        changed = True

    if changed:
        path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    return changed


def merge_zed_keymap(path: pathlib.Path) -> list[dict[str, Any]]:
    raw = load_jsonc(path) if path.exists() else []
    entries: list[dict[str, Any]] = list(raw) if isinstance(raw, list) else []
    changed = False
    already_bound = False
    for item in entries:
        bindings = item.get("bindings") if isinstance(item, dict) else None
        if not isinstance(bindings, dict):
            continue
        if bindings.get(KEYBIND_COMBO) == LEGACY_KEYBIND_ACTION:
            bindings[KEYBIND_COMBO] = KEYBIND_ACTION
            changed = True
            already_bound = True
        elif KEYBIND_ACTION in bindings.values():
            already_bound = True

    if not already_bound:
        entries.append({"bindings": {KEYBIND_COMBO: KEYBIND_ACTION}})
        changed = True

    if changed:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(entries, indent=2) + "\n", encoding="utf-8")
    return entries


def unmerge_zed_keymap(path: pathlib.Path) -> bool:
    if not path.exists():
        return False
    raw = load_jsonc(path)
    if not isinstance(raw, list):
        return False
    changed = False
    new_entries: list[Any] = []
    for item in raw:
        if isinstance(item, dict) and isinstance(item.get("bindings"), dict):
            bindings = dict(item["bindings"])
            if bindings.get(KEYBIND_COMBO) in (KEYBIND_ACTION, LEGACY_KEYBIND_ACTION):
                bindings.pop(KEYBIND_COMBO, None)
                changed = True
                if not bindings and len(item) == 1:
                    continue
                item = dict(item)
                item["bindings"] = bindings
        new_entries.append(item)

    if changed:
        path.write_text(json.dumps(new_entries, indent=2) + "\n", encoding="utf-8")
    return changed


def read_zed_open_workspaces(zed_data_dir: pathlib.Path) -> list[str]:
    dirs: list[str] = []
    seen: set[str] = set()
    for db_path in sorted(zed_data_dir.glob("db/*/db.sqlite")):
        if not db_path.exists():
            continue
        conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
        try:
            has_tbl = conn.execute(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='workspaces'"
            ).fetchone()
            if not has_tbl:
                continue
            for (raw_paths,) in conn.execute("SELECT paths FROM workspaces").fetchall():
                if not raw_paths:
                    continue
                for line in str(raw_paths).splitlines():
                    p = line.strip()
                    if p and os.path.isdir(p) and p not in seen:
                        seen.add(p)
                        dirs.append(p)
        finally:
            conn.close()
    return dirs


def _custom_agent_name(obj: Any) -> str:
    if not isinstance(obj, dict):
        return ""
    custom = obj.get("custom")
    if not isinstance(custom, dict):
        return ""
    return str(custom.get("name") or "").strip()


def configure_zed_terminal_threads(zed_data_dir: pathlib.Path, *, zed_running: bool) -> dict[str, int]:
    """Ensure Zed prefers Terminal Threads and prune stale zed-threads ACP sidebar rows."""
    stale_deleted = 0
    placeholders = ",".join("?" for _ in LEGACY_AGENT_NAMES)

    for db_path in sorted(zed_data_dir.glob("db/*/db.sqlite")):
        if not db_path.exists():
            continue
        conn = sqlite3.connect(f"file:{db_path}?mode=ro" if zed_running else str(db_path), uri=zed_running)
        try:
            tables = {
                r[0]
                for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'").fetchall()
            }
            if "sidebar_threads" in tables:
                st_cols = {r[1] for r in conn.execute("PRAGMA table_info(sidebar_threads)").fetchall()}
                if "agent_id" in st_cols:
                    if zed_running:
                        cnt = conn.execute(
                            f"SELECT COUNT(*) FROM sidebar_threads WHERE agent_id IN ({placeholders})",
                            LEGACY_AGENT_NAMES,
                        ).fetchone()[0]
                        stale_deleted += int(cnt)
                    else:
                        cur = conn.execute(
                            f"DELETE FROM sidebar_threads WHERE agent_id IN ({placeholders})",
                            LEGACY_AGENT_NAMES,
                        )
                        stale_deleted += max(int(cur.rowcount), 0)

            if not zed_running and "scoped_kv_store" in tables:
                cols = [r[1] for r in conn.execute("PRAGMA table_info(scoped_kv_store)").fetchall()]
                ns_col = "namespace" if "namespace" in cols else cols[0]
                key_col = "key" if "key" in cols else cols[1]
                val_col = "value" if "value" in cols else cols[2]
                rows = conn.execute(
                    f"SELECT {key_col}, {val_col} FROM scoped_kv_store WHERE {ns_col} = 'agent_panel'"
                ).fetchall()
                for row_key, raw_val in rows:
                    try:
                        parsed = json.loads(raw_val)
                    except Exception:
                        continue
                    if not isinstance(parsed, dict):
                        continue
                    parsed["last_created_entry_kind"] = "Terminal"
                    if _custom_agent_name(parsed.get("selected_agent")) in LEGACY_AGENT_NAMES:
                        parsed["selected_agent"] = None
                    last_active = parsed.get("last_active_thread")
                    if isinstance(last_active, dict) and _custom_agent_name(last_active.get("agent_type")) in LEGACY_AGENT_NAMES:
                        parsed["last_active_thread"] = None
                        parsed["new_draft_thread_id"] = None
                    conn.execute(
                        f"UPDATE scoped_kv_store SET {val_col} = ? WHERE {ns_col} = 'agent_panel' AND {key_col} = ?",
                        (json.dumps(parsed, separators=(",", ":")), row_key),
                    )

            if not zed_running and "kv_store" in tables:
                conn.execute(
                    "INSERT OR REPLACE INTO kv_store(key, value) VALUES (?, ?)",
                    ("agent_panel__last_created_entry_kind", '{"entry_kind":"Terminal"}'),
                )
                row = conn.execute(
                    "SELECT value FROM kv_store WHERE key = 'agent_panel__last_used_external_agent'"
                ).fetchone()
                if row:
                    try:
                        parsed = json.loads(row[0])
                        if _custom_agent_name((parsed or {}).get("agent")) in LEGACY_AGENT_NAMES:
                            conn.execute("DELETE FROM kv_store WHERE key = 'agent_panel__last_used_external_agent'")
                    except Exception:
                        pass

            if not zed_running:
                conn.commit()
        finally:
            conn.close()

    return {"stale_sidebar_deleted": stale_deleted}

from __future__ import annotations

import json
import pathlib
from typing import Any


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


def load_jsonc(path: pathlib.Path) -> dict[str, Any]:
    if not path.exists():
        return {}
    raw = path.read_text(encoding="utf-8")
    if not raw.strip():
        return {}
    parsed = json.loads(strip_jsonc(raw))
    if not isinstance(parsed, dict):
        raise ValueError(f"Expected JSON object in {path}")
    return parsed


def merge_zed_settings(
    path: pathlib.Path,
    launcher_path: str,
    *,
    backup: bool = True,
) -> dict[str, Any]:
    data = load_jsonc(path)
    if backup and path.exists():
        bak = path.with_name(f"{path.name}.bak-zed-threads")
        if not bak.exists():
            bak.write_text(path.read_text(encoding="utf-8"), encoding="utf-8")

    agent_servers = data.setdefault("agent_servers", {})
    if not isinstance(agent_servers, dict):
        agent_servers = {}
        data["agent_servers"] = agent_servers
    agent_servers["zed-threads"] = {
        "type": "custom",
        "command": launcher_path,
        "args": ["acp"],
    }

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
    tmp = path.with_name(f".{path.name}.tmp")
    tmp.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    tmp.replace(path)
    return data


def unmerge_zed_settings(path: pathlib.Path) -> bool:
    if not path.exists():
        return False
    data = load_jsonc(path)
    changed = False
    for section in ("agent_servers", "context_servers"):
        block = data.get(section)
        if isinstance(block, dict) and "zed-threads" in block:
            block.pop("zed-threads", None)
            if not block:
                data.pop(section, None)
            changed = True
    if changed:
        tmp = path.with_name(f".{path.name}.tmp")
        tmp.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
        tmp.replace(path)
    return changed

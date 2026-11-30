from __future__ import annotations

import json
import os
import pathlib
import sys
from typing import Any

from . import __version__
from .backends import default_backend_name
from .hub import rpc_call
from .model import resolve_state_dir
from .prune import is_zed_running

TOOLS: list[dict[str, Any]] = [
    {
        "name": "thread_create",
        "description": "Create a managed Zed Terminal Thread session and optionally send an initial prompt.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "prompt": {"type": "string", "description": "Initial prompt or shell command."},
                "backend": {
                    "type": "string",
                    "enum": ["shell", "agy", "claude", "codex", "opencode", "acp"],
                    "description": "Backend session type (defaults to agy when installed, else shell).",
                },
                "cwd": {"type": "string", "description": "Working directory for the thread."},
                "title": {"type": "string", "description": "Human-readable title."},
                "wait": {"type": "boolean", "default": False},
                "open": {"type": "boolean", "default": True},
                "focus": {
                    "type": "boolean",
                    "default": False,
                    "description": "Bring Zed to the foreground to open the thread now (default: bind when Zed is next focused).",
                },
            },
        },
    },
    {
        "name": "thread_list",
        "description": "List managed Zed thread sessions.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "cwd": {"type": "string"},
                "state": {"type": "string"},
            },
        },
    },
    {
        "name": "thread_send",
        "description": "Send a prompt or command to an existing managed thread session.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "thread_id": {"type": "string"},
                "prompt": {"type": "string"},
                "wait": {"type": "boolean", "default": True},
            },
            "required": ["thread_id", "prompt"],
        },
    },
    {
        "name": "thread_logs",
        "description": "Read recent stdout/transcript lines from a managed thread.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "thread_id": {"type": "string"},
                "tail_lines": {"type": "integer", "default": 100},
            },
            "required": ["thread_id"],
        },
    },
    {
        "name": "thread_delete",
        "description": "Stop and delete a managed thread (and optionally child threads).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "thread_id": {"type": "string"},
                "cascade": {"type": "boolean", "default": True},
            },
            "required": ["thread_id"],
        },
    },
]


class McpStdioServer:
    """MCP JSON-RPC 2.0 stdio server supporting line-delimited and Content-Length framing."""

    def __init__(self, state_dir: pathlib.Path | None = None) -> None:
        self.state_dir = resolve_state_dir(state_dir)
        self.framing = "line"

    def _read_message(self) -> dict[str, Any] | None:
        stdin = sys.stdin.buffer
        while True:
            line_bytes = stdin.readline()
            if not line_bytes:
                return None
            stripped = line_bytes.strip()
            if not stripped:
                continue
            if stripped.lower().startswith(b"content-length:"):
                self.framing = "lsp"
                length = int(stripped.split(b":", 1)[1].strip())
                while True:
                    hdr = stdin.readline()
                    if not hdr or hdr in (b"\r\n", b"\n"):
                        break
                    if hdr.lower().startswith(b"content-length:"):
                        length = int(hdr.split(b":", 1)[1].strip())
                body = stdin.read(length)
                if not body:
                    return None
                return json.loads(body.decode("utf-8"))
            self.framing = "line"
            return json.loads(stripped.decode("utf-8"))

    def _write_message(self, payload: dict[str, Any]) -> None:
        raw = json.dumps(payload, separators=(",", ":")).encode("utf-8")
        out = sys.stdout.buffer
        if self.framing == "lsp":
            header = f"Content-Length: {len(raw)}\r\n\r\n".encode("ascii")
            out.write(header + raw)
        else:
            out.write(raw + b"\n")
        out.flush()

    def _call_tool(self, name: str, args: dict[str, Any]) -> tuple[dict[str, Any], bool]:
        parent = os.environ.get("ZED_THREAD_ID") or None
        if name == "thread_create":
            open_ui = bool(args.get("open", True)) and os.environ.get("ZED_THREADS_NO_OPEN") != "1" and is_zed_running()
            defer_ui = open_ui and not bool(args.get("focus", False))
            res = rpc_call(
                {
                    "op": "create",
                    "backend": args.get("backend") or default_backend_name(),
                    "cwd": args.get("cwd") or os.getcwd(),
                    "title": args.get("title") or "",
                    "prompt": args.get("prompt"),
                    "parent_thread_id": parent,
                    "wait": bool(args.get("wait", False)),
                    "open_ui": open_ui,
                    "defer_ui": defer_ui,
                },
                state_dir=self.state_dir,
            )
            return res, not bool(res.get("ok"))

        if name == "thread_list":
            res = rpc_call(
                {"op": "list", "cwd": args.get("cwd"), "state": args.get("state")},
                state_dir=self.state_dir,
            )
            return res, not bool(res.get("ok"))

        if name == "thread_send":
            res = rpc_call(
                {
                    "op": "send",
                    "thread_id": args["thread_id"],
                    "prompt": args["prompt"],
                    "wait": bool(args.get("wait", True)),
                },
                state_dir=self.state_dir,
            )
            return res, not bool(res.get("ok"))

        if name == "thread_logs":
            res = rpc_call(
                {
                    "op": "logs",
                    "thread_id": args["thread_id"],
                    "tail": int(args.get("tail_lines", 100)),
                },
                state_dir=self.state_dir,
            )
            return res, not bool(res.get("ok"))

        if name == "thread_delete":
            res = rpc_call(
                {
                    "op": "delete",
                    "thread_ids": [args["thread_id"]],
                    "cascade": bool(args.get("cascade", True)),
                },
                state_dir=self.state_dir,
            )
            return res, not bool(res.get("ok"))

        return {"ok": False, "error": f"unknown tool: {name}"}, True

    def run(self) -> None:
        while True:
            msg = self._read_message()
            if msg is None:
                return
            method = msg.get("method")
            rid = msg.get("id")
            params = msg.get("params") or {}

            if method == "initialize":
                proto = params.get("protocolVersion")
                if proto not in ("2024-11-05", "2025-03-26"):
                    proto = "2025-03-26"
                self._write_message(
                    {
                        "jsonrpc": "2.0",
                        "id": rid,
                        "result": {
                            "protocolVersion": proto,
                            "capabilities": {"tools": {"listChanged": False}},
                            "serverInfo": {"name": "zed-threads", "version": __version__},
                        },
                    }
                )
            elif method == "notifications/initialized":
                continue
            elif method == "ping":
                if rid is not None:
                    self._write_message({"jsonrpc": "2.0", "id": rid, "result": {}})
            elif method == "tools/list":
                self._write_message({"jsonrpc": "2.0", "id": rid, "result": {"tools": TOOLS}})
            elif method == "tools/call":
                tool_name = params.get("name", "")
                tool_args = params.get("arguments") or {}
                try:
                    data, is_err = self._call_tool(tool_name, tool_args)
                except Exception as exc:
                    data, is_err = {"ok": False, "error": str(exc)}, True
                self._write_message(
                    {
                        "jsonrpc": "2.0",
                        "id": rid,
                        "result": {
                            "content": [{"type": "text", "text": json.dumps(data, indent=2)}],
                            "isError": is_err,
                        },
                    }
                )
            elif rid is not None:
                self._write_message(
                    {
                        "jsonrpc": "2.0",
                        "id": rid,
                        "error": {"code": -32601, "message": f"unsupported method: {method}"},
                    }
                )

from __future__ import annotations

import argparse
import json
import os
import pathlib
import platform
import shlex
import subprocess
import sys
import urllib.parse
from typing import Any

from .backends import default_backend_name, tmux_sock_path
from .hub import ThreadHubDaemon, ping_daemon, rpc_call
from .mcp_server import McpStdioServer
from .model import BackendKind, resolve_bin_dir, resolve_state_dir
from .prune import is_zed_running, prune_zed_databases
from .zed_bin import (
    _macos_frontmost_app,
    desktop_idle_ms,
    find_real_zed_command,
    focused_app_state,
    macos_keystroke_granted,
    screen_is_locked,
)


def _print_json(data: Any) -> None:
    print(json.dumps(data, indent=2))


def _cmd_create(args: argparse.Namespace) -> int:
    sdir = resolve_state_dir(args.state_dir)
    cwd = os.path.abspath(args.cwd or os.environ.get("ZED_THREADS_WORKTREE") or os.getcwd())
    parent = os.environ.get("ZED_THREAD_ID") or None
    no_open = bool(args.no_open) or os.environ.get("ZED_THREADS_NO_OPEN") == "1"
    open_ui = (not no_open) and (bool(args.open) or is_zed_running())
    if getattr(args, "open_now", False):
        focus_policy = "now"
    elif getattr(args, "defer_ui", False):
        focus_policy = "defer"
    else:
        focus_policy = os.environ.get("ZED_THREADS_FOCUS_POLICY", "defer").strip().lower() or "defer"
    defer_ui = open_ui and focus_policy != "now"
    backend = args.backend or default_backend_name()
    res = rpc_call(
        {
            "op": "create",
            "backend": backend,
            "cwd": cwd,
            "title": args.title or "",
            "prompt": args.prompt,
            "parent_thread_id": parent,
            "acp_cmd": args.acp_cmd,
            "wait": bool(args.wait),
            "open_ui": open_ui,
            "defer_ui": defer_ui,
        },
        state_dir=sdir,
    )
    if not res.get("ok"):
        print(res.get("error") or "create failed", file=sys.stderr)
        return 1

    thread = res["thread"]
    if args.json:
        _print_json(res)
    elif args.print_output and res.get("output"):
        sys.stdout.write(res["output"])
        if not res["output"].endswith("\n"):
            sys.stdout.write("\n")
    else:
        print(thread["thread_id"])
    if thread.get("defer_ui"):
        print(
            "deferred: the Zed Terminal Thread opens when Zed is next focused and idle "
            f"(force now with: zed thread open {thread['thread_id']})",
            file=sys.stderr,
        )
    return 0


def _cmd_ls(args: argparse.Namespace) -> int:
    sdir = resolve_state_dir(args.state_dir)
    res = rpc_call({"op": "list", "cwd": args.cwd, "state": args.state}, state_dir=sdir)
    if args.json:
        _print_json(res)
        return 0
    rows = res.get("threads") or []
    for row in rows:
        parent = row.get("parent_thread_id") or "-"
        ui_flag = "ui" if row.get("ui_bound") else ("defer" if row.get("defer_ui") else "-")
        print(
            f"{row['thread_id']}\t{row['backend']}\t{row['state']}\t{ui_flag}\t{parent}\t{row['cwd']}\t{row['title']}"
        )
    return 0


def _cmd_send(args: argparse.Namespace) -> int:
    sdir = resolve_state_dir(args.state_dir)
    res = rpc_call(
        {
            "op": "send",
            "thread_id": args.thread_id,
            "prompt": args.prompt,
            "wait": not args.no_wait,
        },
        state_dir=sdir,
    )
    if not res.get("ok"):
        print(res.get("error") or "send failed", file=sys.stderr)
        return 1
    if args.json:
        _print_json(res)
    elif res.get("output"):
        sys.stdout.write(res["output"])
        if not res["output"].endswith("\n"):
            sys.stdout.write("\n")
    else:
        print(res["thread"]["state"])
    return 0


def _cmd_logs(args: argparse.Namespace) -> int:
    sdir = resolve_state_dir(args.state_dir)
    res = rpc_call({"op": "logs", "thread_id": args.thread_id, "tail": args.lines}, state_dir=sdir)
    if not res.get("ok"):
        print(res.get("error") or "logs failed", file=sys.stderr)
        return 1
    if args.json:
        _print_json(res)
    else:
        sys.stdout.write(res.get("logs") or "")
        if res.get("logs") and not res["logs"].endswith("\n"):
            sys.stdout.write("\n")
    return 0


def _cmd_status(args: argparse.Namespace) -> int:
    sdir = resolve_state_dir(args.state_dir)
    res = rpc_call({"op": "get", "thread_id": args.thread_id}, state_dir=sdir)
    if not res.get("ok"):
        print(res.get("error") or "not found", file=sys.stderr)
        return 1
    if args.json:
        _print_json(res["thread"])
    else:
        t = res["thread"]
        print(
            f"{t['thread_id']}  backend={t['backend']}  state={t['state']}  "
            f"ui_bound={t.get('ui_bound')}  pid={t.get('pid')}  cwd={t['cwd']}"
        )
    return 0


def _cmd_open(args: argparse.Namespace) -> int:
    if args.thread_id and getattr(args, "defer", False):
        sdir = resolve_state_dir(args.state_dir)
        res = rpc_call({"op": "defer_ui", "thread_id": args.thread_id}, state_dir=sdir)
        if not res.get("ok"):
            print(res.get("error") or "defer failed", file=sys.stderr)
            return 1
        print(res["thread"]["thread_id"])
        return 0
    if args.thread_id:
        sdir = resolve_state_dir(args.state_dir)
        res = rpc_call({"op": "open_ui", "thread_id": args.thread_id}, state_dir=sdir)
        if not res.get("ok"):
            print(res.get("error") or "open failed", file=sys.stderr)
            return 1
        print(res["thread"]["thread_id"])
        return 0
    real_zed = find_real_zed_command()
    uri = "zed://agent"
    if args.prompt:
        uri = f"zed://agent?prompt={urllib.parse.quote(args.prompt)}"
    os.execvp(real_zed[0], real_zed + [uri])
    return 0


def _cmd_focus(args: argparse.Namespace) -> int:
    state = focused_app_state()
    info = {
        "platform": platform.system(),
        "focused_app_state": state,
        "idle_ms": desktop_idle_ms(),
        "screen_locked": screen_is_locked(),
        "would_bind": state == "zed" and not screen_is_locked(),
    }
    front = _macos_frontmost_app()
    if front:
        info["frontmost_app"] = front
    granted = macos_keystroke_granted()
    if granted is not None:
        info["keystroke_permitted"] = granted
        if not granted:
            print(
                "macOS: this process cannot post synthetic keystrokes (no Accessibility "
                "grant). A hub started from here will never bind deferred threads — start "
                "it from inside Zed, or grant Accessibility to the interpreter.",
                file=sys.stderr,
            )
    if args.json:
        _print_json(info)
    else:
        for key, value in info.items():
            print(f"{key}: {value}")
    return 0


def _cmd_terminal_init(args: argparse.Namespace) -> int:
    try:
        sdir = resolve_state_dir(args.state_dir)
        if not ping_daemon(sdir):
            print(":")
            return 0
        res = rpc_call(
            {"op": "claim_terminal_init", "cwd": os.getcwd()},
            state_dir=sdir,
            timeout=1.5,
            autostart=False,
        )
        if res.get("claimed") and res.get("thread_id"):
            tid = str(res["thread_id"])
            launcher = resolve_bin_dir() / "zed-threads-launch"
            print(
                f"exec {shlex.quote(str(launcher))} --state-dir {shlex.quote(str(sdir))} attach {shlex.quote(tid)}"
            )
            return 0
    except Exception:
        pass
    print(":")
    return 0


def _cmd_attach(args: argparse.Namespace) -> int:
    sdir = resolve_state_dir(args.state_dir)
    tid = args.thread_id
    if not os.environ.get("TERM") or os.environ.get("TERM") == "dumb":
        os.environ["TERM"] = "xterm-256color"
    title = tid
    try:
        res = rpc_call({"op": "mark_attached", "thread_id": tid}, state_dir=sdir, timeout=2.0, autostart=False)
        if res.get("ok"):
            title = f"{res['thread'].get('title') or tid} [{tid}]"
    except Exception:
        pass
    sys.stdout.write(f"\033]0;{title}\007\033]2;{title}\007")
    sys.stdout.flush()
    sock = tmux_sock_path(sdir)
    # Exit 0 even when killed externally so Zed emits Event::CloseTerminal without keyboard input.
    subprocess.run(
        ["tmux", "-S", str(sock), "-f", "/dev/null", "attach-session", "-t", tid],
        check=False,
    )
    return 0


def _cmd_delete(args: argparse.Namespace) -> int:
    sdir = resolve_state_dir(args.state_dir)
    res = rpc_call(
        {
            "op": "delete",
            "thread_ids": args.thread_ids,
            "cascade": not args.no_cascade,
            "force": bool(args.force),
        },
        state_dir=sdir,
    )
    if args.json:
        _print_json(res)
    else:
        for tid in res.get("deleted") or []:
            print(f"deleted {tid}")
        for tid in res.get("not_found") or []:
            print(f"not found: {tid}", file=sys.stderr)
    return 0 if res.get("ok") else 1


def _cmd_prune(args: argparse.Namespace) -> int:
    data_dirs = [pathlib.Path(d).expanduser() for d in args.zed_data_dir] if args.zed_data_dir else None
    try:
        report = prune_zed_databases(
            zed_data_dirs=data_dirs,
            thread_ids=args.thread_id or None,
            prune_all=bool(args.all),
            dry_run=bool(args.dry_run),
        )
    except RuntimeError as exc:
        print(str(exc), file=sys.stderr)
        return 1
    if args.json:
        _print_json(report.to_dict())
    else:
        mode = "dry-run" if report.dry_run else "pruned"
        print(
            f"{mode}: sidebar_threads={report.sidebar_threads_deleted} "
            f"sidebar_terminal_threads={report.sidebar_terminal_threads_deleted} "
            f"threads_db={report.threads_db_deleted}"
        )
    return 0


def _cmd_daemon(args: argparse.Namespace) -> int:
    sdir = resolve_state_dir(args.state_dir)
    if args.stop:
        if ping_daemon(sdir):
            rpc_call({"op": "shutdown"}, state_dir=sdir, autostart=False)
        return 0
    daemon = ThreadHubDaemon(state_dir=sdir, bin_dir=resolve_bin_dir())
    daemon.serve_forever()
    return 0


def _cmd_mcp(args: argparse.Namespace) -> int:
    sdir = resolve_state_dir(args.state_dir)
    McpStdioServer(state_dir=sdir).run()
    return 0


def _cmd_exec_real_zed(argv: list[str]) -> int:
    real_zed = find_real_zed_command()
    os.execvp(real_zed[0], real_zed + argv)
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="zed thread", description="Manage Zed agent threads from the CLI.")
    parser.add_argument("--state-dir", default=None, help="Override zed-threads state directory.")
    sub = parser.add_subparsers(dest="subcommand", required=True)

    p_create = sub.add_parser("create", help="Create a new thread session.")
    p_create.add_argument("-b", "--backend", default=None, choices=[b.value for b in BackendKind])
    p_create.add_argument("-C", "--cwd", default=None)
    p_create.add_argument("-t", "--title", default=None)
    p_create.add_argument("-p", "--prompt", default=None)
    p_create.add_argument("--acp-cmd", default=None)
    p_create.add_argument("--wait", action="store_true")
    p_create.add_argument("-o", "--print-output", action="store_true")
    p_create.add_argument("--open", action="store_true")
    p_create.add_argument("--no-open", action="store_true")
    p_create.add_argument(
        "--defer",
        dest="defer_ui",
        action="store_true",
        help="Bind the Zed Terminal Thread later, when Zed is focused (default; never steals focus).",
    )
    p_create.add_argument(
        "--now",
        dest="open_now",
        action="store_true",
        help="Open the Terminal Thread immediately, focusing Zed if needed.",
    )
    p_create.add_argument("--json", action="store_true")
    p_create.set_defaults(func=_cmd_create)

    p_ls = sub.add_parser("ls", aliases=["list"], help="List managed threads.")
    p_ls.add_argument("-C", "--cwd", default=None)
    p_ls.add_argument("--state", default=None)
    p_ls.add_argument("--json", action="store_true")
    p_ls.set_defaults(func=_cmd_ls)

    p_send = sub.add_parser("send", help="Send a prompt to an existing thread.")
    p_send.add_argument("thread_id")
    p_send.add_argument("prompt")
    p_send.add_argument("--no-wait", action="store_true")
    p_send.add_argument("--json", action="store_true")
    p_send.set_defaults(func=_cmd_send)

    p_logs = sub.add_parser("logs", help="Show output logs for a thread.")
    p_logs.add_argument("thread_id")
    p_logs.add_argument("-n", "--lines", type=int, default=100)
    p_logs.add_argument("--json", action="store_true")
    p_logs.set_defaults(func=_cmd_logs)

    p_status = sub.add_parser("status", help="Show thread metadata.")
    p_status.add_argument("thread_id")
    p_status.add_argument("--json", action="store_true")
    p_status.set_defaults(func=_cmd_status)

    p_open = sub.add_parser("open", help="Open Zed Terminal Thread for an existing thread.")
    p_open.add_argument("thread_id", nargs="?", default=None)
    p_open.add_argument("-p", "--prompt", default=None)
    p_open.add_argument(
        "--defer",
        action="store_true",
        help="Only queue the bind; the pane appears when Zed is next focused and idle.",
    )
    p_open.set_defaults(func=_cmd_open)

    p_focus = sub.add_parser("focus", help="Show the desktop focus probe used by deferred binding.")
    p_focus.add_argument("--json", action="store_true")
    p_focus.set_defaults(func=_cmd_focus)

    p_init = sub.add_parser("terminal-init", help="Internal hook called by Zed terminal_init_command.")
    p_init.set_defaults(func=_cmd_terminal_init)

    p_attach = sub.add_parser("attach", help="Attach interactively to a managed thread session.")
    p_attach.add_argument("thread_id")
    p_attach.set_defaults(func=_cmd_attach)

    p_del = sub.add_parser("delete", aliases=["rm"], help="Stop and delete one or more threads.")
    p_del.add_argument("thread_ids", nargs="+")
    p_del.add_argument("--no-cascade", action="store_true")
    p_del.add_argument("-f", "--force", action="store_true")
    p_del.add_argument("--json", action="store_true")
    p_del.set_defaults(func=_cmd_delete)

    p_prune = sub.add_parser("prune", help="Prune archived or orphaned Zed SQLite thread rows offline.")
    p_prune.add_argument("--dry-run", action="store_true")
    p_prune.add_argument("--thread-id", action="append", default=[])
    p_prune.add_argument("--all", action="store_true")
    p_prune.add_argument("--zed-data-dir", action="append", default=[])
    p_prune.add_argument("--json", action="store_true")
    p_prune.set_defaults(func=_cmd_prune)

    p_daemon = sub.add_parser("daemon", help="Run or stop the hub daemon.")
    p_daemon.add_argument("--stop", action="store_true")
    p_daemon.set_defaults(func=_cmd_daemon)

    p_mcp = sub.add_parser("mcp", help="Run the MCP stdio server.")
    p_mcp.set_defaults(func=_cmd_mcp)

    return parser


def main(argv: list[str] | None = None) -> int:
    raw = list(sys.argv[1:] if argv is None else argv)
    if raw and raw[0] == "_exec-real-zed":
        return _cmd_exec_real_zed(raw[1:])
    parser = build_parser()
    args = parser.parse_args(raw)
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())

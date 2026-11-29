from __future__ import annotations

import argparse
import json
import os
import pathlib
import shutil
import subprocess
import sys
import urllib.parse
from typing import Any

from .hub import AcpBridgeServer, ThreadHubDaemon, ping_daemon, rpc_call
from .mcp_server import McpStdioServer
from .model import BackendKind, resolve_bin_dir, resolve_state_dir
from .prune import prune_zed_databases

SHIM_MARKER = "zed-threads-shim"


def _is_our_shim(path: pathlib.Path) -> bool:
    try:
        real = path.resolve()
        if real.name in ("zed", "zed-thread", "zed-threads-launch"):
            head = real.read_bytes()[:512]
            if SHIM_MARKER.encode("ascii") in head:
                return True
    except OSError:
        pass
    return False


def find_real_zed_command() -> list[str]:
    override = os.environ.get("ZED_REAL_BIN", "").strip()
    if override and os.access(override, os.X_OK):
        return [override]

    for name in ("zed", "zeditor"):
        for directory in os.environ.get("PATH", "").split(os.pathsep):
            if not directory:
                continue
            cand = pathlib.Path(directory) / name
            if cand.is_file() and os.access(cand, os.X_OK) and not _is_our_shim(cand):
                return [str(cand)]

    well_known = [
        pathlib.Path.home() / ".local" / "zed.app" / "bin" / "zed",
        pathlib.Path("/usr/bin/zeditor"),
        pathlib.Path("/usr/local/bin/zed"),
        pathlib.Path("/Applications/Zed.app/Contents/MacOS/cli"),
    ]
    for cand in well_known:
        if cand.is_file() and os.access(cand, os.X_OK) and not _is_our_shim(cand):
            return [str(cand)]

    if shutil.which("flatpak"):
        probe = subprocess.run(
            ["flatpak", "info", "dev.zed.Zed"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        if probe.returncode == 0:
            return ["flatpak", "run", "--command=/app/bin/zed", "dev.zed.Zed"]

    raise FileNotFoundError("Could not locate a real Zed binary or Flatpak dev.zed.Zed installation")


def _print_json(data: Any) -> None:
    print(json.dumps(data, indent=2))


def _cmd_create(args: argparse.Namespace) -> int:
    sdir = resolve_state_dir(args.state_dir)
    cwd = os.path.abspath(args.cwd or os.environ.get("ZED_THREADS_WORKTREE") or os.getcwd())
    parent = os.environ.get("ZED_THREAD_ID") or None
    res = rpc_call(
        {
            "op": "create",
            "backend": args.backend,
            "cwd": cwd,
            "title": args.title or "",
            "prompt": args.prompt,
            "parent_thread_id": parent,
            "acp_cmd": args.acp_cmd,
            "wait": bool(args.wait),
        },
        state_dir=sdir,
    )
    if not res.get("ok"):
        print(res.get("error") or "create failed", file=sys.stderr)
        return 1

    thread = res["thread"]
    if args.open:
        uri = "zed://agent"
        if args.prompt:
            uri = f"zed://agent?prompt={urllib.parse.quote(args.prompt)}"
        real_zed = find_real_zed_command()
        subprocess.run(real_zed + [uri], check=False)

    if args.json:
        _print_json(res)
    elif args.print_output and res.get("output"):
        sys.stdout.write(res["output"])
        if not res["output"].endswith("\n"):
            sys.stdout.write("\n")
    else:
        print(thread["thread_id"])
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
        print(f"{row['thread_id']}\t{row['backend']}\t{row['state']}\t{parent}\t{row['cwd']}\t{row['title']}")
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
        print(f"{t['thread_id']}  backend={t['backend']}  state={t['state']}  pid={t.get('pid')}  cwd={t['cwd']}")
    return 0


def _cmd_open(args: argparse.Namespace) -> int:
    real_zed = find_real_zed_command()
    uri = "zed://agent"
    if args.prompt:
        uri = f"zed://agent?prompt={urllib.parse.quote(args.prompt)}"
    elif args.thread_id:
        sdir = resolve_state_dir(args.state_dir)
        res = rpc_call({"op": "get", "thread_id": args.thread_id}, state_dir=sdir)
        if res.get("ok"):
            title = (res["thread"].get("title") or args.thread_id).strip()
            uri = f"zed://agent?prompt={urllib.parse.quote(f'Attach to thread {args.thread_id}: {title}')}"
    os.execvp(real_zed[0], real_zed + [uri])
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


def _cmd_acp(args: argparse.Namespace) -> int:
    sdir = resolve_state_dir(args.state_dir)
    AcpBridgeServer(state_dir=sdir).run()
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
    p_create.add_argument("-b", "--backend", default="shell", choices=[b.value for b in BackendKind])
    p_create.add_argument("-C", "--cwd", default=None)
    p_create.add_argument("-t", "--title", default=None)
    p_create.add_argument("-p", "--prompt", default=None)
    p_create.add_argument("--acp-cmd", default=None)
    p_create.add_argument("--wait", action="store_true")
    p_create.add_argument("-o", "--print-output", action="store_true")
    p_create.add_argument("--open", action="store_true")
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

    p_open = sub.add_parser("open", help="Open Zed Agent Panel for a prompt or thread.")
    p_open.add_argument("thread_id", nargs="?", default=None)
    p_open.add_argument("-p", "--prompt", default=None)
    p_open.set_defaults(func=_cmd_open)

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

    p_acp = sub.add_parser("acp", help="Run the ACP v2 bridge over stdio.")
    p_acp.set_defaults(func=_cmd_acp)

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

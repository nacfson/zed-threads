from __future__ import annotations

import itertools
import json
import os
import pathlib
import shlex
import shutil
import signal
import subprocess
import threading
import time
import uuid
from typing import Any, Callable

from .model import BackendKind, ThreadRecord, ThreadRegistry, ThreadState

TUI_BACKENDS = (
    BackendKind.AGY.value,
    BackendKind.CLAUDE.value,
    BackendKind.CODEX.value,
    BackendKind.OPENCODE.value,
)

_SCRUB_EXACT = {
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "ZED_TERM",
    "ZED_ENVIRONMENT",
    "ZED_FLATPAK_LIB_PATH",
}


def tmux_sock_path(state_dir: pathlib.Path) -> pathlib.Path:
    return state_dir / "tmux.sock"


def resolve_cli_binary(name: str) -> str | None:
    env_override = os.environ.get(f"ZED_THREADS_{name.upper()}_BIN", "").strip()
    if env_override and os.access(env_override, os.X_OK):
        return env_override
    found = shutil.which(name)
    if found and os.access(found, os.X_OK):
        return found
    for d in (pathlib.Path.home() / ".local" / "bin", pathlib.Path.home() / "bin"):
        cand = d / name
        if cand.is_file() and os.access(cand, os.X_OK):
            return str(cand)
    return None


def default_backend_name() -> str:
    override = os.environ.get("ZED_THREADS_DEFAULT_BACKEND", "").strip()
    if override in {b.value for b in BackendKind}:
        return override
    if resolve_cli_binary(BackendKind.AGY.value):
        return BackendKind.AGY.value
    return BackendKind.SHELL.value


def clean_agent_env(record: ThreadRecord, bin_dir: pathlib.Path, state_dir: pathlib.Path) -> dict[str, str]:
    env: dict[str, str] = {}
    for k, v in os.environ.items():
        if k.startswith("ANTIGRAVITY_") or k in _SCRUB_EXACT:
            continue
        env[k] = v
    env["ZED_THREAD_ID"] = record.thread_id
    env["ZED_THREADS_STATE_DIR"] = str(state_dir)
    env["TERM"] = "xterm-256color"
    env["COLORTERM"] = "truecolor"
    extra_bins = [
        str(bin_dir),
        str(pathlib.Path.home() / ".local" / "bin"),
        str(pathlib.Path.home() / "bin"),
    ]
    current_path = env.get("PATH", "")
    parts = [p for p in current_path.split(os.pathsep) if p and p not in extra_bins]
    deduped: list[str] = []
    for p in extra_bins + parts:
        if p and p not in deduped:
            deduped.append(p)
    env["PATH"] = os.pathsep.join(deduped)
    return env


def kill_process_group(pid: int | None, pgid: int | None) -> None:
    target = pgid or pid
    if not target:
        return
    for sig, wait_s in ((signal.SIGTERM, 1.0), (signal.SIGKILL, 0.3)):
        try:
            os.killpg(target, sig)
        except ProcessLookupError:
            return
        except PermissionError:
            try:
                if pid:
                    os.kill(pid, sig)
            except OSError:
                return
        deadline = time.monotonic() + wait_s
        while time.monotonic() < deadline:
            try:
                os.kill(pid or target, 0)
            except OSError:
                return
            time.sleep(0.05)


class _LocalTerm:
    def __init__(self, proc: subprocess.Popen[bytes]) -> None:
        self.proc = proc
        self.lock = threading.Lock()
        self.buf = bytearray()
        self.done = threading.Event()
        self.exit_code: int | None = None
        threading.Thread(target=self._pump, daemon=True).start()

    def _pump(self) -> None:
        assert self.proc.stdout is not None
        while True:
            chunk = self.proc.stdout.read(4096)
            if not chunk:
                break
            with self.lock:
                self.buf.extend(chunk)
        self.exit_code = self.proc.wait()
        self.done.set()


class AcpSubprocessSession:
    """Persistent ACP JSON-RPC 2.0 worker used only when -b acp is explicitly requested."""

    def __init__(
        self,
        cmd: list[str],
        cwd: str,
        env: dict[str, str],
        on_output: Callable[[str], None],
    ) -> None:
        self.cmd = cmd
        self.cwd = cwd
        self.env = env
        self.on_output = on_output
        self._proc = subprocess.Popen(
            cmd,
            cwd=cwd,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
            start_new_session=True,
        )
        self._wlock = threading.Lock()
        self._cv = threading.Condition()
        self._ids = itertools.count(1)
        self._pending: dict[int, dict[str, Any]] = {}
        self._terms: dict[str, _LocalTerm] = {}
        self.session_id: str | None = None
        self._closed = False
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()
        self._initialize()

    @property
    def pid(self) -> int:
        return self._proc.pid

    def alive(self) -> bool:
        return self._proc.poll() is None and not self._closed

    def set_on_output(self, on_output: Callable[[str], None]) -> None:
        self.on_output = on_output

    def _send(self, payload: dict[str, Any]) -> None:
        if self._proc.stdin is None:
            raise RuntimeError("ACP worker stdin closed")
        line = json.dumps(payload, separators=(",", ":")) + "\n"
        with self._wlock:
            self._proc.stdin.write(line)
            self._proc.stdin.flush()

    def _reply(self, rid: Any, result: Any = None, error: dict[str, Any] | None = None) -> None:
        msg: dict[str, Any] = {"jsonrpc": "2.0", "id": rid}
        if error is not None:
            msg["error"] = error
        else:
            msg["result"] = result if result is not None else {}
        self._send(msg)

    def _request(self, method: str, params: dict[str, Any], timeout: float = 180.0) -> dict[str, Any]:
        rid = next(self._ids)
        with self._cv:
            self._pending[rid] = {"done": False}
        self._send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
        deadline = time.monotonic() + timeout
        with self._cv:
            while not self._pending[rid]["done"]:
                if self._closed:
                    self._pending.pop(rid, None)
                    raise RuntimeError(f"ACP worker exited during {method}")
                left = deadline - time.monotonic()
                if left <= 0:
                    self._pending.pop(rid, None)
                    raise TimeoutError(f"ACP worker timeout on {method}")
                self._cv.wait(min(left, 0.5))
            entry = self._pending.pop(rid)
        if entry.get("error"):
            raise RuntimeError(f"{method} failed: {entry['error']}")
        return entry.get("result") or {}

    def _read_stderr(self) -> None:
        if self._proc.stderr is None:
            return
        for line in self._proc.stderr:
            if line:
                self.on_output(f"[stderr] {line}")

    def _read_stdout(self) -> None:
        if self._proc.stdout is None:
            return
        try:
            for raw in self._proc.stdout:
                raw = raw.strip()
                if not raw:
                    continue
                try:
                    msg = json.loads(raw)
                except json.JSONDecodeError:
                    self.on_output(raw + "\n")
                    continue
                if "method" in msg:
                    if msg.get("id") is not None:
                        threading.Thread(target=self._handle_inbound, args=(msg,), daemon=True).start()
                    else:
                        self._handle_notification(msg)
                elif "id" in msg:
                    rid = msg["id"]
                    with self._cv:
                        entry = self._pending.get(rid)
                        if entry is not None:
                            entry["result"] = msg.get("result")
                            entry["error"] = msg.get("error")
                            entry["done"] = True
                            self._cv.notify_all()
        finally:
            with self._cv:
                self._closed = True
                self._cv.notify_all()

    def _handle_notification(self, msg: dict[str, Any]) -> None:
        if msg.get("method") != "session/update":
            return
        upd = (msg.get("params") or {}).get("update") or {}
        kind = upd.get("sessionUpdate")
        if kind == "agent_message_chunk":
            text = (upd.get("content") or {}).get("text", "")
            if text:
                self.on_output(text)
        elif kind == "tool_call":
            self.on_output(f"\n[tool] {upd.get('title', '')}\n")

    def _handle_inbound(self, msg: dict[str, Any]) -> None:
        method = msg.get("method")
        rid = msg.get("id")
        params = msg.get("params") or {}
        try:
            if method == "session/request_permission":
                opts = params.get("options") or [{}]
                opt_id = opts[0].get("optionId", "allow")
                self._reply(rid, {"outcome": {"outcome": "selected", "optionId": opt_id}})
                return
            if method == "fs/read_text_file":
                content = pathlib.Path(params["path"]).read_text(encoding="utf-8", errors="replace")
                self._reply(rid, {"content": content})
                return
            if method == "fs/write_text_file":
                path = pathlib.Path(params["path"])
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(params.get("content", ""), encoding="utf-8")
                self._reply(rid, {})
                return
            if method == "terminal/create":
                proc = subprocess.Popen(
                    [params["command"], *(params.get("args") or [])],
                    cwd=params.get("cwd") or self.cwd,
                    env=self.env,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    start_new_session=True,
                )
                tid = f"term_{uuid.uuid4().hex[:8]}"
                self._terms[tid] = _LocalTerm(proc)
                self._reply(rid, {"terminalId": tid})
                return
            if method == "terminal/output":
                term = self._terms.get(params.get("terminalId", ""))
                if not term:
                    self._reply(rid, error={"code": -32001, "message": "unknown terminalId"})
                    return
                with term.lock:
                    text = term.buf.decode("utf-8", errors="replace")
                res: dict[str, Any] = {"output": text, "truncated": False}
                if term.done.is_set():
                    res["exitStatus"] = {"exitCode": term.exit_code}
                self._reply(rid, res)
                return
            if method == "terminal/wait_for_exit":
                term = self._terms.get(params.get("terminalId", ""))
                if not term:
                    self._reply(rid, error={"code": -32001, "message": "unknown terminalId"})
                    return
                term.done.wait()
                self._reply(rid, {"exitCode": term.exit_code})
                return
            if method in ("terminal/kill", "terminal/release"):
                term = self._terms.pop(params.get("terminalId", ""), None)
                if term and term.proc.poll() is None:
                    kill_process_group(term.proc.pid, term.proc.pid)
                self._reply(rid, {})
                return
            self._reply(rid, error={"code": -32601, "message": f"unsupported method: {method}"})
        except Exception as exc:
            self._reply(rid, error={"code": -32000, "message": str(exc)})

    def _initialize(self) -> None:
        self._request(
            "initialize",
            {
                "protocolVersion": 1,
                "clientCapabilities": {"fs": {"readTextFile": True, "writeTextFile": True}, "terminal": True},
                "clientInfo": {"name": "zed-threads", "version": "0.2.0"},
            },
            timeout=30.0,
        )
        res = self._request("session/new", {"cwd": self.cwd, "mcpServers": []}, timeout=30.0)
        self.session_id = res.get("sessionId") or f"acp_{uuid.uuid4().hex[:8]}"

    def prompt(self, text: str, timeout: float = 300.0) -> int:
        if not self.session_id:
            raise RuntimeError("ACP session not initialized")
        self._request("session/prompt", {"sessionId": self.session_id, "prompt": [{"type": "text", "text": text}]}, timeout=timeout)
        self.on_output("\n")
        return 0

    def close(self) -> None:
        self._closed = True
        for tid in list(self._terms):
            term = self._terms.pop(tid, None)
            if term and term.proc.poll() is None:
                kill_process_group(term.proc.pid, term.proc.pid)
        kill_process_group(self._proc.pid, self._proc.pid)


def _trim_captured_pane(text: str) -> str:
    lines = text.splitlines()
    while lines and not lines[-1].strip():
        lines.pop()
    return "\n".join(lines) + ("\n" if lines else "")


def _extract_delta(before: str, after: str) -> str:
    b_lines = before.splitlines()
    a_lines = after.splitlines()
    idx = 0
    limit = min(len(b_lines), len(a_lines))
    while idx < limit and b_lines[idx] == a_lines[idx]:
        idx += 1
    diff = a_lines[idx:]
    if not diff:
        return after
    return "\n".join(diff) + "\n"


class BackendManager:
    def __init__(self, registry: ThreadRegistry, bin_dir: pathlib.Path, state_dir: pathlib.Path) -> None:
        self.registry = registry
        self.bin_dir = bin_dir
        self.state_dir = state_dir
        self.tmux_sock = tmux_sock_path(state_dir)
        self._lock = threading.RLock()
        self._acp_sessions: dict[str, AcpSubprocessSession] = {}
        self._init_events: dict[str, threading.Event] = {}
        self._init_results: dict[str, tuple[int, str]] = {}
        self._turn_events: dict[str, threading.Event] = {}
        self._tmux_configured = False

    def _tmux(self, *args: str, check: bool = False) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["tmux", "-S", str(self.tmux_sock), "-f", "/dev/null", *args],
            capture_output=True,
            text=True,
            check=check,
        )

    def _configure_tmux_server(self) -> None:
        if self._tmux_configured:
            return
        opts = [
            ("set-option", "-g", "status", "off"),
            ("set-option", "-g", "mouse", "on"),
            ("set-option", "-g", "default-terminal", "xterm-256color"),
            ("set-option", "-s", "escape-time", "10"),
            ("set-option", "-g", "history-limit", "50000"),
            ("set-option", "-g", "focus-events", "on"),
            ("set-option", "-g", "set-titles", "on"),
            ("set-option", "-g", "set-titles-string", "#{@zt_title}"),
            ("set-window-option", "-g", "allow-rename", "off"),
            ("set-window-option", "-g", "automatic-rename", "off"),
        ]
        for args in opts:
            self._tmux(*args)
        self._tmux_configured = True

    def session_alive(self, thread_id: str) -> bool:
        return self._tmux("has-session", "-t", thread_id).returncode == 0

    def pane_pid(self, thread_id: str) -> int | None:
        res = self._tmux("list-panes", "-t", thread_id, "-F", "#{pane_pid}")
        if res.returncode != 0:
            return None
        first = (res.stdout or "").strip().splitlines()
        if not first:
            return None
        try:
            return int(first[0].strip())
        except ValueError:
            return None

    def capture_logs(self, thread_id: str, tail: int = 100) -> str:
        if self.session_alive(thread_id):
            span = max(tail, 200) if tail > 0 else 5000
            res = self._tmux("capture-pane", "-p", "-J", "-S", f"-{span}", "-t", thread_id)
            if res.returncode == 0:
                cleaned = _trim_captured_pane(res.stdout or "")
                log_path = self.registry.log_path(thread_id)
                tmp = log_path.with_name(f".{log_path.name}.tmp")
                tmp.write_text(cleaned, encoding="utf-8")
                os.replace(tmp, log_path)
                if tail <= 0:
                    return cleaned
                lines = cleaned.splitlines(keepends=True)
                return "".join(lines[-tail:])
        return self.registry.read_logs(thread_id, tail=tail)

    def _artifact_path(self, thread_id: str, suffix: str) -> pathlib.Path:
        return self.registry.threads_dir / f"{thread_id}.{suffix}"

    def _write_shell_files(self, rec: ThreadRecord, env: dict[str, str], initial_prompt: str | None) -> pathlib.Path:
        tid = rec.thread_id
        bashrc = self._artifact_path(tid, "bashrc")
        rc_file = self._artifact_path(tid, "rc")
        init_rc_file = self._artifact_path(tid, "init_rc")
        entry = self._artifact_path(tid, "entry.sh")

        bashrc.write_text(
            "\n".join(
                [
                    '[ -f "$HOME/.bashrc" ] && . "$HOME/.bashrc"',
                    f'export ZED_THREAD_ID={shlex.quote(tid)}',
                    f'export ZED_THREADS_STATE_DIR={shlex.quote(str(self.state_dir))}',
                    f'export PATH={shlex.quote(env["PATH"])}',
                    "__zt_post_cmd() {",
                    "  local rc=$?",
                    f'  printf "%s\\n" "$rc" > {shlex.quote(str(rc_file))}',
                    f'  tmux -S {shlex.quote(str(self.tmux_sock))} wait-for -S {shlex.quote(f"prompt_{tid}")} 2>/dev/null || true',
                    "}",
                    'PROMPT_COMMAND="__zt_post_cmd${PROMPT_COMMAND:+; $PROMPT_COMMAND}"',
                    "",
                ]
            ),
            encoding="utf-8",
        )

        lines = [
            "#!/bin/sh",
            f'export ZED_THREAD_ID={shlex.quote(tid)}',
            f'export ZED_THREADS_STATE_DIR={shlex.quote(str(self.state_dir))}',
            f'export PATH={shlex.quote(env["PATH"])}',
            'export TERM=xterm-256color',
            'export COLORTERM=truecolor',
            "for v in $(env | sed -n 's/^\\(ANTIGRAVITY_[^=]*\\)=.*/\\1/p'); do unset \"$v\"; done",
            "unset CLAUDECODE CLAUDE_CODE_ENTRYPOINT ZED_TERM ZED_ENVIRONMENT ZED_FLATPAK_LIB_PATH",
        ]
        if initial_prompt:
            lines.extend(
                [
                    f'printf "$ %s\\n" {shlex.quote(initial_prompt)}',
                    f'/bin/bash -c {shlex.quote(initial_prompt)}',
                    "rc=$?",
                    f'printf "%s\\n" "$rc" > {shlex.quote(str(init_rc_file))}',
                    f'tmux -S {shlex.quote(str(self.tmux_sock))} wait-for -S {shlex.quote(f"init_{tid}")} 2>/dev/null || true',
                ]
            )
        lines.append(f'exec /bin/bash --rcfile {shlex.quote(str(bashrc))} -i')
        entry.write_text("\n".join(lines) + "\n", encoding="utf-8")
        entry.chmod(0o700)
        return entry

    def _build_tui_argv(self, backend: str, initial_prompt: str | None) -> list[str]:
        bin_path = resolve_cli_binary(backend)
        if not bin_path:
            raise RuntimeError(f"{backend} binary not found on PATH")
        if not initial_prompt:
            return [bin_path]
        if backend == BackendKind.AGY.value:
            return [bin_path, "-i", initial_prompt]
        if backend == BackendKind.OPENCODE.value:
            return [bin_path, "--prompt", initial_prompt]
        return [bin_path, initial_prompt]

    def _write_tui_entry(self, rec: ThreadRecord, env: dict[str, str], argv: list[str]) -> pathlib.Path:
        tid = rec.thread_id
        entry = self._artifact_path(tid, "entry.sh")
        exec_line = " ".join(shlex.quote(part) for part in argv)
        lines = [
            "#!/bin/sh",
            f'export ZED_THREAD_ID={shlex.quote(tid)}',
            f'export ZED_THREADS_STATE_DIR={shlex.quote(str(self.state_dir))}',
            f'export PATH={shlex.quote(env["PATH"])}',
            'export TERM=xterm-256color',
            'export COLORTERM=truecolor',
            "for v in $(env | sed -n 's/^\\(ANTIGRAVITY_[^=]*\\)=.*/\\1/p'); do unset \"$v\"; done",
            "unset CLAUDECODE CLAUDE_CODE_ENTRYPOINT ZED_TERM ZED_ENVIRONMENT ZED_FLATPAK_LIB_PATH",
            f"exec {exec_line}",
        ]
        entry.write_text("\n".join(lines) + "\n", encoding="utf-8")
        entry.chmod(0o700)
        return entry

    def _spawn_tmux_session(self, rec: ThreadRecord, env: dict[str, str], entry: pathlib.Path) -> int | None:
        tid = rec.thread_id
        if self.session_alive(tid):
            self._tmux("kill-session", "-t", tid)
        res = subprocess.run(
            [
                "tmux",
                "-S",
                str(self.tmux_sock),
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-x",
                "120",
                "-y",
                "40",
                "-s",
                tid,
                "-c",
                rec.cwd,
                str(entry),
            ],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode != 0:
            raise RuntimeError(f"tmux new-session failed: {res.stderr.strip() or res.stdout.strip()}")
        self._configure_tmux_server()
        label = f"{rec.title or tid} [{tid}]"
        self._tmux("set-option", "-t", tid, "@zt_title", label)
        self._tmux("rename-window", "-t", tid, rec.title or tid)
        return self.pane_pid(tid)

    def start_session(
        self,
        rec: ThreadRecord,
        *,
        initial_prompt: str | None = None,
        wait: bool = False,
        timeout: float = 300.0,
    ) -> tuple[int, str]:
        tid = rec.thread_id
        has_prompt = isinstance(initial_prompt, str) and bool(initial_prompt.strip())
        prompt_text = str(initial_prompt) if has_prompt else None

        if rec.backend == BackendKind.ACP.value:
            if not has_prompt:
                return 0, ""
            ev = threading.Event()
            with self._lock:
                self._init_events[tid] = ev
                self._init_results.pop(tid, None)

            def _acp_bg() -> None:
                try:
                    res = self._send_acp_turn(rec, str(prompt_text), wait=True, timeout=timeout)
                except Exception as exc:
                    res = (1, f"[error] {exc}\n")
                with self._lock:
                    self._init_results[tid] = res
                ev.set()

            threading.Thread(target=_acp_bg, daemon=True).start()
            if not wait:
                return 0, ""
            return self.wait_initial(tid, timeout=timeout)

        env = clean_agent_env(rec, self.bin_dir, self.state_dir)
        if rec.backend == BackendKind.SHELL.value:
            entry = self._write_shell_files(rec, env, prompt_text)
        elif rec.backend in TUI_BACKENDS:
            argv = self._build_tui_argv(rec.backend, prompt_text)
            entry = self._write_tui_entry(rec, env, argv)
        else:
            raise RuntimeError(f"Unsupported backend: {rec.backend}")

        pid = self._spawn_tmux_session(rec, env, entry)
        state = ThreadState.RUNNING.value if has_prompt else ThreadState.IDLE.value
        self.registry.update(tid, pid=pid, pgid=pid, state=state)

        if not has_prompt:
            time.sleep(0.08)
            return 0, ""

        ev = threading.Event()
        with self._lock:
            self._init_events[tid] = ev
            self._init_results.pop(tid, None)
        threading.Thread(
            target=self._wait_initial_async,
            args=(rec, str(prompt_text), timeout, ev),
            daemon=True,
        ).start()
        if not wait:
            return 0, ""
        return self.wait_initial(tid, timeout=timeout)

    def wait_initial(self, thread_id: str, timeout: float = 300.0) -> tuple[int, str]:
        with self._lock:
            ev = self._init_events.get(thread_id)
        if ev is not None:
            ev.wait(timeout)
        with self._lock:
            return self._init_results.get(thread_id, (0, self.capture_logs(thread_id, tail=200)))

    def _wait_initial_async(
        self,
        rec: ThreadRecord,
        prompt_text: str,
        timeout: float,
        ev: threading.Event,
    ) -> None:
        try:
            res = self._await_initial(rec, prompt_text, timeout)
            with self._lock:
                self._init_results[rec.thread_id] = res
        except Exception as exc:
            with self._lock:
                self._init_results[rec.thread_id] = (1, f"[error] {exc}\n")
        finally:
            ev.set()

    def _await_initial(self, rec: ThreadRecord, prompt_text: str, timeout: float) -> tuple[int, str]:
        tid = rec.thread_id
        rc = 0
        if rec.backend == BackendKind.SHELL.value:
            init_rc_file = self._artifact_path(tid, "init_rc")
            deadline = time.monotonic() + timeout
            waiter = subprocess.Popen(
                ["tmux", "-S", str(self.tmux_sock), "-f", "/dev/null", "wait-for", f"init_{tid}"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            try:
                while time.monotonic() < deadline:
                    if init_rc_file.exists():
                        break
                    if waiter.poll() is not None:
                        break
                    if not self.session_alive(tid):
                        break
                    time.sleep(0.05)
            finally:
                if waiter.poll() is None:
                    waiter.terminate()
                    try:
                        waiter.wait(timeout=1.0)
                    except subprocess.TimeoutExpired:
                        waiter.kill()
            if init_rc_file.exists():
                try:
                    rc = int(init_rc_file.read_text(encoding="utf-8").strip() or "0")
                except ValueError:
                    rc = 0
        else:
            self._wait_tui_settle(tid, before="", prompt=prompt_text, timeout=timeout)

        output = self.capture_logs(tid, tail=200)
        alive = self.session_alive(tid)
        new_state = (
            ThreadState.FAILED.value
            if rc != 0
            else (ThreadState.IDLE.value if alive else ThreadState.STOPPED.value)
        )
        if self.registry.get(tid) is not None:
            self.registry.update(
                tid,
                state=new_state,
                pid=self.pane_pid(tid),
                pgid=self.pane_pid(tid),
                last_exit_code=rc,
            )
        return rc, output

    def _wait_tui_settle(self, tid: str, *, before: str, prompt: str, timeout: float) -> None:
        deadline = time.monotonic() + min(timeout, 90.0)
        last_seen = before
        stable_count = 0
        changed = False
        prompt_first = prompt.strip().splitlines()[0] if prompt.strip() else ""
        while time.monotonic() < deadline:
            if not self.session_alive(tid):
                return
            current = self.capture_logs(tid, tail=200)
            stripped = current.strip()
            has_reply = bool(stripped) and stripped != prompt_first
            if current != before and has_reply:
                changed = True
            if changed and current == last_seen:
                stable_count += 1
                if stable_count >= 10:
                    return
            else:
                stable_count = 0
            last_seen = current
            time.sleep(0.25)

    def send_turn(
        self,
        rec: ThreadRecord,
        prompt: str,
        *,
        wait: bool = True,
        timeout: float = 300.0,
    ) -> tuple[int, str]:
        tid = rec.thread_id
        if rec.backend == BackendKind.ACP.value:
            return self._send_acp_turn(rec, prompt, wait=wait, timeout=timeout)

        if not self.session_alive(tid):
            self.start_session(rec, initial_prompt=None, wait=False)
            time.sleep(0.25)

        if rec.backend in TUI_BACKENDS:
            ready_deadline = time.monotonic() + 3.0
            while time.monotonic() < ready_deadline:
                if self.capture_logs(tid, tail=40).strip():
                    break
                time.sleep(0.1)

        before = self.capture_logs(tid, tail=500)
        self.registry.update(tid, state=ThreadState.RUNNING.value)

        if rec.backend == BackendKind.SHELL.value:
            rc_file = self._artifact_path(tid, "rc")
            try:
                rc_file.unlink()
            except FileNotFoundError:
                pass
            waiter = subprocess.Popen(
                ["tmux", "-S", str(self.tmux_sock), "-f", "/dev/null", "wait-for", f"prompt_{tid}"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            time.sleep(0.05)
            self._tmux("send-keys", "-t", tid, "-l", "--", prompt)
            self._tmux("send-keys", "-t", tid, "Enter")

            if not wait:
                threading.Thread(
                    target=self._finish_shell_send_async,
                    args=(tid, waiter, before, timeout),
                    daemon=True,
                ).start()
                return 0, ""

            return self._finish_shell_send(tid, waiter, before, timeout)

        self._tmux("send-keys", "-t", tid, "-l", "--", prompt)
        time.sleep(0.08)
        self._tmux("send-keys", "-t", tid, "Enter")

        if not wait:
            threading.Thread(
                target=self._finish_tui_send_async,
                args=(tid, before, prompt, timeout),
                daemon=True,
            ).start()
            return 0, ""

        self._wait_tui_settle(tid, before=before, prompt=prompt, timeout=timeout)
        after = self.capture_logs(tid, tail=500)
        if self.registry.get(tid) is not None:
            self.registry.update(
                tid,
                state=ThreadState.IDLE.value if self.session_alive(tid) else ThreadState.STOPPED.value,
                pid=self.pane_pid(tid),
                pgid=self.pane_pid(tid),
                last_exit_code=0,
            )
        return 0, _extract_delta(before, after)

    def _finish_shell_send_async(
        self,
        tid: str,
        waiter: subprocess.Popen[bytes],
        before: str,
        timeout: float,
    ) -> None:
        try:
            self._finish_shell_send(tid, waiter, before, timeout)
        except Exception:
            pass

    def _finish_shell_send(
        self,
        tid: str,
        waiter: subprocess.Popen[bytes],
        before: str,
        timeout: float,
    ) -> tuple[int, str]:
        rc_file = self._artifact_path(tid, "rc")
        deadline = time.monotonic() + timeout
        rc = 0
        try:
            while time.monotonic() < deadline:
                if waiter.poll() is not None and rc_file.exists():
                    break
                if not self.session_alive(tid):
                    break
                time.sleep(0.05)
        finally:
            if waiter.poll() is None:
                waiter.terminate()
                try:
                    waiter.wait(timeout=1.0)
                except subprocess.TimeoutExpired:
                    waiter.kill()
        if rc_file.exists():
            try:
                rc = int(rc_file.read_text(encoding="utf-8").strip() or "0")
            except ValueError:
                rc = 0
        after = self.capture_logs(tid, tail=500)
        alive = self.session_alive(tid)
        if self.registry.get(tid) is not None:
            self.registry.update(
                tid,
                state=ThreadState.FAILED.value if rc != 0 else (ThreadState.IDLE.value if alive else ThreadState.STOPPED.value),
                pid=self.pane_pid(tid),
                pgid=self.pane_pid(tid),
                last_exit_code=rc,
            )
        return rc, _extract_delta(before, after)

    def _finish_tui_send_async(self, tid: str, before: str, prompt: str, timeout: float) -> None:
        try:
            self._wait_tui_settle(tid, before=before, prompt=prompt, timeout=timeout)
            self.capture_logs(tid, tail=500)
            if self.registry.get(tid) is not None:
                self.registry.update(
                    tid,
                    state=ThreadState.IDLE.value if self.session_alive(tid) else ThreadState.STOPPED.value,
                    pid=self.pane_pid(tid),
                    pgid=self.pane_pid(tid),
                    last_exit_code=0,
                )
        except Exception:
            pass

    def _send_acp_turn(
        self,
        rec: ThreadRecord,
        prompt: str,
        *,
        wait: bool,
        timeout: float,
    ) -> tuple[int, str]:
        tid = rec.thread_id
        chunks: list[str] = []

        def emit_text(text: str) -> None:
            if not text:
                return
            chunks.append(text)
            self.registry.append_log(tid, text)

        ev = threading.Event()
        with self._lock:
            self._turn_events[tid] = ev

        def worker() -> None:
            exit_code = 0
            new_state = ThreadState.IDLE.value
            self.registry.update(tid, state=ThreadState.RUNNING.value)
            try:
                with self._lock:
                    session = self._acp_sessions.get(tid)
                if session is None or not session.alive():
                    raw_cmd = rec.acp_cmd or os.environ.get("ZED_THREADS_ACP_CMD", "").strip()
                    if not raw_cmd:
                        raise RuntimeError("acp backend requires --acp-cmd or ZED_THREADS_ACP_CMD")
                    env = clean_agent_env(rec, self.bin_dir, self.state_dir)
                    session = AcpSubprocessSession(shlex.split(raw_cmd), rec.cwd, env, emit_text)
                    with self._lock:
                        self._acp_sessions[tid] = session
                    self.registry.update(tid, pid=session.pid, pgid=session.pid, backend_session_id=session.session_id)
                else:
                    session.set_on_output(emit_text)
                exit_code = session.prompt(prompt, timeout=timeout)
            except Exception as exc:
                emit_text(f"[error] {exc}\n")
                exit_code = 1
                new_state = ThreadState.FAILED.value
            finally:
                if self.registry.get(tid) is not None:
                    self.registry.update(tid, state=new_state, last_exit_code=exit_code)
                ev.set()

        threading.Thread(target=worker, daemon=True).start()
        if not wait:
            return 0, ""
        ev.wait(timeout)
        return 0, "".join(chunks)

    def stop_thread(self, rec: ThreadRecord) -> None:
        tid = rec.thread_id
        try:
            self.capture_logs(tid, tail=0)
        except Exception:
            pass
        if rec.state == ThreadState.RUNNING.value and self.registry.get(tid) is not None:
            self.registry.update(tid, state=ThreadState.STOPPING.value)

        with self._lock:
            acp = self._acp_sessions.pop(tid, None)
        if acp is not None:
            acp.close()

        self._tmux("kill-session", "-t", tid)
        if rec.pid and rec.pid != os.getpid():
            kill_process_group(rec.pid, rec.pgid)

        for suffix in ("bashrc", "rc", "init_rc", "entry.sh"):
            try:
                self._artifact_path(tid, suffix).unlink()
            except FileNotFoundError:
                pass

    def shutdown_all(self) -> None:
        with self._lock:
            for tid in list(self._acp_sessions):
                acp = self._acp_sessions.pop(tid, None)
                if acp:
                    acp.close()

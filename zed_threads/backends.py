from __future__ import annotations

import glob
import grp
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
from dataclasses import dataclass
from typing import Any, Callable, Protocol

from .model import BackendKind, ThreadRecord, ThreadRegistry, ThreadState


class AcpSink(Protocol):
    cwd: str
    supports_terminal: bool

    def request(self, method: str, params: dict[str, Any], timeout: float = 30.0) -> dict[str, Any]: ...
    def notify(self, method: str, params: dict[str, Any]) -> None: ...


def child_env(record: ThreadRecord, bin_dir: pathlib.Path, state_dir: pathlib.Path) -> dict[str, str]:
    env = os.environ.copy()
    env["ZED_THREAD_ID"] = record.thread_id
    env["ZED_THREADS_STATE_DIR"] = str(state_dir)
    current_path = env.get("PATH", "")
    bin_str = str(bin_dir)
    parts = [p for p in current_path.split(os.pathsep) if p and p != bin_str]
    env["PATH"] = os.pathsep.join([bin_str] + parts)
    return env


def kill_process_group(pid: int | None, pgid: int | None) -> None:
    target = pgid or pid
    if not target:
        return
    for sig, wait_s in ((signal.SIGTERM, 1.2), (signal.SIGKILL, 0.3)):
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


def resolve_agy_command(state_dir: pathlib.Path) -> list[str]:
    par_env = os.environ.get("AGY_PAR", "").strip()
    par_path: pathlib.Path | None = pathlib.Path(par_env).expanduser() if par_env else None
    if not par_path or not par_path.exists():
        candidates = sorted(
            glob.glob(os.path.expanduser("~/.local/share/antigravity-acp/*/agy_acp_server.par")),
            reverse=True,
        )
        if not candidates:
            raise RuntimeError("agy_acp_server.par not found; set AGY_PAR or install antigravity-acp")
        par_path = pathlib.Path(candidates[0])

    needs_nobody_shim = False
    try:
        grp.getgrnam("nobody")
    except KeyError:
        needs_nobody_shim = True

    bwrap = shutil.which("bwrap")
    if needs_nobody_shim and bwrap:
        group_file = state_dir / "group.nobody"
        passwd_file = state_dir / "passwd.nobody"
        if not group_file.exists():
            raw_group = pathlib.Path("/etc/group").read_text(encoding="utf-8")
            if "nobody:" not in raw_group:
                raw_group = raw_group.rstrip("\n") + "\nnobody:x:65534:\n"
            group_file.write_text(raw_group, encoding="utf-8")
        if not passwd_file.exists():
            raw_passwd = pathlib.Path("/etc/passwd").read_text(encoding="utf-8")
            if "nobody:" not in raw_passwd:
                raw_passwd = raw_passwd.rstrip("\n") + "\nnobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\n"
            passwd_file.write_text(raw_passwd, encoding="utf-8")
        # Debian lacks a literal "nobody" group name while agy drops privileges by name lookup.
        return [
            bwrap,
            "--dev-bind",
            "/",
            "/",
            "--bind",
            str(group_file),
            "/etc/group",
            "--bind",
            str(passwd_file),
            "/etc/passwd",
            "--",
            str(par_path),
        ]

    return [str(par_path)]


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
    """Persistent ACP JSON-RPC 2.0 worker process (used by agy and generic acp backends)."""

    def __init__(
        self,
        cmd: list[str],
        cwd: str,
        env: dict[str, str],
        on_output: Callable[[str], None],
        on_tool: Callable[[str], None] | None = None,
    ) -> None:
        self.cmd = cmd
        self.cwd = cwd
        self.env = env
        self.on_output = on_output
        self.on_tool = on_tool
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
        self._reader = threading.Thread(target=self._read_stdout, daemon=True)
        self._err_reader = threading.Thread(target=self._read_stderr, daemon=True)
        self._reader.start()
        self._err_reader.start()
        self._initialize()

    @property
    def pid(self) -> int:
        return self._proc.pid

    @property
    def pgid(self) -> int:
        return self._proc.pid

    def alive(self) -> bool:
        return self._proc.poll() is None and not self._closed

    def set_callbacks(
        self,
        on_output: Callable[[str], None],
        on_tool: Callable[[str], None] | None = None,
    ) -> None:
        self.on_output = on_output
        self.on_tool = on_tool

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
            title = upd.get("title", "")
            if self.on_tool:
                self.on_tool(title)
            else:
                self.on_output(f"\n[tool] {title}\n")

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
                path = pathlib.Path(params["path"])
                content = path.read_text(encoding="utf-8", errors="replace")
                line = int(params.get("line") or 1)
                limit = params.get("limit")
                if line > 1 or limit is not None:
                    lines = content.splitlines(keepends=True)
                    start = max(0, line - 1)
                    end = start + int(limit) if limit is not None else None
                    content = "".join(lines[start:end])
                self._reply(rid, {"content": content})
                return

            if method == "fs/write_text_file":
                path = pathlib.Path(params["path"])
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(params.get("content", ""), encoding="utf-8")
                self._reply(rid, {})
                return

            if method == "terminal/create":
                cmd = params["command"]
                args = params.get("args") or []
                term_cwd = params.get("cwd") or self.cwd
                term_env = self.env.copy()
                for item in params.get("env") or []:
                    if isinstance(item, dict) and "name" in item and "value" in item:
                        term_env[str(item["name"])] = str(item["value"])
                proc = subprocess.Popen(
                    [cmd, *args],
                    cwd=term_cwd,
                    env=term_env,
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

            if method == "terminal/kill":
                term = self._terms.get(params.get("terminalId", ""))
                if term and term.proc.poll() is None:
                    kill_process_group(term.proc.pid, term.proc.pid)
                self._reply(rid, {})
                return

            if method == "terminal/release":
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
                "clientCapabilities": {
                    "fs": {"readTextFile": True, "writeTextFile": True},
                    "terminal": True,
                },
                "clientInfo": {"name": "zed-threads-hub", "version": "0.1.0"},
            },
            timeout=30.0,
        )
        res = self._request("session/new", {"cwd": self.cwd, "mcpServers": []}, timeout=30.0)
        self.session_id = res.get("sessionId") or f"acp_{uuid.uuid4().hex[:8]}"

    def prompt(self, text: str, timeout: float = 300.0) -> int:
        if not self.session_id:
            raise RuntimeError("ACP session not initialized")
        self._request(
            "session/prompt",
            {"sessionId": self.session_id, "prompt": [{"type": "text", "text": text}]},
            timeout=timeout,
        )
        self.on_output("\n")
        return 0

    def close(self) -> None:
        self._closed = True
        for tid in list(self._terms):
            term = self._terms.pop(tid, None)
            if term and term.proc.poll() is None:
                kill_process_group(term.proc.pid, term.proc.pid)
        kill_process_group(self._proc.pid, self._proc.pid)


@dataclass(frozen=True)
class CliCommandSpec:
    binary: str
    first_args: Callable[[str, str], list[str]]
    resume_args: Callable[[str, str], list[str]]


def _claude_first(prompt: str, session_id: str) -> list[str]:
    return ["-p", prompt, "--output-format", "text", "--session-id", session_id]


def _claude_resume(prompt: str, session_id: str) -> list[str]:
    return ["-p", prompt, "--output-format", "text", "--resume", session_id]


def _codex_args(prompt: str, _session_id: str) -> list[str]:
    return ["exec", prompt]


def _opencode_args(prompt: str, _session_id: str) -> list[str]:
    return ["run", prompt]


CLI_SPECS: dict[str, CliCommandSpec] = {
    BackendKind.CLAUDE.value: CliCommandSpec("claude", _claude_first, _claude_resume),
    BackendKind.CODEX.value: CliCommandSpec("codex", _codex_args, _codex_args),
    BackendKind.OPENCODE.value: CliCommandSpec("opencode", _opencode_args, _opencode_args),
}


def _send_sink_chunk(sink: AcpSink | None, kind: str, text: str) -> None:
    if sink is None or not text:
        return
    try:
        sink.notify(
            "session/update",
            {
                "update": {
                    "sessionUpdate": kind,
                    "content": {"type": "text", "text": text},
                }
            },
        )
    except Exception:
        pass


def _send_sink_tool(sink: AcpSink | None, call_id: str, title: str, status: str = "completed") -> None:
    if sink is None:
        return
    try:
        sink.notify(
            "session/update",
            {
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": call_id,
                    "title": title,
                    "kind": "other",
                    "status": status,
                }
            },
        )
    except Exception:
        pass


class BackendManager:
    def __init__(self, registry: ThreadRegistry, bin_dir: pathlib.Path, state_dir: pathlib.Path) -> None:
        self.registry = registry
        self.bin_dir = bin_dir
        self.state_dir = state_dir
        self._lock = threading.RLock()
        self._procs: dict[str, subprocess.Popen[str]] = {}
        self._acp_sessions: dict[str, AcpSubprocessSession] = {}
        self._turn_events: dict[str, threading.Event] = {}

    def start_turn(
        self,
        thread_id: str,
        prompt: str,
        *,
        sink_getter: Callable[[str], AcpSink | None],
        from_zed_composer: bool = False,
        on_done: Callable[[ThreadRecord, str], None] | None = None,
    ) -> threading.Event:
        done_ev = threading.Event()
        with self._lock:
            self._turn_events[thread_id] = done_ev

        def worker() -> None:
            rec = self.registry.get(thread_id)
            if rec is None:
                done_ev.set()
                return
            turn_chunks: list[str] = []
            sink = sink_getter(thread_id)

            self.registry.append_event(thread_id, {"type": "user", "text": prompt})
            if sink is not None and not from_zed_composer:
                _send_sink_chunk(sink, "user_message_chunk", prompt)

            def emit_text(text: str, *, mirror_to_sink: bool = True) -> None:
                if not text:
                    return
                turn_chunks.append(text)
                self.registry.append_log(thread_id, text)
                self.registry.append_event(thread_id, {"type": "agent", "text": text})
                if mirror_to_sink:
                    active_sink = sink_getter(thread_id)
                    _send_sink_chunk(active_sink, "agent_message_chunk", text)

            def emit_tool(title: str) -> None:
                line = f"\n[tool] {title}\n"
                turn_chunks.append(line)
                self.registry.append_log(thread_id, line)
                self.registry.append_event(thread_id, {"type": "tool", "title": title})
                active_sink = sink_getter(thread_id)
                _send_sink_tool(active_sink, f"tool_{uuid.uuid4().hex[:8]}", title)

            self.registry.update(thread_id, state=ThreadState.RUNNING.value)
            exit_code = 0
            new_state = ThreadState.IDLE.value
            try:
                if rec.backend == BackendKind.SHELL.value:
                    exit_code = self._run_shell(rec, prompt, emit_text, sink_getter)
                elif rec.backend in (BackendKind.AGY.value, BackendKind.ACP.value):
                    exit_code = self._run_acp(rec, prompt, emit_text, emit_tool)
                elif rec.backend in CLI_SPECS:
                    exit_code = self._run_cli_spec(rec, CLI_SPECS[rec.backend], prompt, emit_text)
                else:
                    raise RuntimeError(f"Unsupported backend: {rec.backend}")
                if exit_code != 0:
                    new_state = ThreadState.FAILED.value
            except Exception as exc:
                emit_text(f"[error] {exc}\n")
                exit_code = 1
                new_state = ThreadState.FAILED.value
            finally:
                with self._lock:
                    self._procs.pop(thread_id, None)
                current = self.registry.get(thread_id)
                if current is not None:
                    if current.state == ThreadState.STOPPING.value:
                        new_state = ThreadState.STOPPED.value
                    updated = self.registry.update(
                        thread_id,
                        state=new_state,
                        pid=self._active_pid(thread_id),
                        pgid=self._active_pid(thread_id),
                        last_exit_code=exit_code,
                    )
                    if on_done:
                        on_done(updated, "".join(turn_chunks))
                done_ev.set()

        threading.Thread(target=worker, daemon=True).start()
        return done_ev

    def _active_pid(self, thread_id: str) -> int | None:
        with self._lock:
            acp = self._acp_sessions.get(thread_id)
            if acp and acp.alive():
                return acp.pid
            proc = self._procs.get(thread_id)
            if proc and proc.poll() is None:
                return proc.pid
        return None

    def wait_turn(self, thread_id: str, timeout: float | None = None) -> bool:
        with self._lock:
            ev = self._turn_events.get(thread_id)
        if ev is None:
            return True
        return ev.wait(timeout)

    def _run_shell(
        self,
        rec: ThreadRecord,
        prompt: str,
        emit_text: Callable[..., None],
        sink_getter: Callable[[str], AcpSink | None],
    ) -> int:
        env = child_env(rec, self.bin_dir, self.state_dir)
        sink = sink_getter(rec.thread_id)
        if sink is not None and sink.supports_terminal:
            try:
                return self._run_shell_via_zed_sink(rec, prompt, env, emit_text, sink)
            except Exception as exc:
                emit_text(f"[acp-terminal fallback] {exc}\n")

        proc = subprocess.Popen(
            ["/bin/bash", "-c", prompt],
            cwd=rec.cwd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            bufsize=1,
            start_new_session=True,
        )
        with self._lock:
            self._procs[rec.thread_id] = proc
        self.registry.update(rec.thread_id, pid=proc.pid, pgid=proc.pid)
        assert proc.stdout is not None
        for line in proc.stdout:
            emit_text(line)
        return proc.wait()

    def _run_shell_via_zed_sink(
        self,
        rec: ThreadRecord,
        prompt: str,
        env: dict[str, str],
        emit_text: Callable[..., None],
        sink: AcpSink,
    ) -> int:
        acp_env = [
            {"name": "ZED_THREAD_ID", "value": env["ZED_THREAD_ID"]},
            {"name": "ZED_THREADS_STATE_DIR", "value": env["ZED_THREADS_STATE_DIR"]},
            {"name": "PATH", "value": env["PATH"]},
        ]
        term_res = sink.request(
            "terminal/create",
            {
                "command": "/bin/bash",
                "args": ["-c", prompt],
                "env": acp_env,
                "cwd": rec.cwd,
                "outputByteLimit": 400000,
            },
            timeout=20.0,
        )
        term_id = term_res.get("terminalId")
        if not term_id:
            raise RuntimeError("Zed terminal/create returned no terminalId")

        self.registry.append_terminal_id(rec.thread_id, term_id)
        call_id = f"{rec.thread_id}_{term_id}"
        sink.notify(
            "session/update",
            {
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": call_id,
                    "title": f"[{rec.thread_id}] $ {prompt}",
                    "kind": "execute",
                    "status": "in_progress",
                    "content": [{"type": "terminal", "terminalId": term_id}],
                }
            },
        )

        last_len = 0
        exit_code = 0
        while True:
            current = self.registry.get(rec.thread_id)
            if current is None or current.state == ThreadState.STOPPING.value:
                break
            out = sink.request("terminal/output", {"terminalId": term_id}, timeout=20.0)
            full_text = out.get("output") or ""
            if len(full_text) > last_len:
                emit_text(full_text[last_len:], mirror_to_sink=False)
                last_len = len(full_text)
            exit_status = out.get("exitStatus")
            if exit_status is not None:
                exit_code = int(exit_status.get("exitCode") or 0)
                break
            time.sleep(0.15)

        sink.request("terminal/wait_for_exit", {"terminalId": term_id}, timeout=20.0)
        final_out = sink.request("terminal/output", {"terminalId": term_id}, timeout=20.0)
        full_text = final_out.get("output") or ""
        if len(full_text) > last_len:
            emit_text(full_text[last_len:], mirror_to_sink=False)

        sink.notify(
            "session/update",
            {
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": call_id,
                    "status": "completed" if exit_code == 0 else "failed",
                }
            },
        )
        return exit_code

    def _run_acp(
        self,
        rec: ThreadRecord,
        prompt: str,
        emit_text: Callable[..., None],
        emit_tool: Callable[[str], None],
    ) -> int:
        with self._lock:
            session = self._acp_sessions.get(rec.thread_id)
        if session is None or not session.alive():
            if rec.backend == BackendKind.AGY.value:
                cmd = resolve_agy_command(self.state_dir)
            else:
                raw_cmd = rec.acp_cmd or os.environ.get("ZED_THREADS_ACP_CMD", "").strip()
                if not raw_cmd:
                    raise RuntimeError("acp backend requires --acp-cmd or ZED_THREADS_ACP_CMD")
                cmd = shlex.split(raw_cmd)
            env = child_env(rec, self.bin_dir, self.state_dir)
            session = AcpSubprocessSession(cmd, rec.cwd, env, emit_text, emit_tool)
            with self._lock:
                self._acp_sessions[rec.thread_id] = session
            self.registry.update(
                rec.thread_id,
                pid=session.pid,
                pgid=session.pgid,
                backend_session_id=session.session_id,
            )
        else:
            session.set_callbacks(emit_text, emit_tool)
        return session.prompt(prompt)

    def _run_cli_spec(
        self,
        rec: ThreadRecord,
        spec: CliCommandSpec,
        prompt: str,
        emit_text: Callable[..., None],
    ) -> int:
        binary = shutil.which(spec.binary)
        if not binary:
            raise RuntimeError(f"{spec.binary} binary not found on PATH")
        is_first = not rec.backend_session_id
        session_id = rec.backend_session_id or str(uuid.uuid4())
        if is_first:
            self.registry.update(rec.thread_id, backend_session_id=session_id)
        args = spec.first_args(prompt, session_id) if is_first else spec.resume_args(prompt, session_id)
        env = child_env(rec, self.bin_dir, self.state_dir)
        proc = subprocess.Popen(
            [binary, *args],
            cwd=rec.cwd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            bufsize=1,
            start_new_session=True,
        )
        with self._lock:
            self._procs[rec.thread_id] = proc
        self.registry.update(rec.thread_id, pid=proc.pid, pgid=proc.pid)
        assert proc.stdout is not None
        for line in proc.stdout:
            emit_text(line)
        return proc.wait()

    def stop_thread(self, rec: ThreadRecord, sink_getter: Callable[[str], AcpSink | None]) -> None:
        if rec.state == ThreadState.RUNNING.value:
            self.registry.update(rec.thread_id, state=ThreadState.STOPPING.value)

        with self._lock:
            acp = self._acp_sessions.pop(rec.thread_id, None)
            proc = self._procs.pop(rec.thread_id, None)

        if acp is not None:
            acp.close()
        if proc is not None and proc.poll() is None:
            kill_process_group(proc.pid, proc.pid)
        elif rec.pid:
            kill_process_group(rec.pid, rec.pgid)

        sink = sink_getter(rec.thread_id)
        if sink is not None:
            for term_id in rec.zed_terminal_ids:
                try:
                    sink.request("terminal/kill", {"terminalId": term_id}, timeout=5.0)
                except Exception:
                    pass
                try:
                    sink.request("terminal/release", {"terminalId": term_id}, timeout=5.0)
                except Exception:
                    pass
                try:
                    sink.notify(
                        "session/update",
                        {
                            "update": {
                                "sessionUpdate": "tool_call_update",
                                "toolCallId": f"{rec.thread_id}_{term_id}",
                                "status": "completed",
                            }
                        },
                    )
                except Exception:
                    pass
            try:
                sink.notify(
                    "session/update",
                    {
                        "update": {
                            "sessionUpdate": "session_info_update",
                            "title": f"[deleted] {rec.title}",
                        }
                    },
                )
            except Exception:
                pass
            _send_sink_chunk(sink, "agent_message_chunk", "\n[Thread deleted]\n")

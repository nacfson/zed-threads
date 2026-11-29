from __future__ import annotations

import collections
import fcntl
import glob
import itertools
import json
import os
import pathlib
import shlex
import socket
import subprocess
import sys
import threading
import time
from typing import Any

from .backends import BackendManager
from .model import (
    BackendKind,
    ThreadRecord,
    ThreadRegistry,
    resolve_bin_dir,
    resolve_state_dir,
)
from .zed_bin import trigger_zed_agent_panel


def socket_path(state_dir: pathlib.Path) -> pathlib.Path:
    return state_dir / "hub.sock"


def pid_path(state_dir: pathlib.Path) -> pathlib.Path:
    return state_dir / "hub.pid"


def lock_path(state_dir: pathlib.Path) -> pathlib.Path:
    return state_dir / "hub.lock"


def _default_interactive_backend() -> str:
    if os.environ.get("AGY_PAR") or glob.glob(
        os.path.expanduser("~/.local/share/antigravity-acp/*/agy_acp_server.par")
    ):
        return BackendKind.AGY.value
    return BackendKind.SHELL.value


class RemoteAcpBridge:
    def __init__(self, bridge_id: str, cwd: str, supports_terminal: bool, sock: socket.socket) -> None:
        self.bridge_id = bridge_id
        self.cwd = os.path.realpath(cwd) if cwd else ""
        self.supports_terminal = supports_terminal
        self._sock = sock
        self._wlock = threading.Lock()
        self._cv = threading.Condition()
        self._ids = itertools.count(1)
        self._pending: dict[int, dict[str, Any]] = {}
        self.sessions: set[str] = set()
        self.closed = False

    def _send(self, payload: dict[str, Any]) -> None:
        line = (json.dumps(payload, separators=(",", ":")) + "\n").encode("utf-8")
        with self._wlock:
            if self.closed:
                raise RuntimeError("ACP bridge disconnected")
            self._sock.sendall(line)

    def notify(self, session_id: str, method: str, params: dict[str, Any]) -> None:
        merged = dict(params)
        merged["sessionId"] = session_id
        self._send({"kind": "acp_notify", "sessionId": session_id, "method": method, "params": merged})

    def request(
        self,
        session_id: str,
        method: str,
        params: dict[str, Any],
        timeout: float = 30.0,
    ) -> dict[str, Any]:
        rid = next(self._ids)
        merged = dict(params)
        merged["sessionId"] = session_id
        with self._cv:
            self._pending[rid] = {"done": False}
        self._send(
            {
                "kind": "acp_request",
                "id": rid,
                "sessionId": session_id,
                "method": method,
                "params": merged,
            }
        )
        deadline = time.monotonic() + timeout
        with self._cv:
            while not self._pending[rid]["done"]:
                if self.closed:
                    self._pending.pop(rid, None)
                    raise RuntimeError("ACP bridge disconnected")
                left = deadline - time.monotonic()
                if left <= 0:
                    self._pending.pop(rid, None)
                    raise TimeoutError(f"ACP bridge timeout on {method}")
                self._cv.wait(min(left, 0.5))
            entry = self._pending.pop(rid)
        if entry.get("error"):
            raise RuntimeError(f"ACP bridge {method} failed: {entry['error']}")
        return entry.get("result") or {}

    def resolve(self, msg: dict[str, Any]) -> None:
        rid = msg.get("id")
        with self._cv:
            entry = self._pending.get(rid)
            if entry is None:
                return
            entry["result"] = msg.get("result")
            entry["error"] = msg.get("error")
            entry["done"] = True
            self._cv.notify_all()

    def close(self) -> None:
        with self._cv:
            self.closed = True
            self._cv.notify_all()
        try:
            self._sock.close()
        except OSError:
            pass


class ThreadSessionSink:
    def __init__(self, bridge: RemoteAcpBridge, session_id: str) -> None:
        self._bridge = bridge
        self.session_id = session_id
        self.cwd = bridge.cwd
        self.supports_terminal = bridge.supports_terminal

    def request(self, method: str, params: dict[str, Any], timeout: float = 30.0) -> dict[str, Any]:
        return self._bridge.request(self.session_id, method, params, timeout=timeout)

    def notify(self, method: str, params: dict[str, Any]) -> None:
        self._bridge.notify(self.session_id, method, params)


class ThreadHubDaemon:
    def __init__(
        self,
        state_dir: pathlib.Path | None = None,
        bin_dir: pathlib.Path | None = None,
    ) -> None:
        self.state_dir = resolve_state_dir(state_dir)
        self.state_dir.mkdir(parents=True, exist_ok=True)
        self.bin_dir = bin_dir or resolve_bin_dir()
        self.registry = ThreadRegistry(self.state_dir)
        self.backends = BackendManager(self.registry, self.bin_dir, self.state_dir)
        self._bridge_lock = threading.RLock()
        self._bridges: dict[str, RemoteAcpBridge] = {}
        self._thread_sinks: dict[str, ThreadSessionSink] = {}
        self._pending_ui_claims: collections.deque[tuple[str, bool]] = collections.deque()
        self._ui_claim_events: dict[str, threading.Event] = {}
        self._bridge_seq = itertools.count(1)
        self._srv: socket.socket | None = None
        self._stop_event = threading.Event()

    def _get_thread_sink(self, thread_id: str) -> ThreadSessionSink | None:
        with self._bridge_lock:
            sink = self._thread_sinks.get(thread_id)
            if sink is not None and sink._bridge.closed:
                self._thread_sinks.pop(thread_id, None)
                return None
            return sink

    def _enqueue_ui_claim(self, thread_id: str, has_prompt: bool) -> threading.Event:
        with self._bridge_lock:
            ev = threading.Event()
            self._ui_claim_events[thread_id] = ev
            self._pending_ui_claims = collections.deque(
                (tid, hp) for (tid, hp) in self._pending_ui_claims if tid != thread_id
            )
            self._pending_ui_claims.append((thread_id, has_prompt))
            return ev

    def _claim_ui_session(self, bridge_id: str, cwd: str) -> dict[str, Any]:
        norm_cwd = os.path.realpath(cwd) if cwd else ""
        with self._bridge_lock:
            bridge = self._bridges.get(bridge_id)
            chosen_tid: str | None = None
            chosen_has_prompt = False

            kept: list[tuple[str, bool]] = []
            for tid, has_prompt in self._pending_ui_claims:
                rec = self.registry.get(tid)
                if rec is None:
                    continue
                if chosen_tid is None and norm_cwd and os.path.realpath(rec.cwd) == norm_cwd:
                    chosen_tid = tid
                    chosen_has_prompt = has_prompt
                else:
                    kept.append((tid, has_prompt))

            if chosen_tid is None and kept:
                chosen_tid, chosen_has_prompt = kept.pop(0)

            self._pending_ui_claims = collections.deque(kept)

            if chosen_tid is None:
                rec = self.registry.create(
                    title="interactive",
                    backend=_default_interactive_backend(),
                    cwd=os.path.abspath(cwd or os.getcwd()),
                )
                chosen_tid = rec.thread_id
                chosen_has_prompt = True  # Keep manually clicked empty drafts clean.
            else:
                rec = self.registry.get(chosen_tid)
                assert rec is not None

            if bridge is not None and not bridge.closed:
                bridge.sessions.add(chosen_tid)
                self._thread_sinks[chosen_tid] = ThreadSessionSink(bridge, chosen_tid)
            updated = self.registry.update(chosen_tid, ui_bound=bridge is not None)
            events = self.registry.read_events(chosen_tid)
            return {
                "ok": True,
                "thread": updated.to_dict(),
                "events": events,
                "has_prompt": chosen_has_prompt,
            }

    def _mark_ui_session_ready(self, thread_id: str) -> dict[str, Any]:
        with self._bridge_lock:
            ev = self._ui_claim_events.get(thread_id)
            if ev is not None:
                ev.set()
        return {"ok": True}

    def _trigger_and_wait_ui(self, thread_id: str, has_prompt: bool, timeout: float = 3.5) -> bool:
        ev = self._enqueue_ui_claim(thread_id, has_prompt)
        try:
            trigger_zed_agent_panel("zed://agent")
        except Exception:
            return False
        return ev.wait(timeout)

    def _handle_rpc(self, req: dict[str, Any]) -> dict[str, Any]:
        op = req.get("op")
        if op == "ping":
            return {"ok": True, "pid": os.getpid(), "state_dir": str(self.state_dir)}

        if op == "shutdown":
            threading.Timer(0.05, self.stop).start()
            return {"ok": True}

        if op == "claim_ui_session":
            return self._claim_ui_session(str(req.get("bridge_id") or ""), str(req.get("cwd") or ""))

        if op == "ui_session_ready":
            return self._mark_ui_session_ready(str(req.get("thread_id") or ""))

        if op == "open_ui":
            tid = str(req.get("thread_id") or "")
            rec = self.registry.get(tid)
            if rec is None:
                return {"ok": False, "error": f"thread not found: {tid}"}
            if self._get_thread_sink(tid) is None:
                self._trigger_and_wait_ui(tid, has_prompt=False)
            updated = self.registry.get(tid) or rec
            return {"ok": True, "thread": updated.to_dict()}

        if op == "create":
            backend = str(req.get("backend") or BackendKind.SHELL.value)
            cwd = os.path.abspath(str(req.get("cwd") or os.getcwd()))
            title = str(req.get("title") or "").strip()
            prompt = req.get("prompt")
            parent_id = req.get("parent_thread_id") or None
            acp_cmd = req.get("acp_cmd") or None
            wait = bool(req.get("wait", False))
            open_ui = bool(req.get("open_ui", False))
            has_prompt = isinstance(prompt, str) and bool(prompt.strip())
            if not title and has_prompt:
                title = str(prompt).strip().splitlines()[0][:60]
            rec = self.registry.create(
                title=title,
                backend=backend,
                cwd=cwd,
                parent_thread_id=parent_id,
                acp_cmd=acp_cmd,
            )

            if open_ui:
                self._trigger_and_wait_ui(rec.thread_id, has_prompt=has_prompt)

            turn_output = ""
            if has_prompt:
                box: dict[str, str] = {}

                def _capture(_updated: ThreadRecord, text: str) -> None:
                    box["output"] = text

                ev = self.backends.start_turn(
                    rec.thread_id,
                    str(prompt),
                    sink_getter=self._get_thread_sink,
                    on_done=_capture,
                )
                if wait:
                    timeout = float(req.get("timeout") or 300.0)
                    ev.wait(timeout)
                    turn_output = box.get("output", "")
            rec = self.registry.get(rec.thread_id) or rec
            return {"ok": True, "thread": rec.to_dict(), "output": turn_output}

        if op == "list":
            threads = self.registry.list(cwd=req.get("cwd"), state=req.get("state"))
            return {"ok": True, "threads": [t.to_dict() for t in threads]}

        if op == "get":
            tid = str(req.get("thread_id") or "")
            rec = self.registry.get(tid)
            if rec is None:
                return {"ok": False, "error": f"thread not found: {tid}"}
            return {"ok": True, "thread": rec.to_dict()}

        if op == "send":
            tid = str(req.get("thread_id") or "")
            prompt = str(req.get("prompt") or "")
            wait = bool(req.get("wait", True))
            from_zed_composer = bool(req.get("from_zed_composer", False))
            rec = self.registry.get(tid)
            if rec is None:
                return {"ok": False, "error": f"thread not found: {tid}"}
            if not prompt.strip():
                return {"ok": False, "error": "prompt must not be empty"}
            box: dict[str, str] = {}

            def _capture(_updated: ThreadRecord, text: str) -> None:
                box["output"] = text

            ev = self.backends.start_turn(
                tid,
                prompt,
                sink_getter=self._get_thread_sink,
                from_zed_composer=from_zed_composer,
                on_done=_capture,
            )
            if wait:
                timeout = float(req.get("timeout") or 300.0)
                ev.wait(timeout)
            updated = self.registry.get(tid) or rec
            return {"ok": True, "thread": updated.to_dict(), "output": box.get("output", "")}

        if op == "logs":
            tid = str(req.get("thread_id") or "")
            tail = int(req.get("tail", 100))
            rec = self.registry.get(tid)
            if rec is None:
                return {"ok": False, "error": f"thread not found: {tid}"}
            return {"ok": True, "thread_id": tid, "logs": self.registry.read_logs(tid, tail=tail)}

        if op == "delete":
            raw_ids = req.get("thread_ids")
            if raw_ids is None and req.get("thread_id"):
                raw_ids = [req["thread_id"]]
            thread_ids = [str(x) for x in (raw_ids or []) if str(x).strip()]
            cascade = bool(req.get("cascade", True))
            force = bool(req.get("force", False))
            if not thread_ids:
                return {"ok": False, "error": "thread_id required"}

            expanded: list[str] = []
            not_found: list[str] = []
            seen: set[str] = set()
            for tid in thread_ids:
                if self.registry.get(tid) is None:
                    not_found.append(tid)
                    continue
                group = [tid] + (self.registry.cascade_children(tid) if cascade else [])
                # Stop children before parents so descendant workers don't outlive cleanup.
                for item in reversed(group):
                    if item not in seen:
                        seen.add(item)
                        expanded.append(item)

            for tid in expanded:
                rec = self.registry.get(tid)
                if rec is not None:
                    self.backends.stop_thread(rec, self._get_thread_sink)
                with self._bridge_lock:
                    self._thread_sinks.pop(tid, None)
                    ev = self._ui_claim_events.pop(tid, None)
                    if ev is not None:
                        ev.set()
            deleted = self.registry.remove(expanded)
            ok = force or not not_found
            resp: dict[str, Any] = {"ok": ok, "deleted": deleted, "not_found": not_found}
            if not ok:
                resp["error"] = f"thread not found: {', '.join(not_found)}"
            return resp

        return {"ok": False, "error": f"unknown op: {op}"}

    def _serve_client(self, conn: socket.socket) -> None:
        bridge: RemoteAcpBridge | None = None
        try:
            reader = conn.makefile("r", encoding="utf-8", errors="replace")
            first_line = reader.readline()
            if not first_line:
                return
            req = json.loads(first_line)
            if req.get("op") == "attach_acp_bridge":
                bridge_id = f"bridge_{next(self._bridge_seq)}"
                bridge = RemoteAcpBridge(
                    bridge_id=bridge_id,
                    cwd=str(req.get("cwd") or ""),
                    supports_terminal=bool(req.get("supports_terminal", False)),
                    sock=conn,
                )
                with self._bridge_lock:
                    self._bridges[bridge_id] = bridge
                bridge._send({"ok": True, "bridge_id": bridge_id})
                for raw in reader:
                    raw = raw.strip()
                    if not raw:
                        continue
                    try:
                        msg = json.loads(raw)
                    except json.JSONDecodeError:
                        continue
                    if msg.get("kind") == "acp_response":
                        bridge.resolve(msg)
                return

            resp = self._handle_rpc(req)
            conn.sendall((json.dumps(resp, separators=(",", ":")) + "\n").encode("utf-8"))
        except Exception as exc:
            if bridge is None:
                try:
                    err = {"ok": False, "error": str(exc)}
                    conn.sendall((json.dumps(err) + "\n").encode("utf-8"))
                except OSError:
                    pass
        finally:
            if bridge is not None:
                bridge.close()
                with self._bridge_lock:
                    self._bridges.pop(bridge.bridge_id, None)
                    for sid in bridge.sessions:
                        sink = self._thread_sinks.get(sid)
                        if sink is not None and sink._bridge is bridge:
                            self._thread_sinks.pop(sid, None)
                            if self.registry.get(sid) is not None:
                                self.registry.update(sid, ui_bound=False)
            else:
                try:
                    conn.close()
                except OSError:
                    pass

    def serve_forever(self) -> None:
        sock = socket_path(self.state_dir)
        if sock.exists():
            sock.unlink()
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(str(sock))
        os.chmod(sock, 0o600)
        srv.listen(64)
        srv.settimeout(0.5)
        self._srv = srv
        pid_path(self.state_dir).write_text(f"{os.getpid()}\n", encoding="utf-8")
        try:
            while not self._stop_event.is_set():
                try:
                    client, _ = srv.accept()
                except TimeoutError:
                    continue
                except OSError:
                    break
                threading.Thread(target=self._serve_client, args=(client,), daemon=True).start()
        finally:
            try:
                srv.close()
            except OSError:
                pass
            try:
                sock.unlink()
            except OSError:
                pass
            try:
                pid_path(self.state_dir).unlink()
            except OSError:
                pass

    def stop(self) -> None:
        self._stop_event.set()
        if self._srv is not None:
            try:
                self._srv.close()
            except OSError:
                pass


def rpc_call(
    payload: dict[str, Any],
    *,
    state_dir: pathlib.Path | None = None,
    timeout: float = 310.0,
    autostart: bool = True,
) -> dict[str, Any]:
    sdir = resolve_state_dir(state_dir)
    if autostart:
        ensure_daemon(sdir)
    sock_file = socket_path(sdir)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(timeout)
        client.connect(str(sock_file))
        client.sendall((json.dumps(payload, separators=(",", ":")) + "\n").encode("utf-8"))
        reader = client.makefile("r", encoding="utf-8", errors="replace")
        line = reader.readline()
        if not line:
            raise RuntimeError("Empty response from zed-threads hub")
        return json.loads(line)


def ping_daemon(state_dir: pathlib.Path) -> bool:
    sock_file = socket_path(state_dir)
    if not sock_file.exists():
        return False
    try:
        resp = rpc_call({"op": "ping"}, state_dir=state_dir, timeout=1.0, autostart=False)
        return bool(resp.get("ok"))
    except OSError:
        return False


def ensure_daemon(state_dir: pathlib.Path | None = None) -> pathlib.Path:
    sdir = resolve_state_dir(state_dir)
    sdir.mkdir(parents=True, exist_ok=True)
    if ping_daemon(sdir):
        return sdir

    with open(lock_path(sdir), "w", encoding="utf-8") as lock_fh:
        fcntl.flock(lock_fh.fileno(), fcntl.LOCK_EX)
        if ping_daemon(sdir):
            return sdir
        sock_file = socket_path(sdir)
        if sock_file.exists():
            try:
                sock_file.unlink()
            except OSError:
                pass

        env = os.environ.copy()
        env["ZED_THREADS_STATE_DIR"] = str(sdir)
        pkg_parent = str(pathlib.Path(__file__).resolve().parent.parent)
        existing_pp = env.get("PYTHONPATH", "")
        if pkg_parent not in existing_pp.split(os.pathsep):
            env["PYTHONPATH"] = os.pathsep.join([pkg_parent] + ([existing_pp] if existing_pp else []))
        log_file = sdir / "hub.log"
        with open(log_file, "a", encoding="utf-8") as log_fh:
            proc = subprocess.Popen(
                [sys.executable, "-m", "zed_threads.cli", "--state-dir", str(sdir), "daemon"],
                stdin=subprocess.DEVNULL,
                stdout=log_fh,
                stderr=log_fh,
                env=env,
                start_new_session=True,
            )

        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            if ping_daemon(sdir):
                return sdir
            if proc.poll() is not None:
                tail = log_file.read_text(encoding="utf-8", errors="replace")[-400:]
                raise RuntimeError(f"zed-threads hub exited early ({proc.returncode}): {tail}")
            time.sleep(0.05)

    raise RuntimeError(f"Timed out starting zed-threads hub in {sdir}")


class AcpBridgeServer:
    """Multi-session ACP bridge mapping each Zed UI thread 1-to-1 to a hub thread."""

    def __init__(self, state_dir: pathlib.Path | None = None) -> None:
        self.state_dir = resolve_state_dir(state_dir)
        self._wlock = threading.Lock()
        self._ids = itertools.count(1000)
        self._cv = threading.Condition()
        self._pending: dict[int, dict[str, Any]] = {}
        self.client_caps: dict[str, Any] = {}
        self.cwd = os.getcwd()
        self._bridge_sock: socket.socket | None = None
        self._bridge_id: str | None = None
        self._bridge_lock = threading.Lock()
        self._sessions: dict[str, str] = {}

    def send(self, obj: dict[str, Any]) -> None:
        data = json.dumps(obj, separators=(",", ":")) + "\n"
        with self._wlock:
            sys.stdout.write(data)
            sys.stdout.flush()

    def notify(self, method: str, params: dict[str, Any]) -> None:
        self.send({"jsonrpc": "2.0", "method": method, "params": params})

    def reply(self, rid: Any, result: Any = None, error: dict[str, Any] | None = None) -> None:
        msg: dict[str, Any] = {"jsonrpc": "2.0", "id": rid}
        if error is not None:
            msg["error"] = error
        else:
            msg["result"] = result if result is not None else {}
        self.send(msg)

    def request(self, method: str, params: dict[str, Any], timeout: float = 30.0) -> dict[str, Any]:
        rid = next(self._ids)
        with self._cv:
            self._pending[rid] = {"done": False}
        self.send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
        deadline = time.monotonic() + timeout
        with self._cv:
            while not self._pending[rid]["done"]:
                left = deadline - time.monotonic()
                if left <= 0:
                    self._pending.pop(rid, None)
                    raise TimeoutError(method)
                self._cv.wait(min(left, 0.5))
            entry = self._pending.pop(rid)
        if entry.get("error"):
            raise RuntimeError(f"{method} failed: {entry['error']}")
        return entry.get("result") or {}

    def resolve(self, msg: dict[str, Any]) -> bool:
        rid = msg.get("id")
        with self._cv:
            entry = self._pending.get(rid)
            if entry is None:
                return False
            entry["result"] = msg.get("result")
            entry["error"] = msg.get("error")
            entry["done"] = True
            self._cv.notify_all()
            return True

    def text_chunk(self, session_id: str, kind: str, text: str) -> None:
        self.notify(
            "session/update",
            {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": kind,
                    "content": {"type": "text", "text": text},
                },
            },
        )

    def _ensure_bridge(self) -> str:
        with self._bridge_lock:
            if self._bridge_sock is not None and self._bridge_id is not None:
                return self._bridge_id
            ensure_daemon(self.state_dir)
            sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            sock.connect(str(socket_path(self.state_dir)))
            hello = {
                "op": "attach_acp_bridge",
                "cwd": self.cwd,
                "supports_terminal": bool(self.client_caps.get("terminal")),
            }
            sock.sendall((json.dumps(hello, separators=(",", ":")) + "\n").encode("utf-8"))
            reader = sock.makefile("r", encoding="utf-8", errors="replace")
            ack = json.loads(reader.readline() or "{}")
            bridge_id = str(ack.get("bridge_id") or "")
            self._bridge_sock = sock
            self._bridge_id = bridge_id
            threading.Thread(target=self._pump_bridge, args=(sock, reader), daemon=True).start()
            return bridge_id

    def _pump_bridge(self, sock: socket.socket, reader: Any) -> None:
        try:
            for raw in reader:
                raw = raw.strip()
                if not raw:
                    continue
                msg = json.loads(raw)
                kind = msg.get("kind")
                if kind == "acp_notify":
                    params = dict(msg.get("params") or {})
                    if msg.get("sessionId") and "sessionId" not in params:
                        params["sessionId"] = msg["sessionId"]
                    self.notify(msg["method"], params)
                elif kind == "acp_request":
                    threading.Thread(
                        target=self._relay_bridge_request,
                        args=(sock, msg),
                        daemon=True,
                    ).start()
        except Exception:
            pass
        finally:
            with self._bridge_lock:
                if self._bridge_sock is sock:
                    self._bridge_sock = None
                    self._bridge_id = None
            try:
                sock.close()
            except OSError:
                pass

    def _relay_bridge_request(self, sock: socket.socket, msg: dict[str, Any]) -> None:
        req_id = msg["id"]
        params = dict(msg.get("params") or {})
        if msg.get("sessionId") and "sessionId" not in params:
            params["sessionId"] = msg["sessionId"]
        try:
            res = self.request(msg["method"], params, timeout=30.0)
            payload = {"kind": "acp_response", "id": req_id, "result": res}
        except Exception as exc:
            payload = {"kind": "acp_response", "id": req_id, "error": str(exc)}
        try:
            sock.sendall((json.dumps(payload, separators=(",", ":")) + "\n").encode("utf-8"))
        except OSError:
            pass

    def _init_session_ui(self, thread: dict[str, Any], events: list[dict[str, Any]], has_prompt: bool) -> None:
        # Yield briefly so Zed registers the sessionId returned by session/new before updates arrive.
        time.sleep(0.05)
        sid = thread["thread_id"]
        title = thread.get("title") or sid
        self.notify(
            "session/update",
            {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "session_info_update",
                    "title": f"{title} [{sid}]",
                },
            },
        )

        if events:
            agent_buf: list[str] = []

            def flush_agent() -> None:
                if agent_buf:
                    self.text_chunk(sid, "agent_message_chunk", "".join(agent_buf))
                    agent_buf.clear()

            for ev in events:
                kind = ev.get("type")
                if kind == "agent":
                    agent_buf.append(str(ev.get("text") or ""))
                    continue
                flush_agent()
                if kind == "user":
                    self.text_chunk(sid, "user_message_chunk", str(ev.get("text") or ""))
                elif kind == "tool":
                    self.notify(
                        "session/update",
                        {
                            "sessionId": sid,
                            "update": {
                                "sessionUpdate": "tool_call",
                                "toolCallId": f"replay_{sid}",
                                "title": str(ev.get("title") or ""),
                                "kind": "other",
                                "status": "completed",
                            },
                        },
                    )
            flush_agent()
        elif not has_prompt:
            self.text_chunk(
                sid,
                "agent_message_chunk",
                f"Session {sid} ({thread.get('backend')}) ready in {thread.get('cwd')}.\n",
            )

        try:
            rpc_call({"op": "ui_session_ready", "thread_id": sid}, state_dir=self.state_dir)
        except Exception:
            pass

    def _run_slash_command(self, text: str) -> str:
        if text in ("/help", "help", "?"):
            return (
                "zed-threads ACP commands:\n"
                "  /ls\n"
                "  /create [backend] <prompt>\n"
                "  /send <thread_id> <prompt>\n"
                "  /logs <thread_id>\n"
                "  /delete <thread_id>\n"
                "  ! <shell command>\n"
            )

        parts = shlex.split(text)
        verb = parts[0].lstrip("/")
        args = parts[1:]

        if verb in ("ls", "list"):
            res = rpc_call({"op": "list"}, state_dir=self.state_dir)
            rows = res.get("threads") or []
            if not rows:
                return "(no managed threads)\n"
            return "\n".join(
                f"{r['thread_id']}  {r['backend']}  {r['state']}  {r['title']}" for r in rows
            ) + "\n"

        if verb == "create" and args:
            backends = {b.value for b in BackendKind}
            backend = BackendKind.SHELL.value
            if args[0] in backends and len(args) >= 2:
                backend = args[0]
                prompt = " ".join(args[1:])
            else:
                prompt = " ".join(args)
            res = rpc_call(
                {"op": "create", "backend": backend, "cwd": self.cwd, "prompt": prompt, "wait": True},
                state_dir=self.state_dir,
            )
            tid = (res.get("thread") or {}).get("thread_id", "")
            return f"created {tid}\n{res.get('output', '')}\n"

        if verb == "send" and len(args) >= 2:
            res = rpc_call(
                {"op": "send", "thread_id": args[0], "prompt": " ".join(args[1:]), "wait": True},
                state_dir=self.state_dir,
            )
            if not res.get("ok"):
                return f"error: {res.get('error')}\n"
            return f"{res.get('output', '')}\n"

        if verb == "logs" and args:
            res = rpc_call({"op": "logs", "thread_id": args[0], "tail": 100}, state_dir=self.state_dir)
            if not res.get("ok"):
                return f"error: {res.get('error')}\n"
            return res.get("logs") or "(empty)\n"

        if verb in ("delete", "rm") and args:
            res = rpc_call({"op": "delete", "thread_ids": args, "cascade": True}, state_dir=self.state_dir)
            return f"deleted: {', '.join(res.get('deleted') or []) or 'none'}\n"

        return f"unknown command: {text}\n"

    def _handle_prompt(self, msg: dict[str, Any]) -> None:
        rid = msg["id"]
        params = msg.get("params") or {}
        sid = str(params.get("sessionId") or "")
        blocks = params.get("prompt") or []
        text = " ".join(b.get("text", "") for b in blocks if isinstance(b, dict)).strip()
        try:
            if text.startswith("/") or text in ("help", "?"):
                reply_text = self._run_slash_command(text)
                self.text_chunk(sid, "agent_message_chunk", reply_text)
            elif text:
                prompt_text = text[1:].strip() if text.startswith("!") else text
                res = rpc_call(
                    {
                        "op": "send",
                        "thread_id": sid,
                        "prompt": prompt_text,
                        "wait": True,
                        "from_zed_composer": True,
                    },
                    state_dir=self.state_dir,
                )
                if not res.get("ok"):
                    self.text_chunk(sid, "agent_message_chunk", f"error: {res.get('error')}\n")
        except Exception as exc:
            self.text_chunk(sid, "agent_message_chunk", f"error: {exc}\n")
        self.reply(rid, {"stopReason": "end_turn"})

    def _handle(self, msg: dict[str, Any]) -> None:
        method = msg.get("method")
        rid = msg.get("id")
        params = msg.get("params") or {}

        if method == "initialize":
            self.client_caps = params.get("clientCapabilities") or {}
            self.reply(
                rid,
                {
                    "protocolVersion": 1,
                    "agentCapabilities": {
                        "loadSession": False,
                        "promptCapabilities": {"image": False, "audio": False, "embeddedContext": True},
                    },
                    "authMethods": [],
                },
            )
            return

        if method == "authenticate":
            self.reply(rid, {})
            return

        if method in ("session/new", "session/load", "session/resume"):
            session_cwd = str(params.get("cwd") or self.cwd)
            self.cwd = session_cwd
            bridge_id = self._ensure_bridge()
            claimed = rpc_call(
                {"op": "claim_ui_session", "bridge_id": bridge_id, "cwd": session_cwd},
                state_dir=self.state_dir,
            )
            thread = claimed["thread"]
            sid = thread["thread_id"]
            self._sessions[sid] = session_cwd
            self.reply(rid, {"sessionId": sid})
            threading.Thread(
                target=self._init_session_ui,
                args=(thread, claimed.get("events") or [], bool(claimed.get("has_prompt", False))),
                daemon=True,
            ).start()
            return

        if method == "session/prompt":
            threading.Thread(target=self._handle_prompt, args=(msg,), daemon=True).start()
            return

        if method == "session/cancel":
            return

        if method in ("session/set_mode", "session/set_model"):
            self.reply(rid, {})
            return

        if rid is not None:
            self.reply(rid, error={"code": -32601, "message": f"unsupported method: {method}"})

    def run(self) -> None:
        for raw in sys.stdin:
            raw = raw.strip()
            if not raw:
                continue
            try:
                msg = json.loads(raw)
            except json.JSONDecodeError:
                continue
            if "method" not in msg:
                self.resolve(msg)
                continue
            if msg.get("id") is None:
                continue
            threading.Thread(target=self._handle, args=(msg,), daemon=True).start()

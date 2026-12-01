from __future__ import annotations

import collections
import fcntl
import itertools
import json
import os
import pathlib
import socket
import subprocess
import sys
import threading
import time
from typing import Any

from .backends import BackendManager, default_backend_name
from .model import (
    BackendKind,
    ThreadRecord,
    ThreadRegistry,
    ThreadState,
    resolve_bin_dir,
    resolve_state_dir,
)
from .zed_bin import (
    UInputShortcutSender,
    desktop_idle_ms,
    focused_app_state,
    macos_keystroke_granted,
    screen_is_locked,
    trigger_zed_new_terminal_thread,
)


def socket_path(state_dir: pathlib.Path) -> pathlib.Path:
    return state_dir / "hub.sock"


def pid_path(state_dir: pathlib.Path) -> pathlib.Path:
    return state_dir / "hub.pid"


def lock_path(state_dir: pathlib.Path) -> pathlib.Path:
    return state_dir / "hub.lock"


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
        self._shortcut = UInputShortcutSender()
        self._pending_lock = threading.RLock()
        self._pending_terminals: collections.deque[tuple[str, float]] = collections.deque()
        self._attach_events: dict[str, threading.Event] = {}
        self._defer_attempts: dict[str, int] = {}
        self._defer_next_try: dict[str, float] = {}
        self._srv: socket.socket | None = None
        self._stop_event = threading.Event()

    def _prune_pending_locked(self, now: float | None = None) -> None:
        ts = time.monotonic() if now is None else now
        kept: list[tuple[str, float]] = []
        for tid, exp in self._pending_terminals:
            if exp > ts and self.registry.get(tid) is not None:
                kept.append((tid, exp))
        self._pending_terminals = collections.deque(kept)

    def _enqueue_pending_terminal(self, thread_id: str, ttl_s: float = 10.0) -> threading.Event:
        with self._pending_lock:
            self._prune_pending_locked()
            ev = threading.Event()
            self._attach_events[thread_id] = ev
            self._pending_terminals = collections.deque(
                (tid, exp) for (tid, exp) in self._pending_terminals if tid != thread_id
            )
            self._pending_terminals.append((thread_id, time.monotonic() + ttl_s))
            return ev

    def _remove_pending_terminal(self, thread_id: str) -> None:
        with self._pending_lock:
            self._pending_terminals = collections.deque(
                (tid, exp) for (tid, exp) in self._pending_terminals if tid != thread_id
            )

    def _open_in_zed_terminal_thread(
        self,
        thread_id: str,
        timeout: float = 4.0,
        *,
        assume_focused: bool = False,
    ) -> bool:
        ev = self._enqueue_pending_terminal(thread_id, ttl_s=max(timeout + 6.0, 10.0))
        if not trigger_zed_new_terminal_thread(
            self._shortcut, settle_s=0.18, assume_focused=assume_focused
        ):
            self._remove_pending_terminal(thread_id)
            return False
        if ev.wait(min(1.6, timeout)):
            return True
        if os.environ.get("ZED_THREADS_TRIGGER_CMD", "").strip():
            # Test hooks already run asynchronously; don't fire a duplicate mock spawn.
            if ev.wait(max(0.5, timeout - 1.6)):
                return True
            self._remove_pending_terminal(thread_id)
            return False

        trigger_zed_new_terminal_thread(
            self._shortcut, settle_s=0.30, assume_focused=assume_focused
        )
        if ev.wait(max(0.6, timeout - 1.6)):
            return True
        self._remove_pending_terminal(thread_id)
        return False

    def _claim_terminal_init(self, cwd: str) -> dict[str, Any]:
        norm_cwd = os.path.realpath(cwd) if cwd else ""
        with self._pending_lock:
            self._prune_pending_locked()
            chosen: str | None = None
            kept: list[tuple[str, float]] = []
            for tid, exp in self._pending_terminals:
                rec = self.registry.get(tid)
                if rec is None:
                    continue
                if chosen is None and norm_cwd and os.path.realpath(rec.cwd) == norm_cwd:
                    chosen = tid
                else:
                    kept.append((tid, exp))
            if chosen is None and kept:
                chosen, _ = kept.pop(0)
            self._pending_terminals = collections.deque(kept)
            if chosen is None:
                return {"ok": True, "claimed": False}
            self.registry.update(chosen, ui_bound=True, defer_ui=False)
            ev = self._attach_events.get(chosen)
            if ev is not None:
                ev.set()
            rec = self.registry.get(chosen)
            return {
                "ok": True,
                "claimed": True,
                "thread_id": chosen,
                "title": rec.title if rec else chosen,
                "state_dir": str(self.state_dir),
            }

    def _mark_attached(self, thread_id: str) -> dict[str, Any]:
        rec = self.registry.get(thread_id)
        if rec is None:
            return {"ok": False, "error": f"thread not found: {thread_id}"}
        updated = self.registry.update(thread_id, ui_bound=True, defer_ui=False)
        with self._pending_lock:
            ev = self._attach_events.get(thread_id)
            if ev is not None:
                ev.set()
        return {"ok": True, "thread": updated.to_dict()}

    def _deferred_candidates(self) -> list[ThreadRecord]:
        try:
            rows = self.registry.list()
        except Exception:
            return []
        return [
            rec
            for rec in rows
            if rec.defer_ui
            and not rec.ui_bound
            and rec.backend != BackendKind.ACP.value
            and rec.state not in (ThreadState.STOPPED.value, ThreadState.FAILED.value)
        ]

    def _defer_bind_loop(self, interval: float = 1.0) -> None:
        """Bind deferred threads only while Zed is focused and the user is idle.

        This is the whole point of deferred binding: no Super+N, no FocusApp, so
        the desktop never jumps to Zed just because a thread was created.
        """
        if os.environ.get("ZED_THREADS_BIND_WATCH", "1") in ("0", "false", "no"):
            return
        idle_floor_ms = 800
        try:
            idle_floor_ms = int(os.environ.get("ZED_THREADS_BIND_IDLE_MS", "800") or 800)
        except ValueError:
            pass
        while not self._stop_event.is_set():
            if self._stop_event.wait(interval):
                break
            try:
                self.defer_bind_once(idle_floor_ms=idle_floor_ms)
            except Exception as exc:
                print(f"[zed-threads] deferred bind loop error: {exc}", file=sys.stderr, flush=True)
                self._stop_event.wait(2.0)

    def defer_bind_once(self, idle_floor_ms: int = 800) -> str:
        """One watcher step. Returns "bound", "wait", or "skip" (no candidate/ready thread)."""
        candidates = self._deferred_candidates()
        if not candidates:
            return "skip"
        now = time.monotonic()
        rec = next(
            (row for row in candidates if self._defer_next_try.get(row.thread_id, 0.0) <= now),
            None,
        )
        if rec is None:
            return "skip"
        if focused_app_state() != "zed":
            return "skip"
        if screen_is_locked():
            return "skip"
        idle = desktop_idle_ms()
        if idle is not None and idle < idle_floor_ms:
            return "skip"
        attempts = self._defer_attempts.get(rec.thread_id, 0)
        ok = False
        try:
            ok = self._open_in_zed_terminal_thread(rec.thread_id, timeout=3.0, assume_focused=True)
        except Exception as exc:
            print(f"[zed-threads] deferred bind error {rec.thread_id}: {exc}", file=sys.stderr, flush=True)
        if ok:
            self._defer_attempts.pop(rec.thread_id, None)
            self._defer_next_try.pop(rec.thread_id, None)
            try:
                self.registry.update(rec.thread_id, ui_bound=True, defer_ui=False)
            except KeyError:
                pass
            print(f"[zed-threads] bound deferred thread {rec.thread_id}", file=sys.stderr, flush=True)
            return "bound"
        self._defer_attempts[rec.thread_id] = attempts + 1
        self._defer_next_try[rec.thread_id] = now + min(3.0 * (attempts + 1), 30.0)
        return "wait"

    def _handle_rpc(self, req: dict[str, Any]) -> dict[str, Any]:
        op = req.get("op")
        if op == "ping":
            return {"ok": True, "pid": os.getpid(), "state_dir": str(self.state_dir)}

        if op == "shutdown":
            threading.Timer(0.05, self.stop).start()
            return {"ok": True}

        if op == "claim_terminal_init":
            return self._claim_terminal_init(str(req.get("cwd") or ""))

        if op == "mark_attached":
            return self._mark_attached(str(req.get("thread_id") or ""))

        if op == "open_ui":
            tid = str(req.get("thread_id") or "")
            rec = self.registry.get(tid)
            if rec is None:
                return {"ok": False, "error": f"thread not found: {tid}"}
            if rec.backend != BackendKind.ACP.value and not self.backends.session_alive(tid):
                self.backends.start_session(rec, initial_prompt=None, wait=False)
            self._open_in_zed_terminal_thread(tid)
            updated = self.registry.get(tid) or rec
            return {"ok": True, "thread": updated.to_dict()}

        if op == "defer_ui":
            tid = str(req.get("thread_id") or "")
            rec = self.registry.get(tid)
            if rec is None:
                return {"ok": False, "error": f"thread not found: {tid}"}
            self._remove_pending_terminal(tid)
            deferred = self.registry.update(tid, defer_ui=True, ui_bound=False)
            return {"ok": True, "thread": deferred.to_dict()}

        if op == "create":
            backend = str(req.get("backend") or "").strip() or default_backend_name()
            cwd = os.path.abspath(str(req.get("cwd") or os.getcwd()))
            title = str(req.get("title") or "").strip()
            prompt = req.get("prompt")
            parent_id = req.get("parent_thread_id") or None
            acp_cmd = req.get("acp_cmd") or None
            wait = bool(req.get("wait", False))
            open_ui = bool(req.get("open_ui", False))
            defer_ui = bool(req.get("defer_ui", False))
            timeout = float(req.get("timeout") or 300.0)
            has_prompt = isinstance(prompt, str) and bool(prompt.strip())
            if not title:
                title = str(prompt).strip().splitlines()[0][:60] if has_prompt else backend
            rec = self.registry.create(
                title=title,
                backend=backend,
                cwd=cwd,
                parent_thread_id=parent_id,
                acp_cmd=acp_cmd,
            )
            try:
                self.backends.start_session(
                    rec,
                    initial_prompt=str(prompt) if has_prompt else None,
                    wait=False,
                    timeout=timeout,
                )
            except Exception as exc:
                self.registry.remove([rec.thread_id])
                return {"ok": False, "error": str(exc)}

            if open_ui and rec.backend != BackendKind.ACP.value:
                if defer_ui:
                    self.registry.update(rec.thread_id, defer_ui=True)
                else:
                    self._open_in_zed_terminal_thread(rec.thread_id)

            turn_output = ""
            if has_prompt and wait:
                _rc, turn_output = self.backends.wait_initial(rec.thread_id, timeout=timeout)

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
            timeout = float(req.get("timeout") or 300.0)
            rec = self.registry.get(tid)
            if rec is None:
                return {"ok": False, "error": f"thread not found: {tid}"}
            if not prompt.strip():
                return {"ok": False, "error": "prompt must not be empty"}
            _rc, output = self.backends.send_turn(rec, prompt, wait=wait, timeout=timeout)
            updated = self.registry.get(tid) or rec
            return {"ok": True, "thread": updated.to_dict(), "output": output}

        if op == "logs":
            tid = str(req.get("thread_id") or "")
            tail = int(req.get("tail", 100))
            rec = self.registry.get(tid)
            if rec is None:
                return {"ok": False, "error": f"thread not found: {tid}"}
            return {"ok": True, "thread_id": tid, "logs": self.backends.capture_logs(tid, tail=tail)}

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
                # Kill children first so subthreads never outlive their parent.
                for item in reversed(group):
                    if item not in seen:
                        seen.add(item)
                        expanded.append(item)

            for tid in expanded:
                self._remove_pending_terminal(tid)
                rec = self.registry.get(tid)
                if rec is not None:
                    self.backends.stop_thread(rec)
                with self._pending_lock:
                    ev = self._attach_events.pop(tid, None)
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
        try:
            reader = conn.makefile("r", encoding="utf-8", errors="replace")
            first_line = reader.readline()
            if not first_line:
                return
            req = json.loads(first_line)
            resp = self._handle_rpc(req)
            conn.sendall((json.dumps(resp, separators=(",", ":")) + "\n").encode("utf-8"))
        except Exception as exc:
            try:
                conn.sendall((json.dumps({"ok": False, "error": str(exc)}) + "\n").encode("utf-8"))
            except OSError:
                pass
        finally:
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
        threading.Thread(target=self._defer_bind_loop, name="zed-threads-bind", daemon=True).start()
        if macos_keystroke_granted() is False:
            print(
                "[zed-threads] WARNING: this hub cannot post synthetic keystrokes "
                "(macOS Accessibility is not granted to its launch context); deferred "
                "threads will not bind. Restart the hub from inside Zed, or grant "
                "Accessibility to the interpreter.",
                file=sys.stderr,
                flush=True,
            )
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
            self.backends.shutdown_all()
            self._shortcut.close()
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
        self._shortcut.close()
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

        scrub = {
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "ZED_TERM",
            "ZED_ENVIRONMENT",
            "ZED_FLATPAK_LIB_PATH",
        }
        env = {k: v for k, v in os.environ.items() if not k.startswith("ANTIGRAVITY_") and k not in scrub}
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

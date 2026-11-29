from __future__ import annotations

import json
import os
import pathlib
import threading
import uuid
from dataclasses import asdict, dataclass, field
from datetime import datetime, timezone
from enum import Enum
from typing import Iterable


class ThreadState(str, Enum):
    STARTING = "starting"
    IDLE = "idle"
    RUNNING = "running"
    STOPPING = "stopping"
    STOPPED = "stopped"
    FAILED = "failed"


class BackendKind(str, Enum):
    SHELL = "shell"
    AGY = "agy"
    CLAUDE = "claude"
    CODEX = "codex"
    OPENCODE = "opencode"
    ACP = "acp"


def utc_now() -> str:
    return datetime.now(timezone.utc).isoformat()


def resolve_state_dir(override: str | os.PathLike[str] | None = None) -> pathlib.Path:
    if override is not None:
        return pathlib.Path(override).expanduser()
    env_dir = os.environ.get("ZED_THREADS_STATE_DIR", "").strip()
    if env_dir:
        return pathlib.Path(env_dir).expanduser()
    xdg_state = os.environ.get("XDG_STATE_HOME", "").strip()
    base = pathlib.Path(xdg_state).expanduser() if xdg_state else pathlib.Path.home() / ".local" / "state"
    return base / "zed-threads"


def resolve_home_dir() -> pathlib.Path:
    env_home = os.environ.get("ZED_THREADS_HOME", "").strip()
    if env_home:
        return pathlib.Path(env_home).expanduser()
    return pathlib.Path(__file__).resolve().parent.parent


def resolve_bin_dir() -> pathlib.Path:
    env_bin = os.environ.get("ZED_THREADS_BIN_DIR", "").strip()
    if env_bin:
        return pathlib.Path(env_bin).expanduser()
    home_bin = resolve_home_dir() / "bin"
    if (home_bin / "zed-thread").exists():
        return home_bin
    installed_bin = pathlib.Path.home() / ".local" / "bin"
    if (installed_bin / "zed-thread").exists():
        return installed_bin
    return home_bin


@dataclass
class ThreadRecord:
    thread_id: str
    title: str
    backend: str
    cwd: str
    state: str = ThreadState.STARTING.value
    pid: int | None = None
    pgid: int | None = None
    backend_session_id: str | None = None
    parent_thread_id: str | None = None
    zed_terminal_ids: list[str] = field(default_factory=list)
    ui_bound: bool = False
    acp_cmd: str | None = None
    created_at: str = field(default_factory=utc_now)
    updated_at: str = field(default_factory=utc_now)
    last_exit_code: int | None = None

    def to_dict(self) -> dict:
        return asdict(self)

    @classmethod
    def from_dict(cls, data: dict) -> ThreadRecord:
        return cls(
            thread_id=data["thread_id"],
            title=data.get("title", ""),
            backend=data.get("backend", BackendKind.SHELL.value),
            cwd=data.get("cwd", os.getcwd()),
            state=data.get("state", ThreadState.IDLE.value),
            pid=data.get("pid"),
            pgid=data.get("pgid"),
            backend_session_id=data.get("backend_session_id"),
            parent_thread_id=data.get("parent_thread_id"),
            zed_terminal_ids=list(data.get("zed_terminal_ids") or []),
            ui_bound=bool(data.get("ui_bound", False)),
            acp_cmd=data.get("acp_cmd"),
            created_at=data.get("created_at") or utc_now(),
            updated_at=data.get("updated_at") or utc_now(),
            last_exit_code=data.get("last_exit_code"),
        )


def new_thread_id() -> str:
    return f"thr_{uuid.uuid4().hex[:10]}"


class ThreadRegistry:
    def __init__(self, state_dir: pathlib.Path) -> None:
        self.state_dir = state_dir
        self.threads_dir = state_dir / "threads"
        self.threads_dir.mkdir(parents=True, exist_ok=True)
        self._lock = threading.RLock()
        self._records: dict[str, ThreadRecord] = {}
        self._load_existing()

    def _meta_path(self, thread_id: str) -> pathlib.Path:
        return self.threads_dir / f"{thread_id}.json"

    def log_path(self, thread_id: str) -> pathlib.Path:
        return self.threads_dir / f"{thread_id}.log"

    def events_path(self, thread_id: str) -> pathlib.Path:
        return self.threads_dir / f"{thread_id}.events.jsonl"

    def _load_existing(self) -> None:
        for path in sorted(self.threads_dir.glob("thr_*.json")):
            try:
                raw = json.loads(path.read_text(encoding="utf-8"))
                rec = ThreadRecord.from_dict(raw)
                # Hub restart drops live ACP bridges and dead child processes.
                rec.ui_bound = False
                if rec.state in (ThreadState.STARTING.value, ThreadState.RUNNING.value, ThreadState.STOPPING.value):
                    if rec.pid and not _pid_alive(rec.pid):
                        rec.state = ThreadState.STOPPED.value
                        rec.pid = None
                        rec.pgid = None
                self._records[rec.thread_id] = rec
            except Exception:
                continue

    def _persist(self, record: ThreadRecord) -> None:
        target = self._meta_path(record.thread_id)
        tmp = self.threads_dir / f".{record.thread_id}.{threading.get_ident()}.tmp"
        tmp.write_text(json.dumps(record.to_dict(), indent=2) + "\n", encoding="utf-8")
        os.replace(tmp, target)

    def create(
        self,
        *,
        title: str,
        backend: str,
        cwd: str,
        parent_thread_id: str | None = None,
        acp_cmd: str | None = None,
        thread_id: str | None = None,
    ) -> ThreadRecord:
        with self._lock:
            tid = thread_id or new_thread_id()
            while tid in self._records:
                tid = new_thread_id()
            now = utc_now()
            record = ThreadRecord(
                thread_id=tid,
                title=title or tid,
                backend=backend,
                cwd=cwd,
                state=ThreadState.IDLE.value,
                parent_thread_id=parent_thread_id,
                acp_cmd=acp_cmd,
                created_at=now,
                updated_at=now,
            )
            self._records[tid] = record
            self.log_path(tid).touch(exist_ok=True)
            self._persist(record)
            return ThreadRecord.from_dict(record.to_dict())

    def get(self, thread_id: str) -> ThreadRecord | None:
        with self._lock:
            rec = self._records.get(thread_id)
            return ThreadRecord.from_dict(rec.to_dict()) if rec else None

    def update(self, thread_id: str, **changes: object) -> ThreadRecord:
        with self._lock:
            rec = self._records[thread_id]
            for key, value in changes.items():
                setattr(rec, key, value)
            rec.updated_at = utc_now()
            self._persist(rec)
            return ThreadRecord.from_dict(rec.to_dict())

    def append_terminal_id(self, thread_id: str, terminal_id: str) -> ThreadRecord:
        with self._lock:
            rec = self._records[thread_id]
            if terminal_id and terminal_id not in rec.zed_terminal_ids:
                rec.zed_terminal_ids.append(terminal_id)
                rec.updated_at = utc_now()
                self._persist(rec)
            return ThreadRecord.from_dict(rec.to_dict())

    def list(self, *, cwd: str | None = None, state: str | None = None) -> list[ThreadRecord]:
        with self._lock:
            items = list(self._records.values())
            if cwd:
                norm = os.path.realpath(cwd)
                items = [r for r in items if os.path.realpath(r.cwd) == norm]
            if state:
                items = [r for r in items if r.state == state]
            items.sort(key=lambda r: r.created_at)
            return [ThreadRecord.from_dict(r.to_dict()) for r in items]

    def cascade_children(self, thread_id: str) -> list[str]:
        with self._lock:
            children_by_parent: dict[str | None, list[str]] = {}
            for rec in self._records.values():
                children_by_parent.setdefault(rec.parent_thread_id, []).append(rec.thread_id)

            result: list[str] = []
            seen: set[str] = {thread_id}
            queue = list(children_by_parent.get(thread_id, []))
            while queue:
                child = queue.pop(0)
                if child in seen:
                    continue
                seen.add(child)
                result.append(child)
                queue.extend(children_by_parent.get(child, []))
            return result

    def remove(self, thread_ids: Iterable[str]) -> list[str]:
        with self._lock:
            removed: list[str] = []
            for tid in thread_ids:
                if tid in self._records:
                    self._records.pop(tid, None)
                    removed.append(tid)
                for path in (self._meta_path(tid), self.log_path(tid), self.events_path(tid)):
                    try:
                        path.unlink()
                    except FileNotFoundError:
                        pass
            return removed

    def append_log(self, thread_id: str, text: str) -> None:
        if not text:
            return
        with self._lock:
            with self.log_path(thread_id).open("a", encoding="utf-8", errors="replace") as fh:
                fh.write(text)

    def read_logs(self, thread_id: str, tail: int = 100) -> str:
        path = self.log_path(thread_id)
        if not path.exists():
            return ""
        content = path.read_text(encoding="utf-8", errors="replace")
        if tail <= 0:
            return content
        lines = content.splitlines(keepends=True)
        return "".join(lines[-tail:])

    def append_event(self, thread_id: str, event: dict) -> None:
        with self._lock:
            with self.events_path(thread_id).open("a", encoding="utf-8") as fh:
                fh.write(json.dumps(event, separators=(",", ":")) + "\n")

    def read_events(self, thread_id: str) -> list[dict]:
        path = self.events_path(thread_id)
        if not path.exists():
            return []
        events: list[dict] = []
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            line = line.strip()
            if not line:
                continue
            try:
                events.append(json.loads(line))
            except Exception:
                continue
        return events


def _pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False

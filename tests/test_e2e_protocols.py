from __future__ import annotations

import json
import os
import pathlib
import pty
import subprocess
import sys
import tempfile
import threading
import time
import unittest

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
LAUNCH = str(REPO_ROOT / "bin" / "zed-threads-launch")
ZED_SHIM = str(REPO_ROOT / "bin" / "zed")


def _short_state_dir() -> tempfile.TemporaryDirectory[str]:
    # Unix domain socket paths must stay below 108 bytes.
    return tempfile.TemporaryDirectory(prefix="zt-", dir="/tmp")


class ProtocolE2ETests(unittest.TestCase):
    def _cli_env(self, state_dir: str, extra: dict[str, str] | None = None) -> dict[str, str]:
        env = os.environ.copy()
        env["ZED_THREADS_STATE_DIR"] = state_dir
        env["ZED_THREADS_HOME"] = str(REPO_ROOT)
        env["ZED_THREADS_BIN_DIR"] = str(REPO_ROOT / "bin")
        env["ZED_THREADS_NO_OPEN"] = "1"
        env["PATH"] = f"{REPO_ROOT / 'bin'}:{env.get('PATH', '')}"
        if extra:
            env.update(extra)
        return env

    def _run_cli(self, state_dir: str, *args: str, env_extra: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [ZED_SHIM, "thread", *args],
            env=self._cli_env(state_dir, env_extra),
            capture_output=True,
            text=True,
            check=False,
        )

    def _stop_daemon(self, state_dir: str) -> None:
        subprocess.run(
            [LAUNCH, "--state-dir", state_dir, "daemon", "--stop"],
            env=self._cli_env(state_dir),
            capture_output=True,
            check=False,
        )

    def test_terminal_thread_agy_and_shell_lifecycle_and_live_close(self) -> None:
        with _short_state_dir() as state_dir:
            mock_agy = pathlib.Path(state_dir) / "mock-agy"
            mock_agy.write_text(
                """#!/usr/bin/env python3
import sys
print("Antigravity CLI v1.5.20", flush=True)
if len(sys.argv) >= 3 and sys.argv[1] == "-i":
    print(f"AGY_INIT:{sys.argv[2]}", flush=True)
for line in sys.stdin:
    txt = line.strip()
    if txt:
        print(f"AGY_REPLY:{txt}", flush=True)
""",
                encoding="utf-8",
            )
            mock_agy.chmod(0o755)

            pty_pid_file = pathlib.Path(state_dir) / "pty_attach.pid"
            trigger_script = pathlib.Path(state_dir) / "sim-zed-terminal.py"
            trigger_script.write_text(
                f"""#!/usr/bin/env python3
import os, pty, select, subprocess, sys, time
cmd = f'eval "$({LAUNCH} --state-dir {state_dir} terminal-init)"'
master, slave = pty.openpty()
proc = subprocess.Popen(
    ["/bin/sh", "-c", cmd],
    stdin=slave,
    stdout=slave,
    stderr=slave,
    close_fds=True,
    start_new_session=True,
)
os.close(slave)
with open({str(pty_pid_file)!r}, "a", encoding="utf-8") as fh:
    fh.write(f"{{proc.pid}}\\n")
out = bytearray()
deadline = time.monotonic() + 20.0
while proc.poll() is None and time.monotonic() < deadline:
    r, _, _ = select.select([master], [], [], 0.1)
    if master in r:
        try:
            chunk = os.read(master, 4096)
            if not chunk:
                break
            out.extend(chunk)
        except OSError:
            break
rc = proc.wait(timeout=5)
os.close(master)
with open({str(pathlib.Path(state_dir) / 'pty_exit.log')!r}, "a", encoding="utf-8") as fh:
    fh.write(f"rc={{rc}}\\n")
""",
                encoding="utf-8",
            )
            trigger_script.chmod(0o755)

            env_extra = {
                "ZED_THREADS_AGY_BIN": str(mock_agy),
                "ZED_THREADS_TRIGGER_CMD": f"{sys.executable} {trigger_script}",
            }
            self._stop_daemon(state_dir)
            self.assertEqual(self._run_cli(state_dir, "ls", env_extra=env_extra).returncode, 0)

            try:
                # 1. Manual terminal-init when nothing is queued must be a harmless no-op ":".
                noop = subprocess.run(
                    [LAUNCH, "--state-dir", state_dir, "terminal-init"],
                    env=self._cli_env(state_dir, env_extra),
                    capture_output=True,
                    text=True,
                    check=True,
                )
                self.assertEqual(noop.stdout.strip(), ":")

                # 2. Default backend uses agy, attaches a simulated Zed Terminal Thread, and runs -i prompt.
                c1 = self._run_cli(
                    state_dir,
                    "create",
                    "-t",
                    "agy-main",
                    "--open",
                    "--wait",
                    "-p",
                    "HELLO_AGY",
                    env_extra={
                        **env_extra,
                        "ZED_THREADS_NO_OPEN": "0",
                        "ZED_THREADS_FOCUS_POLICY": "now",
                    },
                )
                self.assertEqual(c1.returncode, 0, c1.stderr)
                tid1 = c1.stdout.strip()
                st1 = json.loads(self._run_cli(state_dir, "status", tid1, "--json").stdout)
                self.assertEqual(st1["backend"], "agy")
                self.assertTrue(st1["ui_bound"])

                s1 = self._run_cli(state_dir, "send", tid1, "SECOND_AGY_TURN")
                self.assertEqual(s1.returncode, 0, s1.stderr)
                logs1 = self._run_cli(state_dir, "logs", tid1, "-n", "100").stdout
                self.assertIn("Antigravity CLI v1.5.20", logs1)
                self.assertIn("AGY_INIT:HELLO_AGY", logs1)
                self.assertIn("AGY_REPLY:SECOND_AGY_TURN", logs1)

                # 3. Shell backend runs stateful shell commands in its own tmux session.
                c2 = self._run_cli(
                    state_dir,
                    "create",
                    "-b",
                    "shell",
                    "-t",
                    "shell-worker",
                    "--open",
                    "--wait",
                    "-p",
                    "echo SHELL_INIT_OK",
                    env_extra={
                        **env_extra,
                        "ZED_THREADS_NO_OPEN": "0",
                        "ZED_THREADS_FOCUS_POLICY": "now",
                    },
                )
                self.assertEqual(c2.returncode, 0, c2.stderr)
                tid2 = c2.stdout.strip()
                st2 = json.loads(self._run_cli(state_dir, "status", tid2, "--json").stdout)
                self.assertEqual(st2["backend"], "shell")
                self.assertTrue(st2["ui_bound"])

                s2 = self._run_cli(state_dir, "send", tid2, "MYVAR=42; echo VALUE=$MYVAR")
                self.assertEqual(s2.returncode, 0, s2.stderr)
                self.assertIn("VALUE=42", s2.stdout)
                s2b = self._run_cli(state_dir, "send", tid2, "echo STILL=$MYVAR")
                self.assertEqual(s2b.returncode, 0, s2b.stderr)
                self.assertIn("STILL=42", s2b.stdout)

                # 3b. Default create defers the UI bind: session runs, no pane, no trigger fired.
                c3 = self._run_cli(
                    state_dir,
                    "create",
                    "-b",
                    "shell",
                    "-t",
                    "deferred-worker",
                    "--open",
                    "--wait",
                    "-p",
                    "echo DEFERRED_OK",
                    env_extra={**env_extra, "ZED_THREADS_NO_OPEN": "0"},
                )
                self.assertEqual(c3.returncode, 0, c3.stderr)
                tid3 = c3.stdout.strip()
                self.assertIn("deferred", c3.stderr.lower())
                st3 = json.loads(self._run_cli(state_dir, "status", tid3, "--json").stdout)
                self.assertFalse(st3["ui_bound"])
                self.assertTrue(st3["defer_ui"])
                self.assertIn("DEFERRED_OK", self._run_cli(state_dir, "logs", tid3).stdout)
                ls3 = self._run_cli(state_dir, "ls").stdout
                self.assertIn("defer", ls3)

                # 4. Deleting threads kills tmux sessions so Zed Terminal Thread PTYs exit cleanly.
                d = self._run_cli(state_dir, "delete", tid1, tid2, tid3)
                self.assertEqual(d.returncode, 0, d.stderr)
                exit_log = pathlib.Path(state_dir) / "pty_exit.log"
                deadline = time.monotonic() + 5.0
                while time.monotonic() < deadline:
                    if exit_log.exists() and len(exit_log.read_text(encoding="utf-8").splitlines()) >= 2:
                        break
                    time.sleep(0.05)
                lines = exit_log.read_text(encoding="utf-8").splitlines()
                self.assertEqual(lines[:2], ["rc=0", "rc=0"])
            finally:
                self._stop_daemon(state_dir)

    def test_mcp_stdio_full_lifecycle(self) -> None:
        with _short_state_dir() as state_dir:
            env = self._cli_env(state_dir)
            proc = subprocess.Popen(
                [LAUNCH, "mcp"],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=env,
                text=True,
                bufsize=1,
            )
            assert proc.stdin is not None and proc.stdout is not None

            def rpc(rid: int, method: str, params: dict) -> dict:
                proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params}) + "\n")
                proc.stdin.flush()
                line = proc.stdout.readline()
                return json.loads(line)

            try:
                init = rpc(1, "initialize", {"protocolVersion": "2025-03-26", "capabilities": {}})
                self.assertEqual(init["result"]["serverInfo"]["name"], "zed-threads")

                tools_resp = rpc(2, "tools/list", {})
                names = {t["name"] for t in tools_resp["result"]["tools"]}
                self.assertEqual(
                    names,
                    {"thread_create", "thread_list", "thread_send", "thread_logs", "thread_delete"},
                )

                c = rpc(
                    3,
                    "tools/call",
                    {
                        "name": "thread_create",
                        "arguments": {"backend": "shell", "cwd": str(REPO_ROOT), "prompt": "echo MCP_ONE", "wait": True, "open": False},
                    },
                )
                c_data = json.loads(c["result"]["content"][0]["text"])
                tid = c_data["thread"]["thread_id"]
                self.assertIn("MCP_ONE", c_data["output"])

                s = rpc(
                    4,
                    "tools/call",
                    {"name": "thread_send", "arguments": {"thread_id": tid, "prompt": "echo MCP_TWO", "wait": True}},
                )
                s_data = json.loads(s["result"]["content"][0]["text"])
                self.assertIn("MCP_TWO", s_data["output"])

                lg = rpc(5, "tools/call", {"name": "thread_logs", "arguments": {"thread_id": tid, "tail_lines": 20}})
                lg_data = json.loads(lg["result"]["content"][0]["text"])
                self.assertIn("MCP_TWO", lg_data["logs"])

                d = rpc(6, "tools/call", {"name": "thread_delete", "arguments": {"thread_id": tid}})
                d_data = json.loads(d["result"]["content"][0]["text"])
                self.assertEqual(d_data["deleted"], [tid])

                lst = rpc(7, "tools/call", {"name": "thread_list", "arguments": {}})
                lst_data = json.loads(lst["result"]["content"][0]["text"])
                self.assertEqual(lst_data["threads"], [])
            finally:
                proc.terminate()
                proc.wait(timeout=5)
                for pipe in (proc.stdin, proc.stdout, proc.stderr):
                    if pipe:
                        pipe.close()
                self._stop_daemon(state_dir)

    def test_nested_agent_session_creates_inspects_deletes_and_cascades(self) -> None:
        with _short_state_dir() as state_dir:
            try:
                script = (
                    "set -e; "
                    'CHILD=$(zed thread create -b shell -t nested-child --wait -p "echo NESTED_OK_99"); '
                    'echo "CREATED:$CHILD"; '
                    'zed thread ls --json; '
                    'zed thread logs "$CHILD"; '
                    'zed thread delete "$CHILD"; '
                    'SLEEP_ID=$(zed thread create -b shell -t sleeper -p "sleep 60"); '
                    'echo "SLEEPER:$SLEEP_ID"'
                )
                parent = self._run_cli(state_dir, "create", "-b", "shell", "-t", "parent-agent", "--wait", "-p", script)
                self.assertEqual(parent.returncode, 0, parent.stderr)
                parent_id = parent.stdout.strip()

                parent_logs = self._run_cli(state_dir, "logs", parent_id, "-n", "200").stdout
                self.assertIn("NESTED_OK_99", parent_logs)
                self.assertIn(f'"parent_thread_id": "{parent_id}"', parent_logs)

                sleeper_line = [ln for ln in parent_logs.splitlines() if ln.startswith("SLEEPER:")][0]
                sleeper_id = sleeper_line.split(":", 1)[1].strip()
                sleeper_status = json.loads(self._run_cli(state_dir, "status", sleeper_id, "--json").stdout)
                sleeper_pid = sleeper_status["pid"]
                self.assertIsNotNone(sleeper_pid)
                os.kill(sleeper_pid, 0)

                deleted = self._run_cli(state_dir, "delete", parent_id)
                self.assertEqual(deleted.returncode, 0, deleted.stderr)

                time.sleep(0.2)
                with self.assertRaises(ProcessLookupError):
                    os.kill(sleeper_pid, 0)

                remaining = json.loads(self._run_cli(state_dir, "ls", "--json").stdout)["threads"]
                self.assertEqual(remaining, [])
            finally:
                self._stop_daemon(state_dir)


if __name__ == "__main__":
    unittest.main()

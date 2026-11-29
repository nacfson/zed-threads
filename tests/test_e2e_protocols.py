from __future__ import annotations

import json
import os
import pathlib
import subprocess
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
    def _cli_env(self, state_dir: str) -> dict[str, str]:
        env = os.environ.copy()
        env["ZED_THREADS_STATE_DIR"] = state_dir
        env["ZED_THREADS_HOME"] = str(REPO_ROOT)
        env["ZED_THREADS_BIN_DIR"] = str(REPO_ROOT / "bin")
        env["PATH"] = f"{REPO_ROOT / 'bin'}:{env.get('PATH', '')}"
        return env

    def _run_cli(self, state_dir: str, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [ZED_SHIM, "thread", *args],
            env=self._cli_env(state_dir),
            capture_output=True,
            text=True,
            check=False,
        )

    def _stop_daemon(self, state_dir: str) -> None:
        subprocess.run(
            [LAUNCH, "daemon", "--stop"],
            env=self._cli_env(state_dir),
            capture_output=True,
            check=False,
        )

    def test_acp_terminal_card_create_and_delete(self) -> None:
        with _short_state_dir() as state_dir:
            env = self._cli_env(state_dir)
            proc = subprocess.Popen(
                [LAUNCH, "acp"],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=env,
                text=True,
                bufsize=1,
            )
            assert proc.stdin is not None and proc.stdout is not None
            seen_methods: list[str] = []
            seen_updates: list[dict] = []
            terms: dict[str, dict] = {}
            wlock = threading.Lock()
            ready_ev = threading.Event()
            release_ev = threading.Event()

            def send_acp(obj: dict) -> None:
                with wlock:
                    proc.stdin.write(json.dumps(obj) + "\n")
                    proc.stdin.flush()

            def reader() -> None:
                assert proc.stdout is not None
                for raw in proc.stdout:
                    raw = raw.strip()
                    if not raw:
                        continue
                    msg = json.loads(raw)
                    rid = msg.get("id")
                    method = msg.get("method")
                    if method is None:
                        if rid == 2:
                            ready_ev.set()
                        continue
                    seen_methods.append(method)
                    params = msg.get("params") or {}
                    if method == "session/update":
                        seen_updates.append(params.get("update") or {})
                    elif method == "terminal/create":
                        tid = f"zed_term_{len(terms) + 1}"
                        p = subprocess.Popen(
                            [params["command"], *(params.get("args") or [])],
                            cwd=params.get("cwd") or state_dir,
                            stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT,
                            text=True,
                        )
                        terms[tid] = {"proc": p}
                        send_acp({"jsonrpc": "2.0", "id": rid, "result": {"terminalId": tid}})
                    elif method == "terminal/output":
                        t = terms[params["terminalId"]]
                        p = t["proc"]
                        out_text = t.setdefault("out", "")
                        if p.poll() is not None and "read_done" not in t:
                            out_text += p.stdout.read()
                            t["out"] = out_text
                            t["read_done"] = True
                        res: dict = {"output": out_text, "truncated": False}
                        if p.poll() is not None:
                            res["exitStatus"] = {"exitCode": p.returncode}
                        send_acp({"jsonrpc": "2.0", "id": rid, "result": res})
                    elif method == "terminal/wait_for_exit":
                        p = terms[params["terminalId"]]["proc"]
                        code = p.wait()
                        send_acp({"jsonrpc": "2.0", "id": rid, "result": {"exitCode": code}})
                    elif method == "terminal/kill":
                        p = terms[params["terminalId"]]["proc"]
                        if p.poll() is None:
                            p.kill()
                            p.wait()
                        if p.stdout:
                            p.stdout.close()
                        send_acp({"jsonrpc": "2.0", "id": rid, "result": {}})
                    elif method == "terminal/release":
                        t_entry = terms.pop(params["terminalId"], None)
                        if t_entry and t_entry["proc"].stdout:
                            t_entry["proc"].stdout.close()
                        release_ev.set()
                        send_acp({"jsonrpc": "2.0", "id": rid, "result": {}})

            t = threading.Thread(target=reader, daemon=True)
            t.start()

            try:
                send_acp(
                    {
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "initialize",
                        "params": {
                            "protocolVersion": 1,
                            "clientCapabilities": {"terminal": True},
                            "clientInfo": {"name": "fake-zed", "version": "1.30.2"},
                        },
                    }
                )
                send_acp(
                    {
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "session/new",
                        "params": {"cwd": str(REPO_ROOT), "mcpServers": []},
                    }
                )
                self.assertTrue(ready_ev.wait(5.0))
                time.sleep(0.15)

                created = self._run_cli(state_dir, "create", "-b", "shell", "--wait", "-p", "echo ACP_TERM_OK")
                self.assertEqual(created.returncode, 0, created.stderr)
                tid = created.stdout.strip()
                self.assertTrue(tid.startswith("thr_"))

                logs = self._run_cli(state_dir, "logs", tid)
                self.assertIn("ACP_TERM_OK", logs.stdout)
                self.assertIn("terminal/create", seen_methods)
                self.assertTrue(any(u.get("sessionUpdate") == "tool_call" for u in seen_updates))

                deleted = self._run_cli(state_dir, "delete", tid)
                self.assertEqual(deleted.returncode, 0, deleted.stderr)
                self.assertTrue(release_ev.wait(5.0))
                self.assertIn("terminal/kill", seen_methods)
                self.assertIn("terminal/release", seen_methods)
            finally:
                proc.terminate()
                proc.wait(timeout=5)
                for pipe in (proc.stdin, proc.stdout, proc.stderr):
                    if pipe:
                        pipe.close()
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
                        "arguments": {"backend": "shell", "cwd": str(REPO_ROOT), "prompt": "echo MCP_ONE", "wait": True},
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

                parent_logs = self._run_cli(state_dir, "logs", parent_id).stdout
                self.assertIn("NESTED_OK_99", parent_logs)
                self.assertIn(f'"parent_thread_id": "{parent_id}"', parent_logs)

                # Extract sleeper child ID and verify parent deletion cascades & kills the sleeper PID.
                sleeper_line = [ln for ln in parent_logs.splitlines() if ln.startswith("SLEEPER:")][0]
                sleeper_id = sleeper_line.split(":", 1)[1].strip()
                sleeper_status = json.loads(self._run_cli(state_dir, "status", sleeper_id, "--json").stdout)
                sleeper_pid = sleeper_status["pid"]
                self.assertIsNotNone(sleeper_pid)
                os.kill(sleeper_pid, 0)

                deleted = self._run_cli(state_dir, "delete", parent_id)
                self.assertEqual(deleted.returncode, 0, deleted.stderr)

                with self.assertRaises(ProcessLookupError):
                    os.kill(sleeper_pid, 0)

                remaining = json.loads(self._run_cli(state_dir, "ls", "--json").stdout)["threads"]
                self.assertEqual(remaining, [])
            finally:
                self._stop_daemon(state_dir)


if __name__ == "__main__":
    unittest.main()

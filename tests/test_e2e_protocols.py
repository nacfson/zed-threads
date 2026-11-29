from __future__ import annotations

import itertools
import json
import os
import pathlib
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
            [LAUNCH, "daemon", "--stop"],
            env=self._cli_env(state_dir),
            capture_output=True,
            check=False,
        )

    def test_acp_multi_session_terminal_and_agent_streaming(self) -> None:
        with _short_state_dir() as state_dir:
            trigger_file = pathlib.Path(state_dir) / "zed-urls.log"
            fake_zed = pathlib.Path(state_dir) / "fake-zed"
            fake_zed.write_text(
                f"#!/bin/sh\nprintf '%s\\n' \"$@\" >> {trigger_file}\n",
                encoding="utf-8",
            )
            fake_zed.chmod(0o755)

            mock_acp_agent = pathlib.Path(state_dir) / "mock_acp.py"
            mock_acp_agent.write_text(
                """import json, sys
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    m, rid = msg.get("method"), msg.get("id")
    if m == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "mock_s1"}}), flush=True)
    elif m == "session/prompt":
        sid = msg["params"]["sessionId"]
        txt = msg["params"]["prompt"][0]["text"]
        print(json.dumps({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": {"sessionUpdate": "tool_call", "toolCallId": "tc1", "title": "Running view_file", "kind": "read", "status": "completed"}}}), flush=True)
        print(json.dumps({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"ECHO:{txt}"}}}}), flush=True)
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}}), flush=True)
""",
                encoding="utf-8",
            )

            env = self._cli_env(state_dir, {"ZED_REAL_BIN": str(fake_zed)})
            # Stop any old daemon and restart daemon with ZED_REAL_BIN in environment.
            self._stop_daemon(state_dir)
            self.assertEqual(self._run_cli(state_dir, "ls", env_extra={"ZED_REAL_BIN": str(fake_zed)}).returncode, 0)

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
            updates_by_session: dict[str, list[dict]] = {}
            terms: dict[str, dict] = {}
            session_ids: dict[int, str] = {}
            wlock = threading.Lock()
            req_ids = itertools.count(1)
            session_events: dict[int, threading.Event] = {}
            release_ev = threading.Event()

            def send_acp(obj: dict) -> None:
                with wlock:
                    proc.stdin.write(json.dumps(obj) + "\n")
                    proc.stdin.flush()

            def request_new_session() -> str:
                rid = next(req_ids)
                ev = threading.Event()
                session_events[rid] = ev
                send_acp(
                    {
                        "jsonrpc": "2.0",
                        "id": rid,
                        "method": "session/new",
                        "params": {"cwd": str(REPO_ROOT), "mcpServers": []},
                    }
                )
                self.assertTrue(ev.wait(5.0), "timed out waiting for session/new")
                return session_ids[rid]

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
                        if rid in session_events:
                            session_ids[rid] = (msg.get("result") or {}).get("sessionId", "")
                            session_events[rid].set()
                        continue
                    seen_methods.append(method)
                    params = msg.get("params") or {}
                    if method == "session/update":
                        sid = params.get("sessionId", "")
                        updates_by_session.setdefault(sid, []).append(params.get("update") or {})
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

            threading.Thread(target=reader, daemon=True).start()

            def watch_triggers() -> None:
                seen_lines = 0
                while not stop_watch.is_set():
                    if trigger_file.exists():
                        lines = trigger_file.read_text(encoding="utf-8").splitlines()
                        while seen_lines < len(lines):
                            if "zed://agent" in lines[seen_lines]:
                                request_new_session()
                            seen_lines += 1
                    time.sleep(0.05)

            stop_watch = threading.Event()
            threading.Thread(target=watch_triggers, daemon=True).start()

            try:
                init_id = next(req_ids)
                session_events[init_id] = threading.Event()
                send_acp(
                    {
                        "jsonrpc": "2.0",
                        "id": init_id,
                        "method": "initialize",
                        "params": {
                            "protocolVersion": 1,
                            "clientCapabilities": {"terminal": True},
                            "clientInfo": {"name": "fake-zed", "version": "1.30.2"},
                        },
                    }
                )
                self.assertTrue(session_events[init_id].wait(5.0))

                # 1. Shell thread created with --open and no prompt, then driven with send.
                c1 = self._run_cli(
                    state_dir,
                    "create",
                    "-b",
                    "shell",
                    "-t",
                    "live-shell",
                    "--open",
                    env_extra={"ZED_REAL_BIN": str(fake_zed), "ZED_THREADS_NO_OPEN": "0"},
                )
                self.assertEqual(c1.returncode, 0, c1.stderr)
                tid1 = c1.stdout.strip()
                st1 = json.loads(self._run_cli(state_dir, "status", tid1, "--json").stdout)
                self.assertTrue(st1["ui_bound"])

                s1 = self._run_cli(state_dir, "send", tid1, "echo ACP_TERM_OK")
                self.assertEqual(s1.returncode, 0, s1.stderr)
                self.assertIn("ACP_TERM_OK", s1.stdout)
                st1_after = json.loads(self._run_cli(state_dir, "status", tid1, "--json").stdout)
                self.assertEqual(len(st1_after["zed_terminal_ids"]), 1)

                # 2. Second concurrent thread using acp backend streams tool_call + agent_message_chunk.
                c2 = self._run_cli(
                    state_dir,
                    "create",
                    "-b",
                    "acp",
                    "-t",
                    "live-acp",
                    "--acp-cmd",
                    f"{sys.executable} {mock_acp_agent}",
                    "--open",
                    "--wait",
                    "-p",
                    "HELLO_AGENT",
                    env_extra={"ZED_REAL_BIN": str(fake_zed), "ZED_THREADS_NO_OPEN": "0"},
                )
                self.assertEqual(c2.returncode, 0, c2.stderr)
                tid2 = c2.stdout.strip()
                self.assertNotEqual(tid1, tid2)
                time.sleep(0.1)

                u1 = updates_by_session.get(tid1, [])
                u2 = updates_by_session.get(tid2, [])
                self.assertTrue(any(u.get("sessionUpdate") == "session_info_update" and tid1 in u.get("title", "") for u in u1))
                self.assertTrue(any(u.get("sessionUpdate") == "tool_call" for u in u1))
                self.assertTrue(any(u.get("sessionUpdate") == "user_message_chunk" for u in u2))
                self.assertTrue(any(u.get("sessionUpdate") == "tool_call" and u.get("title") == "Running view_file" for u in u2))
                self.assertTrue(any(u.get("sessionUpdate") == "agent_message_chunk" and "ECHO:HELLO_AGENT" in (u.get("content") or {}).get("text", "") for u in u2))

                # 3. Headless thread opened later replays prior transcript into a newly claimed session.
                c3 = self._run_cli(state_dir, "create", "-b", "shell", "-t", "headless-later", "--wait", "-p", "echo REPLAY_ME")
                tid3 = c3.stdout.strip()
                opened = self._run_cli(state_dir, "open", tid3, env_extra={"ZED_REAL_BIN": str(fake_zed)})
                self.assertEqual(opened.returncode, 0, opened.stderr)
                time.sleep(0.1)
                u3 = updates_by_session.get(tid3, [])
                self.assertTrue(any("REPLAY_ME" in (u.get("content") or {}).get("text", "") for u in u3))

                deleted = self._run_cli(state_dir, "delete", tid1, tid2, tid3)
                self.assertEqual(deleted.returncode, 0, deleted.stderr)
                self.assertTrue(release_ev.wait(5.0))
                self.assertIn("terminal/kill", seen_methods)
                self.assertIn("terminal/release", seen_methods)
            finally:
                stop_watch.set()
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

                parent_logs = self._run_cli(state_dir, "logs", parent_id).stdout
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

                with self.assertRaises(ProcessLookupError):
                    os.kill(sleeper_pid, 0)

                remaining = json.loads(self._run_cli(state_dir, "ls", "--json").stdout)["threads"]
                self.assertEqual(remaining, [])
            finally:
                self._stop_daemon(state_dir)


if __name__ == "__main__":
    unittest.main()

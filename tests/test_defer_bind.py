from __future__ import annotations

import pathlib
import sys
import tempfile
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from zed_threads import hub as hub_mod  # noqa: E402


class DeferBindTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        state_dir = pathlib.Path(self.tmp.name) / "state"
        self.daemon = hub_mod.ThreadHubDaemon(state_dir=state_dir)
        self.rec = self.daemon.registry.create(
            title="deferred",
            backend="shell",
            cwd=self.tmp.name,
        )
        self.daemon.registry.update(self.rec.thread_id, defer_ui=True)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def test_no_bind_when_another_app_has_focus(self) -> None:
        for state in ("other", "unknown"):
            with mock.patch.object(hub_mod, "focused_app_state", return_value=state), mock.patch.object(
                self.daemon, "_open_in_zed_terminal_thread"
            ) as opener:
                self.assertEqual(self.daemon.defer_bind_once(), "skip")
            opener.assert_not_called()
            self.assertFalse(self.daemon.registry.get(self.rec.thread_id).ui_bound)

    def test_no_bind_while_the_user_is_typing_in_zed(self) -> None:
        with mock.patch.object(hub_mod, "focused_app_state", return_value="zed"), mock.patch.object(
            hub_mod, "screen_is_locked", return_value=False
        ), mock.patch.object(
            hub_mod, "desktop_idle_ms", return_value=120
        ), mock.patch.object(self.daemon, "_open_in_zed_terminal_thread") as opener:
            self.assertEqual(self.daemon.defer_bind_once(idle_floor_ms=800), "skip")
        opener.assert_not_called()

    def test_no_bind_while_the_screen_is_locked(self) -> None:
        with mock.patch.object(hub_mod, "focused_app_state", return_value="zed"), mock.patch.object(
            hub_mod, "screen_is_locked", return_value=True
        ), mock.patch.object(self.daemon, "_open_in_zed_terminal_thread") as opener:
            self.assertEqual(self.daemon.defer_bind_once(), "skip")
        opener.assert_not_called()

    def test_binds_only_with_focused_idle_zed_and_never_focus_steals(self) -> None:
        calls: list[dict] = []

        def _fake_open(thread_id: str, timeout: float = 4.0, *, assume_focused: bool = False) -> bool:
            calls.append({"thread_id": thread_id, "assume_focused": assume_focused})
            return True

        with mock.patch.object(hub_mod, "focused_app_state", return_value="zed"), mock.patch.object(
            hub_mod, "screen_is_locked", return_value=False
        ), mock.patch.object(
            hub_mod, "desktop_idle_ms", return_value=5000
        ), mock.patch.object(self.daemon, "_open_in_zed_terminal_thread", side_effect=_fake_open):
            self.assertEqual(self.daemon.defer_bind_once(idle_floor_ms=800), "bound")

        self.assertEqual(calls, [{"thread_id": self.rec.thread_id, "assume_focused": True}])
        rec = self.daemon.registry.get(self.rec.thread_id)
        self.assertTrue(rec.ui_bound)
        self.assertFalse(rec.defer_ui)

    def test_failed_bind_backs_off_instead_of_retrying_every_tick(self) -> None:
        with mock.patch.object(hub_mod, "focused_app_state", return_value="zed"), mock.patch.object(
            hub_mod, "screen_is_locked", return_value=False
        ), mock.patch.object(
            hub_mod, "desktop_idle_ms", return_value=5000
        ), mock.patch.object(self.daemon, "_open_in_zed_terminal_thread", return_value=False):
            self.assertEqual(self.daemon.defer_bind_once(), "wait")
            # Backoff must make the very next tick a no-op.
            self.assertEqual(self.daemon.defer_bind_once(), "skip")
        rec = self.daemon.registry.get(self.rec.thread_id)
        self.assertTrue(rec.defer_ui)
        self.assertFalse(rec.ui_bound)


if __name__ == "__main__":
    unittest.main()

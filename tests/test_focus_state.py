from __future__ import annotations

import pathlib
import sys
import types
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from zed_threads import zed_bin  # noqa: E402


class _StateSet:
    def __init__(self, active: bool) -> None:
        self._active = active

    def get_states(self) -> list[str]:
        return ["ACTIVE"] if self._active else []


class _Node:
    def __init__(self, name: str = "", active: bool = False, children: list | None = None) -> None:
        self._name = name
        self._active = active
        self._children = children or []

    def get_name(self) -> str:
        return self._name

    def get_child_count(self) -> int:
        return len(self._children)

    def get_child_at_index(self, idx: int):
        return self._children[idx] if 0 <= idx < len(self._children) else None

    def get_state_set(self) -> _StateSet:
        return _StateSet(self._active)


def _install_fake_atspi(apps: list[_Node] | None, raises: bool = False) -> dict:
    fake_gi = types.ModuleType("gi")
    fake_gi.require_version = lambda *a, **k: None  # type: ignore[attr-defined]
    fake_repo = types.ModuleType("gi.repository")

    class FakeAtspi:
        class StateType:
            ACTIVE = "ACTIVE"

        @staticmethod
        def get_desktop(_idx: int):
            if raises:
                raise RuntimeError("no a11y bus")
            return _Node(children=apps or [])

    fake_repo.Atspi = FakeAtspi  # type: ignore[attr-defined]
    fake_gi.repository = fake_repo  # type: ignore[attr-defined]
    return {"gi": fake_gi, "gi.repository": fake_repo}


class FocusedAppStateTests(unittest.TestCase):
    def setUp(self) -> None:
        self.env = mock.patch.dict(
            "os.environ", {"AT_SPI_BUS_ADDRESS": "unix:path=/run/user/1000/at-spi/bus"}, clear=False
        )
        self.env.start()

    def tearDown(self) -> None:
        self.env.stop()

    def _call(self, apps: list[_Node] | None, raises: bool = False) -> str:
        modules = _install_fake_atspi(apps, raises=raises)
        with mock.patch.dict(sys.modules, modules):
            return zed_bin.focused_app_state()

    def test_other_app_holding_focus_is_reported_as_other(self) -> None:
        apps = [_Node("Brave Browser", children=[_Node("a page", active=True)])]
        self.assertEqual(self._call(apps), "other")

    def test_no_active_window_means_zed_has_focus(self) -> None:
        # Zed never appears on the a11y bus, so a quiet desktop is the Zed signal.
        apps = [_Node("gnome-shell", children=[_Node("Shell", active=False)])]
        self.assertEqual(self._call(apps), "zed")

    def test_empty_accessible_desktop_is_unknown_not_zed(self) -> None:
        self.assertEqual(self._call([]), "unknown")

    def test_dead_accessibility_bus_is_unknown(self) -> None:
        self.assertEqual(self._call(None, raises=True), "unknown")


if __name__ == "__main__":
    unittest.main()

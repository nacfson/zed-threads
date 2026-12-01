from __future__ import annotations

import ast
import fcntl
import glob
import os
import pathlib
import platform
import re
import shutil
import struct
import subprocess
import sys
import threading
import time

SHIM_MARKER = "zed-threads-shim"

_UI_SET_EVBIT = 0x40045564
_UI_SET_KEYBIT = 0x40045565
_UI_DEV_SETUP = 0x405C5503
_UI_DEV_CREATE = 0x5501
_UI_DEV_DESTROY = 0x5502
_EV_SYN = 0
_EV_KEY = 1
_SYN_REPORT = 0
_KEY_1 = 2
_KEY_0 = 11
_KEY_T = 20
_KEY_LEFTCTRL = 29
_KEY_LEFTSHIFT = 42
_KEY_LEFTALT = 56
_KEY_LEFTMETA = 125


def _is_our_shim(path: pathlib.Path) -> bool:
    try:
        real = path.resolve()
        if real.name in ("zed", "zed-thread", "zed-threads-launch"):
            head = real.read_bytes()[:512]
            if SHIM_MARKER.encode("ascii") in head:
                return True
    except OSError:
        pass
    return False


def find_real_zed_command() -> list[str]:
    override = os.environ.get("ZED_REAL_BIN", "").strip()
    if override and os.access(override, os.X_OK):
        return [override]

    for name in ("zed", "zeditor"):
        for directory in os.environ.get("PATH", "").split(os.pathsep):
            if not directory:
                continue
            cand = pathlib.Path(directory) / name
            if cand.is_file() and os.access(cand, os.X_OK) and not _is_our_shim(cand):
                return [str(cand)]

    well_known = [
        pathlib.Path.home() / ".local" / "zed.app" / "bin" / "zed",
        pathlib.Path("/usr/bin/zeditor"),
        pathlib.Path("/usr/local/bin/zed"),
        pathlib.Path("/Applications/Zed.app/Contents/MacOS/cli"),
    ]
    for cand in well_known:
        if cand.is_file() and os.access(cand, os.X_OK) and not _is_our_shim(cand):
            return [str(cand)]

    if shutil.which("flatpak"):
        probe = subprocess.run(
            ["flatpak", "info", "dev.zed.Zed"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        if probe.returncode == 0:
            return ["flatpak", "run", "--command=/app/bin/zed", "dev.zed.Zed"]

    raise FileNotFoundError("Could not locate a real Zed binary or Flatpak dev.zed.Zed installation")


def _desktop_env() -> dict[str, str]:
    env = os.environ.copy()
    rt = env.get("XDG_RUNTIME_DIR") or f"/run/user/{os.getuid()}"
    if os.path.isdir(rt):
        env.setdefault("XDG_RUNTIME_DIR", rt)
        bus = os.path.join(rt, "bus")
        if os.path.exists(bus):
            env.setdefault("DBUS_SESSION_BUS_ADDRESS", f"unix:path={bus}")
        if "WAYLAND_DISPLAY" not in env:
            sockets = [
                os.path.basename(p)
                for p in sorted(glob.glob(os.path.join(rt, "wayland-*")))
                if not p.endswith(".lock")
            ]
            if sockets:
                env["WAYLAND_DISPLAY"] = sockets[0]
    if "DISPLAY" not in env and os.path.exists("/tmp/.X11-unix/X0"):
        env["DISPLAY"] = ":0"
    return env


def _ensure_atspi_env(env: dict[str, str] | None = None) -> None:
    """Export the session's a11y bus address when a plain shell did not inherit it."""
    if os.environ.get("AT_SPI_BUS_ADDRESS"):
        return
    base = env or _desktop_env()
    if not shutil.which("gdbus"):
        return
    try:
        res = subprocess.run(
            [
                "gdbus",
                "call",
                "--session",
                "--dest",
                "org.a11y.Bus",
                "--object-path",
                "/org/a11y/bus",
                "--method",
                "org.a11y.Bus.GetAddress",
            ],
            env=base,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=1.5,
            check=False,
        )
        if res.returncode != 0:
            return
        match = re.search(r"'(unix:[^']+)'", res.stdout)
        if not match:
            return
        os.environ.setdefault("AT_SPI_BUS_ADDRESS", match.group(1))
        os.environ.setdefault("AT_SPI_BUS", match.group(1))
    except Exception:
        return


def _macos_frontmost_app() -> str | None:
    """Display name of the frontmost macOS app, via lsappinfo (no Automation grant)."""
    if not shutil.which("lsappinfo"):
        return None
    try:
        front = subprocess.run(
            ["lsappinfo", "front"],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=2.0,
            check=False,
        )
        first = (front.stdout or "").strip().splitlines()
        asn = first[0].strip() if first else ""
        if not asn.startswith("ASN:"):
            return None
        info = subprocess.run(
            ["lsappinfo", "info", "-only", "name", asn],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=2.0,
            check=False,
        )
        match = re.search(r'"([^"]+)"', info.stdout or "")
        return match.group(1) if match else None
    except Exception:
        return None


def _macos_focused_app_state() -> str:
    name = _macos_frontmost_app()
    if not name:
        return "unknown"
    return "zed" if "zed" in name.lower() else "other"


def focused_app_state() -> str:
    """"zed", "other", or "unknown" for the currently focused window.

    Zed publishes no AT-SPI tree, so when Zed has focus the desktop has no
    ACTIVE window at all. That makes "enumeration worked but nothing is ACTIVE"
    the positive signal for Zed, and any other ACTIVE window a positive signal
    that focus is somewhere else. A dead accessibility bus is "unknown", which
    callers must treat as "do not inject keys". On macOS the frontmost app is
    reported by lsappinfo, so Zed can be matched positively there.
    """
    if platform.system() == "Darwin":
        return _macos_focused_app_state()
    env = _desktop_env()
    for key in ("XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"):
        if key in env and key not in os.environ:
            os.environ[key] = env[key]
    _ensure_atspi_env(env)
    try:
        import gi

        gi.require_version("Atspi", "2.0")
        from gi.repository import Atspi

        desktop = Atspi.get_desktop(0)
        enumerated = False
        for i in range(desktop.get_child_count()):
            app = desktop.get_child_at_index(i)
            if not app:
                continue
            enumerated = True
            app_name = (app.get_name() or "").lower()
            for j in range(app.get_child_count()):
                win = app.get_child_at_index(j)
                if not win:
                    continue
                if Atspi.StateType.ACTIVE in win.get_state_set().get_states():
                    win_name = (win.get_name() or "").lower()
                    return "zed" if ("zed" in app_name or "zed" in win_name) else "other"
        return "zed" if enumerated else "unknown"
    except Exception:
        return "unknown"


def screen_is_locked() -> bool:
    """True when the screen shield/lock is up, so synthetic keys cannot land in an entry."""
    if platform.system() == "Darwin":
        try:
            res = subprocess.run(
                ["ioreg", "-n", "Root", "-d", "1"],
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=2.0,
                check=False,
            )
            return bool(re.search(r'CGSSessionScreenIsLocked"\s*=\s*Yes', res.stdout or ""))
        except Exception:
            return False
    if not shutil.which("gdbus"):
        return False
    try:
        res = subprocess.run(
            [
                "gdbus",
                "call",
                "--session",
                "--dest",
                "org.gnome.ScreenSaver",
                "--object-path",
                "/org/gnome/ScreenSaver",
                "--method",
                "org.gnome.ScreenSaver.GetActive",
            ],
            env=_desktop_env(),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=1.5,
            check=False,
        )
        return res.returncode == 0 and "true" in res.stdout.lower()
    except Exception:
        return False


def macos_keystroke_granted() -> bool | None:
    """Whether this process may post synthetic keystrokes (macOS UI scripting).

    `UI elements enabled` answers exactly that without typing anything; None
    means "not macOS" or "could not ask".
    """
    if platform.system() != "Darwin" or not shutil.which("osascript"):
        return None
    try:
        res = subprocess.run(
            ["osascript", "-e", 'tell application "System Events" to get UI elements enabled'],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=4.0,
            check=False,
        )
        text = (res.stdout or "").strip().lower()
        if res.returncode == 0 and text in ("true", "false"):
            return text == "true"
    except Exception:
        return None
    return None


def desktop_idle_ms() -> int | None:
    """Milliseconds since the last input event (Mutter on Linux, HIDIdleTime on macOS)."""
    if platform.system() == "Darwin":
        try:
            for cmd in (["ioreg", "-c", "IOHIDSystem", "-r", "-d", "1"], ["ioreg", "-l"]):
                res = subprocess.run(
                    cmd,
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    text=True,
                    timeout=4.0,
                    check=False,
                )
                match = re.search(r'"HIDIdleTime"\s*=\s*(\d+)', res.stdout or "")
                if match:
                    return int(match.group(1)) // 1_000_000
        except Exception:
            return None
        return None
    if not shutil.which("gdbus"):
        return None
    try:
        res = subprocess.run(
            [
                "gdbus",
                "call",
                "--session",
                "--dest",
                "org.gnome.Mutter.IdleMonitor",
                "--object-path",
                "/org/gnome/Mutter/IdleMonitor/Core",
                "--method",
                "org.gnome.Mutter.IdleMonitor.GetIdletime",
            ],
            env=_desktop_env(),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=1.5,
            check=False,
        )
        if res.returncode != 0:
            return None
        match = re.search(r"uint64\s+(\d+)", res.stdout)
        if match:
            return int(match.group(1))
    except Exception:
        pass
    return None


def _non_zed_window_is_active() -> bool:
    env = _desktop_env()
    for key in ("XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"):
        if key in env and key not in os.environ:
            os.environ[key] = env[key]
    try:
        import gi

        gi.require_version("Atspi", "2.0")
        from gi.repository import Atspi

        desktop = Atspi.get_desktop(0)
        for i in range(desktop.get_child_count()):
            app = desktop.get_child_at_index(i)
            if not app:
                continue
            app_name = (app.get_name() or "").lower()
            for j in range(app.get_child_count()):
                win = app.get_child_at_index(j)
                if not win:
                    continue
                if Atspi.StateType.ACTIVE in win.get_state_set().get_states():
                    win_name = (win.get_name() or "").lower()
                    return ("zed" not in app_name) and ("zed" not in win_name)
    except Exception:
        return False
    return False


def _zed_gnome_dock_slot() -> int | None:
    try:
        import gi

        gi.require_version("Atspi", "2.0")
        from gi.repository import Atspi

        desktop = Atspi.get_desktop(0)
        shell = desktop.get_child_at_index(0)
        if shell:
            queue = [shell]
            while queue:
                node = queue.pop(0)
                if not node:
                    continue
                if node.get_child_count() >= 3:
                    names: list[str] = []
                    for i in range(node.get_child_count()):
                        ch = node.get_child_at_index(i)
                        if not ch:
                            continue
                        nm = (ch.get_name() or "").strip()
                        if not nm and ch.get_child_count() > 0:
                            sub = ch.get_child_at_index(0)
                            if sub:
                                nm = (sub.get_name() or "").strip()
                        names.append(nm)
                    if "Zed" in names:
                        slot = names.index("Zed") + 1
                        if 1 <= slot <= 10:
                            return slot
                for i in range(min(node.get_child_count(), 60)):
                    queue.append(node.get_child_at_index(i))
    except Exception:
        pass

    try:
        res = subprocess.run(
            ["gsettings", "get", "org.gnome.shell", "favorite-apps"],
            env=_desktop_env(),
            capture_output=True,
            text=True,
            timeout=1.5,
            check=False,
        )
        if res.returncode == 0 and res.stdout.strip():
            favs = ast.literal_eval(res.stdout.strip())
            if isinstance(favs, list):
                for idx, entry in enumerate(favs[:10], 1):
                    if entry in ("dev.zed.Zed.desktop", "zed.desktop"):
                        return idx
    except Exception:
        pass
    return None


def focus_zed_window() -> None:
    env = _desktop_env()
    if platform.system() == "Linux" and shutil.which("gdbus"):
        desktop_id = "dev.zed.Zed.desktop" if pathlib.Path.home().joinpath(".var/app/dev.zed.Zed").exists() else "zed.desktop"
        try:
            subprocess.run(
                [
                    "gdbus",
                    "call",
                    "--session",
                    "--dest",
                    "org.gnome.Shell",
                    "--object-path",
                    "/org/gnome/Shell",
                    "--method",
                    "org.gnome.Shell.FocusApp",
                    desktop_id,
                ],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=1.5,
                check=False,
            )
        except Exception:
            pass

    try:
        cmd = find_real_zed_command() + ["zed://open"]
        subprocess.run(
            cmd,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=3.0,
            check=False,
        )
    except Exception:
        pass


class UInputShortcutSender:
    """Emit Super+<slot> and Ctrl+Alt+Shift+T via Linux /dev/uinput with fallbacks."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._fd: int | None = None

    def _ensure_device(self) -> int:
        if self._fd is not None:
            return self._fd
        fd = os.open("/dev/uinput", os.O_WRONLY | os.O_NONBLOCK)
        try:
            fcntl.ioctl(fd, _UI_SET_EVBIT, _EV_SYN)
            fcntl.ioctl(fd, _UI_SET_EVBIT, _EV_KEY)
            # Register full keyboard range so udev sets ID_INPUT_KEYBOARD=1 for XKB chords.
            for code in range(1, 128):
                fcntl.ioctl(fd, _UI_SET_KEYBIT, code)
            setup = struct.pack("<4H80sI", 0x03, 0x1234, 0x5678, 1, b"zed-threads-hotkey", 0)
            fcntl.ioctl(fd, _UI_DEV_SETUP, setup)
            fcntl.ioctl(fd, _UI_DEV_CREATE)
            time.sleep(0.45)
            self._fd = fd
            return fd
        except Exception:
            try:
                os.close(fd)
            except OSError:
                pass
            raise

    @staticmethod
    def _emit(fd: int, ev_type: int, code: int, value: int) -> None:
        os.write(fd, struct.pack("@llHHi", 0, 0, ev_type, code, value))

    def _send_chord(self, modifiers: tuple[int, ...], key: int) -> bool:
        with self._lock:
            try:
                fd = self._ensure_device()
                for m in modifiers:
                    self._emit(fd, _EV_KEY, m, 1)
                self._emit(fd, _EV_SYN, _SYN_REPORT, 0)
                time.sleep(0.03)
                self._emit(fd, _EV_KEY, key, 1)
                self._emit(fd, _EV_SYN, _SYN_REPORT, 0)
                time.sleep(0.04)
                self._emit(fd, _EV_KEY, key, 0)
                self._emit(fd, _EV_SYN, _SYN_REPORT, 0)
                time.sleep(0.02)
                for m in reversed(modifiers):
                    self._emit(fd, _EV_KEY, m, 0)
                self._emit(fd, _EV_SYN, _SYN_REPORT, 0)
                return True
            except OSError as exc:
                print(f"[zed-threads] uinput chord error: {exc}", file=sys.stderr, flush=True)
                self._close_locked()
                return False

    def send_super_number(self, slot: int) -> bool:
        if platform.system() != "Linux" or slot < 1 or slot > 10:
            return False
        num_key = _KEY_0 if slot == 10 else (_KEY_1 + slot - 1)
        return self._send_chord((_KEY_LEFTMETA,), num_key)

    def send_new_terminal_shortcut(self, activate: bool = True) -> bool:
        if platform.system() == "Linux":
            if self._send_chord((_KEY_LEFTCTRL, _KEY_LEFTALT, _KEY_LEFTSHIFT), _KEY_T):
                return True

            env = _desktop_env()
            fallbacks = [
                ["wtype", "-M", "ctrl", "-M", "alt", "-M", "shift", "-k", "t", "-m", "shift", "-m", "alt", "-m", "ctrl"],
                ["ydotool", "key", "29:1", "56:1", "42:1", "20:1", "20:0", "42:0", "56:0", "29:0"],
                ["xdotool", "key", "--clearmodifiers", "ctrl+alt+shift+t"],
            ]
            for cmd in fallbacks:
                if shutil.which(cmd[0]):
                    res = subprocess.run(cmd, env=env, capture_output=True, timeout=2.0, check=False)
                    if res.returncode == 0:
                        return True
            return False

        if platform.system() == "Darwin" and shutil.which("osascript"):
            argv = ["osascript"]
            if activate:
                argv += ["-e", 'tell application "Zed" to activate', "-e", "delay 0.15"]
            argv += [
                "-e",
                'tell application "System Events" to keystroke "t" using {control down, option down, shift down}',
            ]
            res = subprocess.run(argv, capture_output=True, timeout=3.0, check=False)
            return res.returncode == 0

        return False

    def _close_locked(self) -> None:
        if self._fd is None:
            return
        fd = self._fd
        self._fd = None
        try:
            fcntl.ioctl(fd, _UI_DEV_DESTROY)
        except OSError:
            pass
        try:
            os.close(fd)
        except OSError:
            pass

    def close(self) -> None:
        with self._lock:
            self._close_locked()


def trigger_zed_new_terminal_thread(
    shortcut_sender: UInputShortcutSender,
    *,
    settle_s: float = 0.22,
    assume_focused: bool = False,
) -> bool:
    test_cmd = os.environ.get("ZED_THREADS_TRIGGER_CMD", "").strip()
    if test_cmd:
        subprocess.Popen(
            test_cmd,
            shell=True,
            env=os.environ.copy(),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        return True

    if not assume_focused:
        if platform.system() == "Linux":
            if _non_zed_window_is_active():
                slot = _zed_gnome_dock_slot()
                if slot:
                    shortcut_sender.send_super_number(slot)
                    time.sleep(0.28)
                else:
                    focus_zed_window()
                    time.sleep(settle_s)
        else:
            focus_zed_window()
            time.sleep(settle_s)

    return shortcut_sender.send_new_terminal_shortcut(activate=not assume_focused)

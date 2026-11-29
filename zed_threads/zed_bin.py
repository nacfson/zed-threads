from __future__ import annotations

import os
import pathlib
import shutil
import subprocess

SHIM_MARKER = "zed-threads-shim"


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


def trigger_zed_agent_panel(uri: str = "zed://agent") -> None:
    cmd = find_real_zed_command() + [uri]
    subprocess.Popen(
        cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )

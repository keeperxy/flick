"""Isolated settings for the Linux AT-SPI and Orca checks."""

import json
import os
from pathlib import Path
import subprocess


def enable_atspi():
    subprocess.run(
        ["gdbus", "call", "--session", "--dest", "org.a11y.Bus",
         "--object-path", "/org/a11y/bus", "--method", "org.freedesktop.DBus.Properties.Set",
         "org.a11y.Status", "IsEnabled", "<true>"],
        check=True, timeout=10,
    )


def flick_env(profile, rust_log, *, library=None, data="data"):
    root = Path(profile)
    settings = root / "settings.json"
    values = {
        "remote": {"setup_done": True},
        "transfers": {"seed_completed": True},
        "appearance": {"language": "en"},
    }
    if library is not None:
        values["library"] = library
    settings.write_text(json.dumps(values), encoding="utf-8")
    return {
        **os.environ,
        "FLICK_SETTINGS_PATH": str(settings),
        "FLICK_DATA_DIR": str(root / data),
        "FLICK_DOWNLOAD_DIR": str(root / "downloads"),
        "FLICK_LOCAL_TRANSFERS": "1",
        "FLICK_AUDIO": "null",
        "RUST_LOG": rust_log,
    }

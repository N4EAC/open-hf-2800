"""open-hf-2800 version string, and the packaged build's own label when there is one."""

from __future__ import annotations

import sys
from pathlib import Path

__version__ = "0.5.2-beta.3"

BUILD_VERSION_FILE = "BUILD-VERSION.txt"


def build_version(app_dir: Path | None = None) -> str | None:
    """Release label written next to the frozen `ohf-daemon.exe` by the Windows packager (e.g. a fork test build).

    None when running from source or when the file is missing or unreadable.
    """
    if app_dir is None:
        if not getattr(sys, "frozen", False):
            return None
        app_dir = Path(sys.executable).resolve().parent
    try:
        text = (Path(app_dir) / BUILD_VERSION_FILE).read_text(encoding="utf-8-sig").strip()
    except (OSError, UnicodeDecodeError):
        return None
    return text.splitlines()[0][:80] if text else None

"""Single-use job kits: the code and starter a Vast instance fetches at boot.

The gpu CLI writes each kit to the kit directory as <sha256>.tgz, then its
record <sha256>.json holding {"expires_at": epoch seconds}. The SHA-256 covers
256 random bits inside the kit, so the name cannot be guessed, and it is the
only credential: GET /job-kit/<sha256> serves the kit once, before it expires,
and never again. The instance checks the same SHA-256 before it unpacks.

A claimed kit is opened and unlinked at once, and sent from the open file, so
nothing another request does (every request sweeps the directory first) can
remove it mid-send.
"""

from __future__ import annotations

import json
import re
import time
from pathlib import Path
from typing import BinaryIO

from .config import Config

KIT_PATH = "/job-kit"
TOKEN = re.compile(r"[0-9a-f]{64}")
TAKEN = ".tgz.taken"
# A claim renames, opens and unlinks in one step, so a .taken file is left
# only by a crash midway. Sweep it once it is this old.
TAKEN_SECONDS = 60
# The gpu CLI writes <sha256>.tgz, then <sha256>.json.tmp, then renames it to
# <sha256>.json. A kit or staged record with no record this long after it was
# written was left by a CLI that died between the steps.
ORPHAN_SECONDS = 3600


def kit_dir(config: Config) -> Path:
    return config.data_dir.resolve() / "kits"


def kit_env(config: Config) -> dict[str, str]:
    """What the gpu CLI needs to publish kits this server serves."""
    return {"GPU_KIT_DIR": str(kit_dir(config)), "GPU_KIT_URL": config.public_url + KIT_PATH}


def _expires_at(record: Path) -> float | None:
    try:
        value = json.loads(record.read_text()).get("expires_at")
    except (OSError, ValueError, AttributeError):
        return None
    return value if isinstance(value, int | float) else None


def claim(directory: Path, token: str, now: float) -> BinaryIO | None:
    """Take the kit for `token` if it is complete and unexpired, as an open file
    already removed from the directory; None otherwise.

    The rename is the single use: of two requests for one kit, one rename
    succeeds and the other finds nothing. The caller closes the file once it
    is sent.
    """
    if not TOKEN.fullmatch(token):
        return None
    record = directory / f"{token}.json"
    expires_at = _expires_at(record)
    if expires_at is None:
        return None
    taken = directory / f"{token}{TAKEN}"
    try:
        (directory / f"{token}.tgz").rename(taken)
    except OSError:
        return None
    record.unlink(missing_ok=True)
    try:
        if now >= expires_at:
            return None
        return taken.open("rb")
    except OSError:
        return None
    finally:
        taken.unlink(missing_ok=True)


def _older_than(path: Path, seconds: float) -> bool:
    """Whether `path` was last written more than `seconds` ago."""
    try:
        return path.stat().st_mtime < time.time() - seconds
    except OSError:
        return False


def sweep(directory: Path, now: float) -> None:
    """Remove expired kits, and files a crash left behind: a claimed kit never
    unlinked, or a kit whose record was never written."""
    if not directory.is_dir():
        return
    for path in directory.iterdir():
        name = path.name
        if name.endswith(TAKEN):
            if _older_than(path, TAKEN_SECONDS):
                path.unlink(missing_ok=True)
        elif name.endswith(".json.tmp") or (
                name.endswith(".tgz") and not (directory / f"{name[:-4]}.json").exists()):
            if _older_than(path, ORPHAN_SECONDS):
                path.unlink(missing_ok=True)
        elif name.endswith(".json") and TOKEN.fullmatch(name[:-5]):
            expires_at = _expires_at(path)
            if expires_at is not None and now >= expires_at:
                (directory / f"{name[:-5]}.tgz").unlink(missing_ok=True)
                path.unlink(missing_ok=True)

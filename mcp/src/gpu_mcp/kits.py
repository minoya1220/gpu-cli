"""Single-use job kits: the code and starter a Vast instance fetches at boot.

The gpu CLI writes each kit to the kit directory as <sha256>.tgz, then its
record <sha256>.json holding {"expires_at": epoch seconds}. The SHA-256 covers
256 random bits inside the kit, so the name cannot be guessed, and it is the
only credential: GET /job-kit/<sha256> serves the kit once, before it expires,
and never again. The instance checks the same SHA-256 before it unpacks.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

from .config import Config

KIT_PATH = "/job-kit"
TOKEN = re.compile(r"[0-9a-f]{64}")
TAKEN = ".tgz.taken"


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


def claim(directory: Path, token: str, now: float) -> Path | None:
    """Take the kit for `token` if it is complete and unexpired; None otherwise.

    The rename is the single use: of two requests for one kit, one rename
    succeeds and the other finds nothing. The caller deletes the returned file
    once it is sent.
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
    if now >= expires_at:
        taken.unlink(missing_ok=True)
        return None
    return taken


def sweep(directory: Path, now: float) -> None:
    """Remove expired kits and kits already sent, should a send have died midway."""
    if not directory.is_dir():
        return
    for path in directory.iterdir():
        name = path.name
        if name.endswith(TAKEN):
            path.unlink(missing_ok=True)
        elif name.endswith(".json") and TOKEN.fullmatch(name[:-5]):
            expires_at = _expires_at(path)
            if expires_at is not None and now >= expires_at:
                (directory / f"{name[:-5]}.tgz").unlink(missing_ok=True)
                path.unlink(missing_ok=True)

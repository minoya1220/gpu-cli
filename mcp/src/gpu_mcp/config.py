"""Server configuration: a TOML file for policy, the environment for secrets."""

from __future__ import annotations

import fnmatch
import math
import os
import re
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import urlparse

import tomllib

CLIENT_ID_ENV = "GPU_MCP_GITHUB_CLIENT_ID"
CLIENT_SECRET_ENV = "GPU_MCP_GITHUB_CLIENT_SECRET"
CONFIG_ENV = "GPU_MCP_CONFIG"

# Environment variables never passed to the gpu child process.
SECRET_ENV = (CLIENT_ID_ENV, CLIENT_SECRET_ENV)

# The claude.ai connector callback (and the one Anthropic says it may move to).
DEFAULT_REDIRECT_URIS = (
    "https://claude.ai/api/mcp/auth_callback",
    "https://claude.com/api/mcp/auth_callback",
)

_DURATION = re.compile(r"^(?:([0-9]+)d)?(?:([0-9]+)h)?(?:([0-9]+)m)?(?:([0-9]+)s)?$")


class ConfigError(Exception):
    pass


def parse_duration(text: str) -> int:
    """Seconds in a gpu-style duration such as 30m, 2h or 1h30m."""
    match = _DURATION.match(text) if isinstance(text, str) and text else None
    if not match or not any(match.groups()):
        raise ValueError(f"Use a duration such as 30m, 2h or 1h30m, not {text!r}.")
    seconds = sum(int(n or 0) * unit for n, unit in zip(match.groups(), (86400, 3600, 60, 1)))
    if seconds <= 0:
        raise ValueError("Duration must be positive.")
    return seconds


@dataclass(frozen=True)
class Caps:
    """At least one of max_job_spend (the most one job may cost: its hourly price
    times its lifetime) and max_price_per_hour is set."""

    max_price_per_hour: float | None
    max_expire_seconds: int
    daily_spend_per_caller: float
    max_job_spend: float | None = None


@dataclass(frozen=True)
class Limits:
    inline_files_max_count: int = 20
    inline_file_max_bytes: int = 64 * 1024
    inline_files_max_total_bytes: int = 256 * 1024
    log_max_bytes: int = 32 * 1024
    output_file_max_bytes: int = 32 * 1024
    outputs_inline_total_bytes: int = 64 * 1024
    command_max_bytes: int = 16 * 1024
    tool_wait_seconds: float = 20.0
    read_timeout_seconds: float = 90.0


@dataclass(frozen=True)
class Config:
    public_url: str
    allowed_github_users: frozenset[str]
    caps: Caps
    limits: Limits = field(default_factory=Limits)
    allowed_github_ids: frozenset[int] = frozenset()
    host: str = "127.0.0.1"
    port: int = 8765
    gpu_binary: str = "gpu"
    data_dir: Path = Path("~/.local/state/gpu-mcp").expanduser()
    redirect_uris: tuple[str, ...] = DEFAULT_REDIRECT_URIS
    allow_loopback_redirects: bool = False
    owner_labels: dict[str, str] = field(default_factory=dict)
    access_token_seconds: int = 3600
    refresh_token_seconds: int = 30 * 86400
    work_retention_days: int = 7
    # Patterns a run_job source_repo must match, or None for any repository.
    allowed_source_repos: tuple[str, ...] | None = None
    github_client_id: str = field(default="", repr=False)
    github_client_secret: str = field(default="", repr=False)

    @property
    def issuer_url(self) -> str:
        return self.public_url

    @property
    def resource_url(self) -> str:
        return self.public_url + "/mcp"

    @property
    def github_callback_url(self) -> str:
        return self.public_url + "/github/callback"

    def redirect_allowed(self, uri: str) -> bool:
        """A listed redirect URI, or (when enabled) any http loopback one, as native apps
        such as Claude Code use (RFC 8252 section 7.3)."""
        if uri in self.redirect_uris:
            return True
        parsed = urlparse(uri)
        return (self.allow_loopback_redirects and parsed.scheme == "http"
                and parsed.hostname in ("127.0.0.1", "localhost", "::1"))

    def allowed(self, login: str | None, github_id: int | None = None) -> bool:
        """A listed numeric GitHub user ID, or a listed username.

        IDs never change; a username can be renamed and then taken by
        another account, so a username entry admits whoever holds it now.
        """
        if _github_id(github_id) and github_id in self.allowed_github_ids:
            return True
        return bool(login) and login.lower() in self.allowed_github_users

    def source_repo_allowed(self, repo: str) -> bool:
        """Whether run_job may clone `repo`, as the caller wrote it.

        The server clones with the local git credentials of whoever runs it,
        so without a list every allowed caller can run, and so read, any
        repository those credentials can see. Patterns are shell globs
        (`*` matches any characters, `/` included), compared case-insensitively
        with the repository exactly as written: list each form callers use,
        such as `acme/*` and `https://github.com/acme/*`."""
        if self.allowed_source_repos is None:
            return True
        return any(fnmatch.fnmatchcase(repo.lower(), p.lower()) for p in self.allowed_source_repos)

    def warnings(self) -> list[str]:
        warnings = []
        if self.allowed_github_users:
            warnings.append(
                "allowed_github_users lists GitHub usernames, which can be renamed and then taken by "
                "another account. List numeric user IDs under allowed_github_ids instead "
                "(gh api users/USERNAME --jq .id prints one).")
        if self.allowed_source_repos is None and len(self.allowed_github_users) + len(self.allowed_github_ids) > 1:
            warnings.append(
                "More than one GitHub user is allowed and allowed_source_repos is not set, so each of them "
                "can run any repository the server's git credentials can read. List the repositories "
                "under allowed_source_repos.")
        return warnings

    def owner_label(self, login: str) -> str:
        """The gpu --owner label for a GitHub login (gpu allows 1-32 of [a-z0-9_-])."""
        label = self.owner_labels.get(login.lower(), login.lower())
        if not re.fullmatch(r"[a-z0-9_-]{1,32}", label):
            raise ValueError(
                f"GitHub login {login!r} is not a valid gpu owner label; "
                "map it under [owner_labels] in the server config."
            )
        return label


def _github_id(value) -> bool:
    """A GitHub numeric user ID: a positive integer, not a bool."""
    return isinstance(value, int) and not isinstance(value, bool) and value > 0


def _number(table: dict, key: str, default=None, kind=float):
    value = table.get(key, default)
    if value is None:
        raise ConfigError(f"Missing config key {key}.")
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ConfigError(f"Config key {key} must be a number.")
    if isinstance(value, float) and not math.isfinite(value):
        # TOML reads `nan` and `inf` as floats; either would disable a cap.
        raise ConfigError(f"Config key {key} must be a finite number.")
    value = kind(value)
    if value <= 0:
        raise ConfigError(f"Config key {key} must be positive.")
    return value


def load(path: str | os.PathLike | None = None, env: dict[str, str] | None = None) -> Config:
    env = os.environ if env is None else env
    path = Path(path or env.get(CONFIG_ENV) or "~/.config/gpu-mcp/config.toml").expanduser()
    try:
        raw = tomllib.loads(path.read_text())
    except FileNotFoundError:
        raise ConfigError(f"No config file at {path}.") from None
    except tomllib.TOMLDecodeError as exc:
        raise ConfigError(f"Invalid TOML in {path}: {exc}") from None
    return from_dict(raw, env)


def from_dict(raw: dict, env: dict[str, str]) -> Config:
    public_url = str(raw.get("public_url", "")).rstrip("/")
    parsed = urlparse(public_url)
    loopback = parsed.hostname in ("127.0.0.1", "localhost")
    if not parsed.hostname or (parsed.scheme != "https" and not loopback) or parsed.path:
        raise ConfigError("public_url must be an https origin such as https://mac.tailnet.ts.net.")
    users = raw.get("allowed_github_users", [])
    if not isinstance(users, list) or not all(isinstance(u, str) and u for u in users):
        raise ConfigError("allowed_github_users must be a list of GitHub usernames.")
    ids = raw.get("allowed_github_ids", [])
    if not isinstance(ids, list) or not all(_github_id(i) for i in ids):
        raise ConfigError("allowed_github_ids must be a list of numeric GitHub user IDs.")
    if not users and not ids:
        raise ConfigError("List at least one GitHub user ID under allowed_github_ids.")
    caps_raw = raw.get("caps", {})
    try:
        max_expire = parse_duration(caps_raw.get("max_expire", ""))
    except ValueError as exc:
        raise ConfigError(f"caps.max_expire: {exc}") from None
    price_caps = {key: None if caps_raw.get(key) is None else _number(caps_raw, key)
                  for key in ("max_job_spend", "max_price_per_hour")}
    if all(value is None for value in price_caps.values()):
        raise ConfigError("Set caps.max_job_spend or caps.max_price_per_hour (or both).")
    caps = Caps(
        max_expire_seconds=max_expire,
        daily_spend_per_caller=_number(caps_raw, "daily_spend_per_caller"),
        **price_caps,
    )
    limits_raw = raw.get("limits", {})
    defaults = Limits()
    limits = Limits(
        **{
            name: _number(limits_raw, name, getattr(defaults, name), type(getattr(defaults, name)))
            for name in Limits.__dataclass_fields__
        }
    )
    client_id = env.get(CLIENT_ID_ENV, "")
    client_secret = env.get(CLIENT_SECRET_ENV, "")
    if not client_id or not client_secret:
        raise ConfigError(f"Set {CLIENT_ID_ENV} and {CLIENT_SECRET_ENV} in the environment.")
    redirect_uris = raw.get("redirect_uris", list(DEFAULT_REDIRECT_URIS))
    if not isinstance(redirect_uris, list) or not all(isinstance(u, str) for u in redirect_uris):
        raise ConfigError("redirect_uris must be a list of URLs.")
    host = str(raw.get("host", "127.0.0.1"))
    if host not in ("127.0.0.1", "localhost", "::1"):
        raise ConfigError("host must be a loopback address; put Tailscale Funnel in front for remote access.")
    owner_labels = {str(k).lower(): str(v) for k, v in raw.get("owner_labels", {}).items()}
    source_repos = raw.get("allowed_source_repos")
    if source_repos is not None and (
            not isinstance(source_repos, list) or not all(isinstance(p, str) and p for p in source_repos)):
        raise ConfigError("allowed_source_repos must be a list of repository patterns such as \"acme/*\".")
    return Config(
        public_url=public_url,
        allowed_github_users=frozenset(u.lower() for u in users),
        allowed_github_ids=frozenset(ids),
        caps=caps,
        limits=limits,
        host=host,
        port=int(_number(raw, "port", 8765, int)),
        gpu_binary=str(raw.get("gpu_binary", "gpu")),
        data_dir=Path(str(raw.get("data_dir", "~/.local/state/gpu-mcp"))).expanduser(),
        redirect_uris=tuple(redirect_uris),
        allow_loopback_redirects=raw.get("allow_loopback_redirects", False) is True,
        owner_labels=owner_labels,
        access_token_seconds=int(_number(raw, "access_token_seconds", 3600, int)),
        refresh_token_seconds=int(_number(raw, "refresh_token_seconds", 30 * 86400, int)),
        work_retention_days=int(_number(raw, "work_retention_days", 7, int)),
        allowed_source_repos=None if source_repos is None else tuple(source_repos),
        github_client_id=client_id,
        github_client_secret=client_secret,
    )

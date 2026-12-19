"""The MCP server: tools over OAuth-protected streamable HTTP on localhost."""

from __future__ import annotations

import os
import time
from collections.abc import Iterator
from typing import Annotated, Any, BinaryIO, Literal
from urllib.parse import urlparse

import httpx
from pydantic import Field
from starlette.applications import Starlette
from starlette.background import BackgroundTask
from starlette.requests import Request
from starlette.responses import Response, StreamingResponse

from mcp.server.auth.middleware.auth_context import get_access_token
from mcp.server.auth.settings import AuthSettings, ClientRegistrationOptions, RevocationOptions
from mcp.server.mcpserver import MCPServer
from mcp.server.transport_security import TransportSecuritySettings

from . import kits
from .audit import Audit
from .auth import SCOPE, GitHubOAuthProvider
from .config import Config
from .tools import GpuTools, ToolError

INSTRUCTIONS = """Runs GPU jobs on Vast.ai through the owner's gpu CLI.
Code comes from a git repository and ref the job's machine fetches through the
server (push your branch first). run_job returns quickly: poll job_status until
the state is succeeded, failed, cancelled, expired or lost, read job_logs while
it runs, then call job_outputs before the job's expires_at, which downloads the
outputs and destroys the instance. Prices are USD per hour; the server caps the
hourly price, the lifetime and the daily spend per caller. Pass mode "vm" to
search_offers and run_job for a Vast VM, which exposes the GPU performance
counters Nsight Compute (ncu) needs; it boots slower than a container."""

Mode = Annotated[Literal["container", "vm"], Field(
    description="container (default), or vm: a Vast VM with GPU performance counters for profiling "
                "(Nsight Compute ncu and CUDA 12.8 nvcc on PATH); boots slower. Use the same mode in "
                "search_offers and run_job.")]
POWER_MIN = ("Minimum GPU power limit in whole watts per GPU (Vast's gpu_max_power). An offer that "
             "lists no power limit never matches a power bound.")
POWER_MAX = ("Maximum GPU power limit in whole watts per GPU (Vast's gpu_max_power). An offer that "
             "lists no power limit never matches a power bound.")


def _chunks(file: BinaryIO, size: int = 1 << 20) -> Iterator[bytes]:
    """A kit's bytes, read from its open file, which is closed at the end."""
    with file:
        while chunk := file.read(size):
            yield chunk


def _caller() -> str:
    token = get_access_token()
    if token is None or not token.subject:
        raise ToolError("Not authenticated.")
    return token.subject


def build(config: Config, http: httpx.AsyncClient | None = None) -> Starlette:
    """The ASGI app; `app.state` carries `provider` and `tools` for tests."""
    audit = Audit(config.data_dir / "audit.jsonl")
    provider = GitHubOAuthProvider(config, audit, http)
    tools = GpuTools(config, audit)
    auth = AuthSettings(
        issuer_url=config.issuer_url,
        resource_server_url=config.resource_url,
        # load_access_token checks the token's resource itself, so a client
        # that sends no RFC 8707 resource indicator still works.
        validate_token_resource=False,
        required_scopes=[SCOPE],
        client_registration_options=ClientRegistrationOptions(
            enabled=True, valid_scopes=[SCOPE], default_scopes=[SCOPE]
        ),
        revocation_options=RevocationOptions(enabled=True),
    )
    server = MCPServer(
        "gpu",
        instructions=INSTRUCTIONS,
        auth_server_provider=provider,
        auth=auth,
    )

    @server.custom_route("/github/callback", methods=["GET"])
    async def github_callback(request: Request):
        return await provider.github_callback(request)

    @server.custom_route(kits.KIT_PATH + "/{token}", methods=["GET"])
    async def job_kit(request: Request):
        # Unauthenticated on purpose: the instance has no OAuth token, and the
        # unguessable, single-use, expiring name is the credential.
        if request.method != "GET":
            # Starlette answers HEAD on a GET route; a HEAD must not use up the kit.
            return Response(status_code=405, headers={"Allow": "GET", "Cache-Control": "no-store"})
        directory = kits.kit_dir(config)
        now = time.time()
        kits.sweep(directory, now)
        kit = kits.claim(directory, request.path_params["token"], now)
        if kit is None:
            return Response(status_code=404, headers={"Cache-Control": "no-store"})
        # Sent whole from the open file: no Range, which would use up the kit
        # without sending it.
        size = os.fstat(kit.fileno()).st_size
        return StreamingResponse(_chunks(kit), media_type="application/gzip",
                                 headers={"Cache-Control": "no-store", "Content-Length": str(size)},
                                 background=BackgroundTask(kit.close))

    @server.tool()
    async def search_offers(
        gpu: Annotated[str, Field(description="GPU model, e.g. 'RTX 4090' or 'H100 SXM'.")],
        num_gpus: Annotated[int, Field(description="GPUs per instance.")] = 1,
        max_price: Annotated[float | None, Field(description="Max total USD/hour; default the server cap.")] = None,
        expire: Annotated[str, Field(description="Planned lifetime such as 30m or 2h, for the estimate.")] = "1h",
        disk: Annotated[int | None, Field(description="Disk GB; default the gpu config.")] = None,
        min_gpu_ram: Annotated[float | None, Field(description="Minimum GPU RAM in GB per GPU.")] = None,
        limit: Annotated[int, Field(description="At most this many offers (1 to 25).")] = 10,
        mode: Mode = "container",
        min_gpu_power: Annotated[int | None, Field(description=POWER_MIN)] = None,
        max_gpu_power: Annotated[int | None, Field(description=POWER_MAX)] = None,
    ) -> dict[str, Any]:
        """List the Vast offers run_job could rent now with these filters, cheapest first: offer_id,
        GPU, count, GPU RAM, GPU power limit in watts (gpu_max_power_w), hourly price, estimated cost for `expire`, reliability, location and
        known_good (a job started on that machine in this mode in the last 7 days; run_job without
        `offer` prefers such a machine when it costs little more than the cheapest), plus the server
        caps and the caller's remaining daily budget. Pass an offer_id to run_job as `offer` with the
        same filters. Rents nothing."""
        caller = _caller()
        args = {"gpu": gpu, "num_gpus": num_gpus, "max_price": max_price, "expire": expire, "disk": disk,
                "min_gpu_ram": min_gpu_ram, "limit": limit, "mode": mode,
                "min_gpu_power": min_gpu_power, "max_gpu_power": max_gpu_power}
        return await tools.call("search_offers", caller, args, lambda: tools.search_offers(
            caller, gpu, num_gpus, max_price, expire, disk, min_gpu_ram, limit, mode,
            min_gpu_power, max_gpu_power))

    @server.tool()
    async def run_job(
        source_repo: Annotated[str, Field(description="Git repo: GitHub owner/name, https:// URL or git@host:path.")],
        ref: Annotated[str, Field(description="Commit SHA, branch or tag to run (push it first).")],
        command: Annotated[list[str], Field(description="Program and arguments, e.g. ['python', 'train.py']. "
                                            "Use ['sh', '-c', '...'] for shell syntax.")],
        gpu: Annotated[str, Field(description="GPU model, e.g. 'RTX 4090'.")],
        expire: Annotated[str, Field(description="Lifetime ceiling such as 45m or 2h, boot and output "
                                     "collection included; must exceed 10m. The instance is destroyed then.")],
        num_gpus: int = 1,
        max_price: Annotated[float | None, Field(description="Max total USD/hour; default the server cap.")] = None,
        outputs: Annotated[str, Field(description="Results folder relative to the repo root.")] = "outputs",
        files: Annotated[dict[str, str] | None, Field(
            description="Small extra text files to add to the checkout, relative path -> content.")] = None,
        setup: Annotated[str | None, Field(description="Shell command that installs dependencies "
                                           "(default: uv for uv.lock/pyproject.toml/requirements.txt).")] = None,
        no_setup: Annotated[bool, Field(description="Skip dependency setup.")] = False,
        image: Annotated[str | None, Field(description="Container image override (container mode only).")] = None,
        disk: Annotated[int | None, Field(description="Disk GB; default the gpu config.")] = None,
        min_gpu_ram: Annotated[float | None, Field(description="Minimum GPU RAM in GB per GPU.")] = None,
        offer: Annotated[int | None, Field(description="An offer_id from search_offers, searched with the "
                                           "same filters; default the cheapest matching offer.")] = None,
        mode: Mode = "container",
        min_gpu_power: Annotated[int | None, Field(description=POWER_MIN)] = None,
        max_gpu_power: Annotated[int | None, Field(description=POWER_MAX)] = None,
    ) -> dict[str, Any]:
        """Start a GPU job on Vast from a git commit. Returns a job_id once the job runs, or a
        launch_id to poll with job_status while the machine boots. The job writes results to
        `outputs`; collect them with job_outputs before expires_at. The daily spend cap counts an
        hourly price times expire: the offer's, or with no offer the third cheapest match's, so a
        retry on another machine fits. The job never rents above that price, retries included."""
        caller = _caller()
        args = {"source_repo": source_repo, "ref": ref, "command": command, "gpu": gpu,
                "expire": expire, "num_gpus": num_gpus, "max_price": max_price, "outputs": outputs,
                "files": files, "setup": setup, "no_setup": no_setup, "image": image, "disk": disk,
                "min_gpu_ram": min_gpu_ram, "offer": offer, "mode": mode,
                "min_gpu_power": min_gpu_power, "max_gpu_power": max_gpu_power}
        return await tools.call("run_job", caller, args, lambda: tools.run_job(
            caller, source_repo, ref, command, gpu, expire, num_gpus, max_price, outputs, files,
            setup, no_setup, image, disk, min_gpu_ram, offer, mode, min_gpu_power, max_gpu_power))

    @server.tool()
    async def job_status(
        job_id: Annotated[str, Field(description="job_id or launch_id from run_job.")],
    ) -> dict[str, Any]:
        """A job's state (starting, booting, running, succeeded, failed, cancelled, expired or lost),
        exit code, elapsed time, estimated cost and deadline."""
        caller = _caller()
        return await tools.call("job_status", caller, {"job_id": job_id},
                                lambda: tools.job_status(caller, job_id))

    @server.tool()
    async def job_logs(
        job_id: str,
        offset: Annotated[int | None, Field(description="Byte offset to read from (next_offset of an "
                                            "earlier call); omit for the tail.")] = None,
        max_bytes: Annotated[int | None, Field(description="At most this many bytes (server limit applies).")] = None,
    ) -> dict[str, Any]:
        """The job's combined output: the tail by default, or from `offset`, size-limited. For a
        finished job whose machine does not answer in time, returns retryable: true and an empty log;
        call again, or call job_outputs, after which the log is read from the collected outputs."""
        caller = _caller()
        return await tools.call("job_logs", caller, {"job_id": job_id, "offset": offset, "max_bytes": max_bytes},
                                lambda: tools.job_logs(caller, job_id, offset, max_bytes))

    @server.tool()
    async def job_outputs(
        job_id: str,
        path: Annotated[str | None, Field(description="One result file to read, as listed.")] = None,
        offset: Annotated[int, Field(description="Byte offset within `path`.")] = 0,
    ) -> dict[str, Any]:
        """Collect a finished job's results: downloads them to the server and destroys the instance,
        then lists the files with sizes, small text files inline. With `path`, reads one file in
        size-limited chunks. Returns state 'collecting' if the download takes longer; call again."""
        caller = _caller()
        return await tools.call("job_outputs", caller, {"job_id": job_id, "path": path, "offset": offset},
                                lambda: tools.job_outputs(caller, job_id, path, offset))

    @server.tool()
    async def cancel_job(job_id: str) -> dict[str, Any]:
        """Stop a job and destroy its instance. Its outputs are lost."""
        caller = _caller()
        return await tools.call("cancel_job", caller, {"job_id": job_id},
                                lambda: tools.cancel_job(caller, job_id))

    @server.tool()
    async def list_jobs() -> dict[str, Any]:
        """The caller's jobs with their states, launches still starting, the caller's estimated
        spend in the last 24 hours and the server caps."""
        caller = _caller()
        return await tools.call("list_jobs", caller, {}, lambda: tools.list_jobs(caller))

    public = urlparse(config.public_url)
    public_host = public.netloc
    security = TransportSecuritySettings(
        enable_dns_rebinding_protection=True,
        allowed_hosts=[public_host, f"127.0.0.1:{config.port}", f"localhost:{config.port}"],
        allowed_origins=[config.public_url, "https://claude.ai", "https://claude.com"],
    )
    app = server.streamable_http_app(
        json_response=True,
        stateless_http=True,
        transport_security=security,
        host=config.host,
    )
    app.state.provider = provider
    app.state.tools = tools
    return app

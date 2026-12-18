import hashlib
import json
import os
import time

import httpx
import pytest
from conftest import job
from gpu_mcp import kits
from gpu_mcp.server import build
from starlette.testclient import TestClient

PUBLIC = "https://gpu.example.ts.net"


def publish(kit_dir, body=b"kit bytes", expires_at=None):
    """Write a kit the way the gpu CLI does: <sha256>.tgz beside <sha256>.json."""
    kit_dir.mkdir(parents=True, exist_ok=True)
    token = hashlib.sha256(body).hexdigest()
    (kit_dir / f"{token}.tgz").write_bytes(body)
    meta = {"expires_at": int(time.time()) + 600 if expires_at is None else expires_at}
    (kit_dir / f"{token}.json").write_text(json.dumps(meta) + "\n")
    return token


@pytest.fixture
def client(config):
    app = build(config, httpx.AsyncClient(transport=httpx.MockTransport(lambda r: httpx.Response(404))))
    with TestClient(app, base_url=PUBLIC) as c:
        yield c


def kit_dir(config):
    return config.data_dir.resolve() / "kits"


def test_a_kit_downloads_once_and_is_gone(client, config):
    token = publish(kit_dir(config))
    first = client.get(f"/job-kit/{token}")
    assert first.status_code == 200 and first.content == b"kit bytes"
    assert first.headers["cache-control"] == "no-store"
    assert client.get(f"/job-kit/{token}").status_code == 404
    assert list(kit_dir(config).iterdir()) == []


def test_an_expired_kit_is_refused_and_removed(client, config):
    token = publish(kit_dir(config), expires_at=int(time.time()) - 1)
    assert client.get(f"/job-kit/{token}").status_code == 404
    assert list(kit_dir(config).iterdir()) == []


@pytest.mark.parametrize("token", ["0" * 64, "A" * 64, "abc", "../" + "0" * 61, "0" * 64 + ".json"])
def test_an_unknown_or_malformed_token_is_refused(client, config, token):
    publish(kit_dir(config))
    assert client.get(f"/job-kit/{token}").status_code == 404


def test_a_kit_without_its_expiry_is_refused(client, config):
    token = publish(kit_dir(config))
    (kit_dir(config) / f"{token}.json").unlink()
    assert client.get(f"/job-kit/{token}").status_code == 404


def test_claim_is_single_use_even_when_two_requests_race(config):
    token = publish(kit_dir(config))
    now = time.time()
    first = kits.claim(kit_dir(config), token, now)
    assert first is not None and first.read() == b"kit bytes"
    first.close()
    assert kits.claim(kit_dir(config), token, now) is None


def test_sweep_removes_expired_and_orphaned_kits_only(config):
    d = kit_dir(config)
    live = publish(d, b"live")
    old = publish(d, b"old", expires_at=int(time.time()) - 1)
    left = d / ("f" * 64 + ".tgz.taken")
    left.write_bytes(b"left over")
    fresh = d / ("e" * 64 + ".tgz.taken")
    fresh.write_bytes(b"just claimed")
    stale = time.time() - kits.TAKEN_SECONDS - 1
    os.utime(left, (stale, stale))
    kits.sweep(d, time.time())
    # A crash's leftover goes once it is a minute old; a just-claimed one stays.
    assert sorted(p.name for p in d.iterdir()) == sorted(
        [fresh.name, f"{live}.json", f"{live}.tgz"]
    )
    assert old not in {p.stem for p in d.iterdir()}


def test_jobs_are_started_with_the_kit_server(tools, fake_gpu, config):
    fake_gpu.offers(0.5)
    fake_gpu.reply("job start", {**job("job-1"), "price_per_hour": 0.5, "phase": "started",
                                 "results_dir": "/x/gpu-runs/job-1", "created": True})
    from test_tools import RUN, call
    call(tools, "run_job", **RUN)
    start = [c for c in fake_gpu.calls() if c["argv"][1:3] == ["job", "start"]][0]
    assert start["env"]["GPU_KIT_DIR"] == str(kit_dir(config))
    assert start["env"]["GPU_KIT_URL"] == PUBLIC + "/job-kit"

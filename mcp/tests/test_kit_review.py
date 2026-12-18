"""Reproducing tests for the kit endpoint findings of the security review
(KIT-1 to KIT-3 in docs/security-review.md on main)."""

import os
import time

from gpu_mcp import kits
from test_kits import client, kit_dir, publish  # noqa: F401 (client is a fixture)


def test_kit1_another_request_between_claim_and_send_does_not_break_the_download(
        client, config, monkeypatch):  # noqa: F811
    """Any request runs the sweep first. One that lands after a kit was claimed
    but before its response is sent must not delete it."""
    token = publish(kit_dir(config))
    claim = kits.claim

    def claim_then_another_request(directory, token, now):
        taken = claim(directory, token, now)
        # Another request (a second instance booting, or anyone on the
        # internet asking for any token) starts by sweeping the directory.
        kits.sweep(directory, time.time())
        return taken

    monkeypatch.setattr(kits, "claim", claim_then_another_request)
    reply = client.get(f"/job-kit/{token}")
    assert reply.status_code == 200 and reply.content == b"kit bytes"
    assert list(kit_dir(config).iterdir()) == []


def test_kit2_a_head_request_does_not_use_up_the_kit(client, config):  # noqa: F811
    token = publish(kit_dir(config))
    assert client.head(f"/job-kit/{token}").status_code == 405
    reply = client.get(f"/job-kit/{token}")
    assert reply.status_code == 200 and reply.content == b"kit bytes"


def test_kit2_a_range_request_gets_the_whole_kit(client, config):  # noqa: F811
    token = publish(kit_dir(config))
    reply = client.get(f"/job-kit/{token}", headers={"Range": "bytes=0-2"})
    assert reply.status_code == 200 and reply.content == b"kit bytes"
    assert reply.headers["content-length"] == str(len(b"kit bytes"))


def test_kit3_a_kit_whose_record_was_never_written_is_swept_once_stale(config):
    d = kit_dir(config)
    d.mkdir(parents=True)
    old_orphan, new_orphan = d / ("a" * 64 + ".tgz"), d / ("b" * 64 + ".tgz")
    old_tmp = d / ("c" * 64 + ".json.tmp")
    for path in (old_orphan, new_orphan, old_tmp):
        path.write_bytes(b"code")
    hour_ago = time.time() - kits.ORPHAN_SECONDS - 1
    for path in (old_orphan, old_tmp):
        os.utime(path, (hour_ago, hour_ago))
    kits.sweep(d, time.time())
    assert sorted(p.name for p in d.iterdir()) == [new_orphan.name]

"""Reproducing tests for the OAuth findings of the security review (docs/security-review.md).

Each test names its finding. Before the fixes they fail; they pin the fixes.
"""

from urllib.parse import parse_qs, urlparse

import httpx
import pytest
from conftest import audit_lines, make_config
from gpu_mcp import auth
from gpu_mcp.server import build
import test_auth
from test_auth import CALLBACK, list_jobs, register, tokens
from starlette.testclient import TestClient

@pytest.fixture
def github():
    return test_auth.GitHub()


@pytest.fixture
def client(config, github):
    app = build(config, httpx.AsyncClient(transport=httpx.MockTransport(github.handler)))
    with TestClient(app, base_url=test_auth.PUBLIC) as c:
        yield c


AUTHORIZE = {"response_type": "code", "redirect_uri": CALLBACK, "state": "s",
             "code_challenge": "c" * 43, "code_challenge_method": "S256", "scope": "gpu"}


def authorize(client, client_id, state="s"):
    reply = client.get("/authorize", params={**AUTHORIZE, "client_id": client_id, "state": state},
                       follow_redirects=False)
    assert reply.status_code == 302, reply.text
    return reply


def github_state(reply) -> str:
    return parse_qs(urlparse(reply.headers["location"]).query)["state"][0]


# SEC-1: the GitHub login must finish in the browser that started it ----------

def test_sec1_login_started_elsewhere_gets_no_code(client, github, config):
    """An attacker starts a login for their own client and sends the GitHub link
    to the owner. The owner's browser finishes it; no code may come out of it."""
    client_id = register(client).json()["client_id"]
    state = github_state(authorize(client, client_id, state="attackers-state"))
    client.cookies.clear()  # the owner's browser never visited /authorize
    back = client.get("/github/callback", params={"code": "gh-code", "state": state}, follow_redirects=False)
    assert back.status_code == 403
    assert "code=" not in back.headers.get("location", "")
    assert github.requests == []  # refused before GitHub was asked who logged in
    assert [(e["tool"], e["status"]) for e in audit_lines(config)] == [("login", "refused")]


def test_sec1_login_in_the_same_browser_still_works(client, github, fake_gpu):
    fake_gpu.reply("job ls", {"jobs": []})
    tok, _ = tokens(client, github)
    assert list_jobs(client, tok["access_token"]).status_code == 200


def test_sec1_the_browser_cookie_is_scoped_and_one_per_login(client, github):
    client_id = register(client).json()["client_id"]
    first, second = authorize(client, client_id, "a"), authorize(client, client_id, "b")
    for reply in (first, second):
        cookie = reply.headers["set-cookie"]
        assert "Path=/github/callback" in cookie and "HttpOnly" in cookie and "Secure" in cookie
        assert "SameSite=lax" in cookie or "SameSite=Lax" in cookie
    # Two logins under way in one browser do not overwrite each other.
    for reply in (second, first):
        back = client.get("/github/callback", params={"code": "gh", "state": github_state(reply)},
                          follow_redirects=False)
        assert back.status_code == 302 and "code=" in back.headers["location"]


def test_sec1_the_cookie_is_dropped_however_the_login_ends(client, github):
    client_id = register(client).json()["client_id"]
    state = github_state(authorize(client, client_id))
    # GitHub sends the browser back without a code: the user cancelled.
    back = client.get("/github/callback", params={"state": state}, follow_redirects=False)
    assert back.status_code == 302 and "error=access_denied" in back.headers["location"]
    assert auth.login_cookie(state) in back.headers["set-cookie"]
    assert "Max-Age=0" in back.headers["set-cookie"]


# SEC-2: unauthenticated /authorize calls cannot grow memory or lock out logins

def test_sec2_pending_logins_are_bounded(client):
    client_id = register(client).json()["client_id"]
    for n in range(auth.MAX_PENDING_PER_CLIENT * 3):
        authorize(client, client_id, state=str(n))
    provider = client.app.state.provider
    assert len(provider.pending) == auth.MAX_PENDING_PER_CLIENT


def test_sec2_total_pending_logins_are_bounded(client):
    provider = client.app.state.provider
    for _ in range(auth.MAX_PENDING // auth.MAX_PENDING_PER_CLIENT + 5):
        client_id = register(client).json()["client_id"]
        for n in range(auth.MAX_PENDING_PER_CLIENT):
            authorize(client, client_id, state=str(n))
    assert len(provider.pending) <= auth.MAX_PENDING


def test_sec2_clients_held_open_by_pending_logins_cannot_lock_out_registration(client, github):
    _, kept = tokens(client, github)
    for _ in range(auth.MAX_CLIENTS):
        reply = register(client)
        if reply.status_code != 201:
            break
        authorize(client, reply.json()["client_id"])
    # Every slot is held by a client that started a login and never finished it.
    reply = register(client)
    assert reply.status_code == 201, reply.text
    clients = client.app.state.provider.store.data["clients"]
    assert kept in clients and len(clients) <= auth.MAX_CLIENTS


# SEC-3: a replayed refresh token revokes the whole login --------------------

def test_sec3_replayed_refresh_token_revokes_the_family(client, github, fake_gpu, config, monkeypatch):
    monkeypatch.setattr(auth, "REFRESH_RETRY_SECONDS", 0)  # the replay comes after the retry window
    fake_gpu.reply("job ls", {"jobs": []})
    tok, client_id = tokens(client, github)
    # Whoever refreshes first (here, a thief) gets new tokens.
    new = client.post("/token", data={"grant_type": "refresh_token", "refresh_token": tok["refresh_token"],
                                      "client_id": client_id}).json()
    assert list_jobs(client, new["access_token"]).status_code == 200
    # The rightful client then presents the rotated token: replay detected.
    again = client.post("/token", data={"grant_type": "refresh_token", "refresh_token": tok["refresh_token"],
                                        "client_id": client_id})
    assert again.status_code == 400
    assert list_jobs(client, new["access_token"]).status_code == 401
    after = client.post("/token", data={"grant_type": "refresh_token", "refresh_token": new["refresh_token"],
                                        "client_id": client_id})
    assert after.status_code == 400
    assert ("refresh", "refused") in [(e["tool"], e["status"]) for e in audit_lines(config)]
    # The used token is remembered only by its hash.
    assert tok["refresh_token"] not in (config.data_dir / "oauth.json").read_text()


def refresh(client, client_id, token):
    return client.post("/token", data={"grant_type": "refresh_token", "refresh_token": token,
                                       "client_id": client_id})


def test_sec3_a_quick_retry_by_the_client_does_not_log_it_out(client, github, fake_gpu, config):
    """A client that resends a refresh token it just used, say after a lost
    reply, gets invalid_grant but keeps the tokens the first request returned."""
    fake_gpu.reply("job ls", {"jobs": []})
    tok, client_id = tokens(client, github)
    new = refresh(client, client_id, tok["refresh_token"]).json()
    assert refresh(client, client_id, tok["refresh_token"]).status_code == 400
    assert list_jobs(client, new["access_token"]).status_code == 200
    assert refresh(client, client_id, new["refresh_token"]).status_code == 200
    assert ("refresh", "refused") not in [(e["tool"], e["status"]) for e in audit_lines(config)]


def test_sec3_a_replay_after_the_new_token_was_used_still_revokes(client, github, fake_gpu):
    fake_gpu.reply("job ls", {"jobs": []})
    tok, client_id = tokens(client, github)
    second = refresh(client, client_id, tok["refresh_token"]).json()
    third = refresh(client, client_id, second["refresh_token"]).json()
    # The first token comes back within the retry window, but the family has moved on.
    assert refresh(client, client_id, tok["refresh_token"]).status_code == 400
    assert list_jobs(client, third["access_token"]).status_code == 401


def test_sec3_replay_by_another_client_does_not_revoke(client, github, fake_gpu):
    fake_gpu.reply("job ls", {"jobs": []})
    tok, client_id = tokens(client, github)
    new = client.post("/token", data={"grant_type": "refresh_token", "refresh_token": tok["refresh_token"],
                                      "client_id": client_id}).json()
    other = register(client).json()["client_id"]
    client.post("/token", data={"grant_type": "refresh_token", "refresh_token": tok["refresh_token"],
                                "client_id": other})
    assert list_jobs(client, new["access_token"]).status_code == 200


# SEC-5 (not fixed, owner's call): jobs and spend follow the login, not the ID

@pytest.mark.xfail(strict=True, reason="SEC-5: owner labels follow the GitHub login; not fixed")
def test_sec5_a_second_allowed_account_taking_a_freed_login_does_not_inherit_its_jobs(
        tmp_path, fake_gpu, github):
    fake_gpu.reply("job ls", {"jobs": []})
    app = build(make_config(tmp_path, fake_gpu, allowed_github_users=[], allowed_github_ids=[1001, 2002]),
                httpx.AsyncClient(transport=httpx.MockTransport(github.handler)))
    with TestClient(app, base_url=test_auth.PUBLIC) as client:
        tokens(client, github, user="octo-cat", github_id=1001)
        # Account 1001 renames; allowed account 2002 then takes the freed login.
        tok, _ = tokens(client, github, user="octo-cat", github_id=2002)
        assert list_jobs(client, tok["access_token"]).status_code == 200
        assert fake_gpu.calls()[-1]["argv"][-1] != "--owner=octo-cat"

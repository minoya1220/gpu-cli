import base64
import hashlib
import json
import secrets
import time
from urllib.parse import parse_qs, urlparse

import httpx
import pytest
from conftest import audit_lines, make_config
from gpu_mcp import auth
from gpu_mcp.server import build
from starlette.testclient import TestClient

PUBLIC = "https://gpu.example.ts.net"
CALLBACK = "https://claude.ai/api/mcp/auth_callback"
MCP_HEADERS = {"accept": "application/json, text/event-stream", "content-type": "application/json",
               "mcp-protocol-version": "2025-06-18"}


class GitHub:
    """A scripted GitHub: which login and (made-up) user ID the next OAuth code belongs to."""

    def __init__(self):
        self.login = "Owner"
        self.id = 1001
        self.requests: list[httpx.Request] = []

    def handler(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(request)
        if request.url == "https://github.com/login/oauth/access_token":
            return httpx.Response(200, json={"access_token": "gh-token", "token_type": "bearer"})
        if request.url == "https://api.github.com/user":
            assert request.headers["authorization"] == "Bearer gh-token"
            return httpx.Response(200, json={"login": self.login, "id": self.id})
        return httpx.Response(404)


@pytest.fixture
def github():
    return GitHub()


@pytest.fixture
def client(config, github):
    app = build(config, httpx.AsyncClient(transport=httpx.MockTransport(github.handler)))
    with TestClient(app, base_url=PUBLIC) as c:
        yield c


def register(client, redirect=CALLBACK):
    return client.post("/register", json={
        "redirect_uris": [redirect], "client_name": "Claude", "token_endpoint_auth_method": "none",
        "grant_types": ["authorization_code", "refresh_token"], "response_types": ["code"],
    })


def login(client, github, user="Owner", github_id=1001):
    """Run the browser part of the flow; return the final redirect response."""
    reg = register(client)
    assert reg.status_code == 201, reg.text
    client_id = reg.json()["client_id"]
    verifier = secrets.token_urlsafe(48)
    challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).rstrip(b"=").decode()
    auth = client.get("/authorize", params={
        "response_type": "code", "client_id": client_id, "redirect_uri": CALLBACK, "state": "claude-state",
        "code_challenge": challenge, "code_challenge_method": "S256", "scope": "gpu",
        "resource": f"{PUBLIC}/mcp",
    }, follow_redirects=False)
    assert auth.status_code == 302, auth.text
    to_github = urlparse(auth.headers["location"])
    assert to_github.netloc == "github.com"
    q = parse_qs(to_github.query)
    assert q["client_id"] == ["test-client-id"]
    assert q["redirect_uri"] == [f"{PUBLIC}/github/callback"]
    github.login, github.id = user, github_id
    back = client.get("/github/callback", params={"code": "gh-code", "state": q["state"][0]},
                      follow_redirects=False)
    return back, client_id, verifier


def tokens(client, github, user="Owner", github_id=1001):
    back, client_id, verifier = login(client, github, user, github_id)
    assert back.status_code == 302, back.text
    target = urlparse(back.headers["location"])
    assert f"{target.scheme}://{target.netloc}{target.path}" == CALLBACK
    q = parse_qs(target.query)
    assert q["state"] == ["claude-state"]
    tok = client.post("/token", data={
        "grant_type": "authorization_code", "code": q["code"][0], "redirect_uri": CALLBACK,
        "client_id": client_id, "code_verifier": verifier, "resource": f"{PUBLIC}/mcp",
    })
    assert tok.status_code == 200, tok.text
    return tok.json(), client_id


def list_jobs(client, token=None):
    headers = dict(MCP_HEADERS)
    if token is not None:
        headers["authorization"] = f"Bearer {token}"
    return client.post("/mcp", headers=headers, json={
        "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "list_jobs", "arguments": {}},
    })


def test_full_login_then_tool_call(client, github, fake_gpu, config):
    fake_gpu.reply("job ls", {"jobs": []})
    tok, _ = tokens(client, github)
    assert tok["expires_in"] == 3600 and tok["refresh_token"]
    reply = list_jobs(client, tok["access_token"])
    assert reply.status_code == 200, reply.text
    body = reply.json()["result"]
    assert body["isError"] is False
    assert json.loads(body["content"][0]["text"])["jobs"] == []
    assert fake_gpu.calls()[0]["argv"] == ["--json", "job", "ls", "--owner=owner"]
    lines = audit_lines(config)
    assert [(e["tool"], e["caller"], e["status"]) for e in lines] == [
        ("login", "owner", "ok"), ("list_jobs", "owner", "ok")]
    # The GitHub secret went only to GitHub's token endpoint, never into the audit log.
    assert "test-client-secret" not in (config.data_dir / "audit.jsonl").read_text()
    assert "test-client-secret" in github.requests[0].content.decode()
    # Tokens are stored hashed.
    assert tok["access_token"] not in (config.data_dir / "oauth.json").read_text()


def test_tools_refuse_without_or_with_a_bad_token(client, fake_gpu):
    fake_gpu.reply("job ls", {"jobs": []})
    for token in (None, "not-a-token"):
        reply = list_jobs(client, token)
        assert reply.status_code == 401
        assert "resource_metadata" in reply.headers["www-authenticate"]
    assert fake_gpu.calls() == []


def test_wrong_github_user_gets_no_code(client, github, fake_gpu, config):
    back, _, _ = login(client, github, user="mallory")
    assert back.status_code == 403
    assert "not allowed" in back.text
    assert [(e["tool"], e["caller"], e["status"]) for e in audit_lines(config)] == [
        ("login", "mallory", "refused")]


def test_user_removed_from_config_loses_access_at_once(client, github, fake_gpu, tmp_path):
    fake_gpu.reply("job ls", {"jobs": []})
    tok, client_id = tokens(client, github)
    assert list_jobs(client, tok["access_token"]).status_code == 200
    client.app.state.provider.config = make_config(tmp_path, fake_gpu, allowed_github_users=["someone"])
    assert list_jobs(client, tok["access_token"]).status_code == 401
    refresh = client.post("/token", data={"grant_type": "refresh_token", "refresh_token": tok["refresh_token"],
                                          "client_id": client_id})
    assert refresh.status_code == 400


def test_expired_token_is_refused(client, github, fake_gpu):
    tok, _ = tokens(client, github)
    store = client.app.state.provider.store
    for entry in store.data["access"].values():
        entry["expires_at"] = 1
    assert list_jobs(client, tok["access_token"]).status_code == 401


def test_refresh_rotates_and_old_tokens_die(client, github, fake_gpu):
    fake_gpu.reply("job ls", {"jobs": []})
    tok, client_id = tokens(client, github)
    new = client.post("/token", data={"grant_type": "refresh_token", "refresh_token": tok["refresh_token"],
                                      "client_id": client_id})
    assert new.status_code == 200, new.text
    assert list_jobs(client, new.json()["access_token"]).status_code == 200
    assert list_jobs(client, tok["access_token"]).status_code == 401
    again = client.post("/token", data={"grant_type": "refresh_token", "refresh_token": tok["refresh_token"],
                                        "client_id": client_id})
    assert again.status_code == 400


def test_codes_are_single_use(client, github):
    back, client_id, verifier = login(client, github)
    code = parse_qs(urlparse(back.headers["location"]).query)["code"][0]
    data = {"grant_type": "authorization_code", "code": code, "redirect_uri": CALLBACK,
            "client_id": client_id, "code_verifier": verifier}
    assert client.post("/token", data=data).status_code == 200
    assert client.post("/token", data=data).status_code == 400


def test_registration_only_accepts_configured_redirects(client):
    reply = register(client, redirect="https://evil.example/callback")
    assert reply.status_code == 400
    assert reply.json()["error"] == "invalid_redirect_uri"


def test_idle_registrations_are_pruned_so_registering_never_runs_out(client, github, config):
    _, kept = tokens(client, github)
    for _ in range(auth.MAX_CLIENTS + 20):
        assert register(client).status_code == 201
    store = json.loads((config.data_dir / "oauth.json").read_text())
    assert len(store["clients"]) <= auth.MAX_CLIENTS
    live = {t["client_id"] for t in store["refresh"].values()}
    assert live == {kept}
    assert kept in store["clients"]
    provider = client.app.state.provider
    for cid, entry in provider.store.data["clients"].items():
        if cid not in live:
            entry["registered_at"] = time.time() - auth.CLIENT_GRACE_SECONDS - 1
    assert register(client).status_code == 201
    assert set(provider.store.data["clients"]) - live and len(provider.store.data["clients"]) == len(live) + 1


def test_loopback_redirects_only_when_enabled(tmp_path, fake_gpu, github):
    for enabled, status in ((False, 400), (True, 201)):
        config = make_config(tmp_path, fake_gpu, allow_loopback_redirects=enabled)
        app = build(config, httpx.AsyncClient(transport=httpx.MockTransport(github.handler)))
        with TestClient(app, base_url=PUBLIC) as c:
            assert register(c, redirect="http://localhost:53682/callback").status_code == status
            assert register(c, redirect="http://evil.example/callback").status_code == 400


def test_github_callback_rejects_unknown_state(client, github):
    reply = client.get("/github/callback", params={"code": "x", "state": "forged"})
    assert reply.status_code == 400
    assert github.requests == []


def test_metadata_points_at_this_server(client):
    meta = client.get("/.well-known/oauth-authorization-server").json()
    assert meta["issuer"].rstrip("/") == PUBLIC
    assert meta["registration_endpoint"] == f"{PUBLIC}/register"
    resource = client.get("/.well-known/oauth-protected-resource/mcp").json()
    assert resource["resource"] == f"{PUBLIC}/mcp"


def test_search_offers_and_run_job_publish_the_mode_choice(client, github):
    tok, _ = tokens(client, github)
    reply = client.post("/mcp", headers={**MCP_HEADERS, "authorization": f"Bearer {tok['access_token']}"},
                        json={"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})
    assert reply.status_code == 200, reply.text
    schemas = {t["name"]: t["inputSchema"] for t in reply.json()["result"]["tools"]}
    for tool in ("search_offers", "run_job"):
        mode = schemas[tool]["properties"]["mode"]
        assert mode["enum"] == ["container", "vm"] and mode["default"] == "container", mode
        assert "mode" not in schemas[tool].get("required", [])


def test_unknown_host_header_is_refused(client, github, fake_gpu):
    fake_gpu.reply("job ls", {"jobs": []})
    tok, _ = tokens(client, github)
    reply = client.post("/mcp", headers={**MCP_HEADERS, "authorization": f"Bearer {tok['access_token']}",
                                         "host": "evil.example"},
                        json={"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})
    assert reply.status_code == 421
    assert fake_gpu.calls() == []


def test_config_never_binds_beyond_loopback(tmp_path, fake_gpu):
    from gpu_mcp.config import ConfigError

    with pytest.raises(ConfigError, match="loopback"):
        make_config(tmp_path, fake_gpu, host="0.0.0.0")
    with pytest.raises(ConfigError, match="https"):
        make_config(tmp_path, fake_gpu, public_url="http://gpu.example.ts.net")


def id_client(tmp_path, fake_gpu, github, **config):
    app = build(make_config(tmp_path, fake_gpu, **config),
                httpx.AsyncClient(transport=httpx.MockTransport(github.handler)))
    return TestClient(app, base_url=PUBLIC)


def test_an_allowed_id_is_admitted_under_a_new_login(tmp_path, fake_gpu, github):
    fake_gpu.reply("job ls", {"jobs": []})
    with id_client(tmp_path, fake_gpu, github, allowed_github_users=[], allowed_github_ids=[1001]) as client:
        tok, _ = tokens(client, github, user="octo-cat", github_id=1001)
        assert list_jobs(client, tok["access_token"]).status_code == 200
        # Renamed on GitHub, same account: still admitted; its owner label follows the login.
        tok, client_id = tokens(client, github, user="octo-renamed", github_id=1001)
        assert list_jobs(client, tok["access_token"]).status_code == 200
        assert fake_gpu.calls()[-1]["argv"][-1] == "--owner=octo-renamed"
        refresh = client.post("/token", data={"grant_type": "refresh_token",
                                              "refresh_token": tok["refresh_token"], "client_id": client_id})
        assert refresh.status_code == 200, refresh.text
        assert list_jobs(client, refresh.json()["access_token"]).status_code == 200


def test_a_reused_login_with_another_id_is_refused(tmp_path, fake_gpu, github):
    with id_client(tmp_path, fake_gpu, github, allowed_github_users=[], allowed_github_ids=[1001]) as client:
        # Another account has taken the login the allowed account used to have.
        back, _, _ = login(client, github, user="octo-cat", github_id=2002)
        assert back.status_code == 403
        # GitHub answering without a numeric ID ends the login.
        back, _, _ = login(client, github, user="octo-cat", github_id=None)
        assert back.status_code == 502
    assert fake_gpu.calls() == []


def test_removing_an_id_cuts_off_its_tokens_at_once(tmp_path, fake_gpu, github):
    fake_gpu.reply("job ls", {"jobs": []})
    with id_client(tmp_path, fake_gpu, github, allowed_github_users=[], allowed_github_ids=[1001]) as client:
        tok, client_id = tokens(client, github, user="octo-cat", github_id=1001)
        client.app.state.provider.config = make_config(
            tmp_path, fake_gpu, allowed_github_users=[], allowed_github_ids=[3003])
        assert list_jobs(client, tok["access_token"]).status_code == 401
        refresh = client.post("/token", data={"grant_type": "refresh_token",
                                              "refresh_token": tok["refresh_token"], "client_id": client_id})
        assert refresh.status_code == 400


def test_config_takes_ids_and_warns_about_usernames(tmp_path, fake_gpu):
    from gpu_mcp.config import ConfigError

    ids_only = make_config(tmp_path, fake_gpu, allowed_github_users=[], allowed_github_ids=[1001])
    assert ids_only.warnings() == []
    assert ids_only.allowed("anyone", 1001) and not ids_only.allowed("owner", 2002)
    names = make_config(tmp_path, fake_gpu)
    [warning] = names.warnings()
    assert "allowed_github_ids" in warning
    # A username entry still admits whoever holds that login, with or without an ID.
    assert names.allowed("Owner") and names.allowed("owner", 2002)
    for bad in ([0], [-5], ["1001"], [True], 1001):
        with pytest.raises(ConfigError, match="allowed_github_ids"):
            make_config(tmp_path, fake_gpu, allowed_github_ids=bad)
    with pytest.raises(ConfigError, match="at least one"):
        make_config(tmp_path, fake_gpu, allowed_github_users=[], allowed_github_ids=[])


def test_startup_prints_the_username_warning(tmp_path, fake_gpu, monkeypatch, capsys):
    from gpu_mcp.__main__ import main

    path = tmp_path / "config.toml"
    path.write_text('public_url = "https://gpu.example.ts.net"\nallowed_github_users = ["Owner"]\n'
                    '[caps]\nmax_job_spend = 2.0\nmax_expire = "4h"\ndaily_spend_per_caller = 5\n')
    assert main(["--config", str(path), "--check"]) == 0
    assert "warning: allowed_github_users" in capsys.readouterr().err
    path.write_text(path.read_text().replace('allowed_github_users = ["Owner"]', "allowed_github_ids = [1001]"))
    assert main(["--config", str(path), "--check"]) == 0
    assert "warning" not in capsys.readouterr().err


def test_startup_refuses_the_replaced_hourly_cap(tmp_path, fake_gpu, capsys):
    from gpu_mcp.__main__ import main

    path = tmp_path / "config.toml"
    for job_cap in ("", "max_job_spend = 2.0\n"):
        path.write_text('public_url = "https://gpu.example.ts.net"\nallowed_github_ids = [1001]\n'
                        f'[caps]\n{job_cap}max_price_per_hour = 1.0\nmax_expire = "4h"\n'
                        'daily_spend_per_caller = 5\n')
        assert main(["--config", str(path), "--check"]) == 2
        assert "max_price_per_hour was replaced by caps.max_job_spend" in capsys.readouterr().err

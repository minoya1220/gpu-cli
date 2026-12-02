"""Invariants of the MCP server. See docs/invariants-and-state-machines.md.

Each test shows an invariant holding. The ones that were xfail(strict=True)
before the fixes for INV-M2 to INV-M5 now pass as normal tests.
"""

import math
import tempfile
from pathlib import Path
from types import SimpleNamespace

import pytest
from conftest import make_config
from gpu_mcp import auth
from gpu_mcp.audit import Audit
from gpu_mcp.config import ConfigError
from gpu_mcp.ledger import Ledger, LedgerError
from gpu_mcp.tools import GpuTools, ToolError, _inline_files
from hypothesis import given, settings
from hypothesis import strategies as st
from test_auth import CALLBACK, PUBLIC, client, github, login, register  # noqa: F401 (fixtures)
from test_tools import RUN, call

# --- INV-M1: the ledger never passes the daily cap --------------------------

ops = st.lists(
    st.one_of(
        st.tuples(st.just("reserve"), st.floats(0, 3, allow_nan=False)),
        st.tuples(st.just("release"), st.integers(0, 20)),
        # A launch settles at its rented price, which gpu keeps at or under
        # --max-price, so at a fraction of its reservation.
        st.tuples(st.just("settle"), st.integers(0, 20), st.floats(0, 1, allow_nan=False)),
    ),
    max_size=15,
)


@settings(max_examples=1000, deadline=None)
@given(cap=st.floats(0.1, 10, allow_nan=False), ops=ops)
def test_ledger_never_passes_the_cap(cap, ops):
    with tempfile.TemporaryDirectory() as tmp:
        ledger = Ledger(Path(tmp) / "ledger.json")
        held: list[tuple[str, float]] = []
        for op in ops:
            before = ledger.spent("owner")
            if op[0] == "reserve":
                try:
                    held.append((ledger.reserve("owner", op[1], cap), op[1]))
                except LedgerError:
                    assert before + op[1] > cap
                    assert ledger.spent("owner") == before
            elif held:
                key, usd = held.pop(op[1] % len(held))
                ledger.settle("owner", key, None if op[0] == "release" else usd * op[2])
                assert ledger.spent("owner") <= before + 1e-9
            assert ledger.spent("owner") <= cap + 1e-9


@pytest.mark.parametrize("value", [math.nan, math.inf, -math.inf, -1.0])
def test_a_daily_cap_that_is_not_a_positive_number_is_refused(tmp_path, fake_gpu, value):
    # TOML spells them `nan` and `inf`; tomllib reads float("nan") and float("inf").
    with pytest.raises(ConfigError):
        make_config(tmp_path, fake_gpu, caps={"daily_spend_per_caller": value})


@pytest.mark.parametrize("cap, usd", [(math.nan, 1.0), (math.inf, 1.0), (10.0, math.nan)])
def test_a_cap_or_estimate_that_is_not_a_number_refuses_the_reservation(tmp_path, cap, usd):
    """INV-M2 in depth: the ledger never takes nan as a pass."""
    ledger = Ledger(tmp_path / "ledger.json")
    with pytest.raises(LedgerError):
        ledger.reserve("owner", usd, cap)
    assert ledger.spent("owner") == 0


# --- INV-M3: a launch that ended holds no more than it could have cost -------

def test_a_failed_launch_that_created_an_instance_holds_its_rented_price(tools, fake_gpu):
    # gpu rented at $0.50/hr, then failed (setup error) and destroyed the
    # instance. The reservation was the cap, $1.00/hr for 2 hours.
    fake_gpu.reply("job start", {"created": True, "price_per_hour": 0.5}, code=1, error="Setup failed")
    with pytest.raises(ToolError, match="Setup failed"):
        call(tools, "run_job", **RUN)
    assert tools.ledger.spent("owner") <= 0.5 * 2 + 1e-9


# --- INV-M4: a GPU RAM minimum can be asked for ------------------------------

def test_run_job_passes_a_gpu_ram_minimum(tools, fake_gpu):
    fake_gpu.reply("job start", {"created": True, "price_per_hour": 0.5, "job_id": "job-1"})
    call(tools, "run_job", **RUN, min_gpu_ram=16)
    assert "--min-gpu-ram=16" in fake_gpu.calls()[0]["argv"]


def test_search_offers_passes_a_gpu_ram_minimum(tools, fake_gpu):
    fake_gpu.reply("job start", {"request": ["vastai", "create", "instance", "7"]})
    call(tools, "search_offers", gpu_name="RTX 5060 Ti", min_gpu_ram=15.5)
    assert "--min-gpu-ram=15.5" in fake_gpu.calls()[0]["argv"]


@pytest.mark.parametrize("value", [0, -4, math.nan, math.inf, True, "16"])
def test_a_gpu_ram_minimum_that_is_not_a_positive_number_is_refused(tools, fake_gpu, value):
    with pytest.raises(ToolError, match="min_gpu_ram"):
        call(tools, "run_job", **RUN, min_gpu_ram=value)
    assert fake_gpu.calls() == []


# --- INV-M5: a client in the middle of a login is never pruned ---------------

def test_a_client_mid_login_survives_other_registrations(client, github):  # noqa: F811
    back, client_id, verifier = login(client, github)
    code = back.headers["location"].split("code=")[1].split("&")[0]
    for _ in range(auth.MAX_CLIENTS):
        assert register(client).status_code == 201
    tok = client.post("/token", data={
        "grant_type": "authorization_code", "code": code, "redirect_uri": CALLBACK,
        "client_id": client_id, "code_verifier": verifier, "resource": f"{PUBLIC}/mcp",
    })
    assert tok.status_code == 200, tok.text


# --- INV-M6: served paths stay inside the job's results ----------------------

PARTS = ["a.txt", "sub", "b.txt", "..", ".", "link", "dirlink", "outputs", "x"]


def _results(tmp: Path) -> tuple[GpuTools, dict, Path]:
    fake = SimpleNamespace(binary=tmp / "gpu")
    config = make_config(tmp, fake)
    tools = GpuTools(config, Audit(config.data_dir / "audit.jsonl"))
    root = config.data_dir / "work" / ("launch-" + "0" * 16) / "gpu-runs" / "job-1"
    (root / "outputs" / "sub").mkdir(parents=True)
    (root / "outputs" / "a.txt").write_text("a")
    (root / "outputs" / "sub" / "b.txt").write_text("b")
    outside = tmp / "outside"
    outside.mkdir()
    (outside / "b.txt").write_text("SECRET")
    (outside / "a.txt").write_text("SECRET")
    (root / "outputs" / "link").symlink_to(outside / "a.txt")
    (root / "outputs" / "dirlink").symlink_to(outside)
    status = {"job_id": "job-1", "outputs_collected": True, "results_dir": str(root)}
    return tools, status, root.resolve()


@settings(max_examples=1000, deadline=None)
@given(parts=st.lists(st.sampled_from(PARTS), min_size=1, max_size=5), absolute=st.booleans())
def test_read_output_never_serves_a_file_outside_the_results(parts, absolute):
    with tempfile.TemporaryDirectory() as tmp:
        tools, status, root = _results(Path(tmp).resolve())
        path = ("/" if absolute else "") + "/".join(parts)
        try:
            served = tools._read_output(status, path, 0)
        except ToolError:
            return
        assert served["content"] != "SECRET"
        assert (root / path).resolve().is_relative_to(root)


def test_listing_never_shows_a_file_outside_the_results(tmp_path):
    tools, status, _ = _results(tmp_path.resolve())
    listed = tools._listing(status)
    assert sorted(f["path"] for f in listed["files"]) == ["outputs/a.txt", "outputs/sub/b.txt"]
    assert all(f.get("content") != "SECRET" for f in listed["files"])


@settings(max_examples=2000, deadline=None)
@given(path=st.text(alphabet="ab./\\\0-_", min_size=0, max_size=12))
def test_inline_files_land_inside_the_launch_folder(path):
    limits = SimpleNamespace(inline_files_max_count=3, inline_file_max_bytes=100,
                             inline_files_max_total_bytes=150)
    try:
        clean = _inline_files({path: "x"}, limits)
    except ToolError:
        return
    work = Path("/work/launch")
    for name in clean:
        target = work / name
        assert target.resolve().is_relative_to(work)
        assert Path(name).parts[0] not in ("gpu-runs", ".git")

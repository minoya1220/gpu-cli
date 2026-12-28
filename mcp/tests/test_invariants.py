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
from hypothesis import HealthCheck, given, settings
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
    # instance. The reservation was that price for 2 hours.
    fake_gpu.offers(0.5)
    fake_gpu.reply("job start", {"created": True, "price_per_hour": 0.5}, code=1, error="Setup failed")
    with pytest.raises(ToolError, match="Setup failed"):
        call(tools, "run_job", **RUN)
    assert tools.ledger.spent("owner") <= 0.5 * 2 + 1e-9


# --- INV-M7: one launch's attempts bill at most its reservation -------------
#
# run_job reserves the price of the third cheapest matching offer (the
# dearest when fewer match) times the lifetime and launches gpu with that
# price as --max-price. gpu's retries run one after another under the
# launch's one deadline (checked on the gpu side in
# src/run/tests/retry_property.rs), so whatever its hosts do, the attempts'
# bills fit in the reservation, and the ledger never counts more.

attempt = st.tuples(st.floats(0.01, 1.0), st.integers(0, 3600))  # share of the rate, seconds billed


@settings(max_examples=40, deadline=None, suppress_health_check=[HealthCheck.function_scoped_fixture])
@given(prices=st.lists(st.floats(0.05, 1.0), min_size=1, max_size=5), minutes=st.integers(11, 240), failed=st.lists(attempt, max_size=3),
       final_share=st.floats(0.01, 1.0), ok=st.booleans())
def test_a_retried_launch_never_counts_more_than_its_reservation(
        fake_gpu, config, prices, minutes, failed, final_share, ok):
    seconds = minutes * 60
    prices = sorted(prices)
    rate = prices[min(2, len(prices) - 1)]
    failed = [(rate * share, billed) for share, billed in failed]
    # Failed attempts run one after another inside the lifetime.
    used, kept = 0, []
    for price, billed in failed:
        billed = min(billed, seconds - used)
        kept.append((price, billed))
        used += billed
    attempts = [{"machine_id": n, "offer_id": n, "id": str(n), "price_per_hour": price, "phase": "booting",
                 "error": "wait_timeout", "billed_seconds": billed, "cost": price * billed / 3600,
                 "job_id": None} for n, (price, billed) in enumerate(kept)]
    final_rate = rate * final_share
    attempts.append({"machine_id": 99, "offer_id": 99, "id": "99", "price_per_hour": final_rate,
                     "phase": "started" if ok else "uploading", "error": None if ok else "error",
                     "billed_seconds": None, "cost": None, "job_id": "job-1" if ok else None})
    fake_gpu.offers(*prices)
    if ok:
        fake_gpu.reply("job start", {"job_id": "job-1", "id": "99", "created": True, "phase": "started",
                                     "price_per_hour": final_rate, "attempts": attempts})
    else:
        # The last attempt's destroy is not confirmed: it may bill to the deadline.
        fake_gpu.reply("job start", {"created": True, "price_per_hour": final_rate, "destroyed": False,
                                     "attempts": attempts}, code=19, error="Cleanup unverified")
    with tempfile.TemporaryDirectory() as tmp:
        tools = GpuTools(config, Audit(Path(tmp) / "audit.jsonl"), Ledger(Path(tmp) / "spend.json"))
        reserved = rate * seconds / 3600
        try:
            result = call(tools, "run_job", **{**RUN, "expire": f"{minutes}m"})
            assert "warning" not in result
        except ToolError as exc:
            assert not ok and "Cleanup unverified" in str(exc) and "above the reserved" not in str(exc)
        assert tools.ledger.spent("owner") <= reserved + 1e-9
        start = [c for c in fake_gpu.calls() if c["argv"][1:3] == ["job", "start"]][-1]
        assert f"--max-price={rate!r}" in start["argv"] and rate <= config.caps.max_price_per_hour
        if ok:
            # The job's own bill, once destroyed at the deadline.
            tools.ledger.bill("owner", "job-1", final_rate * (seconds - used) / 3600)
            assert tools.ledger.spent("owner") <= reserved + 1e-9


# --- No accepted launch can cost more than max_job_spend --------------------
#
# gpu rents every attempt at or under --max-price and ends them all at one
# deadline (src/run/tests/retry_property.rs), so --max-price times the lifetime
# bounds what a launch's attempts bill together.

money = st.floats(0.01, 100, allow_nan=False)


@settings(max_examples=60, deadline=None, suppress_health_check=[HealthCheck.function_scoped_fixture])
@given(job_cap=money, hourly=st.none() | money, price=money, max_price=st.none() | money,
       seconds=st.integers(601, 4 * 3600), offer=st.booleans(), at_ceiling=st.booleans())
def test_no_accepted_launch_can_cost_more_than_the_job_cap(
        fake_gpu, tmp_path, job_cap, hourly, price, max_price, seconds, offer, at_ceiling):
    with tempfile.TemporaryDirectory() as tmp:
        config = make_config(Path(tmp), fake_gpu, caps={
            "max_price_per_hour": hourly, "max_job_spend": job_cap, "daily_spend_per_caller": 1e6})
        tools = GpuTools(config, Audit(Path(tmp) / "audit.jsonl"))
        if at_ceiling:
            # The dearest price the caps allow, where rounding would show.
            price, max_price = min(job_cap * 3600 / seconds, hourly or math.inf), None
        (fake_gpu.root / "calls.jsonl").unlink(missing_ok=True)
        fake_gpu.offers(price, ids=[7])
        fake_gpu.reply("job start", {"job_id": "job-1", "created": True, "price_per_hour": price})
        try:
            call(tools, "run_job", **{**RUN, "expire": f"{seconds}s"}, max_price=max_price,
                 offer=7 if offer else None)
        except ToolError:
            assert [c for c in fake_gpu.calls() if c["argv"][1] == "job"] == []
            return
        [start] = [c for c in fake_gpu.calls() if c["argv"][1] == "job"]
        [rate] = [float(a.split("=")[1]) for a in start["argv"] if a.startswith("--max-price=")]
        assert rate * seconds / 3600 <= job_cap
        assert hourly is None or rate <= hourly


# --- INV-M4: a GPU RAM minimum can be asked for ------------------------------

def test_run_job_passes_a_gpu_ram_minimum(tools, fake_gpu):
    fake_gpu.offers(0.5)
    fake_gpu.reply("job start", {"created": True, "price_per_hour": 0.5, "job_id": "job-1"})
    call(tools, "run_job", **RUN, min_gpu_ram=16)
    # Both the price search and the launch.
    assert all("--min-gpu-ram=16" in c["argv"] for c in fake_gpu.calls())


def test_search_offers_passes_a_gpu_ram_minimum(tools, fake_gpu):
    fake_gpu.reply("offers", {"matched": 0, "offers": []})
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


# --- GPU power bounds pass straight through to gpu --------------------------

def test_run_job_passes_power_bounds_to_the_price_search_and_the_launch(tools, fake_gpu):
    fake_gpu.offers(0.5)
    fake_gpu.reply("job start", {"created": True, "price_per_hour": 0.5, "job_id": "job-1"})
    call(tools, "run_job", **RUN, min_gpu_power=300, max_gpu_power=400)
    calls = fake_gpu.calls()
    assert len(calls) == 2
    assert all("--min-gpu-power=300" in c["argv"] and "--max-gpu-power=400" in c["argv"] for c in calls)


def test_search_offers_passes_power_bounds_and_shows_each_power_limit(tools, fake_gpu):
    fake_gpu.reply("offers", {"matched": 1, "offers": [
        {"id": 35, "gpu": "RTX 3090", "num_gpus": 1, "gpu_ram_gb": 24.6, "gpu_max_power_w": 350.0,
         "price_per_hour": 0.09, "reliability": 0.99, "location": None, "known_good": False}]})
    result = call(tools, "search_offers", gpu_name="RTX 3090", min_gpu_power=300)
    argv = fake_gpu.calls()[0]["argv"]
    assert "--min-gpu-power=300" in argv
    assert not any(a.startswith("--max-gpu-power") for a in argv)
    assert result["offers"][0]["gpu_max_power_w"] == 350.0
    fake_gpu.reply("offers", {"matched": 0, "offers": []})
    call(tools, "search_offers", gpu_name="RTX 3090", max_gpu_power=250)
    argv = fake_gpu.calls()[1]["argv"]
    assert "--max-gpu-power=250" in argv
    assert not any(a.startswith("--min-gpu-power") for a in argv)


@pytest.mark.parametrize("name", ["min_gpu_power", "max_gpu_power"])
@pytest.mark.parametrize("value", [0, -300, 300.5, math.nan, True, "300"])
def test_a_power_bound_that_is_not_a_positive_whole_number_of_watts_is_refused(tools, fake_gpu, name, value):
    with pytest.raises(ToolError, match=name):
        call(tools, "run_job", **RUN, **{name: value})
    with pytest.raises(ToolError, match=name):
        call(tools, "search_offers", gpu_name="RTX 3090", **{name: value})
    assert fake_gpu.calls() == []


def test_a_minimum_above_the_maximum_is_refused_by_gpu_before_any_launch(tools, fake_gpu):
    fake_gpu.reply("offers", {}, code=2, error="--min-gpu-power 400 is above --max-gpu-power 300")
    with pytest.raises(ToolError, match="is above --max-gpu-power"):
        call(tools, "run_job", **RUN, min_gpu_power=400, max_gpu_power=300)
    [search] = fake_gpu.calls()
    assert search["argv"][1] == "offers"
    assert "--min-gpu-power=400" in search["argv"] and "--max-gpu-power=300" in search["argv"]

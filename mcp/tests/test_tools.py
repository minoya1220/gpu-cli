import asyncio
import json
import math
import os
import time

import pytest
from conftest import audit_lines, job, make_config
from gpu_mcp import gpu
from gpu_mcp.config import ConfigError
from gpu_mcp.audit import Audit
from gpu_mcp.tools import GpuTools, ToolError

RUN = {"source_repo": "acme/widgets", "ref": "my-branch", "command": ["python", "train.py"],
       "gpu_name": "RTX 4090", "expire": "2h"}


def run(coro):
    return asyncio.run(coro)


def call(tools, tool, caller="owner", **kwargs):
    """Call a tool through the audited wrapper, like the MCP layer does."""
    fn = getattr(tools, tool)
    audit_args = {("gpu" if k == "gpu_name" else k): v for k, v in kwargs.items()}

    async def go():
        return await tools.call(tool, caller, audit_args, lambda: fn(caller, **kwargs))

    return run(go())


def starts(fake_gpu) -> list[dict]:
    """The gpu job start calls, leaving out the offer searches before them."""
    return [c for c in fake_gpu.calls() if c["argv"][1:3] == ["job", "start"]]


def started(fake_gpu, job_id="job-1", rate=0.5):
    """gpu job start succeeds at `rate`, the price of the one offer the search lists."""
    fake_gpu.offers(rate)
    fake_gpu.reply("job start", {**job(job_id), "price_per_hour": rate, "phase": "started",
                                 "results_dir": "/x/gpu-runs/" + job_id, "source_repo": "acme/widgets",
                                 "source_ref": "my-branch", "source_commit": "a" * 40, "created": True})


def test_run_job_maps_arguments_and_keeps_secrets_out(tools, fake_gpu, config):
    started(fake_gpu)
    result = call(tools, "run_job", **RUN, files={"scripts/job.sh": "echo hi\n"}, max_price=0.8,
                  setup="pip install -e .", disk=40)
    assert result["job_id"] == "job-1"
    assert result["source_commit"] == "a" * 40
    assert "results_dir" not in result and "outputs_dir" not in result
    search, c = fake_gpu.calls()
    assert "--max-price=0.8" in search["argv"]
    # The only match rents at $0.50/hr, so that is gpu's price cap.
    assert c["argv"] == [
        "--json", "job", "start", "--yes", "--gpu=RTX 4090", "--num-gpus=1", "--max-price=0.5",
        "--disk=40", "--expire=2h", "--owner=owner", "--source-repo=acme/widgets", "--ref=my-branch",
        "--outputs=outputs", "--retries=2", "--setup=pip install -e .", "--include=scripts/job.sh",
        "--", "python", "train.py",
    ]
    workdir = config.data_dir / "work"
    assert c["cwd"].startswith(str(workdir.resolve())) or c["cwd"].startswith(str(workdir))
    assert (workdir / c["cwd"].rsplit("/", 1)[1] / "scripts/job.sh").read_text() == "echo hi\n"
    assert "GPU_MCP_GITHUB_CLIENT_SECRET" not in c["env_keys"]
    assert "GPU_MCP_GITHUB_CLIENT_ID" not in c["env_keys"]
    assert "GPU_OWNER" not in c["env_keys"]
    # The reservation is the rented price times the lifetime.
    assert tools.ledger.spent("owner") == pytest.approx(0.5 * 2)
    [line] = audit_lines(config)
    assert line["tool"] == "run_job" and line["status"] == "ok" and line["caller"] == "owner"
    assert line["job_id"] == "job-1"
    assert line["args"]["files"] == {"scripts/job.sh": 8}
    assert "echo hi" not in json.dumps(line)


def test_run_job_searches_under_the_cap_by_default(tools, fake_gpu):
    started(fake_gpu)
    call(tools, "run_job", **RUN)
    search, start = fake_gpu.calls()
    assert "--max-price=1.0" in search["argv"] and "--max-price=0.5" in start["argv"]


@pytest.mark.parametrize(
    "change, message",
    [
        ({"max_price": 1.5}, "over the server cap"),
        ({"expire": "5h"}, "over the server cap of 240 minutes"),
        ({"expire": "10m"}, "must exceed 10 minutes"),
        ({"expire": "6pm"}, "duration"),
        ({"source_repo": "/Users/owner/private"}, "source_repo"),
        ({"source_repo": "file:///etc"}, "source_repo"),
        ({"source_repo": "acme/../x"}, "source_repo"),
        ({"ref": "--upload-pack=x"}, "ref"),
        ({"command": []}, "command"),
        ({"command": "python train.py"}, "command"),
        ({"gpu_name": "--offer=1"}, "gpu"),
        ({"files": {"../evil": "x"}}, "Inline file path"),
        ({"files": {"/abs": "x"}}, "Inline file path"),
        ({"files": {"gpu-runs/x": "x"}}, "Inline file path"),
        ({"files": {"big.txt": "x" * 101}}, "limit is 100"),
        ({"files": {"a": "x" * 80, "b": "x" * 80}}, "total 160 bytes"),
        ({"files": {"a": "", "b": "", "c": "", "d": ""}}, "At most 3"),
        ({"outputs": "../up"}, "outputs"),
        ({"setup": "x", "no_setup": True}, "not both"),
    ],
)
def test_run_job_refusals_start_nothing(tools, fake_gpu, config, change, message):
    started(fake_gpu)
    with pytest.raises(ToolError, match=message):
        call(tools, "run_job", **{**RUN, **change})
    assert fake_gpu.calls() == []
    assert tools.ledger.spent("owner") == 0
    [line] = audit_lines(config)
    assert line["status"] == "refused"


def test_daily_cap_counts_earlier_jobs(tools, fake_gpu, config):
    started(fake_gpu, rate=1.0)
    call(tools, "run_job", **{**RUN, "expire": "4h"})
    assert tools.ledger.spent("owner") == pytest.approx(4.0)
    with pytest.raises(ToolError, match=r"daily spend cap for owner is \$5.00; \$4.00"):
        call(tools, "run_job", **{**RUN, "expire": "2h"})
    assert len(starts(fake_gpu)) == 1
    # A cheaper job that fits under the remaining budget is fine.
    call(tools, "run_job", **{**RUN, "expire": "30m", "max_price": 1.0})
    assert audit_lines(config)[1]["status"] == "refused"


def test_daily_cap_is_per_caller(tmp_path, fake_gpu):
    config = make_config(tmp_path, fake_gpu, allowed_github_users=["owner", "friend"])
    tools = GpuTools(config, Audit(config.data_dir / "audit.jsonl"))
    started(fake_gpu, rate=1.0)
    call(tools, "run_job", **{**RUN, "expire": "4h"})
    call(tools, "run_job", caller="friend", **{**RUN, "expire": "4h"})
    assert "--owner=friend" in starts(fake_gpu)[1]["argv"]


def test_failed_launch_gives_back_only_uncreated_reservations(tools, fake_gpu):
    fake_gpu.offers(0.5)
    fake_gpu.reply("job start", {"created": False}, code=10, error="No capacity")
    with pytest.raises(ToolError, match="No capacity"):
        call(tools, "run_job", **RUN)
    assert tools.ledger.spent("owner") == 0
    fake_gpu.reply("job start", {"created": None}, code=14, error="Readiness timeout")
    with pytest.raises(ToolError, match="Readiness timeout"):
        call(tools, "run_job", **RUN)
    assert tools.ledger.spent("owner") == pytest.approx(1.0)
    # A failure before planning (an unknown ref) reports an empty result.
    fake_gpu.reply("job start", {}, code=2, error="Unknown ref main in acme/widgets.")
    with pytest.raises(ToolError, match="Unknown ref"):
        call(tools, "run_job", **RUN)
    assert tools.ledger.spent("owner") == pytest.approx(1.0)


def test_a_launch_that_fails_after_create_settles_at_the_time_billed(tools, fake_gpu):
    # Rented at $0.5/hr, then the start failed and gpu destroyed it after 6 minutes.
    fake_gpu.offers(0.5)
    fake_gpu.reply("job start", {"created": True, "price_per_hour": 0.5, "destroyed": True,
                                 "billed_seconds": 360}, code=1, error="Job start failed")
    with pytest.raises(ToolError, match="Job start failed"):
        call(tools, "run_job", **RUN)
    assert tools.ledger.spent("owner") == pytest.approx(0.05)
    [entry] = json.loads(tools.ledger.path.read_text())["owner"]
    assert entry["billed"] == pytest.approx(0.05) and entry["estimate"] == pytest.approx(1.0)
    # A destroy gpu could not confirm may bill to the deadline: the rented price times the lifetime.
    fake_gpu.reply("job start", {"created": True, "price_per_hour": 0.5, "destroyed": False},
                   code=19, error="Cleanup unverified")
    with pytest.raises(ToolError, match="Cleanup unverified"):
        call(tools, "run_job", **RUN)
    assert tools.ledger.spent("owner") == pytest.approx(0.05 + 1.0)


FAILED_ATTEMPT = {"machine_id": 11, "offer_id": 1, "id": "1001", "gpu": "RTX 4090", "location": "Region, ZZ",
                  "price_per_hour": 0.4, "phase": "booting", "error": "wait_timeout", "billed_seconds": 90,
                  "cost": 0.01, "job_id": None}


def test_a_retried_launch_bills_each_failed_attempt(tools, fake_gpu):
    # gpu's first machine never booted ($0.4/hr for 90 s, $0.01); the second ran the job.
    final = {**FAILED_ATTEMPT, "machine_id": 12, "offer_id": 2, "id": "1002", "phase": "started",
             "error": None, "billed_seconds": None, "cost": None, "job_id": "job-1"}
    fake_gpu.offers(0.5)
    fake_gpu.reply("job start", {**job("job-1"), "price_per_hour": 0.5, "phase": "started", "created": True,
                                 "attempts": [FAILED_ATTEMPT, final]})
    result = call(tools, "run_job", **RUN)
    assert [a["phase"] for a in result["attempts"]] == ["booting", "started"]
    assert result["attempts"][0]["instance_id"] == "1001" and "id" not in result["attempts"][0]
    # The failed attempt's bill plus the running job's rented price times its
    # lifetime, never more than the $1.00 reserved.
    assert tools.ledger.spent("owner") == pytest.approx(1.0)
    # Billing the job later replaces only the job's own entry.
    tools.ledger.bill("owner", "job-1", 0.25)
    assert tools.ledger.spent("owner") == pytest.approx(0.01 + 0.25)


def test_a_launch_whose_retries_all_fail_bills_every_attempt(tools, fake_gpu):
    last = {**FAILED_ATTEMPT, "machine_id": 12, "offer_id": 2, "id": "1002", "phase": "uploading",
            "error": "error", "price_per_hour": 0.5, "billed_seconds": 360, "cost": 0.05}
    fake_gpu.offers(0.5)
    fake_gpu.reply("job start", {"created": True, "price_per_hour": 0.5, "destroyed": True,
                                 "billed_seconds": 360, "attempts": [FAILED_ATTEMPT, last]},
                   code=1, error="Upload failed")
    with pytest.raises(ToolError, match=r"Upload failed.*2 attempts.*machine 11.*booting"):
        call(tools, "run_job", **RUN)
    assert tools.ledger.spent("owner") == pytest.approx(0.01 + 0.05)
    # Together they never count more than the launch's reservation.
    entries = json.loads(tools.ledger.path.read_text())["owner"]
    assert sum(e["estimate"] for e in entries) == pytest.approx(1.0)


def test_a_slow_launch_failure_reports_its_attempts_on_poll(tools, fake_gpu):
    fake_gpu.offers(0.4)
    fake_gpu.reply("job start", {"created": True, "price_per_hour": 0.4, "destroyed": True,
                                 "billed_seconds": 90, "attempts": [FAILED_ATTEMPT]},
                   code=14, error="Readiness timeout", sleep=3)

    async def go():
        first = await tools.run_job("owner", **RUN)
        await tools.ops[first["launch_id"]].task
        polled = await tools.job_status("owner", first["launch_id"])
        assert polled["state"] == "start_failed"
        assert polled["attempts"][0]["machine_id"] == 11

    run(go())


def ended(job_id="job-1", elapsed=900, **extra):
    """A job record whose instance is destroyed after `elapsed` seconds at $0.5/hr."""
    fields = {"state": "succeeded", "exit_code": 0, "destroyed": True, "elapsed_seconds": elapsed,
              "price_per_hour": 0.5, **extra}
    return job(job_id, **fields)


def test_job_outputs_settles_an_early_finish_at_the_time_billed(tools, fake_gpu, config):
    started(fake_gpu)
    call(tools, "run_job", **RUN)
    # Held at the rented price times the 2h lifetime while it runs.
    assert tools.ledger.spent("owner") == pytest.approx(1.0)
    fake_gpu.reply("job status job-1", job(state="succeeded", exit_code=0, price_per_hour=0.5))
    fake_gpu.reply("job outputs job-1", collected(config, files={"outputs/a.txt": b"a"})
                   | {"elapsed_seconds": 900, "price_per_hour": 0.5})
    call(tools, "job_outputs", job_id="job-1")
    # Destroyed after 15 minutes: $0.125, not the lifetime's $1.00.
    assert tools.ledger.spent("owner") == pytest.approx(0.125)


def test_cancel_settles_at_the_time_billed(tools, fake_gpu):
    started(fake_gpu)
    call(tools, "run_job", **RUN)
    fake_gpu.reply("job status job-1", job())
    fake_gpu.reply("job cancel job-1", ended(elapsed=360, state="cancelled", exit_code=None))
    call(tools, "cancel_job", job_id="job-1")
    assert tools.ledger.spent("owner") == pytest.approx(0.05)


def test_a_status_check_that_finds_the_job_ended_settles_it(tools, fake_gpu):
    started(fake_gpu)
    call(tools, "run_job", **RUN)
    # Still running, or ended with its instance kept: nothing settles yet.
    fake_gpu.reply("job status job-1", job(state="succeeded", exit_code=0, price_per_hour=0.5))
    call(tools, "job_status", job_id="job-1")
    assert tools.ledger.spent("owner") == pytest.approx(1.0)
    fake_gpu.reply("job status job-1", ended(elapsed=1800))
    call(tools, "job_status", job_id="job-1")
    assert tools.ledger.spent("owner") == pytest.approx(0.25)
    # list_jobs settles what it sees the same way; a repeat changes nothing.
    fake_gpu.reply("job ls", {"jobs": [ended(elapsed=1800)]})
    call(tools, "list_jobs")
    assert tools.ledger.spent("owner") == pytest.approx(0.25)


def test_a_bill_never_counts_more_than_the_reservation(tools, fake_gpu):
    started(fake_gpu)
    call(tools, "run_job", **RUN)
    # Destroyed late, past its lifetime: the bill is kept, but the cap counts at
    # most the $1.00 reserved, so later launches are judged as when this one was.
    fake_gpu.reply("job status job-1", ended(elapsed=6 * 3600))
    call(tools, "job_status", job_id="job-1")
    [entry] = json.loads(tools.ledger.path.read_text())["owner"]
    assert entry["billed"] == pytest.approx(3.0) and entry["usd"] == pytest.approx(1.0)
    assert tools.ledger.spent("owner") == pytest.approx(1.0)
    # Jobs of other callers, and amounts that are not numbers, settle nothing.
    tools.ledger.bill("owner", "job-1", math.nan)
    tools.ledger.bill("friend", "job-1", 0.0)
    assert tools.ledger.spent("owner") == pytest.approx(1.0)


def test_launch_that_dies_without_an_envelope_keeps_its_reservation(tools, fake_gpu, monkeypatch):
    fake_gpu.offers(0.5)
    search = gpu.run

    async def died(binary, args, cwd, timeout):
        if args[:2] == ["job", "start"]:
            return gpu.GpuResult(-9, None, "")
        return await search(binary, args, cwd, timeout)

    monkeypatch.setattr(gpu, "run", died)
    with pytest.raises(ToolError):
        call(tools, "run_job", **RUN)
    assert tools.ledger.spent("owner") == pytest.approx(1.0)


def test_old_launch_folders_of_ended_jobs_are_removed(tools, fake_gpu, config):
    def folder(name, job_id, age_days):
        root = config.data_dir / "work" / name / "gpu-runs" / job_id
        root.mkdir(parents=True)
        stamp = time.time() - age_days * 86400
        for path in (root, root.parent, root.parent.parent):
            os.utime(path, (stamp, stamp))
        return root.parent.parent

    ended = folder("launch-" + "1" * 16, "job-ended", 10)
    running = folder("launch-" + "2" * 16, "job-running", 10)
    recent = folder("launch-" + "3" * 16, "job-recent", 1)
    # Collected, but its instance destroy failed: it may still bill.
    billing = folder("launch-" + "4" * 16, "job-billing", 10)
    fake_gpu.reply("job ls", {"jobs": [job("job-ended", state="succeeded"), job("job-running", state="running"),
                                       job("job-recent", state="succeeded"),
                                       job("job-billing", state="destroying", outputs_collected=True,
                                           destroy_pending=True)]})
    started(fake_gpu)
    call(tools, "run_job", **RUN)
    assert not ended.exists()
    assert running.exists() and recent.exists() and billing.exists()


def test_slow_launch_returns_a_launch_id_to_poll(tools, fake_gpu, config):
    started(fake_gpu)
    fake_gpu.responses["job start"]["sleep"] = 3
    fake_gpu._save()
    fake_gpu.reply("job status job-1", job())

    async def go():
        first = await tools.run_job("owner", **RUN)
        assert first["state"] == "starting"
        launch = first["launch_id"]
        polled = await tools.job_status("owner", launch)
        assert polled["state"] == "starting"
        with pytest.raises(ToolError, match="not found"):
            await tools.job_status("intruder", launch)
        listed_ops = [op for op in tools.ops.values() if op.result is None]
        assert len(listed_ops) == 1
        await listed_ops[0].task
        done = await tools.job_status("owner", launch)
        assert done["job_id"] == "job-1" and done["state"] == "running"

    run(go())


def test_slow_launch_failure_is_reported_on_poll(tools, fake_gpu):
    fake_gpu.offers(0.5)
    fake_gpu.reply("job start", {"created": False}, code=11, error="Over --max-price", sleep=3)

    async def go():
        first = await tools.run_job("owner", **RUN)
        await tools.ops[first["launch_id"]].task
        polled = await tools.job_status("owner", first["launch_id"])
        assert polled == {"launch_id": first["launch_id"], "state": "start_failed", "error": "Over --max-price"}

    run(go())


def test_jobs_of_other_owners_are_not_found(tools, fake_gpu, config):
    fake_gpu.reply("job status job-2", job("job-2", owner="alice"))
    fake_gpu.reply("job status job-3", {}, code=16, error="Job job-3 not found on this machine.")
    for tool in ("job_status", "job_logs", "job_outputs", "cancel_job"):
        with pytest.raises(ToolError, match="Job job-2 not found"):
            call(tools, tool, job_id="job-2")
    with pytest.raises(ToolError, match="Job job-3 not found"):
        call(tools, "job_status", job_id="job-3")
    # Only status lookups ran: nothing was cancelled, collected or read.
    assert {tuple(c["argv"][1:3]) for c in fake_gpu.calls()} == {("job", "status")}
    with pytest.raises(ToolError, match="job_id must be"):
        call(tools, "job_status", job_id="--all")


def test_status_view(tools, fake_gpu):
    fake_gpu.reply("job status job-1", job(log_bytes=10))
    result = call(tools, "job_status", job_id="job-1")
    assert result["state"] == "running" and result["instance_id"] == "12345"
    assert "results_dir" not in result
    assert fake_gpu.calls()[0]["argv"] == ["--json", "job", "status", "job-1"]


def test_logs_tail_and_offsets(tools, fake_gpu):
    fake_gpu.reply("job status job-1", job(log_bytes=100))
    fake_gpu.reply("job logs job-1", {"log": "x" * 36 + "y" * 64, "next_offset": 100, "log_bytes": 100})
    tail = call(tools, "job_logs", job_id="job-1")
    # The tail starts log_bytes - limit (64) in, and is cut to the limit.
    assert fake_gpu.calls()[-1]["argv"] == ["--json", "job", "logs", "job-1", "--offset=36"]
    assert tail["log"] == "y" * 64 and tail["truncated"] and tail["next_offset"] == 100
    forward = call(tools, "job_logs", job_id="job-1", offset=0, max_bytes=10)
    assert fake_gpu.calls()[-1]["argv"][-1] == "--offset=0"
    assert forward["log"] == "x" * 10 and forward["next_offset"] == 10 and forward["truncated"]
    with pytest.raises(ToolError, match="max_bytes"):
        call(tools, "job_logs", job_id="job-1", max_bytes=10_000)


def test_logs_of_a_finished_job_on_a_slow_host_are_retryable(tools, fake_gpu, config):
    # gpu exits 14 when the host does not answer SSH within its quick timeout.
    slow = "Could not reach the instance for the log: timed out"
    fake_gpu.reply("job status job-1", job(state="succeeded", exit_code=0, stale=True))
    fake_gpu.reply("job logs job-1", {}, code=14, error=slow)
    later = call(tools, "job_logs", job_id="job-1")
    assert later["retryable"] is True and later["log"] == "" and later["state"] == "succeeded"
    assert "job_outputs" in later["next"]
    assert audit_lines(config)[-1]["status"] == "ok"
    # From an offset, the caller resumes where it asked.
    again = call(tools, "job_logs", job_id="job-1", offset=7)
    assert again["offset"] == 7 and again["next_offset"] == 7
    # After job_outputs, gpu reads the collected log from the outputs.
    fake_gpu.reply("job status job-1", job(state="succeeded", exit_code=0, outputs_collected=True,
                                           destroyed=True))
    fake_gpu.reply("job logs job-1", {"log": "step 1\nstep 2\n", "next_offset": 14, "log_bytes": 14})
    log = call(tools, "job_logs", job_id="job-1")
    assert log["log"] == "step 1\nstep 2\n" and "retryable" not in log
    # A running job's unreachable host is still an error.
    fake_gpu.reply("job status job-1", job(state="running", stale=True))
    fake_gpu.reply("job logs job-1", {}, code=14, error=slow)
    with pytest.raises(ToolError, match="Could not reach"):
        call(tools, "job_logs", job_id="job-1")
    # So is a finished job whose instance is stopped: asking again will not help.
    fake_gpu.reply("job status job-1", job(state="succeeded", exit_code=0))
    fake_gpu.reply("job logs job-1", {}, code=1, error="Vast instance 12345 is exited, not running")
    with pytest.raises(ToolError, match="exited"):
        call(tools, "job_logs", job_id="job-1")


def test_logs_while_outputs_download_say_so(tools, fake_gpu, config):
    done = collected(config, files={"outputs/a.txt": b"a"})
    fake_gpu.reply("job status job-1", job(state="succeeded", exit_code=0))
    fake_gpu.reply("job outputs job-1", done, sleep=3)
    fake_gpu.reply("job logs job-1", {}, code=14, error="Could not reach the instance for the log")

    async def go():
        assert (await tools.job_outputs("owner", "job-1"))["state"] == "collecting"
        later = await tools.job_logs("owner", "job-1")
        assert later["retryable"] is True and "downloading" in later["next"]
        await next(op for op in tools.ops.values() if op.kind == "outputs").task

    run(go())


def collected(config, job_id="job-1", files=None):
    root = config.data_dir / "work" / "launch-0000000000000000" / "gpu-runs" / job_id
    for rel, content in (files or {}).items():
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)
    return job(job_id, state="succeeded", exit_code=0, outputs_collected=True, destroyed=True,
               results_dir=str(root), outputs_dir=str(root / "outputs"))


def test_outputs_collects_then_lists_small_files_inline(tools, fake_gpu, config):
    done = collected(config, files={"result.json": b'{"exit": 0}', "outputs/small.txt": b"hello",
                                    "outputs/big.txt": b"z" * 40, "outputs/img.bin": b"\xff\xfe",
                                    "outputs/second.txt": b"q" * 30, "outputs/third.txt": b"t" * 20})
    fake_gpu.reply("job status job-1", job(state="succeeded", exit_code=0))
    fake_gpu.reply("job outputs job-1", done)
    result = call(tools, "job_outputs", job_id="job-1")
    assert fake_gpu.calls()[-1]["argv"] == ["--json", "job", "outputs", "job-1"]
    files = {f["path"]: f for f in result["files"]}
    assert files["outputs/small.txt"]["content"] == "hello"
    assert "content" not in files["outputs/big.txt"] and files["outputs/big.txt"]["bytes"] == 40
    assert files["outputs/img.bin"]["binary"] is True
    # In path order, second (30) and small (5) leave 13 of the 48-byte inline budget:
    # third (20) is only listed, result.json (11) still fits.
    assert files["outputs/second.txt"]["content"] == "q" * 30
    assert "content" not in files["outputs/third.txt"] and files["outputs/third.txt"]["bytes"] == 20
    assert files["result.json"]["content"] == '{"exit": 0}'
    assert "results_dir" not in result
    # Already collected: list without downloading again; read a big file in chunks.
    fake_gpu.reply("job status job-1", done)
    chunk = call(tools, "job_outputs", job_id="job-1", path="outputs/big.txt")
    assert chunk["content"] == "z" * 32 and chunk["next_offset"] == 32
    rest = call(tools, "job_outputs", job_id="job-1", path="outputs/big.txt", offset=32)
    assert rest["content"] == "z" * 8 and rest["next_offset"] is None
    assert [c["argv"][2] for c in fake_gpu.calls()].count("outputs") == 1


def test_outputs_paths_stay_inside_results(tools, fake_gpu, config, tmp_path):
    done = collected(config, files={"outputs/a.txt": b"a"})
    secret = tmp_path / "secret.txt"
    secret.write_text("top secret")
    link = config.data_dir / "work" / "launch-0000000000000000" / "gpu-runs" / "job-1" / "outputs" / "link"
    link.symlink_to(secret)
    fake_gpu.reply("job status job-1", done)
    for path in ("../../../../../secret.txt", "/etc/passwd", "outputs/link"):
        with pytest.raises(ToolError):
            call(tools, "job_outputs", job_id="job-1", path=path)
    listing = call(tools, "job_outputs", job_id="job-1")
    assert [f["path"] for f in listing["files"]] == ["outputs/a.txt"]


def test_outputs_of_jobs_started_elsewhere_are_not_served(tools, fake_gpu):
    fake_gpu.reply("job status job-1", job(state="succeeded", outputs_collected=True, results_dir="/tmp/x"))
    with pytest.raises(ToolError, match="not started by this server"):
        call(tools, "job_outputs", job_id="job-1")


def test_slow_collection_returns_collecting(tools, fake_gpu, config):
    done = collected(config, files={"outputs/a.txt": b"a"})
    fake_gpu.reply("job status job-1", job(state="succeeded", exit_code=0))
    fake_gpu.reply("job outputs job-1", done, sleep=3)

    async def go():
        first = await tools.job_outputs("owner", "job-1")
        assert first["state"] == "collecting"
        assert (await tools.job_status("owner", "job-1"))["pending"] == "outputs"
        second = await tools.job_outputs("owner", "job-1")
        third = second if "files" in second else await tools.job_outputs("owner", "job-1")
        assert [f["path"] for f in third["files"]] == ["outputs/a.txt"]

    run(go())
    assert [c["argv"][2] for c in fake_gpu.calls()].count("outputs") == 1


def test_cancel_maps_to_job_cancel(tools, fake_gpu):
    fake_gpu.reply("job status job-1", job())
    fake_gpu.reply("job cancel job-1", job(state="cancelled", destroyed=True))
    result = call(tools, "cancel_job", job_id="job-1")
    assert result["state"] == "cancelled" and result["destroyed"]
    assert fake_gpu.calls()[-1]["argv"] == ["--json", "job", "cancel", "job-1"]


def test_list_jobs_is_the_callers_own(tools, fake_gpu):
    fake_gpu.reply("job ls", {"jobs": [job("job-1"), job("job-9", owner="alice")], "unreachable": 0})
    result = call(tools, "list_jobs")
    assert fake_gpu.calls()[0]["argv"] == ["--json", "job", "ls", "--owner=owner"]
    assert [j["job_id"] for j in result["jobs"]] == ["job-1"]
    assert result["server_caps"]["daily_spend_per_caller"] == 5.0


def offer(offer_id, price, gpu_ram=24.0, location="Sweden, SE", known_good=False):
    """One row of gpu offers --provider vast --json."""
    return {"id": offer_id, "machine_id": 5000 + offer_id, "gpu": "RTX 4090", "num_gpus": 1,
            "gpu_ram_gb": gpu_ram, "price_per_hour": price, "reliability": 0.995,
            "verification": "verified", "location": location, "known_good": known_good}


def test_search_offers_lists_matching_offers_cheapest_first(tools, fake_gpu, config):
    fake_gpu.reply("offers", {"provider": "vast", "mode": "container", "query": "gpu_name=RTX_4090",
                              "matched": 7, "offers": [offer(987, 0.35),
                                                         offer(988, 0.42, location=None, known_good=True)]})
    result = call(tools, "search_offers", gpu_name="RTX 4090", max_price=0.5, expire="2h",
                  min_gpu_ram=20, disk=40, limit=2)
    [c] = fake_gpu.calls()
    assert c["argv"] == ["--json", "offers", "--provider=vast", "--gpu=RTX 4090", "--num-gpus=1",
                         "--max-price=0.5", "--disk=40", "--min-gpu-ram=20", "--sort=price", "--limit=2"]
    assert [o["offer_id"] for o in result["offers"]] == [987, 988]
    assert result["offers"][0] == {"offer_id": 987, "gpu": "RTX 4090", "num_gpus": 1, "gpu_ram_gb": 24.0,
                                   "gpu_max_power_w": None, "price_per_hour": 0.35, "estimated_spend": 0.7, "reliability": 0.995,
                                   "location": "Sweden, SE", "known_good": False, "run_job_accepts": True}
    assert result["offers"][1]["location"] is None
    assert result["offers"][1]["known_good"] is True
    assert result["matched"] == 7 and result["daily_remaining"] == 5.0
    assert "query" not in result and "machine_id" not in result["offers"][0]


def test_search_offers_default_and_capped_count(tools, fake_gpu):
    fake_gpu.reply("offers", {"matched": 0, "offers": []})
    call(tools, "search_offers", gpu_name="RTX 4090")
    assert fake_gpu.calls()[-1]["argv"][-1] == "--limit=10"
    for bad in (0, 26, True, "5"):
        with pytest.raises(ToolError, match="limit"):
            call(tools, "search_offers", gpu_name="RTX 4090", limit=bad)
    assert len(fake_gpu.calls()) == 1


def test_search_offers_has_no_price_limit_unless_given_one(tools, fake_gpu):
    fake_gpu.offers(0.35, 1.0, 2.5)
    result = call(tools, "search_offers", gpu_name="H100 SXM")
    assert not any(a.startswith("--max-price") for a in fake_gpu.calls()[-1]["argv"])
    assert result["max_price_per_hour"] is None
    assert result["server_caps"]["max_price_per_hour"] == 1.0
    assert [o["run_job_accepts"] for o in result["offers"]] == [True, True, False]
    assert "run_job_accepts" in result["note"]


def test_search_offers_passes_a_max_price_over_the_cap_as_given(tools, fake_gpu):
    fake_gpu.offers(8.0)
    result = call(tools, "search_offers", gpu_name="H100 SXM", max_price=10)
    assert "--max-price=10.0" in fake_gpu.calls()[-1]["argv"]
    assert result["max_price_per_hour"] == 10.0
    assert result["offers"][0]["run_job_accepts"] is False


@pytest.mark.parametrize("bad", [0, -1, True, "2", float("nan"), float("inf"), 10**400])
def test_search_offers_refuses_a_max_price_that_is_not_a_positive_number(tools, fake_gpu, bad):
    with pytest.raises(ToolError, match="max_price must be a positive number"):
        call(tools, "search_offers", gpu_name="RTX 4090", max_price=bad)
    assert fake_gpu.calls() == []


@pytest.mark.parametrize("expire, seconds", [("5m", 300), ("10m", 600), ("7d", 604800)])
def test_search_offers_estimates_any_positive_lifetime(tools, fake_gpu, expire, seconds):
    fake_gpu.offers(0.6)
    result = call(tools, "search_offers", gpu_name="RTX 4090", expire=expire)
    assert result["expire_seconds"] == seconds
    assert result["offers"][0]["estimated_spend"] == round(0.6 * seconds / 3600, 4)


@pytest.mark.parametrize("expire", ["0m", "soon", ""])
def test_search_offers_refuses_an_invalid_lifetime(tools, fake_gpu, expire):
    with pytest.raises(ToolError, match="expire"):
        call(tools, "search_offers", gpu_name="RTX 4090", expire=expire)
    assert fake_gpu.calls() == []


def test_run_job_refuses_an_offer_search_offers_listed_over_the_cap(tools, fake_gpu):
    started(fake_gpu)
    fake_gpu.offers(2.5, ids=[987])
    [found] = call(tools, "search_offers", gpu_name="RTX 4090")["offers"]
    assert found["offer_id"] == 987 and found["run_job_accepts"] is False
    with pytest.raises(ToolError, match="over the server cap"):
        call(tools, "run_job", **RUN, offer=987, max_price=found["price_per_hour"])
    with pytest.raises(ToolError, match="over the server cap"):
        call(tools, "run_job", **RUN, max_price=found["price_per_hour"])
    assert len(fake_gpu.calls()) == 1
    # Without max_price, run_job's own search is limited to the cap, where gpu
    # reports the offer as over it.
    fake_gpu.reply("offers", {}, code=11, error="Offers exceed --max-price")
    with pytest.raises(ToolError, match="exceed --max-price"):
        call(tools, "run_job", **RUN, offer=987)
    assert "--max-price=1.0" in fake_gpu.calls()[-1]["argv"]
    assert starts(fake_gpu) == []
    assert tools.ledger.spent("owner") == 0


def test_search_offers_with_no_match_is_an_empty_list(tools, fake_gpu):
    fake_gpu.reply("offers", {"provider": "vast"}, code=10, error="No matching Vast offers.")
    result = call(tools, "search_offers", gpu_name="RTX 4090")
    assert result["offers"] == [] and result["matched"] == 0
    assert result["note"] == "No matching Vast offers."
    fake_gpu.reply("offers", {}, code=1, error="vastai failed")
    with pytest.raises(ToolError, match="vastai failed"):
        call(tools, "search_offers", gpu_name="RTX 4090")


def test_run_job_passes_an_offer_through_with_every_cap(tools, fake_gpu, config):
    started(fake_gpu, rate=0.35)
    fake_gpu.offers(0.35, ids=[987])
    call(tools, "run_job", **RUN, offer=987, max_price=0.5, min_gpu_ram=20)
    search, start = fake_gpu.calls()
    assert search["argv"][:8] == ["--json", "offers", "--provider=vast", "--gpu=RTX 4090", "--num-gpus=1",
                                  "--max-price=0.5", "--min-gpu-ram=20", "--sort=price"]
    argv = start["argv"]
    assert argv[:9] == ["--json", "job", "start", "--yes", "--gpu=RTX 4090", "--num-gpus=1",
                        "--max-price=0.35", "--min-gpu-ram=20", "--expire=2h"]
    assert "--offer=987" in argv and argv.index("--offer=987") < argv.index("--")
    # gpu never retries a named offer, so run_job asks for no retries with one.
    assert not any(a.startswith("--retries") for a in argv)
    # The caps still refuse before gpu runs, offer or not.
    for change, message in [({"max_price": 1.5}, "over the server cap"),
                            ({"expire": "5h"}, "over the server cap"),
                            ({"offer": 0}, "offer must be"), ({"offer": "987"}, "offer must be"),
                            ({"offer": True}, "offer must be")]:
        with pytest.raises(ToolError, match=message):
            call(tools, "run_job", **{**RUN, "offer": 987, **change})
    assert len(fake_gpu.calls()) == 2
    # The daily cap counts the offer's price times the lifetime, as without an
    # offer: 0.7 spent plus 3.0 held elsewhere leaves less than 4h at $0.35/hr.
    tools.ledger.reserve("owner", 3.0, 5.0)
    with pytest.raises(ToolError, match="daily spend cap"):
        call(tools, "run_job", **{**RUN, "expire": "4h", "offer": 987})
    assert len(starts(fake_gpu)) == 1


def test_an_offer_gpu_refuses_gives_the_reservation_back(tools, fake_gpu):
    # The offer got dearer between the search and the create: gpu finds it
    # over the reserved price and rents nothing.
    fake_gpu.offers(0.45, ids=[987])
    fake_gpu.reply("job start", {"created": False, "offer_requested": 987}, code=11,
                   error="Offer 987 costs $0.90/hr, above --max-price 0.45")
    with pytest.raises(ToolError, match="above --max-price 0.45"):
        call(tools, "run_job", **RUN, offer=987, max_price=0.5)
    assert "--max-price=0.45" in starts(fake_gpu)[0]["argv"]
    assert tools.ledger.spent("owner") == 0


# Reserving at the rental price ----------------------------------------------
#
# A launch reserves the most it may rent at per hour (the price of the third
# cheapest matching offer, so each of gpu's two retries has a machine left
# under it, or the named offer's price) times its lifetime, and gpu may rent
# no dearer than that on any attempt.


def entries(tools, caller="owner"):
    return json.loads(tools.ledger.path.read_text())[caller]


def test_run_job_reserves_the_third_cheapest_offers_price_times_the_lifetime(tools, fake_gpu):
    started(fake_gpu, rate=0.09)
    fake_gpu.offers(0.09, 0.091, 0.092)
    call(tools, "run_job", **RUN, min_gpu_ram=15)
    search, start = fake_gpu.calls()
    # The same filters run_job passes to gpu, at the caller's price cap, down
    # to one offer per attempt: the first and gpu's two retries.
    assert search["argv"] == ["--json", "offers", "--provider=vast", "--gpu=RTX 4090", "--num-gpus=1",
                              "--max-price=1.0", "--min-gpu-ram=15", "--sort=price", "--limit=3"]
    # $0.092/hr for 2 h, not the $1/hr cap's $2.00.
    [entry] = entries(tools)
    assert entry["estimate"] == pytest.approx(0.092 * 2)
    # gpu may rent no dearer than the reserved price, on the first attempt or a
    # retry, and retries twice: once per offer under that price after the first.
    assert "--max-price=0.092" in start["argv"] and "--max-price=1.0" not in start["argv"]
    assert "--retries=2" in start["argv"]


@pytest.mark.parametrize("prices, rate", [((0.09,), 0.09), ((0.09, 0.1), 0.1)])
def test_with_fewer_matches_than_attempts_run_job_reserves_the_dearest(tools, fake_gpu, prices, rate):
    started(fake_gpu, rate=0.09)
    fake_gpu.offers(*prices)
    call(tools, "run_job", **RUN)
    [entry] = entries(tools)
    assert entry["estimate"] == pytest.approx(rate * 2)
    assert f"--max-price={rate!r}" in starts(fake_gpu)[0]["argv"]


def test_a_retry_after_a_failed_host_rents_another_machine_under_the_reservation(tools, fake_gpu):
    # The cheapest host never boots. Reserving at its own $0.09/hr would leave
    # gpu no other machine to retry on; at the third cheapest, the second
    # cheapest is still under --max-price and the launch runs there.
    fake_gpu.offers(0.09, 0.0905, 0.091)
    failed = {**FAILED_ATTEMPT, "price_per_hour": 0.09, "billed_seconds": 600, "cost": 0.09 * 600 / 3600}
    final = {**failed, "machine_id": 12, "offer_id": 2, "id": "1002", "price_per_hour": 0.0905,
             "phase": "started", "error": None, "billed_seconds": None, "cost": None, "job_id": "job-1"}
    fake_gpu.reply("job start", {**job("job-1"), "price_per_hour": 0.0905, "phase": "started",
                                 "created": True, "attempts": [failed, final]})
    result = call(tools, "run_job", **RUN)
    assert "warning" not in result and len(result["attempts"]) == 2
    assert "--max-price=0.091" in starts(fake_gpu)[0]["argv"]
    reserved = 0.091 * 2
    assert sum(e["estimate"] for e in entries(tools)) <= reserved + 1e-9
    # gpu's record once the instance is destroyed at the deadline.
    tools.ledger.bill("owner", "job-1", 0.0905 * 6600 / 3600)
    assert tools.ledger.spent("owner") <= reserved + 1e-9


def test_the_headroom_never_passes_the_callers_price_cap(tools, fake_gpu):
    # gpu lists only offers under the caller's max_price, so the reserved
    # price is at most that cap however many offers there are.
    started(fake_gpu, rate=0.3)
    fake_gpu.offers(0.3, 0.4, 0.5)
    call(tools, "run_job", **RUN, max_price=0.5)
    search, start = fake_gpu.calls()
    assert "--max-price=0.5" in search["argv"] and "--max-price=0.5" in start["argv"]
    fake_gpu.offers(0.3, 0.4, 0.6)
    with pytest.raises(ToolError, match="at or under \\$0.5/hr"):
        call(tools, "run_job", **RUN, max_price=0.5)
    assert len(starts(fake_gpu)) == 1


def test_a_named_offer_reserves_at_that_offers_price(tools, fake_gpu):
    started(fake_gpu, rate=0.12)
    fake_gpu.offers(0.09, 0.12, ids=[5, 987])
    call(tools, "run_job", **RUN, offer=987)
    search, start = fake_gpu.calls()
    assert search["argv"][1] == "offers" and "--limit=200" in search["argv"]
    # Only the named offer's price: gpu does not retry a named offer.
    [entry] = entries(tools)
    assert entry["estimate"] == pytest.approx(0.12 * 2)
    assert "--max-price=0.12" in start["argv"] and "--offer=987" in start["argv"]


@pytest.mark.parametrize("offer", [None, 987])
@pytest.mark.parametrize("code, message", [(10, "No matching Vast offers."),
                                           (11, "No offer under --max-price 0.5.")])
def test_no_matching_offer_is_refused_and_reserves_nothing(tools, fake_gpu, config, offer, code, message):
    started(fake_gpu)
    fake_gpu.reply("offers", {"provider": "vast"}, code=code, error=message)
    with pytest.raises(ToolError, match=message):
        call(tools, "run_job", **RUN, max_price=0.5, offer=offer)
    assert [c["argv"][1] for c in fake_gpu.calls()] == ["offers"]
    assert tools.ledger.spent("owner") == 0
    assert audit_lines(config)[-1]["status"] == "refused"


def test_a_named_offer_the_search_no_longer_lists_is_refused(tools, fake_gpu, config):
    started(fake_gpu)
    fake_gpu.offers(0.09, ids=[5])
    with pytest.raises(ToolError, match="Offer 987 is not among the offers"):
        call(tools, "run_job", **RUN, offer=987)
    assert [c["argv"][1] for c in fake_gpu.calls()] == ["offers"]
    assert tools.ledger.spent("owner") == 0
    assert audit_lines(config)[-1]["status"] == "refused"


@pytest.mark.parametrize("price", [0, -0.1, None, "0.1", True, math.inf, 1.5])
def test_an_offer_price_that_is_not_usable_is_refused(tools, fake_gpu, price):
    # gpu lists only offers at or under --max-price; one above the cap, or a
    # price that is not a positive number, is refused rather than reserved.
    started(fake_gpu)
    fake_gpu.offers(price)
    with pytest.raises(ToolError, match="price"):
        call(tools, "run_job", **RUN)
    assert [c["argv"][1] for c in fake_gpu.calls()] == ["offers"]
    assert tools.ledger.spent("owner") == 0


def test_cheap_launches_fit_under_a_daily_cap_the_price_cap_would_fill(tools, fake_gpu):
    # $5 a day. Reserving the $1/hr cap for 2 h held $2.00 a launch, so the
    # third was refused; at the card's $0.09/hr ten launches hold $1.80.
    started(fake_gpu, rate=0.09)
    for _ in range(10):
        call(tools, "run_job", **RUN)
    assert tools.ledger.spent("owner") == pytest.approx(10 * 0.09 * 2)


def test_a_retried_launch_never_bills_past_its_reservation(tools, fake_gpu):
    # Reserved $0.50/hr for 2 h. The first machine never booted and billed
    # 10 minutes; the second rented at the same price under the same deadline,
    # so it bills at most the 110 minutes left.
    failed = {**FAILED_ATTEMPT, "price_per_hour": 0.5, "billed_seconds": 600, "cost": 0.5 * 600 / 3600}
    final = {**failed, "machine_id": 12, "offer_id": 2, "id": "1002", "phase": "started", "error": None,
             "billed_seconds": None, "cost": None, "job_id": "job-1"}
    started(fake_gpu, rate=0.5)
    fake_gpu.reply("job start", {**job("job-1"), "price_per_hour": 0.5, "phase": "started", "created": True,
                                 "attempts": [failed, final]})
    result = call(tools, "run_job", **RUN)
    assert "warning" not in result
    assert sum(e["estimate"] for e in entries(tools)) == pytest.approx(1.0)
    # gpu's record once the instance is destroyed at the deadline.
    tools.ledger.bill("owner", "job-1", 0.5 * 6600 / 3600)
    assert tools.ledger.spent("owner") == pytest.approx(1.0)


def test_an_attempt_dearer_than_the_reservation_is_counted_in_full(tools, fake_gpu):
    # gpu should never rent above --max-price. If it reports that it did, the
    # daily cap counts the most the launch can bill, not the reservation.
    dear = {**FAILED_ATTEMPT, "price_per_hour": 0.8, "billed_seconds": 600, "cost": 0.8 * 600 / 3600}
    final = {**dear, "machine_id": 12, "offer_id": 2, "id": "1002", "price_per_hour": 0.5, "phase": "started",
             "error": None, "billed_seconds": None, "cost": None, "job_id": "job-1"}
    started(fake_gpu, rate=0.5)
    fake_gpu.reply("job start", {**job("job-1"), "price_per_hour": 0.5, "phase": "started", "created": True,
                                 "attempts": [dear, final]})
    result = call(tools, "run_job", **RUN)
    most = 0.8 * 600 / 3600 + 0.5 * 6600 / 3600
    assert "above the reserved $0.5/hr" in result["warning"]
    assert tools.ledger.spent("owner") == pytest.approx(most)


def test_login_without_valid_owner_label_is_refused(tmp_path, fake_gpu):
    long_login = "a" * 39
    config = make_config(tmp_path, fake_gpu, allowed_github_users=[long_login])
    tools = GpuTools(config, Audit(config.data_dir / "audit.jsonl"))
    with pytest.raises(ToolError, match="owner_labels"):
        call(tools, "list_jobs", caller=long_login)
    config = make_config(tmp_path, fake_gpu, allowed_github_users=[long_login],
                         owner_labels={long_login: "me"})
    tools = GpuTools(config, Audit(config.data_dir / "audit.jsonl"))
    fake_gpu.reply("job ls", {"jobs": []})
    call(tools, "list_jobs", caller=long_login)
    assert fake_gpu.calls()[-1]["argv"][-1] == "--owner=me"


def test_unreadable_ledger_refuses_launches(tools, fake_gpu, config):
    config.data_dir.mkdir(parents=True, exist_ok=True)
    (config.data_dir / "spend.json").write_text("{")
    started(fake_gpu)
    with pytest.raises(ToolError, match="unreadable"):
        call(tools, "run_job", **RUN)
    assert starts(fake_gpu) == []


def test_ledger_window_drops_old_entries(tools):
    key = tools.ledger.reserve("owner", 4.0, 5.0)
    data = json.loads(tools.ledger.path.read_text())
    data["owner"][0]["at"] = time.time() - 90000
    tools.ledger.path.write_text(json.dumps(data))
    assert tools.ledger.spent("owner") == 0
    tools.ledger.settle("owner", key, 1.0)
    tools.ledger.reserve("owner", 4.9, 5.0)


def test_run_job_and_search_offers_pass_vm_mode_through(tools, fake_gpu):
    started(fake_gpu, rate=0.35)
    fake_gpu.offers(0.35, ids=[987])
    fake_gpu.reply("job start", {**job("job-1", mode="vm"), "price_per_hour": 0.35, "phase": "started",
                                 "created": True})
    result = call(tools, "search_offers", gpu_name="RTX 4090", mode="vm", limit=1)
    assert result["offers"][0]["offer_id"] == 987
    result = call(tools, "run_job", **RUN, mode="vm", offer=987)
    assert result["mode"] == "vm"
    search, priced, start = fake_gpu.calls()
    assert search["argv"] == ["--json", "offers", "--provider=vast", "--gpu=RTX 4090", "--num-gpus=1",
                              "--mode=vm", "--sort=price", "--limit=1"]
    # run_job prices the rental with the same VM search it then launches with.
    assert priced["argv"][:8] == ["--json", "offers", "--provider=vast", "--gpu=RTX 4090", "--num-gpus=1",
                                  "--max-price=1.0", "--mode=vm", "--sort=price"]
    assert start["argv"][:8] == ["--json", "job", "start", "--yes", "--gpu=RTX 4090", "--num-gpus=1",
                                 "--max-price=0.35", "--mode=vm"]
    assert "--offer=987" in start["argv"] and start["argv"].index("--offer=987") < start["argv"].index("--")


def test_container_mode_is_the_default_and_adds_no_flag(tools, fake_gpu):
    fake_gpu.reply("offers", {"matched": 0, "offers": []})
    call(tools, "search_offers", gpu_name="RTX 4090", mode="container")
    started(fake_gpu)
    call(tools, "run_job", **RUN, mode="container")
    call(tools, "run_job", **RUN)
    assert all(not any(a.startswith("--mode") for a in c["argv"]) for c in fake_gpu.calls())


@pytest.mark.parametrize(
    "change, message",
    [
        ({"mode": "kvm"}, "mode must be container or vm"),
        ({"mode": "--yes"}, "mode must be container or vm"),
        ({"mode": None}, "mode must be container or vm"),
        ({"mode": "vm", "image": "nvidia/cuda:12.8.0-devel-ubuntu22.04"}, "image applies to container jobs"),
        ({"mode": "vm", "max_price": 1.5}, "over the server cap"),
        ({"mode": "vm", "expire": "5h"}, "over the server cap"),
    ],
)
def test_vm_jobs_keep_every_refusal(tools, fake_gpu, config, change, message):
    started(fake_gpu)
    with pytest.raises(ToolError, match=message):
        call(tools, "run_job", **{**RUN, **change})
    if change.keys() == {"mode"}:
        with pytest.raises(ToolError, match=message):
            call(tools, "search_offers", gpu_name="RTX 4090",
                 mode=change["mode"])
    assert fake_gpu.calls() == []
    assert tools.ledger.spent("owner") == 0


def test_vm_jobs_count_against_the_daily_cap(tools, fake_gpu):
    fake_gpu.offers(1.0)
    tools.ledger.reserve("owner", 4.0, 5.0)
    with pytest.raises(ToolError, match="daily spend cap"):
        call(tools, "run_job", **{**RUN, "mode": "vm"})
    # Only the VM pricing search ran; nothing was started.
    [priced] = fake_gpu.calls()
    assert priced["argv"][1] == "offers" and "--mode=vm" in priced["argv"]


def test_a_vm_job_reserves_and_caps_at_exactly_the_price_gpu_offers_reports(tools, fake_gpu):
    # gpu offers reports a VM's price at its rented 130 GB disk; gpu job start
    # checks --max-price itself against that same price, so this exact cap is
    # the price it rents at, and the reservation is that price over the lifetime.
    rate = 0.1935185185185185
    started(fake_gpu, rate=rate)
    call(tools, "run_job", **RUN, mode="vm")
    priced, start = fake_gpu.calls()
    assert priced["argv"][1] == "offers" and "--mode=vm" in priced["argv"]
    assert f"--max-price={rate!r}" in start["argv"] and "--mode=vm" in start["argv"]
    assert tools.ledger.spent("owner") == pytest.approx(rate * 2)


# --- The cap on one job's total charge (max_job_spend) -----------------------

def job_capped(tmp_path, fake_gpu, hourly=None, job_spend=2.0):
    config = make_config(tmp_path, fake_gpu, caps={"max_price_per_hour": hourly, "max_job_spend": job_spend})
    return GpuTools(config, Audit(config.data_dir / "audit.jsonl"))


def test_an_expensive_gpu_for_a_short_time_is_accepted(tmp_path, fake_gpu):
    tools = job_capped(tmp_path, fake_gpu)
    started(fake_gpu, rate=8.0)
    fake_gpu.offers(8.0, ids=[987])
    call(tools, "run_job", **{**RUN, "expire": "12m"}, offer=987)
    call(tools, "run_job", **{**RUN, "expire": "12m"}, max_price=8.0)
    for start in starts(fake_gpu):
        assert "--max-price=8.0" in start["argv"]
    assert tools.ledger.spent("owner") == pytest.approx(2 * 8.0 * 720 / 3600)


@pytest.mark.parametrize("by", [{"offer": 987}, {"max_price": 0.6}, {"offer": 987, "max_price": 0.6}])
def test_a_cheap_gpu_for_a_long_time_over_the_total_is_refused(tmp_path, fake_gpu, by):
    tools = job_capped(tmp_path, fake_gpu)
    started(fake_gpu, rate=0.6)
    # gpu finds the offer over the hourly ceiling of $2.00 / 4h.
    fake_gpu.reply("offers", {}, code=11, error="Offers exceed --max-price")
    with pytest.raises(ToolError, match=r"\$2\.00 per job.*Shorten expire or pick a cheaper GPU"):
        call(tools, "run_job", **{**RUN, "expire": "4h"}, **by)
    assert all("--max-price=0.5" in c["argv"] for c in fake_gpu.calls())
    assert starts(fake_gpu) == []
    assert tools.ledger.spent("owner") == 0


def test_a_named_offer_missing_under_the_job_cap_names_the_total(tmp_path, fake_gpu):
    tools = job_capped(tmp_path, fake_gpu)
    fake_gpu.offers(0.4, ids=[1])
    with pytest.raises(ToolError, match=r"Offer 987 is not among.*\$2\.00 per job"):
        call(tools, "run_job", **{**RUN, "expire": "4h"}, offer=987)
    assert starts(fake_gpu) == []


def test_a_max_price_over_the_job_cap_is_refused_naming_the_total(tmp_path, fake_gpu):
    tools = job_capped(tmp_path, fake_gpu)
    with pytest.raises(ToolError) as refused:
        call(tools, "run_job", **RUN, max_price=2.5)
    assert str(refused.value) == ("Refused: $2.50/hr for 2h could cost $5.00, over the server cap of "
                                  "$2.00 per job. Shorten expire or pick a cheaper GPU.")
    assert fake_gpu.calls() == []


def test_the_lowest_of_the_hourly_and_job_caps_applies(tmp_path, fake_gpu):
    tools = job_capped(tmp_path, fake_gpu, hourly=1.0)
    started(fake_gpu)
    for expire, ceiling in (("12m", 1.0), ("4h", 0.5)):
        call(tools, "run_job", **{**RUN, "expire": expire})
        assert f"--max-price={ceiling!r}" in fake_gpu.calls()[-2]["argv"]
    with pytest.raises(ToolError, match=r"over the server cap of \$1\.0/hr"):
        call(tools, "run_job", **{**RUN, "expire": "12m"}, max_price=1.5)


def test_search_offers_says_which_offers_run_job_would_accept(tmp_path, fake_gpu):
    tools = job_capped(tmp_path, fake_gpu)
    fake_gpu.offers(0.4, 0.6, 8.0)
    accepted = lambda expire: [o["run_job_accepts"] for o in
                               call(tools, "search_offers", gpu_name="H100 SXM", expire=expire)["offers"]]
    assert accepted("4h") == [True, False, False]
    assert accepted("12m") == [True, True, True]
    # run_job refuses these lifetimes whatever the price.
    assert accepted("10m") == accepted("5h") == [False, False, False]
    # And what the daily cap has no room for.
    tools.ledger.reserve("owner", 4.0, 5.0)
    assert accepted("2h") == [True, False, False]
    result = call(tools, "search_offers", gpu_name="H100 SXM")
    assert result["server_caps"]["max_job_spend"] == 2.0
    assert result["server_caps"]["max_price_per_hour"] is None


def test_a_config_with_only_the_hourly_cap_still_works(tools, fake_gpu, config):
    assert config.caps.max_job_spend is None
    started(fake_gpu, rate=1.0)
    fake_gpu.offers(1.0)
    call(tools, "run_job", **{**RUN, "expire": "4h"})
    assert "--max-price=1.0" in starts(fake_gpu)[0]["argv"]


def test_a_config_must_set_a_job_cap_or_an_hourly_cap(tmp_path, fake_gpu):
    with pytest.raises(ConfigError, match="max_job_spend.*max_price_per_hour"):
        job_capped(tmp_path, fake_gpu, job_spend=None)
    for bad in (0, -1.0, float("nan"), float("inf"), True, "2"):
        with pytest.raises(ConfigError, match="max_job_spend"):
            job_capped(tmp_path, fake_gpu, hourly=1.0, job_spend=bad)

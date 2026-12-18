"""SEC-4 of the security review (docs/security-review.md): which repositories a
caller may have the server clone with its own git credentials."""

import pytest
from conftest import TEST_ENV, make_config
from gpu_mcp.audit import Audit
from gpu_mcp.config import ConfigError, from_dict
from gpu_mcp.tools import GpuTools, ToolError
from test_tools import RUN, call, started


@pytest.fixture
def limited(tmp_path, fake_gpu):
    config = make_config(tmp_path, fake_gpu, allowed_source_repos=["acme/*", "https://github.com/acme/*"])
    return GpuTools(config, Audit(config.data_dir / "audit.jsonl"))


@pytest.mark.parametrize("repo", ["someone/private", "https://github.com/someone/private",
                                  "git@github.com:acme/widgets.git", "https://intranet.example/acme/x",
                                  "widgets"])
def test_sec4_repos_outside_the_allowlist_are_refused_before_any_clone(limited, fake_gpu, repo):
    started(fake_gpu)
    with pytest.raises(ToolError, match="allowed_source_repos"):
        call(limited, "run_job", **{**RUN, "source_repo": repo})
    assert fake_gpu.calls() == []


@pytest.mark.parametrize("repo", ["acme/widgets", "ACME/Widgets", "https://github.com/acme/widgets.git"])
def test_sec4_repos_inside_the_allowlist_start(limited, fake_gpu, repo):
    started(fake_gpu)
    call(limited, "run_job", **{**RUN, "source_repo": repo})
    assert any(c["argv"][1:3] == ["job", "start"] for c in fake_gpu.calls())


def test_sec4_no_allowlist_keeps_todays_behavior_and_warns_when_shared(tmp_path, fake_gpu):
    started(fake_gpu)
    config = make_config(tmp_path, fake_gpu, allowed_github_users=[], allowed_github_ids=[1, 2])
    assert config.allowed_source_repos is None
    assert any("allowed_source_repos" in w for w in config.warnings())
    alone = make_config(tmp_path, fake_gpu, allowed_github_users=[], allowed_github_ids=[1])
    assert not any("allowed_source_repos" in w for w in alone.warnings())


@pytest.mark.parametrize("value", ["acme/*", [1], [""], {"a": 1}])
def test_sec4_allowlist_must_be_a_list_of_patterns(tmp_path, fake_gpu, value):
    raw = {
        "public_url": "https://gpu.example.ts.net", "allowed_github_ids": [1],
        "caps": {"max_price_per_hour": 1.0, "max_expire": "4h", "daily_spend_per_caller": 5.0},
    }
    raw["allowed_source_repos"] = value
    with pytest.raises(ConfigError, match="allowed_source_repos"):
        from_dict(raw, TEST_ENV)

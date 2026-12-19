//! The generated onstart script for container and VM instances.

use jiff::Timestamp;

use crate::config;
use crate::error::{Error, Result};
use crate::expiry::deadline_seconds;
use crate::pyfmt::{py_str, shell_quote, shell_quote_value};
use crate::pyjson::Dict;
use crate::repos::{resolve_repo, Repo};
use crate::vast::expiry::GUARD_SOURCE;
use crate::vast::Mode;

/// Vast's limit on the onstart field. The API reference gives 4048
/// characters ("Key Quirks": "`onstart` field is limited to 4048 characters
/// -- gzip+base64 for longer scripts"); the CLI guide says 16KB. vastai 1.8.2
/// checks nothing locally, so the smaller documented limit is enforced here.
pub const ONSTART_LIMIT: usize = 4048;

// Release checksums: https://github.com/astral-sh/uv/releases/tag/0.10.4
const UV_INSTALL: &str = r#"command -v uv >/dev/null 2>&1 || (
set -eu
case $(uname -m) in
x86_64) h=6b52a47358deea1c5e173278bf46b2b489747a59ae31f2a4362ed5c6c1c269f7;;
aarch64) h=c84a6e6405715caa6e2f5ef8e5f29a5d0bc558a954e9f1b5c082b9d4708c222e;;
*) echo 'Unsupported uv architecture' >&2; exit 1;;
esac
a=uv-$(uname -m)-unknown-linux-gnu
t=$(mktemp -d); trap 'rm -rf "$t"' EXIT
curl -fLsS --connect-timeout 15 --max-time 120 https://github.com/astral-sh/uv/releases/download/0.10.4/$a.tar.gz -o "$t/uv.tgz"
echo "$h  $t/uv.tgz" | sha256sum -c -
tar -xzf "$t/uv.tgz" -C "$t"
mkdir -p /root/.local/bin
install "$t/$a/uv" "$t/$a/uvx" /root/.local/bin/
)"#;

/// Workspace state is independent of SSH readiness. The EXIT trap records
/// clone/installer failures; success is published before a long-lived entrypoint.
pub(crate) const SETUP_START: &str = "set -e\nmkdir -p /workspace\necho pending >/workspace/.gpu-setup\ntrap 'echo failed >/workspace/.gpu-setup' EXIT";
pub(crate) const SETUP_DONE: &str = "echo done >/workspace/.gpu-setup\ntrap - EXIT";

/// How the expiry guard's code travels in the onstart script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GuardCode {
    /// gzip+base64 on the guard line, in a script that goes as it is.
    Packed,
    /// As text in a here-document, in a script that is packed whole, so the
    /// guard's code is compressed once rather than twice.
    Text,
}

/// The script `build` makes, as it is when it fits the onstart limit, and
/// otherwise packed whole (with the guard's code as text) behind a short
/// wrapper.
fn bounded_script(build: impl Fn(GuardCode) -> Vec<String>) -> Result<String> {
    let script = build(GuardCode::Packed).join("\n") + "\n";
    if script.len() <= ONSTART_LIMIT {
        return Ok(script);
    }
    let packed = crate::packing::gzip_base64(&(build(GuardCode::Text).join("\n") + "\n"))?;
    let wrapper = format!("#!/bin/bash\nbash -c \"$(echo {packed} | base64 -d | gunzip)\"\n");
    if wrapper.len() > ONSTART_LIMIT {
        return Err(Error::msg(format!("Startup script exceeds Vast's {ONSTART_LIMIT} character onstart limit; use a shorter repository URL or identity.")));
    }
    Ok(wrapper)
}

/// Onstart lines that install `remote/expiry_guard.sh` and start it with the
/// absolute `deadline`, so the instance destroys itself then even if the CLI
/// never reaches SSH. Onstart runs again when Vast starts the instance, and
/// the guard then resumes the latest deadline. The guard's code travels
/// without its comment lines, gzip+base64 as Vast documents for long onstart
/// scripts, or as text in a script that is packed whole (`GuardCode`).
pub(crate) fn expiry_guard(deadline: Timestamp, code: GuardCode) -> Vec<String> {
    let text: String = GUARD_SOURCE
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .map(|line| format!("{line}\n"))
        .collect();
    let start = format!(
        "(setsid bash \"$GPU_EXPIRE/guard.sh\" boot {} </dev/null >/dev/null 2>&1 &)",
        deadline_seconds(deadline)
    );
    let install = match code {
        GuardCode::Packed => {
            let packed = crate::packing::gzip_base64(&text).expect("writing to memory cannot fail");
            format!("echo {packed} | base64 -d | gunzip >\"$GPU_EXPIRE/guard.sh\" && {start}")
        }
        GuardCode::Text => {
            assert!(
                !text.lines().any(|line| line == GUARD_END),
                "the guard ends its here-document"
            );
            format!("cat >\"$GPU_EXPIRE/guard.sh\" <<'{GUARD_END}' && {start}\n{text}{GUARD_END}")
        }
    };
    vec![
        "GPU_EXPIRE=${HOME:-/root}/.local/state/gpu-expire".into(),
        format!("mkdir -p \"$GPU_EXPIRE\" && chmod 700 \"$GPU_EXPIRE\" && {install}"),
    ]
}

/// The line that ends the guard's here-document.
const GUARD_END: &str = "GPU_GUARD_END";

fn preamble(deadline: Option<Timestamp>, code: GuardCode) -> Vec<String> {
    let mut lines = vec!["#!/bin/bash".into()];
    lines.extend(deadline.map(|d| expiry_guard(d, code)).unwrap_or_default());
    lines
}

/// Where the VM installs Nsight Compute (`ncu`) and the CUDA 12.8 compiler;
/// added to PATH for workspace shells and for every VM job.
pub const VM_TOOL_PATH: &str = "/opt/nvidia/nsight-compute/2025.4.0:/usr/local/cuda-12.8/bin";

/// Where a VM's startup writes its output: Vast shows no onstart log for a
/// VM, so a failed setup is diagnosed from this file over SSH.
pub const VM_ONSTART_LOG: &str = "/root/gpu-onstart.log";

/// VM tooling that `gpu up --mode vm` and VM jobs share: Nsight Compute, the
/// CUDA 12.8 compiler and a host C++ compiler, their PATH, and uv. The default
/// `vm_image` (`vastai/kvm:cuda-12.8.1-auto`) ships `ncu` and `nvcc` in these
/// directories but not on PATH, so PATH comes first and the apt install runs
/// only for a tool still missing, waiting for the dpkg lock a fresh VM's
/// unattended upgrades may hold. Jobs run as root, so the driver's default
/// of allowing GPU performance counters to admin users only needs no change.
fn vm_tools() -> Vec<String> {
    vec![
        format!("exec >>{VM_ONSTART_LOG} 2>&1"),
        r#"trap 'echo "gpu onstart failed at: $BASH_COMMAND" >&2' ERR"#.to_string(),
        format!("export PATH=$PATH:{VM_TOOL_PATH}"),
        "if ! (command -v ncu && command -v nvcc && command -v g++ && command -v curl) >/dev/null 2>&1; then \
            cd /tmp; wget -q --timeout=120 \
            https://developer.download.nvidia.com/compute/cuda/repos/ubuntu2204/x86_64/cuda-keyring_1.1-1_all.deb; \
            echo 'd93190d50b98ad4699ff40f4f7af50f16a76dac3bb8da1eaaf366d47898ff8df  cuda-keyring_1.1-1_all.deb' | \
            sha256sum -c -; dpkg -i cuda-keyring_1.1-1_all.deb; apt-get -o DPkg::Lock::Timeout=600 update || true; \
            apt-get -o DPkg::Lock::Timeout=600 install -y gh git curl build-essential nsight-compute-2025.4.0 \
            cuda-nvcc-12-8; fi".to_string(),
        format!("grep -q nsight-compute /root/.bashrc || cat >> /root/.bashrc <<'EOF'\nexport \
            PATH=$PATH:{VM_TOOL_PATH}\nexport \
            LD_LIBRARY_PATH=${{LD_LIBRARY_PATH:-}}:/usr/local/cuda-12.8/lib64\nexport PATH=\"/root/.local/bin:$PATH\"\nEOF"),
        UV_INSTALL.to_string(),
    ]
}

/// Job image startup: no GitHub auth or cloning. A container keeps its
/// image's entrypoint (and SSH) running even if setup fails; a VM installs
/// the same profiling tools as `gpu up --mode vm`. A boot-start `starter`
/// line (`crate::run::boot`) goes right after the expiry guard, so the guard
/// is started before it and the boot setup runs alongside it.
pub fn run_script(deadline: Timestamp, mode: Mode, starter: Option<&str>) -> Result<String> {
    bounded_script(|code| {
        let mut lines = run_lines(Some(deadline), mode, code);
        if let Some(starter) = starter {
            lines.insert(preamble(Some(deadline), code).len(), starter.into());
        }
        lines
    })
}

fn run_lines(deadline: Option<Timestamp>, mode: Mode, code: GuardCode) -> Vec<String> {
    let mut lines = preamble(deadline, code);
    match mode {
        Mode::Container => {
            lines.push("(".into());
            lines.push(SETUP_START.into());
            lines.extend(
                [
                    "touch /root/.no_auto_tmux",
                    "mkdir -p /workspace",
                    "export PATH=\"/root/.local/bin:$PATH\"",
                    UV_INSTALL,
                    SETUP_DONE,
                    "touch /root/.works",
                    ")",
                    "entrypoint.sh",
                ]
                .map(String::from),
            );
        }
        Mode::Vm => {
            lines.push(SETUP_START.into());
            lines.extend(vm_tools());
            lines.extend([SETUP_DONE.into(), "touch /root/.works".into()]);
        }
    }
    lines
}

#[cfg(test)]
mod tests;

fn git_identity(cfg: &Dict, key: &str) -> Result<String> {
    let value = config::get(cfg, key)?;
    shell_quote_value(value).map_err(|_| {
        Error::msg(format!(
            "Config '{key}' must be a string, got {}.",
            value.kind()
        ))
    })
}

/// The onstart script; with a `deadline`, the expiry guard starts first.
pub fn startup_script(
    repo: &Repo,
    mode: &str,
    cfg: &Dict,
    deadline: Option<Timestamp>,
) -> Result<String> {
    let mode = Mode::try_from(mode)?;
    let (clone_url, name) = resolve_repo(repo.as_arg(), &py_str(config::get(cfg, "owner")?))?;
    let target = format!("/workspace/{name}");
    // The lines after the guard; the guard's encoding depends on the length.
    let mut lines = Vec::new();
    if mode == Mode::Container {
        lines.push("(".into());
    }
    lines.push(SETUP_START.into());
    lines.extend([
        "source /etc/environment 2>/dev/null || true".into(),
        "export GH_TOKEN".into(),
    ]);
    if mode == Mode::Container {
        lines.extend(
            [
                "apt update || true; apt install -y gh || echo 'WARNING: gh install failed; continuing without it.' >&2",
                "touch /root/.no_auto_tmux",
                "rm -rf /venv",
            ]
            .map(String::from),
        );
    } else {
        lines.extend(vm_tools());
    }
    lines.push("mkdir -p /workspace".into());
    for (key, field) in [("git_name", "name"), ("git_email", "email")] {
        let identity = git_identity(cfg, key)?;
        if cfg
            .get(key)
            .and_then(crate::pyjson::Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            lines.push(format!("git config --global user.{field} {identity}"));
        }
    }
    lines.push(
        concat!(
            r#"if [ -n "${GH_TOKEN:-}" ]; then gh auth setup-git || "#,
            r#"echo "WARNING: gh auth setup-git failed; private GitHub repos may not clone." >&2; "#,
            r#"else echo "WARNING: GH_TOKEN is not set in Vast account environment; "#,
            r#"private GitHub repos may not clone." >&2; fi"#,
        )
        .into(),
    );
    if *repo != Repo::NoRepo {
        lines.push(format!(
            "[ -d {} ] || git clone {} {}",
            shell_quote(&target),
            shell_quote(&clone_url),
            shell_quote(&target)
        ));
        lines.push(format!(
            "if [ -f {} ]; then uv sync --directory {}; fi",
            shell_quote(&format!("{target}/pyproject.toml")),
            shell_quote(&target)
        ));
    }
    lines.push(SETUP_DONE.into());
    if mode == Mode::Container {
        lines.push(r#"sed -i 's|^cd \${WORKSPACE}$|[ "$PWD" = "$HOME" ] \&\& cd "${WORKSPACE:-/workspace}"|' /root/.bashrc"#.into());
        lines.push("touch /root/.works".into());
        lines.push(")".into());
        lines.push("entrypoint.sh".into());
    } else {
        lines.push("touch /root/.works".into());
    }
    bounded_script(|code| {
        let mut script = preamble(deadline, code);
        script.extend(lines.iter().cloned());
        script
    })
}

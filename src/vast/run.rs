//! The Vast backend for `gpu run`.
use jiff::Timestamp;

use crate::cli::RunFlags;
use crate::ctx::Ctx;
use crate::error::{Error, ExitCode, Result};
use crate::process::Cmd;
use crate::provider::Provider;
use crate::pyjson::{Dict, Value};
use crate::run::timings::{epoch, Mark};
use crate::run::{RunBackend, RunPlan, DOWNLOAD_RESERVE, READINESS_TIMEOUT};
use crate::vast::offers::offer_price;
use crate::vast::startup::VM_TOOL_PATH;
use crate::vast::{self, Mode, Vast};

/// The default `--timeout` for a VM. It pulls a large image and boots a whole
/// OS: one live VM took 8 minutes to run and another did not answer within
/// 20, so it gets 30 (still capped by `--expire`, less the results reserve).
pub(crate) const VM_READINESS_TIMEOUT: f64 = 1800.0;

/// How long a VM that answers SSH may take to list its GPUs. A live host
/// that never did would otherwise hold the launch for the rest of the boot
/// wait; failing sooner lets the launch retry on another machine.
const GPU_WAIT: f64 = 300.0;

fn ssh(alias: &str, command: &str, timeout: f64) -> Cmd {
    crate::ssh::command(&["ssh", "-T"], true, alias, command)
        .timeout(Some(timeout.max(0.1)))
        .raw_output()
}

/// `gpu run` on a Vast offer: create, wait for SSH, arm the instance's
/// own expiry, then supervise over the managed SSH alias. A container and
/// a VM differ only in the create request, the boot wait and the job's PATH.
#[derive(Clone)]
pub(crate) struct VastBackend {
    alias: String,
    offer: Option<Dict>,
    mode: Mode,
    /// When `launch` first reached SSH and armed the expiry.
    marks: Vec<(Mark, f64)>,
}

impl VastBackend {
    /// The GPUs the rented offer has; at least one.
    fn gpus(&self) -> i64 {
        self.offer
            .as_ref()
            .and_then(|offer| offer.get("num_gpus"))
            .and_then(|n| crate::pyfmt::py_float(n).ok())
            .filter(|n| n.is_finite() && *n >= 1.0)
            .map_or(1, |n| n as i64)
    }

    /// A VM can answer SSH before its GPU is usable (the driver still
    /// loading, or a broken passthrough), and the job would then fail with
    /// "No devices were found". Wait, within what is left of the boot wait,
    /// until `nvidia-smi -L` lists every rented GPU; otherwise fail the launch
    /// with what it printed, so the instance is destroyed like one that never
    /// booted.
    fn wait_for_gpus(&self, ctx: &Ctx, id: &str, timeout: f64, hint: &str) -> Result<()> {
        let expected = self.gpus();
        let poll = ctx.polling(timeout, 5.0);
        let mut shown = String::new();
        let mut listed = 0;
        loop {
            poll.check_cancelled()?;
            let out = ctx.run(&self.remote("nvidia-smi -L", poll.remaining().clamp(1.0, 30.0)));
            let last = match out {
                // Still booting: a VM's own sshd may replace the key that
                // answered first. Record the new one and ask again.
                Ok(out) if out.stderr.contains(crate::vast::instance::HOST_KEY_CHANGED) => {
                    crate::vast::ssh_config::forget_host_key(&ctx.env, id)?;
                    ctx.eprintln(&format!(
                        "Instance {id}: SSH host key changed while it boots; recording the new key."
                    ))?;
                    "host key changed while booting".to_string()
                }
                Ok(out) => {
                    listed = out
                        .stdout
                        .lines()
                        .filter(|line| line.starts_with("GPU "))
                        .count() as i64;
                    if out.code == 0 && listed >= expected {
                        return Ok(());
                    }
                    let detail = crate::process::failure_detail(&out);
                    let line = detail.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
                    format!(
                        "exit status {}: {}",
                        out.code,
                        ctx.safe_diagnostic(line.trim())
                    )
                }
                Err(error) => ctx.safe_diagnostic(&error.describe("ssh")),
            };
            if poll.remaining() <= 0.0 {
                return Err(Error::status(
                    ExitCode::WaitTimeout,
                    format!(
                        "Instance {id} answers SSH but its GPU is not usable after {}s: nvidia-smi -L listed \
                         {listed} of {expected} GPU(s) (last: {last}). {hint}",
                        crate::pyfmt::general(timeout)
                    ),
                ));
            }
            if last != shown {
                ctx.progress(&format!("Instance {id}: waiting for its GPU ({last})"))?;
                shown = last.clone();
            }
            poll.pause();
        }
    }

    pub(crate) fn new(offer: Dict, mode: Mode) -> Self {
        Self {
            alias: String::new(),
            offer: Some(offer),
            mode,
            marks: Vec::new(),
        }
    }

    /// A backend for an instance a previous process launched in `mode`,
    /// answering on `alias`.
    pub(crate) fn resumed(alias: &str, mode: Mode) -> Self {
        Self {
            alias: alias.into(),
            offer: None,
            mode,
            marks: Vec::new(),
        }
    }

    /// A backend whose container already answers on `alias`.
    #[cfg(test)]
    pub(crate) fn connected(alias: &str) -> Self {
        Self::resumed(alias, Mode::Container)
    }
}

impl RunBackend for VastBackend {
    fn provider(&self) -> Provider {
        Provider::Vast
    }

    fn plan(
        &self,
        ctx: &Ctx,
        flags: &RunFlags,
        cfg: &Dict,
        deadline: Timestamp,
        label: String,
    ) -> Result<RunPlan> {
        // The alias names this key once the instance boots.
        crate::ssh_key::SshKey::from_config(cfg, &ctx.env)?.check()?;
        let offer = self
            .offer
            .clone()
            .ok_or_else(|| Error::msg("No Vast offer selected."))?;
        let rate = offer_price(&offer)?;
        if !rate.is_finite() || rate < 0.0 {
            return Err(Error::msg(
                "Offer has no finite nonnegative hourly price; no instance created.",
            ));
        }
        let request = vast::run_request(&offer, self.mode, flags.disk, cfg, deadline, label)
            .and_then(|request| vast::argv(&request).map(|_| Value::List(request)));
        Ok(RunPlan {
            gpu: offer.get("gpu_name").cloned().unwrap_or(Value::Null),
            rate,
            request,
        })
    }

    fn launch(
        &mut self,
        ctx: &Ctx,
        request: &Value,
        deadline: Timestamp,
        timeout: f64,
        created: &mut dyn FnMut(&str, Option<&str>) -> Result<()>,
    ) -> Result<String> {
        ctx.set_interrupt_notice(Some(format!(
            "Vast may have created an instance; boot expiry is {deadline}. Check: gpu ls"
        )));
        ctx.result("created", Value::Null);
        let request = request
            .as_list()
            .ok_or_else(|| Error::msg("Invalid Vast run request.").rejected())?;
        let reply = Vast::new(ctx).create(request).inspect_err(|_| {
            if let Some(notice) = ctx.interrupt_notice() {
                let _ = ctx.eprintln(&notice);
            }
        })?;
        vast::created_summary(reply.as_ref()).inspect_err(|_| {
            ctx.result("created", Value::Bool(false));
            ctx.set_interrupt_notice(None);
        })?;
        let id = reply
            .as_ref()
            .and_then(vast::created_id)
            .ok_or_else(|| {
                Error::status(
                    ExitCode::CleanupUnverified,
                    "Create response has no instance ID; cleanup cannot be verified. Check: gpu ls, then gpu down ID --yes",
                )
            })?;
        ctx.result("id", Value::str(&id));
        ctx.result("created", Value::Bool(true));
        ctx.set_interrupt_notice(Some(format!("Instance {id} may still be running; it self-destroys at {deadline}. Check: gpu ls, gpu down {id} --yes")));
        created(&id, None)?;
        ctx.check_cancelled()?;
        let remaining =
            (deadline.as_second() - DOWNLOAD_RESERVE - ctx.clock.now().as_second()) as f64;
        let wait_timeout = timeout.min(remaining.max(0.0));
        let cap = if remaining < timeout {
            let message = format!("SSH wait limited to {}s by --expire (requested --timeout {}s; 10m reserved for results). Use a longer \
                --expire to allow more boot time.", crate::pyfmt::general(wait_timeout), crate::pyfmt::general(timeout));
            ctx.eprintln(&message)?;
            message + " "
        } else {
            String::new()
        };
        let hint = format!(
            "{cap}Next: retry gpu run with a longer --expire/--timeout or another --offer."
        );
        let waiting = ctx.clock.monotonic();
        let (alias, _) = crate::vast::instance::wait_for_ssh_with_hint(
            ctx,
            &id,
            wait_timeout,
            &hint,
            crate::vast::instance::HostKeys::Booting,
        )?;
        self.marks
            .push((Mark::SshReachable, epoch(ctx.clock.now())));
        crate::vast::expiry::manage_expiry(ctx, &alias, &id, "arm", Some(deadline))?;
        self.marks.push((Mark::ExpiryArmed, epoch(ctx.clock.now())));
        self.alias = alias;
        ctx.result("expiry_armed", Value::Bool(true));
        if self.mode == Mode::Vm {
            let left = wait_timeout - (ctx.clock.monotonic() - waiting);
            self.wait_for_gpus(ctx, &id, left.clamp(0.0, GPU_WAIT), &hint)?;
        }
        Ok(id)
    }

    fn remote(&self, command: &str, timeout: f64) -> Cmd {
        ssh(&self.alias, command, timeout)
    }

    fn lost(&self, ctx: &Ctx, id: &str) -> bool {
        let live = vast::list_instances(ctx, Some(15.0)).ok();
        live.as_ref().is_some_and(|live| {
            vast::find_instance(live, id).is_none_or(|i| {
                matches!(
                    i.get("actual_status").and_then(Value::as_str),
                    Some("stopped" | "exited" | "destroyed")
                )
            })
        })
    }

    fn restore_expiry(&self, ctx: &Ctx, id: &str, deadline: Timestamp) -> Result<()> {
        crate::vast::expiry::manage_expiry(ctx, &self.alias, id, "arm", Some(deadline)).map(|_| ())
    }

    fn hook(&self, id: &str) -> String {
        format!("#!/bin/bash\nroot=\"${{HOME:-/root}}/.local/state/gpu-expire\"\nGPU_EXPIRE_SOURCE=$(cat \
            \"$root/runner.sh\")\nexport GPU_EXPIRE_SOURCE\nexec bash \"$root/runner.sh\" arm {id} \"$1\"\n")
    }

    /// A VM job's command finds the profiler and CUDA compiler its startup
    /// installs; the variable reaches the job through the supervisor.
    fn start_prelude(&self, _jobdir: &str, _outputs: &str) -> String {
        match self.mode {
            Mode::Container => String::new(),
            Mode::Vm => format!("export PATH=\"$PATH:{VM_TOOL_PATH}\"\n"),
        }
    }

    fn wait_for_startup(&self) -> bool {
        true
    }

    fn boot_request(&self, request: &Value, deadline: Timestamp, starter: &str) -> Result<Value> {
        let script = crate::vast::startup::run_script(deadline, self.mode, Some(starter))?;
        vast::with_onstart(request, script)
    }

    fn launch_marks(&self) -> Vec<(Mark, f64)> {
        self.marks.clone()
    }

    fn readiness_timeout(&self) -> f64 {
        match self.mode {
            Mode::Container => READINESS_TIMEOUT,
            Mode::Vm => VM_READINESS_TIMEOUT,
        }
    }

    fn destroy(&self, ctx: &Ctx, id: &str) -> Result<()> {
        crate::vast::instance::destroy_created(ctx, id)
    }
}

//! Vast instance commands: SSH readiness, `ssh`, `stop`, `down` and
//! `expire`, plus the polling shared by them.

use jiff::Timestamp;

use crate::ctx::Ctx;
use crate::error::{Error, ExitCode, Result};
use crate::instances::repo_name;
use crate::process::RunError;
use crate::prompt::confirm;
use crate::pyfmt::{general, py_str, truthy};
use crate::pyjson::{Dict, Value};
use crate::redact::redact_text;
use crate::vast::api;
use crate::vast::expiry::{expiry_summary, manage_expiry};
use crate::vast::ssh_config::{forget_host_key, has_host, remove_host, update_host, HostError};

/// What ssh prints when a host's key differs from the one recorded for it.
pub(crate) const HOST_KEY_CHANGED: &str = "Host key verification failed";
use crate::vast::{find_instance, list_instances};

/// Bounded provider read with typed retryability; a read that runs out is
/// retried by the caller.
fn poll_instances(ctx: &Ctx, timeout: f64) -> Result<Vec<Dict>> {
    list_instances(ctx, Some(timeout.min(45.0)))
}

/// Verify provider state, not just acceptance of a lifecycle request. Call it
/// for a stop only after Vast accepted the request: a stopped container is
/// listed as `exited`, and so is one that ended by itself.
pub fn wait_for_lifecycle(ctx: &Ctx, instance_id: &str, action: &str, timeout: f64) -> Result<()> {
    let poll = ctx.polling(timeout, 2.0);
    loop {
        let remaining = poll.remaining();
        if remaining <= 0.0 {
            let detail = if action == "destroy" {
                "still listed"
            } else {
                "stopped status not observed"
            };
            return Err(Error::msg(format!(
                "Instance {instance_id}: {action} not verified within {}s ({detail})",
                general(timeout)
            )));
        }
        let live = match poll_instances(ctx, remaining) {
            Ok(live) => live,
            Err(err) if err.retryable() => {
                poll.pause();
                continue;
            }
            Err(err) => return Err(err),
        };
        let instance = find_instance(&live, instance_id);
        if action == "destroy" && instance.is_none() {
            return Ok(());
        }
        if action == "stop"
            && instance.is_some_and(|i| {
                matches!(
                    i.get("actual_status").and_then(Value::as_str),
                    Some("stopped" | "exited")
                )
            })
        {
            return Ok(());
        }
        let remaining = poll.remaining();
        if remaining > 0.0 {
            poll.pause();
        }
    }
}

/// Fragments of Vast's `status_msg` that mean the instance will never run.
/// An image that cannot be pulled fails on every host; a container or VM the
/// host cannot create is that host's fault. A slow pull, a plain "loading" or
/// a rate limit Vast retries is not among them.
const IMAGE_ERRORS: [&str; 5] = [
    "manifest unknown",
    "pull access denied",
    "repository does not exist",
    "invalid reference format",
    "no such image",
];
const HOST_ERRORS: [&str; 3] = [
    "oci runtime create failed",
    "failed to create",
    "creation failed",
];

/// Whose fault a definite launch error is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    /// The image: every host would fail the same way.
    Image,
    /// This host: another machine may start the instance.
    Host,
}

/// How long a VM may stay created or loading after Vast reported its image
/// loaded. A live VM started 4 minutes after its image loaded; one host loaded
/// the image and never started the VM, which only the boot timeout ended.
const VM_START_LIMIT: f64 = 480.0;

/// How long a VM may stay created or loading, from the start of the wait
/// (its create), before Vast reports its image loaded. Live VM images
/// loaded in 4 to 9 minutes; one host was still verifying the download
/// after the whole 30-minute boot wait.
const VM_PULL_LIMIT: f64 = 900.0;

/// Fragments of Vast's `status_msg` saying the image is on the host.
const IMAGE_LOADED: [&str; 4] = [
    "successfully loaded",
    "success, running",
    "image is up to date",
    "downloaded newer image",
];

/// Vast's message for a definite launch error, redacted and bounded, or
/// `None` while the instance may still start.
pub(crate) fn launch_error(instance: &Dict) -> Option<(String, Fault)> {
    if instance.get("actual_status").and_then(Value::as_str) == Some("running") {
        return None;
    }
    let message = instance.get("status_msg").and_then(Value::as_str)?.trim();
    let lower = message.to_ascii_lowercase();
    let fault = if IMAGE_ERRORS.iter().any(|error| lower.contains(error))
        || (lower.contains("manifest for") && lower.contains("not found"))
    {
        Fault::Image
    } else if HOST_ERRORS.iter().any(|error| lower.contains(error)) {
        Fault::Host
    } else {
        return None;
    };
    Some((
        redact_text(&message.chars().take(500).collect::<String>()),
        fault,
    ))
}

/// What a changed SSH host key means for a readiness wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostKeys {
    /// The instance was just created and nothing has been uploaded or run:
    /// a VM can answer with one key early in boot and another once its own
    /// sshd starts, so a changed key replaces the recorded one.
    Booting,
    /// The instance passed readiness before (or is someone's existing
    /// instance): its recorded key is trusted, and a change is fatal.
    Pinned,
}

/// Poll Vast and SSH until ready; shared by all editor launchers and expiry.
/// The instance already exists, so its host key is pinned.
pub fn wait_for_ssh(ctx: &Ctx, instance_id: &str, timeout: f64) -> Result<(String, String)> {
    wait_for_ssh_with_hint(
        ctx,
        instance_id,
        timeout,
        &format!("Next: gpu wait {instance_id} --timeout 120"),
        HostKeys::Pinned,
    )
}

/// Callers that own a temporary instance must not suggest reconnecting after
/// their cleanup has destroyed it. Keep the readiness diagnostic shared.
pub(crate) fn wait_for_ssh_with_hint(
    ctx: &Ctx,
    instance_id: &str,
    timeout: f64,
    hint: &str,
    keys: HostKeys,
) -> Result<(String, String)> {
    let key = crate::ssh_key::SshKey::load(&ctx.env)?;
    let poll = ctx.polling(timeout, 3.0);
    let waiting_since = ctx.clock.monotonic();
    let mut seen = Seen::default();
    let timed_out = |seen: &Seen| {
        ctx.result("readiness", seen.value());
        Error::status(
            crate::error::ExitCode::WaitTimeout,
            format!(
                "Timed out waiting for instance {instance_id} to run and answer SSH after {}s ({}). {hint}",
                general(timeout),
                seen.describe()
            ),
        )
    };
    ctx.progress(&format!(
        "Waiting for instance {instance_id} and SSH (up to {}s)...",
        general(timeout)
    ))?;
    loop {
        poll.check_cancelled()?;
        let remaining = poll.remaining();
        if remaining <= 0.0 {
            return Err(timed_out(&seen));
        }
        let live = match poll_instances(ctx, remaining) {
            Ok(live) => live,
            Err(err) if err.is_throttled() => {
                // Slow down instead of adding to the load: 5s doubling to 40s.
                seen.rate_limited += 1;
                let backoff = (5.0 * 2f64.powi(seen.rate_limited.min(4) as i32 - 1)).min(60.0);
                poll.pause_for(backoff);
                continue;
            }
            Err(err) if err.retryable() => {
                seen.read_failures += 1;
                seen.read_error = Some(err.text().into());
                poll.pause();
                continue;
            }
            Err(err) => return Err(err),
        };
        let instance =
            find_instance(&live, instance_id).ok_or_else(|| Error::not_found(instance_id))?;
        if let Some((message, fault)) = launch_error(instance) {
            let error = Error::status(
                ExitCode::LaunchFailed,
                format!("Vast could not start instance {instance_id}: {message}"),
            );
            return Err(match fault {
                Fault::Host => error.host_failure(),
                Fault::Image => error,
            });
        }
        seen.status(ctx, instance_id, instance)?;
        let loaded = seen.loaded_vm(ctx, instance);
        if seen.pulling && ctx.clock.monotonic() - waiting_since >= VM_PULL_LIMIT {
            return Err(Error::status(
                ExitCode::LaunchFailed,
                format!(
                    "Vast did not finish loading the image for instance {instance_id} within {}s \
                     (last provider status: {}); its host is treated as failed.",
                    general(VM_PULL_LIMIT),
                    seen.provider()
                ),
            )
            .host_failure());
        }
        if let Some(since) = loaded {
            if ctx.clock.monotonic() - since >= VM_START_LIMIT {
                return Err(Error::status(
                    ExitCode::LaunchFailed,
                    format!(
                        "Vast loaded the image but did not start instance {instance_id} within {}s \
                         (last provider status: {}); its host is treated as failed.",
                        general(VM_START_LIMIT),
                        seen.provider()
                    ),
                )
                .host_failure());
            }
        }
        if let Some(Value::Str(state)) = instance.get("actual_status") {
            let stopping = matches!(
                instance.get("intended_status"),
                Some(Value::Str(intended)) if intended != "running"
            );
            if state == "destroyed" || (stopping && ["stopped", "exited"].contains(&state.as_str()))
            {
                return Err(Error::msg(format!(
                    "Instance {instance_id} is {state}; SSH cannot become ready"
                ))
                .next("gpu ls"));
            }
        }
        if instance.get("actual_status") == Some(&Value::str("running")) {
            let (endpoint, route) = crate::vast::ssh_config::describe_endpoint(instance);
            match update_host(&ctx.env, &key, instance) {
                // SSH endpoint not provisioned yet.
                Err(HostError::NotReady(_)) => {
                    seen.ssh_error = Some(format!("no usable {route} SSH endpoint listed yet"));
                }
                Err(HostError::Failed(err)) => return Err(err),
                Ok(alias) => {
                    let remaining = poll.remaining();
                    if remaining > 0.0 {
                        seen.ssh_attempts += 1;
                        seen.endpoint = Some((endpoint, route));
                        let probe = crate::ssh::command(&["ssh"], false, &alias, "true")
                            .timeout(Some(remaining.min(11.0)));
                        match ctx.run(&probe) {
                            Ok(output) if output.code == 0 => {
                                let repo = repo_name(instance);
                                let directory = match &repo {
                                    Some(repo) => format!("/workspace/{repo}"),
                                    None => "/workspace".into(),
                                };
                                if repo.is_none() {
                                    ctx.progress(
                                        "No repository recorded on instance; opening /workspace.",
                                    )?;
                                }
                                return Ok((alias, directory));
                            }
                            Ok(output)
                                if keys == HostKeys::Booting
                                    && output.stderr.contains(HOST_KEY_CHANGED) =>
                            {
                                let (endpoint, _) = seen.endpoint.clone().unwrap_or_default();
                                forget_host_key(&ctx.env, instance_id)?;
                                ctx.eprintln(&format!(
                                    "Instance {instance_id}: SSH host key changed while it boots \
                                     ({endpoint}); recording the new key."
                                ))?;
                                seen.ssh_error = Some(
                                    "host key changed while booting; recorded the new key".into(),
                                );
                            }
                            Ok(output) if output.stderr.contains(HOST_KEY_CHANGED) => {
                                // Not something a later probe fixes: the key
                                // recorded for this instance no longer matches.
                                seen.ssh_error = Some("Host key verification failed".into());
                                ctx.result("readiness", seen.value());
                                let (endpoint, route) = seen.endpoint.clone().unwrap_or_default();
                                return Err(Error::status(
                                    crate::error::ExitCode::WaitTimeout,
                                    format!(
                                        "SSH to instance {instance_id} at {endpoint} ({route}) failed: Host key \
                                         verification failed: its key differs from the one recorded for this \
                                         instance, so gpu stops probing. {hint}"
                                    ),
                                ));
                            }
                            Ok(output) => {
                                let detail = crate::process::failure_detail(&output);
                                let last = detail.lines().rev().find(|l| !l.trim().is_empty());
                                seen.ssh_error = Some(match last {
                                    Some(line) => format!(
                                        "exit status {}: {}",
                                        output.code,
                                        ctx.safe_diagnostic(line.trim())
                                    ),
                                    None => format!("exit status {}", output.code),
                                });
                            }
                            Err(RunError::TimedOut) => {
                                seen.ssh_error = Some("SSH probe timed out".into());
                            }
                            Err(other) => return Err(Error::msg(other.describe("ssh"))),
                        }
                    }
                }
            }
        }
        let remaining = poll.remaining();
        if remaining <= 0.0 {
            return Err(timed_out(&seen));
        }
        poll.pause();
    }
}

/// What a readiness wait last saw, so a timeout says why without a rerun.
#[derive(Default)]
struct Seen {
    actual_status: Option<String>,
    status_msg: Option<String>,
    /// The SSH endpoint last probed, and its route (`proxy` or `direct`).
    endpoint: Option<(String, &'static str)>,
    ssh_error: Option<String>,
    ssh_attempts: i64,
    read_failures: i64,
    read_error: Option<String>,
    /// Provider reads refused with HTTP 429, retried after a back-off.
    rate_limited: i64,
    /// When a VM was first seen created or loading with its image loaded.
    loaded_since: Option<f64>,
    /// A VM is created or loading and Vast has not reported its image loaded.
    pulling: bool,
}

impl Seen {
    /// Record the provider's status, and print it when it changes.
    fn status(&mut self, ctx: &Ctx, instance_id: &str, instance: &Dict) -> Result<()> {
        let text = |key: &str| match instance.get(key) {
            Some(Value::Str(value)) if !value.trim().is_empty() => Some(redact_text(
                &value.trim().chars().take(200).collect::<String>(),
            )),
            _ => None,
        };
        let (status, message) = (text("actual_status"), text("status_msg"));
        if (&status, &message) != (&self.actual_status, &self.status_msg) {
            self.actual_status = status;
            self.status_msg = message;
            ctx.progress(&format!("Instance {instance_id}: {}", self.provider()))?;
        }
        Ok(())
    }

    /// For a VM still created or loading after Vast reported its image
    /// loaded, when that was first seen; `None` otherwise.
    fn loaded_vm(&mut self, ctx: &Ctx, instance: &Dict) -> Option<f64> {
        let waiting = matches!(
            instance.get("actual_status").and_then(Value::as_str),
            Some("created" | "loading")
        );
        if !waiting || !crate::vast::ssh_config::is_vm(instance) {
            self.loaded_since = None;
            self.pulling = false;
            return None;
        }
        let message = instance
            .get("status_msg")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if self.loaded_since.is_none() && IMAGE_LOADED.iter().any(|m| message.contains(m)) {
            self.loaded_since = Some(ctx.clock.monotonic());
        }
        self.pulling = self.loaded_since.is_none();
        self.loaded_since
    }

    fn provider(&self) -> String {
        match (&self.actual_status, &self.status_msg) {
            (Some(status), Some(message)) => format!("{status} ({message})"),
            (Some(status), None) => status.clone(),
            (None, Some(message)) => format!("no status ({message})"),
            (None, None) => "no status".into(),
        }
    }

    fn describe(&self) -> String {
        let mut parts = vec![
            if self.actual_status.is_some() || self.status_msg.is_some() {
                format!("last provider status: {}", self.provider())
            } else {
                "no provider status seen".into()
            },
        ];
        match (&self.endpoint, &self.ssh_error) {
            (Some((endpoint, route)), Some(error)) => parts.push(format!(
                "SSH to {endpoint} ({route}) failed: {error}, {} attempt(s)",
                self.ssh_attempts
            )),
            (None, Some(error)) => parts.push(error.clone()),
            _ => {}
        }
        if self.rate_limited > 0 {
            parts.push(format!(
                "{} provider reads were rate-limited (HTTP 429) and retried more slowly",
                self.rate_limited
            ));
        }
        if self.read_failures > 0 {
            parts.push(format!(
                "{} provider reads failed, last: {}",
                self.read_failures,
                self.read_error.as_deref().unwrap_or("unknown")
            ));
        }
        parts.join("; ")
    }

    fn value(&self) -> Value {
        let text = |value: &Option<String>| value.as_deref().map_or(Value::Null, Value::str);
        let mut d = Dict::new();
        d.insert("actual_status", text(&self.actual_status));
        d.insert("status_msg", text(&self.status_msg));
        let (endpoint, route) = match &self.endpoint {
            Some((endpoint, route)) => (Value::str(endpoint), Value::str(*route)),
            None => (Value::Null, Value::Null),
        };
        d.insert("ssh_endpoint", endpoint);
        d.insert("ssh_route", route);
        d.insert("ssh_error", text(&self.ssh_error));
        d.insert("ssh_attempts", Value::Int(self.ssh_attempts));
        d.insert("provider_read_failures", Value::Int(self.read_failures));
        d.insert("provider_read_error", text(&self.read_error));
        d.insert("provider_rate_limited", Value::Int(self.rate_limited));
        Value::Dict(d)
    }
}

pub(crate) fn expire_instance(
    ctx: &Ctx,
    instance_id: &str,
    action: &str,
    deadline: Option<Timestamp>,
    keys: HostKeys,
) -> Result<String> {
    let (alias, _) = wait_for_ssh_with_hint(
        ctx,
        instance_id,
        ctx.ssh_timeout(),
        &format!("Next: gpu wait {instance_id} --timeout 120"),
        keys,
    )?;
    let result = manage_expiry(ctx, &alias, instance_id, action, deadline)?;
    let deadlines = match result.get("deadline") {
        Some(Value::Int(seconds)) => Timestamp::from_second(*seconds)
            .ok()
            .map(|at| vec![Value::str(at.to_string())])
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    crate::expiry::report(
        ctx,
        result.get("status").cloned().unwrap_or(Value::Null),
        deadlines,
    );
    ctx.println(&expiry_summary(ctx, instance_id, &result)?)?;
    if result.get("status") == Some(&Value::str("inactive")) {
        let rearm = format!("gpu expire {instance_id} 2h");
        return Err(
            Error::msg(format!("Timer is NOT running; re-arm with {rearm}.")).recovers_with(rearm),
        );
    }
    Ok(alias)
}

/// The `ssh://root@HOST:PORT` the vastai CLI's `ssh-url` printed: the
/// public address and the port Vast maps to 22 when there is one, else
/// Vast's SSH proxy (one port higher for a Jupyter instance).
fn ssh_url(instance: &Dict) -> Option<String> {
    let text = |value: Option<&Value>| value.map(py_str).filter(|text| !text.is_empty());
    let direct = instance
        .get("ports")
        .and_then(|ports| ports.get("22/tcp"))
        .filter(|mapping| !matches!(mapping, Value::Null));
    let (host, port) = match direct {
        Some(mapping) => (
            text(instance.get("public_ipaddr"))?,
            text(mapping.as_list()?.first()?.get("HostPort"))?
                .parse::<i64>()
                .ok()?,
        ),
        None => {
            let port = text(instance.get("ssh_port"))?.parse::<i64>().ok()?;
            let jupyter =
                text(instance.get("image_runtype")).is_some_and(|r| r.contains("jupyter"));
            (text(instance.get("ssh_host"))?, port + i64::from(jupyter))
        }
    };
    (port > 0).then(|| format!("ssh://root@{host}:{port}"))
}

pub fn ssh(ctx: &Ctx, instance_id: &str, exec: bool) -> Result<()> {
    let live = list_instances(ctx, None)?;
    let instance =
        find_instance(&live, instance_id).ok_or_else(|| Error::not_found(instance_id))?;
    let url = ssh_url(instance).ok_or_else(|| {
        Error::msg(format!("Instance {instance_id} has no SSH port yet"))
            .next(format!("gpu wait {instance_id}"))
    })?;
    if exec {
        let words = shlex::split(&url).ok_or_else(|| Error::msg("No closing quotation"))?;
        let mut argv = vec!["ssh".to_string()];
        argv.extend(crate::ssh::connect_options());
        // The instance's own host keys, as its managed alias uses: a reused
        // host address must not meet a key from an earlier rental.
        let known = crate::vast::ssh_config::known_hosts(&ctx.env, instance_id);
        if let Some(directory) = known.parent() {
            let _ = std::os::unix::fs::DirBuilderExt::mode(
                std::fs::DirBuilder::new().recursive(true),
                0o700,
            )
            .create(directory);
        }
        argv.extend([
            "-o".into(),
            "StrictHostKeyChecking=accept-new".into(),
            "-o".into(),
            format!("UserKnownHostsFile={}", known.display()),
        ]);
        argv.extend(words);
        return Err(Error::msg(ctx.exec(&argv)));
    }
    ctx.result("ssh_command", Value::str(redact_text(&url)));
    ctx.println(&redact_text(&url))
}

/// Ask Vast to `destroy` or `stop` an instance; completion is not verified.
fn request(ctx: &Ctx, instance_id: &str, action: &str, timeout: f64) -> Result<()> {
    if action == "destroy" {
        api::destroy(ctx, instance_id, timeout)
    } else {
        api::stop(ctx, instance_id, timeout)
    }
}

const DESTROY_ATTEMPTS: usize = 3;
const DESTROY_VERIFY_SECONDS: f64 = 60.0;

/// Only ever called with the ID this invocation just created. A successful
/// mutation is not enough: verify disappearance. Always remove the local alias.
pub(crate) fn destroy_created(ctx: &Ctx, id: &str) -> Result<()> {
    let cleanup = || -> Result<()> {
        // This invocation owns the freshly created ID. A lagging or broken
        // inventory must never suppress the paid-resource cleanup request.
        let mut verified = Ok(());
        for _ in 0..DESTROY_ATTEMPTS {
            let sent = request(ctx, id, "destroy", 30.0);
            if let Err(error) = sent {
                // A failed/timeout reply does not prove the mutation was rejected.
                // A definite absence after the request still verifies completion.
                let _ = ctx.eprintln(&format!(
                    "Destroy request completion uncertain: {}",
                    ctx.safe_diagnostic(error.text())
                ));
            }
            verified = wait_for_lifecycle(
                ctx,
                id,
                "destroy",
                DESTROY_VERIFY_SECONDS / DESTROY_ATTEMPTS as f64,
            );
            if verified.is_ok() {
                break;
            }
        }
        verified
    };
    let outcome = cleanup();
    let _ = remove_host(&ctx.env, id);
    outcome.map_err(|_| {
        Error::status(
            ExitCode::CleanupUnverified,
            format!("Instance {id}: destruction unverified; billing may continue"),
        )
        .next(format!("gpu down {id} --yes"))
    })
}

/// `stop` keeps the instance; `down` destroys it after a typed confirmation.
pub fn lifecycle(ctx: &Ctx, instance_id: &str, destroy: bool, yes: bool) -> Result<()> {
    // Prove the requested ID belongs to this account before authorizing a
    // mutation. Disappearance only verifies a destroy after this preflight.
    let live = list_instances(ctx, Some(60.0))?;
    let Some(instance) = find_instance(&live, instance_id) else {
        if destroy && has_host(&ctx.env, instance_id)? {
            remove_host(&ctx.env, instance_id)?;
            ctx.result("state", Value::str("already_absent"));
            return ctx.println(&format!("Instance {instance_id} is already absent."));
        }
        return Err(Error::not_found(instance_id));
    };
    let gpu = instance
        .get("gpu_name")
        .filter(|name| truthy(name))
        .map(py_str)
        .unwrap_or_else(|| "unknown GPU".into());
    if destroy && !yes && !confirm(ctx, Some(&format!("Destroy instance {instance_id}?")))? {
        return ctx.println("Cancelled.");
    }
    let action = if destroy { "destroy" } else { "stop" };
    let billed = destroy
        .then(|| crate::vast::billing::estimate(instance, ctx.clock.now()))
        .flatten();
    if let Err(err) = request(ctx, instance_id, action, 60.0) {
        let message = format!(
            "Instance {instance_id}: {action} failed; completion not verified: {}",
            err.text()
        );
        return Err(err.with_text(message));
    }
    ctx.progress(&format!(
        "Waiting for instance {instance_id} to {action}..."
    ))?;
    wait_for_lifecycle(ctx, instance_id, action, 60.0)?;
    if destroy {
        remove_host(&ctx.env, instance_id)?;
        ctx.result("state", Value::str("destroyed"));
        let Some(billed) = billed else {
            return ctx.println(&format!(
                "Instance {instance_id} ({gpu}) destroyed; billing stopped."
            ));
        };
        crate::vast::billing::record(ctx, &billed);
        crate::spend::settle_best_effort(
            ctx,
            &crate::spend::key("vast", instance_id),
            billed.amount,
        );
        ctx.println(&format!(
            "Instance {instance_id} ({gpu}) destroyed{}.",
            crate::vast::billing::describe(&billed)
        ))
    } else {
        ctx.result("state", Value::str("stopped"));
        ctx.println(&format!(
            "Instance {instance_id} ({gpu}) stopped; storage charges may continue."
        ))
    }
}

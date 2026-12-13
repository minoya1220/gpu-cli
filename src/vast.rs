//! The authenticated `vastai` CLI: offer search, instance listing, and the
//! exact `create instance` request.
pub(crate) mod billing;
pub mod expiry;
pub(crate) mod instance;
pub(crate) mod offer_list;
pub mod offers;
pub(crate) mod run;
pub(crate) mod ssh_config;
pub mod startup;

use jiff::Timestamp;

use crate::config::{self, CONTAINER_ENV};
use crate::ctx::Ctx;
use crate::error::{Error, Result};
use crate::process::{Cmd, Output, RunError};
use crate::pyfmt::{float_repr, py_str, truthy};
use crate::pyjson::{self, Dict, Value};
use crate::redact::redact_text;
use crate::repos::{resolve_repo, Repo};
use crate::vast::offers::{offer_number, price_field};
use crate::vast::startup::startup_script;

/// Deadline for a Vast CLI call that names none.
const CLI_TIMEOUT: f64 = 60.0;
/// Vast subcommands that change nothing, so their failures are retryable.
const READS: [&str; 3] = ["show", "search", "ssh-url"];

/// Run `vastai ...` (`argv` starts with `vastai`), translating Vast's known
/// failure signatures before the generic command report.
pub(crate) fn run_output<S: AsRef<str>>(
    ctx: &Ctx,
    argv: &[S],
    timeout: Option<f64>,
) -> Result<Output> {
    let cmd = Cmd::new(argv).timeout(Some(timeout.unwrap_or(CLI_TIMEOUT)));
    match ctx.run(&cmd) {
        Err(RunError::NotFound) => Err(Error::status(
            crate::error::ExitCode::NotSetup,
            "Install the Vast CLI, then check authentication",
        )
        .next("gpu setup --provider vast")),
        Ok(output) if output.code != 0 => {
            let detail = crate::process::failure_detail(&output);
            if let Some(error) = crate::provider_errors::vast(&detail) {
                return Err(error);
            }
            let message = if detail.is_empty() {
                "Command failed: vastai".to_string()
            } else {
                detail
            };
            let read = argv
                .get(1)
                .is_some_and(|command| READS.contains(&command.as_ref()));
            Err(if read {
                Error::unavailable(message)
            } else {
                Error::msg(message)
            })
        }
        result => crate::process::checked("vastai", result),
    }
}

/// `run_output`, keeping only the trimmed stdout.
pub(crate) fn run<S: AsRef<str>>(ctx: &Ctx, argv: &[S], timeout: Option<f64>) -> Result<String> {
    run_output(ctx, argv, timeout).map(|output| output.stdout.trim().to_string())
}

/// What a Vast instance runs as. A VM boots slower than a container but
/// exposes the whole GPU, including the performance counters profilers
/// such as Nsight Compute read, which rented containers usually block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Container,
    Vm,
}

impl Mode {
    /// The `--mode` word, also the prefix of its `{mode}_image` config key.
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Container => "container",
            Mode::Vm => "vm",
        }
    }

    /// A `--mode` parser that yields the typed mode.
    pub(crate) fn parser() -> impl clap::builder::TypedValueParser<Value = Mode> {
        use clap::builder::TypedValueParser;
        clap::builder::PossibleValuesParser::new(["container", "vm"])
            .map(|word| Mode::try_from(word.as_str()).expect("clap accepted a mode"))
    }

    /// The config key naming the image this mode boots.
    pub fn image_key(self) -> &'static str {
        match self {
            Mode::Container => "container_image",
            Mode::Vm => "vm_image",
        }
    }
}

impl TryFrom<&str> for Mode {
    type Error = Error;
    fn try_from(mode: &str) -> Result<Self> {
        match mode {
            "container" => Ok(Self::Container),
            "vm" => Ok(Self::Vm),
            _ => Err(Error::msg(format!("Unsupported mode: {mode}"))),
        }
    }
}

/// The choices a create request depends on.
pub struct RequestArgs<'a> {
    pub repo: &'a Repo,
    pub mode: &'a str,
    pub interruptible: bool,
    pub disk: Option<i64>,
    /// `--expire`: the onstart script starts the boot-time expiry guard.
    pub deadline: Option<Timestamp>,
}

#[derive(Clone)]
pub struct Vast {
    pub ctx: Ctx,
}

impl Vast {
    pub fn new(ctx: &Ctx) -> Vast {
        Vast { ctx: ctx.clone() }
    }

    pub fn json(&self, args: &[&str]) -> Result<Value> {
        let mut argv = vec!["vastai"];
        argv.extend_from_slice(args);
        argv.push("--raw");
        parse_reply(&run(&self.ctx, &argv, None)?)
    }

    /// Offers matching `query`, priced with `storage` GB of disk. Vast
    /// prices an offer's `dph_total` at the storage the search names (5 GB
    /// when none is given) and filters and orders by that price, so the
    /// search must name the disk the launch will rent: a 130 GB VM costs
    /// a third more per hour than its 5 GB price on a typical host.
    pub fn offers(&self, query: &str, bid: bool, storage: &str) -> Result<Value> {
        let order = if bid { "min_bid" } else { "dph" };
        let mut args = vec![
            "search",
            "offers",
            query,
            "--no-default",
            "--limit",
            "1000",
            "--order",
            order,
            "--storage",
            storage,
        ];
        if bid {
            args.push("--interruptible");
        }
        self.json(&args)
    }

    pub fn request(&self, offer: &Dict, args: &RequestArgs, cfg: &Dict) -> Result<Vec<Value>> {
        request(offer, args, cfg)
    }

    /// Send a create request; the reply, or `None` when it is unreadable.
    /// vastai 1.8.2 reports a refused request (HTTP 410 under
    /// `--cancel-unavail`, low credit, bad arguments) by printing
    /// `{"error": true, "status_code": N, "msg": ...}` to stderr and exiting
    /// 0 with no stdout; that becomes a `{"success": false, "msg": ...}` reply.
    pub fn create(&self, request: &[Value]) -> Result<Option<Dict>> {
        let output = run_output(&self.ctx, &argv(request)?, Some(120.0)).map_err(|error| {
            if matches!(error, Error::Timeout(_)) {
                Error::timeout("Vast create timed out; completion unverified. An instance may be billing. Check: gpu ls before retrying.")
            } else { error }
        })?;
        let stdout = output.stdout.trim();
        if !stdout.is_empty() {
            return Ok(match pyjson::loads(stdout) {
                Ok(Value::Dict(reply)) => Some(reply),
                _ => None,
            });
        }
        Ok(output.stderr.lines().rev().find_map(|line| {
            let Ok(Value::Dict(error)) = pyjson::loads(line) else {
                return None;
            };
            (error.get("error") == Some(&Value::Bool(true))).then(|| {
                let msg = error.get("msg").map(py_str).unwrap_or_default();
                Dict::from_iter([
                    ("success".into(), Value::Bool(false)),
                    ("msg".into(), Value::Str(redact_text(&msg))),
                ])
            })
        }))
    }
}

pub fn request(offer: &Dict, args: &RequestArgs, cfg: &Dict) -> Result<Vec<Value>> {
    let mode = args.mode;
    let script = startup_script(args.repo, mode, cfg, args.deadline)?;
    let label = resolve_repo(args.repo.as_arg(), &py_str(config::get(cfg, "owner")?))?.1;
    let label = crate::owner::tag(&label, cfg);
    request_script(offer, args, cfg, script, label)
}

/// Job startup shares the exact create flags of a `gpu up` in the same
/// mode, but never clones a repository.
pub fn run_request(
    offer: &Dict,
    mode: Mode,
    disk: Option<i64>,
    cfg: &Dict,
    deadline: Timestamp,
    label: String,
) -> Result<Vec<Value>> {
    let args = RequestArgs {
        repo: &Repo::NoRepo,
        mode: mode.as_str(),
        interruptible: false,
        disk,
        deadline: Some(deadline),
    };
    request_script(
        offer,
        &args,
        cfg,
        crate::vast::startup::run_script(deadline, mode, None)?,
        label,
    )
}

fn request_script(
    offer: &Dict,
    args: &RequestArgs,
    cfg: &Dict,
    script: String,
    label: String,
) -> Result<Vec<Value>> {
    let mode = args.mode;
    let none = Value::Null;
    let (key, price) = if args.interruptible {
        ("min_bid", offer.get("min_bid").unwrap_or(&none))
    } else {
        price_field(offer).unwrap_or(("dph_total", &Value::Int(0)))
    };
    let hourly = offer_number(key, price)?;
    let disk = match args.disk {
        Some(disk) if disk != 0 => disk.to_string(),
        _ => py_str(config::get(
            cfg,
            if mode == "vm" { "vm_disk" } else { "disk" },
        )?),
    };
    let mut command: Vec<Value> = vec![
        Value::str("vastai"),
        Value::str("create"),
        Value::str("instance"),
        Value::Str(py_str(offer.get("id").ok_or_else(|| Error::key("id"))?)),
        Value::str("--image"),
        config::get(cfg, &format!("{mode}_image"))?.clone(),
        Value::str("--disk"),
        Value::Str(disk),
        Value::str("--onstart-cmd"),
        Value::Str(script),
        Value::str("--ssh"),
        Value::str("--direct"),
        // Fail when the host cannot start it now, instead of creating a
        // stopped instance that can still bill storage.
        Value::str("--cancel-unavail"),
        Value::str("--label"),
        Value::Str(label),
    ];
    if mode == "container" {
        command.extend([Value::str("--env"), Value::str(CONTAINER_ENV)]);
    }
    if args.interruptible {
        command.extend([Value::str("--bid_price"), Value::Str(float_repr(hourly))]);
    }
    command.push(Value::str("--raw"));
    Ok(command)
}

/// `request` with its onstart script replaced by `script`.
pub(crate) fn with_onstart(request: &Value, script: String) -> Result<Value> {
    let Value::List(items) = request else {
        return Err(Error::msg("Internal error: a Vast request is a list."));
    };
    let at = items
        .iter()
        .position(|item| item.as_str() == Some("--onstart-cmd"))
        .filter(|at| at + 1 < items.len())
        .ok_or_else(|| Error::msg("Internal error: the Vast request has no onstart script."))?;
    let mut items = items.clone();
    items[at + 1] = Value::Str(script);
    Ok(Value::List(items))
}

/// The request as process arguments; a non-string item fails with the
/// `TypeError` text `subprocess.run` raises before starting anything.
pub fn argv(request: &[Value]) -> Result<Vec<String>> {
    request
        .iter()
        .map(|item| match item {
            Value::Str(s) => Ok(s.clone()),
            other => Err(Error::msg(format!(
                "Request argument must be text, got {}. Check image and repository config.",
                other.kind()
            ))),
        })
        .collect()
}

pub(crate) fn created_id(response: &Dict) -> Option<String> {
    response
        .get("new_contract")
        .map(py_str)
        .filter(|id| crate::pyfmt::is_digits(id) && id.bytes().any(|b| b != b'0'))
}

/// Summarize a `vastai create instance --raw` reply (`None`: unreadable)
/// without echoing its secrets (`instance_api_key`).
pub fn created_summary(reply: Option<&Dict>) -> Result<String> {
    let Some(response) = reply else {
        return Ok("Vast accepted the create request but its response was unreadable; run `gpu ls` to find the instance."
            .into());
    };
    if !response.get("success").is_some_and(truthy) {
        let reason = ["msg", "error"]
            .iter()
            .filter_map(|k| response.get(k))
            .find(|v| truthy(v))
            .map(py_str)
            .unwrap_or_else(|| "unknown error".into());
        if let Some(error) = crate::provider_errors::vast(&reason) {
            return Err(error.rejected());
        }
        return Err(Error::msg(format!(
            "Vast did not create the instance: {}",
            redact_text(&reason)
        ))
        .rejected());
    }
    match created_id(response) {
        None => Ok("Created instance. Next: `gpu ls` to find it.".into()),
        Some(instance) => Ok(format!(
            "Created instance {instance}.\nConnect: gpu ssh {instance} --exec"
        )),
    }
}

/// `vastai show instances --raw` as instance dicts.
pub fn list_instances(ctx: &Ctx, timeout: Option<f64>) -> Result<Vec<Dict>> {
    let value = parse_reply(&run(
        ctx,
        &["vastai", "show", "instances", "--raw"],
        timeout,
    )?)?;
    let unreadable =
        || Error::unavailable("Vast returned an unreadable instance list. Retry: gpu ls");
    if !matches!(value, Value::List(_)) {
        return Err(unreadable());
    }
    let instances = crate::vast::offers::offer_dicts(value).map_err(|_| unreadable())?;
    if instances.iter().any(|item| {
        item.get("id")
            .is_none_or(|id| !crate::pyfmt::is_digits(&py_str(id)))
    }) {
        return Err(unreadable());
    }
    Ok(instances)
}

/// Decode provider data without exposing raw output or decoder diagnostics.
pub(crate) fn parse_reply(output: &str) -> Result<Value> {
    let value = pyjson::loads(output).map_err(|_| {
        crate::provider_errors::vast(output).unwrap_or_else(|| {
            Error::unavailable("Vast returned no readable data; the provider may be temporarily unavailable. Retry: gpu ls")
        })
    })?;
    if let Some(dict) = value.as_dict() {
        if dict.get("success") == Some(&Value::Bool(false)) || dict.get("error").is_some() {
            for key in ["error", "msg"] {
                if let Some(detail) = dict.get(key) {
                    if let Some(error) = crate::provider_errors::vast(&py_str(detail)) {
                        return Err(error);
                    }
                }
            }
            return Err(Error::unavailable(
                "Vast returned an unsuccessful reply. Retry: gpu ls",
            ));
        }
    }
    Ok(value)
}

/// The listed instance whose `str(id)` equals `instance_id`.
pub fn find_instance<'a>(instances: &'a [Dict], instance_id: &str) -> Option<&'a Dict> {
    instances
        .iter()
        .find(|item| py_str(item.get("id").unwrap_or(&Value::Null)) == instance_id)
}

#[cfg(test)]
mod tests;

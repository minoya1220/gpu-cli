//! Attached jobs: detached remote execution, resumable logs, download, verified cleanup.
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::Timestamp;

use crate::cli::RunFlags;
use crate::ctx::Ctx;
use crate::error::{Error, ExitCode, Result};
use crate::launch::UpArgs;
use crate::picker::Job;
use crate::process::{Cmd, Input, Output};
use crate::provider::Provider;
use crate::pyfmt::{shell_join, shell_quote};
use crate::pyjson::{self, Dict, Value};
use crate::run_files;
use crate::vast::offers::OfferSearch;
use crate::vast::{Mode, Vast};

pub(crate) mod boot;
pub(crate) mod retry;
pub(crate) mod stage;
#[cfg(test)]
mod tests;
pub(crate) mod timings;

use boot::{BootJob, KitContents, KitDrop, LaunchPath, SshReason};
use retry::Attempt;
pub(crate) use stage::Stage;
use timings::{epoch, Mark, Timings};

pub const REMOTE_SOURCE: &str = include_str!("../remote/run_remote.sh");
pub(crate) const DOWNLOAD_RESERVE: i64 = 600;
pub(crate) const CHUNK: u64 = 131072;
/// Default `--timeout`: how long launch waits for SSH readiness.
pub(crate) const READINESS_TIMEOUT: f64 = 600.0;
/// How long past the readiness timeout a boot-path kit stays downloadable.
const KIT_GRACE: i64 = 300;
/// Seconds between the boot path's checks for the job on the instance.
const BOOT_POLL: f64 = 5.0;
/// Where results land, under the directory `gpu run` was started in.
const RESULTS_DIR: &str = "gpu-runs";

/// The run's current phase, reported as the `phase` result field.
pub(crate) struct Phase<'a> {
    ctx: &'a Ctx,
    current: std::cell::RefCell<String>,
}

impl<'a> Phase<'a> {
    pub(crate) fn start(ctx: &'a Ctx, phase: &str) -> Phase<'a> {
        let started = Phase {
            ctx,
            current: std::cell::RefCell::new(String::new()),
        };
        started.set(phase);
        started
    }
    pub(crate) fn set(&self, phase: &str) {
        *self.current.borrow_mut() = phase.into();
        self.ctx.result("phase", Value::str(phase));
    }
    fn get(&self) -> String {
        self.current.borrow().clone()
    }
}

pub(crate) fn step_result(
    ctx: &Ctx,
    result: std::result::Result<Output, crate::process::RunError>,
    message: &str,
) -> Result<Output> {
    match result {
        Ok(out) if out.code == 0 => Ok(out),
        Ok(out) => {
            // Mask exact forwarded values before taking a bounded stderr tail.
            let detail = ctx.safe_diagnostic(&out.stderr);
            let tail: String = detail
                .chars()
                .rev()
                .take(2048)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            Err(Error::msg(format!(
                "{message} Exit status {}. {}",
                out.code,
                tail.trim()
            )))
        }
        Err(error) => Err(Error::msg(format!(
            "{message} {}",
            ctx.safe_diagnostic(&error.describe("ssh"))
        ))),
    }
}

pub(crate) fn checked(
    ctx: &Ctx,
    backend: &dyn RunBackend,
    cmd: &Cmd,
    message: &str,
) -> Result<Output> {
    backend.remote_result(ctx, ctx.run(cmd), message)
}

fn checked_transfer(
    ctx: &Ctx,
    backend: &dyn RunBackend,
    cmd: &Cmd,
    threshold: usize,
    message: &str,
) -> Result<Output> {
    backend.remote_result(ctx, ctx.transfer(cmd, threshold), message)
}

/// The shared runner owns uploads, supervision, logs and downloads. A backend
/// owns provider planning, paid-resource lifecycle and remote command transport.
#[derive(Debug)]
pub(crate) struct RunPlan {
    pub(crate) gpu: Value,
    pub(crate) rate: f64,
    // Report request errors after publishing pricing, preserving partial JSON.
    pub(crate) request: Result<Value>,
}

/// `gpu run` rents Vast or Modal GPUs, never TPUs.
const NO_TPU: &str = "gpu run uses Vast or Modal GPUs; TPUs are not supported.";

pub(crate) trait RunBackend {
    fn provider(&self) -> Provider;
    fn plan(
        &self,
        ctx: &Ctx,
        flags: &RunFlags,
        cfg: &Dict,
        deadline: Timestamp,
        label: String,
    ) -> Result<RunPlan>;
    /// Call `created` as soon as the ID is known, before any fallible readiness
    /// work, so the shared runner can always clean up a partially launched host.
    fn launch(
        &mut self,
        ctx: &Ctx,
        request: &Value,
        deadline: Timestamp,
        timeout: f64,
        // The created instance ID, and the provider's own run ID if it names runs.
        created: &mut dyn FnMut(&str, Option<&str>) -> Result<()>,
    ) -> Result<String>;
    fn remote(&self, command: &str, timeout: f64) -> Cmd;
    fn remote_result(
        &self,
        ctx: &Ctx,
        result: std::result::Result<Output, crate::process::RunError>,
        message: &str,
    ) -> Result<Output> {
        step_result(ctx, result, message)
    }
    fn lost(&self, ctx: &Ctx, id: &str) -> bool;
    fn restore_expiry(&self, ctx: &Ctx, id: &str, deadline: Timestamp) -> Result<()>;
    fn hook(&self, id: &str) -> String;
    /// Wrap the source archive extraction, which reads the archive on stdin.
    fn upload(&self, extract: String) -> String {
        extract
    }
    fn start_prelude(&self, _jobdir: &str, _outputs: &str) -> String {
        String::new()
    }
    fn outputs_hook(&self) -> &str {
        ""
    }
    /// The tar operand that archives the live outputs directory.
    fn archive_operand(&self, outputs: &str) -> String {
        outputs.into()
    }
    /// Persistent providers can fetch committed outputs after the host is lost.
    fn output_archive(&self, _outputs: &str, _timeout: f64) -> Option<Cmd> {
        None
    }
    fn wait_for_startup(&self) -> bool;
    /// `request` with the boot path's `starter` line in its onstart script,
    /// right after the expiry guard. Only Vast's boot script starts jobs.
    fn boot_request(
        &self,
        _request: &Value,
        _deadline: Timestamp,
        _starter: &str,
    ) -> Result<Value> {
        Err(Error::msg(
            "Internal error: this provider's boot script cannot start jobs.",
        ))
    }
    /// When `launch` reached SSH and armed the expiry, for the timings.
    fn launch_marks(&self) -> Vec<(Mark, f64)> {
        Vec::new()
    }
    /// The default `--timeout`: how long a new instance may take to answer.
    fn readiness_timeout(&self) -> f64 {
        READINESS_TIMEOUT
    }
    fn destroy(&self, ctx: &Ctx, id: &str) -> Result<()>;
}

pub(crate) fn control(root: &str, token: &str, action: &str) -> String {
    format!(
        "bash {} {action} {} {}",
        shell_quote(&format!("{root}/runner.sh")),
        shell_quote(root),
        shell_quote(token)
    )
}

fn setup(flags: &RunFlags, cwd: &Path) -> String {
    if flags.no_setup {
        return String::new();
    }
    if let Some(cmd) = &flags.setup {
        return cmd.clone();
    }
    if cwd.join("uv.lock").is_file() {
        "uv sync --frozen".into()
    } else if cwd.join("pyproject.toml").is_file() {
        "uv sync".into()
    } else if cwd.join("requirements.txt").is_file() {
        "uv venv --system-site-packages .venv && uv pip install -r requirements.txt".into()
    } else {
        String::new()
    }
}

fn duration(text: &str, now: Timestamp) -> Result<i64> {
    crate::expiry::parse_deadline_duration(text, now)
        .map(|at| at.as_second() - now.as_second())
        .map_err(Error::usage)
}

fn run_duration(text: &str, now: Timestamp) -> Result<i64> {
    let seconds = duration(text, now)?;
    if seconds <= DOWNLOAD_RESERVE {
        return Err(Error::usage(
            "gpu run needs --expire longer than 10m to reserve time for downloading results.",
        ));
    }
    Ok(seconds)
}

fn expiry_screen(now: Timestamp) -> crate::picker::Screen<String, String> {
    crate::picker::Screen::new(
        "Run expiry (e.g. 30m, 2h; longer than 10m)",
        Vec::new,
        crate::picker::Next::Done,
    )
    .text_input(Some(Box::new(move |text| {
        run_duration(text.trim(), now)
            .map(|_| ())
            .map_err(|e| e.text().to_string())
    })))
    .input_label("Expiry")
    .submit_on_right(false)
    .back_clears_input(false)
}

/// A run is a launch without a repository, in a container unless `--mode vm`.
impl From<&RunFlags> for UpArgs {
    fn from(flags: &RunFlags) -> UpArgs {
        UpArgs {
            repo: Some(crate::repos::Repo::NoRepo),
            mode: Some(flags.mode.unwrap_or_default().as_str().into()),
            gpu: flags.gpu.clone(),
            num_gpus: flags.num_gpus,
            min_gpu_ram: flags.min_gpu_ram,
            gpu_power: crate::launch::PowerBounds {
                min: flags.min_gpu_power,
                max: flags.max_gpu_power,
            },
            max_price: flags.max_price,
            offer: flags.offer,
            disk: flags.disk,
            yes: flags.yes || flags.dry_run,
            dry_run: flags.dry_run,
            expire: flags.expire.clone(),
            reliability: flags.reliability,
            unverified: flags.unverified,
            interruptible: false,
            max_upload: String::new(),
        }
    }
}

enum Selection {
    Vast(Dict),
    Modal(String, Option<crate::modal::Rates>),
}

/// `offers` without those on machines that failed before their job started
/// in the last 24 hours; says how many it skipped.
fn skip_bad(ctx: &Ctx, offers: Vec<Dict>, bad: &[String]) -> Result<Vec<Dict>> {
    let found = offers.len();
    let offers = retry::without(offers, bad);
    let skipped = found - offers.len();
    if skipped > 0 && offers.is_empty() {
        return Err(Error::status(
            ExitCode::NoCapacity,
            "Every matching offer is on a machine that failed before its job started in the last 24 hours (see gpu launches). Pass --retry-bad-hosts to use them.",
        ));
    }
    if skipped > 0 {
        ctx.eprintln(&format!(
            "Skipped {skipped} offer(s) on machines that failed before their job started in the last 24 hours; --retry-bad-hosts uses them."
        ))?;
    }
    Ok(offers)
}

fn choose(
    ctx: &Ctx,
    flags: &RunFlags,
    cfg: &Dict,
    args: &UpArgs,
    bad: &[String],
    prefer: &crate::launches::Preference,
    mode: Mode,
) -> Result<Selection> {
    if ctx.interactive() {
        let modal_only = flags.provider == Some(Provider::Modal);
        let search = if modal_only {
            None
        } else {
            Some(OfferSearch::new(Vast::new(ctx), args, cfg)?)
        };
        // Only Vast rents VMs, so a VM run offers no Modal GPUs.
        let modal = if flags.provider != Some(Provider::Vast) && mode == Mode::Container {
            let worker = ctx.clone();
            let (cpu, memory) = crate::modal::resources(flags)?;
            let rates =
                Job::new(move || crate::modal::rates(&worker).map_err(|e| e.text().to_string()));
            Some((rates, flags.num_gpus, cpu, memory))
        } else {
            None
        };
        let wizard = crate::wizard::LaunchWizard::new(
            &ctx.env,
            crate::wizard::WizardOptions {
                search: search
                    .clone()
                    .map(|s| Arc::new(s) as Arc<dyn crate::wizard::Search>),
                models: if modal_only {
                    Vec::new()
                } else {
                    crate::vast::offers::known_gpu_models(&ctx.env)
                },
                recent_gpus: crate::history::recent_picks(&ctx.env, "gpu"),
                choose_offer: !flags.yes && flags.offer.is_none(),
                tpu: crate::wizard::TpuOptions {
                    setup_error: Some(NO_TPU.into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .with_modal(modal.clone(), modal_only);
        let picks = wizard.run(
            ctx,
            crate::wizard::Picks::new(
                Some(crate::repos::Repo::NoRepo),
                Some(mode.as_str()),
                flags.gpu.as_deref(),
            ),
        )?;
        if let Some(name) = picks.modal {
            return Ok(Selection::Modal(
                name,
                modal.and_then(|(rates, ..)| rates.result()),
            ));
        }
        if picks.tpu.is_some() {
            return Err(Error::usage(NO_TPU));
        }
        if let Some(offer) = picks.offer {
            return Ok(Selection::Vast(offer));
        }
        let search = search.ok_or_else(|| Error::usage("Modal requires --gpu MODEL."))?;
        let offers = skip_bad(
            ctx,
            search.offers(mode.as_str(), picks.gpu.as_deref())?,
            bad,
        )?;
        return crate::launch::select_offer(ctx, offers, args, prefer).map(Selection::Vast);
    }
    let search = OfferSearch::new(Vast::new(ctx), args, cfg)?;
    // The Vast query, as `gpu offers` reports it for the same flags.
    ctx.result(
        "query",
        Value::str(search.query(mode.as_str(), flags.gpu.as_deref())),
    );
    let offers = skip_bad(
        ctx,
        search.offers(mode.as_str(), flags.gpu.as_deref())?,
        bad,
    )?;
    crate::launch::select_offer(ctx, offers, args, prefer).map(Selection::Vast)
}

/// `cwd` is explicit so all file tests are isolated without process-wide chdir.
pub fn run(ctx: &Ctx, flags: &RunFlags, cfg: &Dict, cwd: &Path) -> Result<()> {
    let outcome = run_inner(ctx, flags, cfg, cwd, false);
    ctx.end_run();
    outcome
}

/// `gpu job start`: everything `gpu run` does up to and including starting the
/// job, then return with the instance still running and a job record saved.
/// A failure before that point cleans up exactly as `gpu run` does.
pub fn start_job(ctx: &Ctx, flags: &RunFlags, cfg: &Dict, cwd: &Path) -> Result<()> {
    let outcome = run_inner(ctx, flags, cfg, cwd, true);
    ctx.end_run();
    outcome
}

fn run_inner(ctx: &Ctx, flags: &RunFlags, cfg: &Dict, cwd: &Path, detached: bool) -> Result<()> {
    let started = ctx.clock.monotonic();
    if flags.provider.is_some_and(Provider::amd) {
        crate::amd::validate_run(flags)?;
    }
    if detached && flags.provider.is_some_and(|p| p != Provider::Vast) {
        return Err(crate::job::vast_only());
    }
    let mut job = prepare(ctx, flags, cfg, cwd, detached)?;
    let phase = Phase::start(ctx, "launch");
    report_plan(ctx, flags, &job);
    let log = crate::launches::Log::new(ctx);
    // A named offer is the user's choice, even on a machine that failed:
    // nothing is skipped or preferred.
    let (bad, prefer) = if flags.offer.is_some() {
        (Vec::new(), crate::launches::Preference::none())
    } else {
        let margin = crate::launches::margin(&job.cfg)?;
        let hosts = log.hosts(ctx);
        let bad = if flags.retry_bad_hosts {
            Vec::new()
        } else {
            hosts.bad()
        };
        (
            bad,
            crate::launches::Preference::new(hosts.known_good(job.mode), margin),
        )
    };
    let (mut backend, selected, mut offer) = select_backend(ctx, flags, &job, &bad, &prefer)?;
    let path = std::mem::replace(&mut job.path, LaunchPath::Ssh(SshReason::Provider));
    job.path = path.for_provider(backend.provider());
    report_path(ctx, &job.path);
    if detached && backend.provider() != Provider::Vast {
        return Err(crate::job::vast_only());
    }
    let Some(mut quote) = approve(ctx, flags, &selected, &job, backend.as_ref())? else {
        return Ok(());
    };
    // gpu retries only an offer it chose itself; a named offer is the user's.
    let may_retry = backend.provider() == Provider::Vast && flags.yes && flags.offer.is_none();
    let mut retries = flags.retries;
    let mut attempts: Vec<Attempt> = Vec::new();
    // Before create, Ctrl-C cancels at once: nothing has been rented yet.
    ctx.begin_run();
    let launch = Launch {
        phase: &phase,
        flags,
        selected: &selected,
        job: &job,
        cwd,
        started,
        bad: &bad,
        prefer: &prefer,
    };
    loop {
        let (outcome, attempt) = launch.attempt(backend.as_mut(), &quote, offer.take());
        let host_failed = outcome
            .as_ref()
            .err()
            .is_some_and(|error| retry::host_failed_before_start(&attempt.stage, error))
            && attempt.billed_seconds.is_some()
            && ctx.interrupts() == 0;
        if host_failed {
            let _ = ctx.eprintln(&attempt.summary(attempts.len() + 1));
        }
        log.record(
            ctx,
            &crate::launches::line(
                ctx,
                crate::owner::from_cfg(&job.cfg),
                backend.provider(),
                job.mode,
                &attempt,
                host_failed,
            ),
        );
        let results = attempt.results.clone();
        attempts.push(attempt);
        ctx.result("attempts", retry::report(&attempts));
        let outcome = match results {
            Some(local) => write_result(ctx, &local, outcome),
            None => outcome,
        };
        if !host_failed {
            return outcome;
        }
        if !may_retry {
            if flags.offer.is_some() {
                let _ = ctx.eprintln("The named offer's host failed before the command started. gpu retries on another machine only when it picks the offer: drop --offer to let it.");
            }
            return outcome;
        }
        if retries == 0 {
            return outcome;
        }
        retries -= 1;
        match launch.next(&attempts) {
            Ok(Some(next)) => {
                backend = next.backend;
                offer = Some(next.offer);
                quote = next.quote;
            }
            Ok(None) => return outcome,
            // A cap or Ctrl-C ends the launch with its own error.
            Err(error @ (Error::Status(ExitCode::SpendLimit, _) | Error::Cancelled(_))) => {
                return Err(error)
            }
            Err(error) => {
                let _ = ctx.eprintln(&format!("Could not retry: {}", error.text()));
                return outcome;
            }
        }
    }
}

/// What a launch attempt was approved with: the provider request, the
/// estimate to reserve before create, and the hourly price.
struct Quote {
    request: Value,
    ledger: Option<crate::spend::Budget>,
    rate: f64,
}

/// The attempt after a failed one: a new machine and its approval.
struct Next {
    backend: Box<dyn RunBackend>,
    offer: Dict,
    quote: Quote,
}

/// What every attempt of one launch shares.
struct Launch<'a> {
    phase: &'a Phase<'a>,
    flags: &'a RunFlags,
    selected: &'a RunFlags,
    job: &'a Prepared,
    cwd: &'a Path,
    started: f64,
    /// Machines that failed before their job started in the last 24 hours.
    bad: &'a [String],
    /// How a retry picks among the machines left.
    prefer: &'a crate::launches::Preference,
}

impl Launch<'_> {
    /// One attempt: create, upload and start (and follow, for `gpu run`),
    /// then clean up whatever it created. The attempt records how far it got.
    fn attempt(
        &self,
        backend: &mut dyn RunBackend,
        quote: &Quote,
        offer: Option<Dict>,
    ) -> (Result<()>, Attempt) {
        let mut attempt = Attempt {
            offer,
            rate: quote.rate,
            stage: Stage::Searching,
            error: None,
            billed_seconds: None,
            job_id: None,
            results: None,
        };
        let outcome = self.attempt_inner(backend, quote, &mut attempt);
        attempt.error = outcome.as_ref().err().cloned();
        (outcome, attempt)
    }

    fn attempt_inner(
        &self,
        backend: &mut dyn RunBackend,
        quote: &Quote,
        attempt: &mut Attempt,
    ) -> Result<()> {
        let Launch {
            phase, flags, job, ..
        } = *self;
        let ctx = phase.ctx;
        let (results, staging) = stage_results(ctx, self.cwd)?;
        let mut session = Session {
            stage: Stage::Searching,
            ledger: quote.ledger,
            run_id: String::new(),
            local: results.clone(),
            paths: None,
            rate: quote.rate,
            created_at: 0,
            timings: Default::default(),
        };
        let mut outcome = execute(
            phase,
            flags,
            job,
            backend,
            &quote.request,
            (&results, staging.path()),
            &mut session,
        );
        attempt.stage = session.stage.clone();
        // A create failure without an ID cannot be cleaned up, just as before.
        let Some(id) = session.stage.id().map(str::to_owned) else {
            return outcome;
        };
        if job.detached && outcome.is_ok() {
            // The job runs on without this process: save what a later one needs
            // to find it, and leave the instance and its expiry to the job.
            outcome = match session.paths.as_ref() {
                Some(paths) => crate::job::save_started(
                    ctx,
                    crate::job::Start {
                        run_id: &session.run_id,
                        instance: &id,
                        owner: crate::owner::from_cfg(&job.cfg),
                        gpu: self.selected.gpu.clone(),
                        command: &flags.command,
                        source: job.source.clone(),
                        rate: session.rate,
                        created_at: session.created_at,
                        deadline: job.deadline.as_second(),
                        linger: job.linger,
                        outputs: &flags.outputs,
                        local: &session.local,
                        paths,
                        mode: job.mode,
                        timings: session.timings.borrow().clone(),
                    },
                ),
                None => Err(Error::msg("Job start left no remote paths.")),
            };
            if outcome.is_ok() {
                attempt.job_id = Some(session.run_id.clone());
                report_timings(ctx, &session);
                ctx.set_interrupt_notice(None);
                phase.set("started");
                return Ok(());
            }
        }
        let owned = Owned {
            phase,
            outputs: &flags.outputs,
            deadline: job.deadline,
            backend: &*backend,
            session: &session,
            id: &id,
        };
        let (outcome, billed) = settle(&owned, outcome, self.started);
        attempt.billed_seconds = billed;
        attempt.results = Some(session.local.clone());
        outcome
    }

    /// The next attempt after a host failed before the command started:
    /// search again with the same flags and caps, without the machines that
    /// already failed, and price it against the caps with the earlier
    /// attempts' bills. `None` when there is no time or no machine left.
    fn next(&self, attempts: &[Attempt]) -> Result<Option<Next>> {
        let Launch {
            phase, flags, job, ..
        } = *self;
        let ctx = phase.ctx;
        ctx.check_cancelled()?;
        if ctx.clock.now().as_second() >= job.deadline.as_second() - DOWNLOAD_RESERVE {
            ctx.eprintln(
                "No time is left in the job's lifetime for another attempt; not retrying.",
            )?;
            return Ok(None);
        }
        let mut excluded: Vec<String> = attempts.iter().filter_map(Attempt::machine).collect();
        excluded.extend(self.bad.iter().cloned());
        let search = OfferSearch::new(Vast::new(ctx), &job.args, &job.cfg)?;
        let offers = retry::without(
            search.offers(job.mode.as_str(), flags.gpu.as_deref())?,
            &excluded,
        );
        if offers.is_empty() {
            ctx.eprintln("No other machine matches the search; not retrying.")?;
            return Ok(None);
        }
        let index = self.prefer.choose(ctx, &offers)?;
        let offer = offers
            .into_iter()
            .nth(index)
            .expect("choose picks a listed offer");
        let backend = crate::vast::run::VastBackend::new(offer.clone(), job.mode);
        let plan = backend.plan(ctx, self.selected, &job.cfg, job.deadline, label(job))?;
        let earlier: f64 = attempts.iter().filter_map(Attempt::cost).sum();
        let ledger = crate::guardrails::spending_after(
            ctx,
            &job.cfg,
            Some(plan.rate),
            Some(job.deadline),
            earlier,
        )?;
        let request = plan.request?;
        // Refused retries above leave the failed attempt's report in place.
        reset_attempt_results(ctx);
        phase.set("launch");
        ctx.result("price_per_hour", Value::Float(plan.rate));
        ctx.result("gpu", plan.gpu);
        ctx.result("gpu_ram_gb", crate::vast::offers::gpu_ram_value(&offer));
        let quote = Quote {
            request,
            ledger,
            rate: plan.rate,
        };
        Ok(Some(Next {
            backend: Box::new(backend),
            offer,
            quote,
        }))
    }
}

/// Clear what the failed attempt reported about its own instance, so the
/// next attempt's result does not inherit it.
fn reset_attempt_results(ctx: &Ctx) {
    for key in ["created", "destroyed", "expiry_armed"] {
        ctx.result(key, Value::Bool(false));
    }
    for key in [
        "id",
        "run_id",
        "log_path",
        "log_tail",
        "exit_code",
        "downloaded_bytes",
        "billed_seconds",
    ] {
        ctx.remove_result(key);
    }
    ctx.result("timings", Value::Null);
}

/// The run's `timings` result field.
fn report_timings(ctx: &Ctx, session: &Session) {
    ctx.result("timings", session.timings.borrow().to_value());
}

/// The marks the instance recorded for the job: when its boot setup was
/// ready and when the command started and finished. Best effort: an
/// instance that does not answer, or a runner from before the marks
/// existed, reports none.
pub(crate) fn remote_timings(
    ctx: &Ctx,
    backend: &dyn RunBackend,
    root: &str,
    token: &str,
) -> Timings {
    match ctx.run(&backend.remote(&control(root, token, "times"), 10.0)) {
        Ok(out) if out.code == 0 => Timings::remote(&out.stdout),
        _ => Timings::default(),
    }
}

/// Everything `gpu run` checks and builds locally before choosing hardware.
struct Prepared {
    now: Timestamp,
    expire: String,
    seconds: i64,
    deadline: Timestamp,
    linger: i64,
    /// `export NAME=value` lines for the forwarded `--env` variables.
    env: String,
    args: UpArgs,
    upload: run_files::Upload,
    /// The repository and commit the upload was fetched from, if any.
    source: Option<crate::source::SourceInfo>,
    setup: String,
    cfg: Dict,
    /// What a Vast instance runs as; always `Container` for other providers.
    mode: Mode,
    /// `gpu job start`: leave the job running for a later `gpu job` command.
    detached: bool,
    /// How the job gets onto the instance: chosen once, for every attempt.
    path: LaunchPath,
}

/// What a run owns once a paid instance may exist.
pub(crate) struct Session {
    /// How far the launch got: the instance it owns, and whether the start
    /// request went out.
    pub(crate) stage: Stage,
    /// The launch estimate to reserve right before create.
    pub(crate) ledger: Option<crate::spend::Budget>,
    pub(crate) run_id: String,
    pub(crate) local: PathBuf,
    /// The remote state root and job directory, once known.
    pub(crate) paths: Option<(String, String)>,
    /// The hourly price the plan was approved at.
    pub(crate) rate: f64,
    /// When the instance was created, as the clock read it.
    pub(crate) created_at: i64,
    /// When each launch phase was reached.
    pub(crate) timings: std::cell::RefCell<Timings>,
}

/// A created instance's run, as the phases after the job see it.
pub(crate) struct Owned<'a> {
    pub(crate) phase: &'a Phase<'a>,
    /// The `--outputs` directory and the lifetime ceiling the run started with.
    pub(crate) outputs: &'a str,
    pub(crate) deadline: Timestamp,
    pub(crate) backend: &'a dyn RunBackend,
    pub(crate) session: &'a Session,
    pub(crate) id: &'a str,
}

/// Validate flags and config, then pack the upload. Nothing remote happens.
fn prepare(
    ctx: &Ctx,
    flags: &RunFlags,
    cfg: &Dict,
    cwd: &Path,
    detached: bool,
) -> Result<Prepared> {
    let gpu = if detached { "gpu job start" } else { "gpu run" };
    let mode = vm_checked(flags)?;
    let now = ctx.clock.now();
    let expire = flags
        .expire
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| cfg.get("default_expire").and_then(Value::as_str));
    let expire = match expire {
        Some(expire) => expire.to_string(),
        None if ctx.interactive() => crate::picker::pick(ctx, expiry_screen(now))?
            .trim()
            .to_string(),
        None => {
            return Err(Error::usage(format!(
                "{gpu} requires --expire DURATION or default_expire in config.json."
            )));
        }
    };
    let seconds = run_duration(&expire, now)?;
    if flags.provider == Some(Provider::Modal) {
        crate::modal::validate(flags, seconds)?;
    } else if flags.cpu.is_some() || flags.memory.is_some() {
        return Err(Error::usage("--cpu and --memory require --provider modal."));
    }
    let deadline = Timestamp::from_second(now.as_second() + seconds)
        .map_err(|_| Error::usage("Expiry out of range."))?;
    let linger = if flags.linger == "0" {
        0
    } else {
        duration(&flags.linger, now)?
    };
    if !run_files::relative(Path::new(&flags.outputs)) {
        return Err(Error::usage(
            "--outputs must be a relative directory without . or .. components.",
        ));
    }
    if !ctx.interactive() && flags.gpu.is_none() {
        return Err(Error::usage(format!(
            "Non-terminal {gpu} requires --gpu MODEL."
        )));
    }
    if !ctx.interactive() && !flags.yes && !flags.dry_run {
        return Err(Error::usage(format!(
            "Non-terminal {gpu} requires --yes; use --dry-run to inspect without renting."
        )));
    }
    if flags.image.as_deref().is_some_and(str::is_empty) {
        return Err(Error::usage("--image must not be empty."));
    }
    let env = forwarded_env(ctx, flags)?;
    let args = UpArgs::from(flags);
    crate::launch::validate_launch_args(&args).map_err(|e| Error::usage(e.text()))?;
    let cap = run_files::max_bytes(&flags.max_upload)?;
    // The checkout lives only until the archive exists, on success or failure.
    let (upload, source) = match (&flags.source_repo, &flags.git_ref) {
        (Some(repo), Some(git_ref)) => {
            let owner = cfg.get("owner").and_then(Value::as_str).unwrap_or("");
            let checkout = crate::source::fetch(ctx, repo, owner, git_ref)?;
            let upload = run_files::prepare_from_source(
                ctx,
                &checkout.path(),
                cwd,
                cap,
                false,
                &flags.include,
            )?;
            ctx.println(&format!(
                "Source: {} at commit {} ({git_ref}).",
                checkout.info.repo, checkout.info.commit
            ))?;
            (upload, Some(checkout.info.clone()))
        }
        _ => (
            run_files::prepare_including(ctx, cwd, cap, false, &flags.include)?,
            None,
        ),
    };
    let key = crate::ssh_key::SshKey::from_config(cfg, &ctx.env)?;
    let secrets: Vec<_> = upload
        .files
        .iter()
        .filter(|path| run_files::secret_path(path, &key))
        .collect();
    if !secrets.is_empty() {
        let names = secrets
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        if !flags.allow_secrets {
            return Err(Error::usage(format!(
                "Refusing secret-looking upload files: {names}. Ignore them in .gitignore or explicitly pass --allow-secrets."
            )));
        }
        ctx.eprintln(&format!(
            "WARNING: uploading secret-looking files allowed by --allow-secrets: {names}."
        ))?;
    }
    let setup = setup(flags, &upload.root);
    let mut cfg = cfg.clone();
    if let Some(image) = &flags.image {
        cfg.insert("container_image", Value::str(image));
    }
    // Vast startup/config do not apply to Modal's default Debian image.
    let vast = flags.provider.is_none_or(|p| p == Provider::Vast);
    if vast {
        crate::vast::startup::run_script(deadline, mode, None)?;
    }
    let image = mode.image_key();
    if vast && !matches!(cfg.get(image), Some(Value::Str(name)) if !name.is_empty()) {
        return Err(Error::usage(format!("{image} must be a non-empty string.")));
    }
    let path = LaunchPath::choose(&ctx.env, vast, source.as_ref(), !env.is_empty());
    Ok(Prepared {
        now,
        expire,
        seconds,
        deadline,
        linger,
        env,
        args,
        upload,
        source,
        setup,
        cfg,
        mode,
        detached,
        path,
    })
}

/// The `--mode` a run asked for, refused where it cannot apply: only Vast
/// rents VMs, and a VM boots `vm_image`, never a container image.
fn vm_checked(flags: &RunFlags) -> Result<Mode> {
    let mode = flags.mode.unwrap_or_default();
    if mode == Mode::Vm {
        if let Some(provider) = flags.provider.filter(|p| *p != Provider::Vast) {
            return Err(Error::usage(format!(
                "--mode vm rents a Vast VM; --provider {} has no VM jobs.",
                provider.key()
            )));
        }
        if flags.image.is_some() {
            return Err(Error::usage(
                "--image sets a container image; a VM boots vm_image from config.json.",
            ));
        }
    }
    Ok(mode)
}

/// `export` lines for each `--env NAME`, read from the local environment and
/// protected from every later diagnostic.
fn forwarded_env(ctx: &Ctx, flags: &RunFlags) -> Result<String> {
    let mut env = String::new();
    for key in &flags.env {
        if key.is_empty()
            || !key
                .bytes()
                .enumerate()
                .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
        {
            return Err(Error::usage(format!(
                "Invalid --env name: {key}. Pass a variable NAME, not NAME=value."
            )));
        }
        let value = ctx
            .env
            .get(key)
            .ok_or_else(|| Error::usage(format!("Local variable {key} is not set.")))?;
        if value.contains('\0') {
            return Err(Error::usage(format!(
                "Local variable {key} contains a NUL."
            )));
        }
        ctx.protect_secret(value);
        env.push_str(&format!("export {key}={}\n", shell_quote(value)));
    }
    Ok(env)
}

/// Every `gpu run` result field, in contract order, before hardware is chosen.
fn report_path(ctx: &Ctx, path: &LaunchPath) {
    ctx.result("launch_path", Value::str(path.name()));
    ctx.result(
        "launch_path_reason",
        match path {
            LaunchPath::Ssh(reason) => Value::str(reason.text()),
            LaunchPath::Boot(_) => Value::Null,
        },
    );
}

fn report_plan(ctx: &Ctx, flags: &RunFlags, job: &Prepared) {
    ctx.result(
        "provider",
        Value::str(flags.provider.unwrap_or(Provider::Vast).key()),
    );
    ctx.result("dry_run", Value::Bool(flags.dry_run));
    ctx.result("created", Value::Bool(false));
    ctx.result("destroyed", Value::Bool(false));
    ctx.result("expiry_armed", Value::Bool(false));
    for key in [
        "id",
        "run_id",
        "exit_code",
        "outputs_dir",
        "log_path",
        "log_tail",
        "downloaded_bytes",
        "timings",
    ] {
        ctx.result(key, Value::Null);
    }
    ctx.result("expires_at", Value::str(job.deadline.to_string()));
    if flags.provider.is_some_and(Provider::amd) {
        ctx.result("expires_at", Value::Null);
        ctx.result("requested_expires_at", Value::str(job.deadline.to_string()));
        ctx.result("expiry_supported", Value::Bool(false));
        ctx.result("live_supported", Value::Bool(false));
    }
    if let Some(source) = &job.source {
        ctx.result("source_repo", Value::str(&source.repo));
        ctx.result("source_ref", Value::str(&source.git_ref));
        ctx.result("source_commit", Value::str(&source.commit));
    }
    report_path(ctx, &job.path);
    ctx.result("uploaded_files", Value::Int(job.upload.files.len() as i64));
    if flags.dry_run {
        ctx.result(
            "files",
            Value::List(
                job.upload
                    .files
                    .iter()
                    .map(|p| Value::str(p.to_string_lossy()))
                    .collect(),
            ),
        );
    }
    ctx.result("uploaded_bytes", Value::Int(job.upload.bytes as i64));
    ctx.result(
        "setup",
        if job.setup.is_empty() {
            Value::Null
        } else {
            Value::str(&job.setup)
        },
    );
}

/// The backend for the chosen hardware, and the flags as that choice
/// completed them.
fn select_backend(
    ctx: &Ctx,
    flags: &RunFlags,
    job: &Prepared,
    bad: &[String],
    prefer: &crate::launches::Preference,
) -> Result<(Box<dyn RunBackend>, RunFlags, Option<Dict>)> {
    let mut selected = flags.clone();
    let mut chosen = None;
    let backend: Box<dyn RunBackend> = if let Some(provider) = flags.provider.filter(|p| p.amd()) {
        Box::new(crate::amd::Backend(provider))
    } else if flags.provider == Some(Provider::Modal) && (flags.gpu.is_some() || !ctx.interactive())
    {
        Box::new(crate::modal::ModalBackend::new(None))
    } else {
        match choose(ctx, flags, &job.cfg, &job.args, bad, prefer, job.mode)? {
            Selection::Vast(offer) => {
                ctx.result("gpu_ram_gb", crate::vast::offers::gpu_ram_value(&offer));
                ctx.result("mode", Value::str(job.mode.as_str()));
                chosen = Some(offer.clone());
                Box::new(crate::vast::run::VastBackend::new(offer, job.mode))
            }
            Selection::Modal(name, rates) => {
                selected.provider = Some(Provider::Modal);
                selected.gpu = Some(name);
                ctx.result("provider", Value::str(Provider::Modal.key()));
                crate::modal::validate(&selected, job.seconds)?;
                Box::new(crate::modal::ModalBackend::new(rates))
            }
        }
    };
    ctx.result("provider", Value::str(backend.provider().key()));
    Ok((backend, selected, chosen))
}

/// Price the plan against the spending limits, then end a dry run or ask for
/// confirmation. `None` when nothing should be rented.
fn approve(
    ctx: &Ctx,
    flags: &RunFlags,
    selected: &RunFlags,
    job: &Prepared,
    backend: &dyn RunBackend,
) -> Result<Option<Quote>> {
    let plan = backend.plan(ctx, selected, &job.cfg, job.deadline, label(job))?;
    let rate = plan.rate;
    let ledger = crate::guardrails::spending(ctx, &job.cfg, Some(rate), Some(job.deadline))?;
    let estimate = rate * job.seconds as f64 / 3600.0;
    ctx.result("estimated_spend", Value::Float(estimate));
    ctx.result("price_per_hour", Value::Float(rate));
    ctx.result("gpu", plan.gpu);
    let request = plan.request?;
    if flags.dry_run {
        crate::guardrails::dry_run_budget(ctx, &job.cfg)?;
        if backend.provider().amd() {
            ctx.eprintln("AMD planning only: estimated spend is hypothetical; no enforceable deadline or live attached run is supported.")?;
        }
        ctx.result("request", request);
        ctx.println(&format!(
            "DRY RUN: {} files, {} bytes; setup: {}; maximum compute estimate ${}. No instance created.",
            job.upload.files.len(),
            job.upload.bytes,
            job.setup,
            crate::pyfmt::fixed(estimate, 3)
        ))?;
        return Ok(None);
    }
    crate::owner::warn_duplicate(ctx, &job.cfg, backend.provider())?;
    if !flags.yes
        && !crate::prompt::confirm(
            ctx,
            Some(&format!(
                "Run {} ({} files, {} bytes) at ${}/hr, at most {} (up to ${})?",
                shell_join(&flags.command),
                job.upload.files.len(),
                job.upload.bytes,
                crate::pyfmt::fixed(rate, 3),
                job.expire,
                crate::pyfmt::fixed(estimate, 3)
            )),
        )?
    {
        return Err(Error::Cancelled(130));
    }
    if ctx.clock.now().as_second() >= job.deadline.as_second() - DOWNLOAD_RESERVE {
        return Err(Error::usage(
            "Not enough time remains before expiry; choose a longer --expire.",
        ));
    }
    Ok(Some(Quote {
        request,
        ledger,
        rate,
    }))
}

/// The instance label: the project directory's name, tagged with the owner.
fn label(job: &Prepared) -> String {
    let name = job
        .upload
        .root
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    crate::owner::tag(&name, &job.cfg)
}

/// Prove the destination is writable before spending anything. Keep a unique
/// staging directory on the same filesystem, renamed once the ID is known.
fn stage_results(ctx: &Ctx, cwd: &Path) -> Result<(PathBuf, tempfile::TempDir)> {
    let results = cwd.join(RESULTS_DIR);
    if !results.exists() {
        ctx.eprintln(&format!(
            "Results go in {RESULTS_DIR}/; add {RESULTS_DIR}/ to .gitignore."
        ))?;
    }
    fs::create_dir_all(&results).map_err(|e| crate::error::os_error(&e, &results))?;
    let staging = tempfile::Builder::new()
        .prefix(".gpu-run-")
        .tempdir_in(&results)
        .map_err(|e| crate::error::os_error(&e, &results))?;
    fs::write(staging.path().join("log.txt"), b"")
        .map_err(|e| crate::error::os_error(&e, &staging.path().join("log.txt")))?;
    Ok((results, staging))
}

/// Create, upload, start and follow the job. `session` records ownership as
/// soon as an instance exists, whatever fails afterwards.
fn execute(
    phase: &Phase,
    flags: &RunFlags,
    job: &Prepared,
    backend: &mut dyn RunBackend,
    request: &Value,
    (results, staging): (&Path, &Path),
    session: &mut Session,
) -> Result<()> {
    let ctx = phase.ctx;
    let timeout = flags.timeout.unwrap_or(backend.readiness_timeout());
    // The boot path publishes its kit and adds its starter to the onstart
    // script before anything is rented.
    let boot = match &job.path {
        LaunchPath::Boot(drop) => Some(BootStart::publish(
            ctx, flags, job, &*backend, drop, request, timeout,
        )?),
        LaunchPath::Ssh(_) => None,
    };
    let request = boot.as_ref().map_or(request, |boot| &boot.request);
    let backend_key = backend.provider().key();
    let mut reservation = crate::spend::reserve(ctx, session.ledger)?;
    session.stage.request()?;
    session
        .timings
        .borrow_mut()
        .requested(epoch(ctx.clock.now()));
    let timings = &session.timings;
    let launched = backend.launch(ctx, request, job.deadline, timeout, &mut |id, named| {
        // Record ownership before any local I/O can fail. Launch readiness
        // failures must still reach provider-state-verified destruction.
        session.stage.created(id)?;
        session.created_at = ctx.clock.now().as_second();
        timings
            .borrow_mut()
            .mark(Mark::Created, epoch(ctx.clock.now()));
        crate::spend::claim_best_effort(
            ctx,
            reservation.take(),
            &crate::spend::key(backend_key, id),
        );
        session.run_id = match (named, &boot) {
            (Some(named), _) => named.into(),
            // The boot script already uses the ID the kit was made with.
            (None, Some(boot)) => boot.run_id.clone(),
            (None, None) => format!("{}-{id}", job.now.strftime("%Y%m%dT%H%M%SZ")),
        };
        session.local = results.join(&session.run_id);
        fs::rename(staging, &session.local)
            .map_err(|e| crate::error::os_error(&e, &session.local))?;
        ctx.result("run_id", Value::str(&session.run_id));
        ctx.result(
            "log_path",
            Value::str(session.local.join("log.txt").to_string_lossy()),
        );
        session.stage.booting()
    });
    for (mark, at) in backend.launch_marks() {
        session.timings.borrow_mut().mark(mark, at);
    }
    let id = match launched {
        Err(error) if error.is_rejection() && session.stage.id().is_none() => {
            crate::spend::release_best_effort(ctx, reservation.take());
            return Err(error);
        }
        launched => launched?,
    };
    let run_id = session.run_id.clone();
    let jobdir = format!("/workspace/gpu-run-{run_id}");
    let root = format!("/root/.local/state/gpu-run/{run_id}");
    session.paths = Some((root.clone(), jobdir.clone()));
    if let Some(boot) = &boot {
        boot.wait(phase, flags, backend, &id, &root, &jobdir, session)?;
        if job.detached {
            return Ok(());
        }
        return follow(
            phase,
            backend,
            &id,
            &root,
            &run_id,
            job.deadline,
            &session.local,
        );
    }
    session.stage.uploading()?;
    ctx.check_cancelled()?;
    phase.set("upload");
    let command = backend.upload(format!(
        "mkdir -p {} && tar -xzf - --no-same-owner -C {}",
        shell_quote(&jobdir),
        shell_quote(&jobdir)
    ));
    let remaining =
        (job.deadline.as_second() - DOWNLOAD_RESERVE - ctx.clock.now().as_second()).max(1) as f64;
    checked_transfer(
        ctx,
        backend,
        &backend
            .remote(&command, remaining)
            .stdin(Input::File(job.upload.archive.path().into())),
        1,
        "Upload failed; instance will be destroyed.",
    )?;
    session
        .timings
        .borrow_mut()
        .mark(Mark::UploadDone, epoch(ctx.clock.now()));
    ctx.check_cancelled()?;
    let config = job_config(flags, job, &jobdir, backend.wait_for_startup());
    let payload = start_payload(
        backend,
        &jobdir,
        &flags.outputs,
        &config,
        &backend.hook(&id),
    );
    let start = format!(
        "bash -s -- start {} {}",
        shell_quote(&root),
        shell_quote(&run_id)
    );
    // A job started after its own deadline is killed at once with exit 17
    // and an empty log: fail the launch instead, before anything runs.
    if ctx.clock.now().as_second() >= job.deadline.as_second() - DOWNLOAD_RESERVE {
        return Err(Error::status(
            ExitCode::WaitTimeout,
            "Booting and uploading used all of the job's time (its lifetime minus the 10 minutes kept for results); the command was not started.",
        )
        .next("retry with a longer --expire"));
    }
    session.stage.start()?;
    checked(
        ctx,
        backend,
        &backend.remote(&start, 30.0).stdin(Input::Text(payload)),
        "Job startup unverified; instance will be destroyed.",
    )?;
    if job.detached {
        return Ok(());
    }
    follow(
        phase,
        backend,
        &id,
        &root,
        &run_id,
        job.deadline,
        &session.local,
    )
}

/// The job's settings, as the runner reads them from `ROOT/config`.
fn job_config(flags: &RunFlags, job: &Prepared, jobdir: &str, wait_for_startup: bool) -> String {
    let mut config = format!("FORWARDED={}\n", shell_quote(&job.env));
    for (key, value) in [
        ("JOBDIR", jobdir.to_string()),
        ("OUTPUTS", flags.outputs.clone()),
        ("SETUP", job.setup.clone()),
        ("COMMAND", shell_join(&flags.command)),
        ("DEADLINE", job.deadline.as_second().to_string()),
        (
            "JOB_DEADLINE",
            (job.deadline.as_second() - DOWNLOAD_RESERVE).to_string(),
        ),
        ("LINGER", job.linger.to_string()),
        (
            "WAIT_FOR_STARTUP",
            if wait_for_startup { "1" } else { "0" }.into(),
        ),
    ] {
        config.push_str(&format!("{key}={}\n", shell_quote(&value)));
    }
    if job.detached {
        config.push_str("DETACHED=1\n");
    }
    config
}

/// What `bash -s -- start|boot ROOT TOKEN` reads on stdin: the backend's
/// prelude, the runner, its config and hooks, then the runner itself.
fn start_payload(
    backend: &dyn RunBackend,
    jobdir: &str,
    outputs: &str,
    config: &str,
    hook: &str,
) -> String {
    format!(
        "{}GPU_RUN_SOURCE={}\nGPU_RUN_CONFIG={}\nGPU_RUN_HOOK={}\nGPU_RUN_OUTPUTS_HOOK={}\n{REMOTE_SOURCE}",
        backend.start_prelude(jobdir, outputs),
        shell_quote(REMOTE_SOURCE),
        shell_quote(config),
        shell_quote(hook),
        shell_quote(backend.outputs_hook())
    )
}

/// One attempt on the boot path: the kit published for it (removed when
/// the attempt ends), the create request whose onstart script starts it,
/// and what the CLI's boot check sends.
struct BootStart {
    run_id: String,
    kit: boot::Kit,
    request: Value,
    config: String,
}

impl BootStart {
    fn publish(
        ctx: &Ctx,
        flags: &RunFlags,
        job: &Prepared,
        backend: &dyn RunBackend,
        drop: &KitDrop,
        request: &Value,
        timeout: f64,
    ) -> Result<BootStart> {
        let source = job
            .source
            .as_ref()
            .ok_or_else(|| Error::msg("Internal error: the boot path needs a source commit."))?;
        // The instance starts the job before the CLI knows the instance ID,
        // so the run ID comes first: the time and a random suffix.
        let run_id = format!(
            "{}-b{}",
            job.now.strftime("%Y%m%dT%H%M%SZ"),
            boot::random_hex(4)?
        );
        let jobdir = format!("/workspace/gpu-run-{run_id}");
        let config = job_config(flags, job, &jobdir, backend.wait_for_startup());
        // The expiry hook names the instance, which does not exist yet; the
        // boot check installs it.
        let payload = start_payload(backend, &jobdir, &flags.outputs, &config, "");
        let starter = BootJob {
            run_id: &run_id,
            commit: &source.commit,
        };
        let expires_at = ctx.clock.now().as_second() + timeout.ceil() as i64 + KIT_GRACE;
        let kit = boot::Kit::publish(
            drop,
            &KitContents {
                code: job.upload.archive.path(),
                start: &payload,
                boot: &starter.script(),
                commit: &source.commit,
            },
            expires_at,
        )?;
        let request = backend.boot_request(request, job.deadline, &starter.starter_line(&kit))?;
        Ok(BootStart {
            run_id,
            kit,
            request,
            config,
        })
    }

    /// Once the instance answers SSH and its expiry is verified: check until
    /// the boot script started the job or gave up on it (the runner records
    /// that as a failed job), then move to `Started`. A kit never fetched by
    /// its expiry is a host that failed before the job started.
    #[allow(clippy::too_many_arguments)]
    fn wait(
        &self,
        phase: &Phase,
        flags: &RunFlags,
        backend: &dyn RunBackend,
        id: &str,
        root: &str,
        jobdir: &str,
        session: &mut Session,
    ) -> Result<()> {
        let ctx = phase.ctx;
        phase.set("boot");
        let payload = start_payload(
            backend,
            jobdir,
            &flags.outputs,
            &self.config,
            &backend.hook(id),
        );
        let check = format!(
            "bash -s -- boot {} {}",
            shell_quote(root),
            shell_quote(&self.run_id)
        );
        loop {
            ctx.check_cancelled()?;
            let output = checked(
                ctx,
                backend,
                &backend
                    .remote(&check, 30.0)
                    .stdin(Input::Text(payload.clone())),
                "Checking the job on the instance failed; instance will be destroyed.",
            )?;
            match output.stdout.trim() {
                "started" | "failed" => return session.stage.boot_started(),
                "waiting" if ctx.clock.now().as_second() < self.kit.expires_at => {
                    ctx.clock.sleep(BOOT_POLL)
                }
                "waiting" => {
                    return Err(Error::status(
                        ExitCode::WaitTimeout,
                        "The instance did not fetch the job's code before its download expired; the command was not started and the instance will be destroyed.",
                    ))
                }
                other => {
                    return Err(Error::msg(format!(
                        "Unexpected reply from the job check on the instance: {other}"
                    )))
                }
            }
        }
    }
}

/// After a created instance's job ends, however it ended: recover the log
/// and outputs, destroy the instance, and write `result.json`. Also returns
/// the seconds the instance billed, once its destroy is confirmed.
fn settle(owned: &Owned, mut outcome: Result<()>, started: f64) -> (Result<()>, Option<i64>) {
    let Owned {
        phase,
        backend,
        session,
        id,
        ..
    } = *owned;
    let ctx = phase.ctx;
    let mut failure_phase = Value::str(phase.get());
    // Cancellation is cooperative, including a setup/start SSH error caused by SIGINT.
    if ctx.interrupts() > 0 {
        outcome = Err(Error::Cancelled(130));
    }
    // Logs and supervisor state are ephemeral, but Modal outputs survive in a
    // run-scoped Volume. Preserve exit 18 while recovering its last commit.
    let modal_lost = backend.provider() == Provider::Modal
        && (matches!(outcome, Err(Error::Status(ExitCode::InstanceLost, _)))
            || (outcome.is_err() && backend.lost(ctx, id)));
    if modal_lost && ctx.interrupts() == 0 {
        outcome = Err(Error::status(
            ExitCode::InstanceLost,
            if session.stage.started() {
                "Modal sandbox ended while the job was running (possibly preempted); recovering the last committed outputs.".into()
            } else {
                format!("Modal sandbox ended during {}, before the job started; the job never ran. A sandbox stops itself when its upload makes no progress for 5 minutes; check network access to Modal.", phase.get())
            },
        ));
    }
    // Before the start request nothing ran, so there is no log or output to
    // fetch: go straight to cleanup.
    if let Some(paths) = session.paths.as_ref().filter(|_| session.stage.started()) {
        if modal_lost {
            if ctx.interrupts() < 2 {
                phase.set("download");
                if let Err(error) = download(
                    ctx,
                    backend,
                    paths,
                    owned.outputs,
                    &session.local,
                    owned.deadline,
                    true,
                ) {
                    let _ = ctx.eprintln(&format!(
                        "Could not fetch committed outputs: {}",
                        error.text()
                    ));
                }
            }
        } else if recover(owned, paths, &mut outcome) {
            failure_phase = Value::str("download");
        }
        if ctx.interrupts() < 2 {
            session.timings.borrow_mut().merge(&remote_timings(
                ctx,
                backend,
                &paths.0,
                &session.run_id,
            ));
        }
    }
    report_timings(ctx, session);
    phase.set("cleanup");
    let cleaned = backend.destroy(ctx, id);
    let mut billed_seconds = None;
    if let Err(error) = cleaned {
        outcome = Err(error);
        failure_phase = Value::str("cleanup");
    } else {
        // From create to the confirmed destroy: what the instance billed,
        // reported so a caller with its own ledger can settle the same way.
        let billed = (ctx.clock.now().as_second() - session.created_at).max(0);
        billed_seconds = Some(billed);
        ctx.result("destroyed", Value::Bool(true));
        ctx.result("billed_seconds", Value::Int(billed));
        crate::spend::settle_best_effort(
            ctx,
            &crate::spend::key(backend.provider().key(), id),
            crate::spend::at_rate(session.rate, billed),
        );
        ctx.set_interrupt_notice(None);
        if let Err(Error::Status(ExitCode::WaitTimeout | ExitCode::LaunchFailed, message)) =
            &mut outcome
        {
            message.prepend(&format!("Instance {id} was destroyed. "));
        }
        if ctx.interrupts() > 0 {
            outcome = Err(Error::Cancelled(130));
        }
    }
    ctx.result(
        "duration_seconds",
        Value::Float(ctx.clock.monotonic() - started),
    );
    let local = &session.local;
    ctx.result(
        "log_tail",
        run_files::tail(&local.join("log.txt"))
            .map(Value::Str)
            .unwrap_or(Value::Null),
    );
    if outcome.is_ok() {
        phase.set("done");
    } else {
        ctx.result("phase", failure_phase);
    }
    (outcome, billed_seconds)
}

/// Write the run's envelope to `result.json` in its results folder, once
/// the attempt is recorded in it.
fn write_result(ctx: &Ctx, local: &Path, mut outcome: Result<()>) -> Result<()> {
    let object = crate::output::envelope(ctx, "run", &outcome);
    if local.exists() {
        if let Err(error) = fs::write(local.join("result.json"), pyjson::dumps(&object, None)) {
            if outcome.is_ok() {
                outcome = Err(error.into());
            }
        }
        let _ = ctx.eprintln(&format!("Results: {}", local.display()));
    }
    outcome
}

/// Stop a failed job, fetch the rest of its log and download its outputs
/// under the original deadline. True when a download failure replaced
/// `outcome`.
pub(crate) fn recover(owned: &Owned, paths: &(String, String), outcome: &mut Result<()>) -> bool {
    let Owned {
        phase,
        outputs,
        deadline,
        backend,
        session,
        id,
    } = *owned;
    let ctx = phase.ctx;
    let root = &paths.0;
    let run_id = &session.run_id;
    let response = || {
        checked(
            ctx,
            backend,
            &backend.remote(&control(root, run_id, "status"), 5.0),
            "Status unavailable.",
        )
        .ok()
    };
    let status = || response().and_then(|out| parse_status(&out.stdout));
    let mut last = None;
    if outcome.is_err() && session.stage.started() {
        let _ = checked(
            ctx,
            backend,
            &backend.remote(&control(root, run_id, "stop"), 10.0),
            "Stop unverified.",
        );
        // The supervisor runs the linger hook before publishing the final
        // status; wait through transient SSH failures until it is seen.
        let poll = ctx.polling(35.0, 1.0);
        while ctx.interrupts() < 2 && !poll.expired() {
            let out = response();
            if out.as_ref().is_some_and(|o| o.stdout.trim() == "lost") {
                break;
            }
            if let Some(s) = out
                .and_then(|o| parse_status(&o.stdout))
                .filter(|s| s.exit.is_some())
            {
                last = Some(s);
                break;
            }
            poll.pause();
        }
    }
    if ctx.interrupts() >= 2 {
        return false;
    }
    // Fetch bytes written during cancellation/TERM grace, too.
    if let Some(status) = last.or_else(status) {
        let _ = finish_log(ctx, backend, root, &session.local, status.size);
    }
    // The finished job shortened expiry to linger; an attached
    // download keeps the original deadline.
    if backend.restore_expiry(ctx, id, deadline).is_err() {
        let _ = ctx.eprintln(&format!(
            "Could not restore expiry to {deadline}; downloading anyway."
        ));
    }
    phase.set("download");
    let downloaded = download(
        ctx,
        backend,
        paths,
        outputs,
        &session.local,
        deadline,
        false,
    );
    let Err(error) = downloaded else {
        return false;
    };
    let _ = ctx.eprintln(&format!("Could not fetch results: {}", error.text()));
    let lost = backend.provider() == Provider::Modal && backend.lost(ctx, id);
    let committed = lost
        && ctx.interrupts() < 2
        && download(ctx, backend, paths, outputs, &session.local, deadline, true)
            .inspect_err(|error| {
                let _ = ctx.eprintln(&format!(
                    "Could not fetch committed outputs: {}",
                    error.text()
                ));
            })
            .is_ok();
    if outcome.is_ok()
        || matches!(
            outcome,
            Err(Error::Remote(_) | Error::Status(ExitCode::JobTimeout | ExitCode::InstanceLost, _))
        )
    {
        *outcome = if committed {
            Err(Error::status(
                ExitCode::InstanceLost,
                "Modal sandbox ended during download; fetched its last committed outputs.",
            ))
        } else if lost {
            Err(Error::status(
                ExitCode::InstanceLost,
                "Modal sandbox ended during download; could not fetch its last committed outputs.",
            ))
        } else {
            Err(error)
        };
        return true;
    }
    false
}

#[derive(Clone)]
pub(crate) struct Status {
    pub(crate) phase: String,
    pub(crate) exit: Option<i32>,
    pub(crate) timed: bool,
    pub(crate) size: u64,
    /// The marks the instance recorded, when they were asked for.
    pub(crate) times: Timings,
}
pub(crate) fn parse_status(text: &str) -> Option<Status> {
    let fields: Vec<_> = text.trim().split('\t').collect();
    if fields.len() != 4 || !["setup", "job"].contains(&fields[0]) {
        return None;
    }
    Some(Status {
        phase: fields[0].into(),
        exit: if fields[1] == "-" {
            None
        } else {
            Some(fields[1].parse().ok()?)
        },
        timed: fields[2] == "1",
        size: fields[3].parse().ok()?,
        times: Timings::default(),
    })
}

fn follow(
    phase: &Phase,
    backend: &dyn RunBackend,
    id: &str,
    root: &str,
    token: &str,
    deadline: Timestamp,
    local: &Path,
) -> Result<()> {
    let ctx = phase.ctx;
    let mut offset = 0u64;
    let mut retry = 1.0f64;
    let chunk = tempfile::NamedTempFile::new()?;
    let mut log = OpenOptions::new()
        .append(true)
        .open(local.join("log.txt"))?;
    loop {
        ctx.check_cancelled()?;
        if ctx.clock.now() >= deadline {
            return Err(Error::status(
                ExitCode::JobTimeout,
                "Job lifetime deadline reached.",
            ));
        }
        let response = checked(
            ctx,
            backend,
            &backend.remote(&control(root, token, "status"), 15.0),
            "Job status unavailable.",
        );
        let response = match response {
            Err(
                error @ Error::Status(
                    ExitCode::NotSetup | ExitCode::AuthExpired | ExitCode::CommandTimeout,
                    _,
                ),
            ) if backend.provider() == Provider::Modal => return Err(error),
            response => response.ok(),
        };
        if response.as_ref().is_some_and(|o| o.stdout.trim() == "lost") {
            return Err(Error::status(
                ExitCode::InstanceLost,
                "Remote job supervisor vanished (instance may have restarted).",
            ));
        }
        let status = response.and_then(|o| parse_status(&o.stdout));
        let Some(status) = status else {
            if backend.lost(ctx, id) {
                return Err(Error::status(
                    ExitCode::InstanceLost,
                    "Instance stopped or vanished while the job was running.",
                ));
            }
            if retry == 1.0 {
                ctx.eprintln("Connection lost; job keeps running on the instance; reconnecting.")?;
            }
            ctx.clock.sleep(retry);
            retry = (retry * 2.0).min(15.0);
            continue;
        };
        phase.set(&status.phase);
        let amount = status.size.saturating_sub(offset).min(CHUNK);
        if amount > 0 {
            if let Err(error) = checked(
                ctx,
                backend,
                &log_chunk(backend, root, offset, amount, chunk.path()),
                "Log connection interrupted.",
            ) {
                if backend.provider() == Provider::Modal
                    && matches!(
                        error,
                        Error::Status(
                            ExitCode::NotSetup | ExitCode::AuthExpired | ExitCode::CommandTimeout,
                            _
                        )
                    )
                {
                    return Err(error);
                }
                ctx.clock.sleep(1.0);
                continue;
            }
            append_chunk(ctx, &mut log, chunk.path(), amount)?;
            offset += amount;
        }
        retry = 1.0;
        if offset >= status.size {
            if let Some(exit) = status.exit {
                ctx.result("exit_code", Value::Int(exit.into()));
                if status.timed {
                    return Err(Error::status(
                        ExitCode::JobTimeout,
                        "Job reached its deadline; fetching partial results.",
                    ));
                }
                return if exit == 0 {
                    Ok(())
                } else {
                    Err(Error::Remote(exit))
                };
            }
            ctx.clock.sleep(1.0);
        }
    }
}

/// The remote command writing `amount` log bytes from `offset` to `into`.
pub(crate) fn log_chunk(
    backend: &dyn RunBackend,
    root: &str,
    offset: u64,
    amount: u64,
    into: &Path,
) -> Cmd {
    let command = format!(
        "dd if={} bs=64K iflag=skip_bytes,count_bytes skip={offset} count={amount} status=none",
        shell_quote(&format!("{root}/log"))
    );
    backend.remote(&command, 15.0).stdout_file(into)
}

/// Append a fetched chunk to the local log and echo it: to stderr under
/// `--json`, so stdout stays one JSON document.
fn append_chunk(ctx: &Ctx, log: &mut fs::File, chunk: &Path, amount: u64) -> Result<()> {
    let bytes = fs::read(chunk)?;
    if bytes.len() as u64 != amount {
        return Err(Error::msg(
            "Remote log truncated; refusing to lose or duplicate bytes.",
        ));
    }
    log.write_all(&bytes)?;
    if ctx.json() {
        ctx.console.write_err_bytes(&bytes)?;
    } else {
        ctx.console.write_out_bytes(&bytes)?;
    }
    Ok(())
}

fn finish_log(
    ctx: &Ctx,
    backend: &dyn RunBackend,
    root: &str,
    local: &Path,
    size: u64,
) -> Result<()> {
    let path = local.join("log.txt");
    let mut offset = fs::metadata(&path)?.len();
    let mut log = OpenOptions::new().append(true).open(path)?;
    let chunk = tempfile::NamedTempFile::new()?;
    while offset < size && ctx.interrupts() < 2 {
        let amount = (size - offset).min(CHUNK);
        checked_transfer(
            ctx,
            backend,
            &log_chunk(backend, root, offset, amount, chunk.path()),
            2,
            "Final log fetch interrupted.",
        )?;
        append_chunk(ctx, &mut log, chunk.path(), amount)?;
        offset += amount;
    }
    Ok(())
}

/// Only SSH transport failures are retried, a few times; a remote tar error,
/// a definite not-found or an exhausted budget proceeds straight to destroy.
const DOWNLOAD_RETRY_DELAYS: [f64; 3] = [5.0, 15.0, 30.0];

fn download(
    ctx: &Ctx,
    backend: &dyn RunBackend,
    (root, jobdir): &(String, String),
    outputs: &str,
    local: &Path,
    deadline: Timestamp,
    committed: bool,
) -> Result<()> {
    let archive = tempfile::NamedTempFile::new()?;
    let seconds = (deadline.as_second() - ctx.clock.now().as_second()).max(1) as f64;
    let attached = shell_quote(&format!("{root}/attached"));
    let command = format!(
        "tar -C {} -cf - -- {} & p=$!; while kill -0 $p 2>/dev/null; do date +%s >{attached}.$$ && mv -f {attached}.$$ {attached}; sleep 5; done; wait $p",
        shell_quote(jobdir),
        shell_quote(&backend.archive_operand(outputs)),
    );
    let poll = ctx.polling(seconds, 0.0);
    let message = "Results download failed; instance will still be destroyed.";
    for delay in DOWNLOAD_RETRY_DELAYS
        .iter()
        .copied()
        .map(Some)
        .chain([None])
    {
        let remaining = poll.remaining().max(0.1);
        let cmd = committed
            .then(|| backend.output_archive(outputs, remaining))
            .flatten()
            .unwrap_or_else(|| backend.remote(&command, remaining));
        let result = ctx.transfer(&cmd.stdout_file(archive.path()), 2);
        let transport = matches!(result, Ok(Output { code: 255, .. }));
        let error = match backend.remote_result(ctx, result, message) {
            Ok(_) => break,
            Err(error) => error,
        };
        // A missing instance or output Volume will not come back.
        let transport = transport && !matches!(error, Error::Status(ExitCode::NotFound, _));
        let Some(delay) =
            delay.filter(|delay| transport && ctx.interrupts() < 2 && *delay < poll.remaining())
        else {
            return Err(error);
        };
        ctx.eprintln(&format!("{} Retrying download.", error.text()))?;
        poll.pause_for(delay);
    }
    let bytes = run_files::unpack(ctx, archive.path(), local, Path::new(outputs))?;
    ctx.result("downloaded_bytes", Value::Int(bytes as i64));
    ctx.result(
        "outputs_dir",
        Value::str(local.join(outputs).to_string_lossy()),
    );
    Ok(())
}

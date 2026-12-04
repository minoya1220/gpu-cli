//! The launch log: one JSON line per launch attempt of `gpu run` and
//! `gpu job start`, and per `gpu up` instance that answered SSH, in
//! `launches.jsonl` next to `spend.json` (`$XDG_STATE_HOME/gpu/`).
//!
//! A line says where an attempt ran and how it ended, never what it ran: no
//! command, arguments, file names, environment or secrets. Each write is a
//! locked whole-file rename (`atomic_file::update`), so a line is either all
//! there or absent, and it also drops lines older than 30 days. The log is a
//! convenience: a write or read that fails, or a damaged line, is reported
//! once per command and ignored, and never fails or blocks a launch.
//!
//! The log is also gpu's memory of each machine ([`Hosts`]), read in file
//! order:
//! - a machine is bad while its latest `host_failed` line (an attempt that
//!   failed before its job started) is under 24 hours old; a new launch skips
//!   it unless `--retry-bad-hosts`;
//! - a machine is known-good in a mode while its latest start in that mode
//!   (phase `started`, outcome `ok`) is under 7 days old and no
//!   `host_failed` line followed it; a launch that picks its own offer
//!   prefers the cheapest known-good one priced within `known_good_margin`
//!   of the cheapest ([`Preference`]);
//! - `gpu launches --forget MACHINE` appends a `forget` line, and only lines
//!   after a machine's latest `forget` line count for it. Nothing is ever
//!   removed but by the 30-day pruning, which never drops a `forget` line
//!   before the older lines it cancels.
use std::cell::Cell;
use std::path::PathBuf;

use jiff::Timestamp;

use crate::ctx::{Ctx, Env};
use crate::error::{Error, Result};
use crate::provider::Provider;
use crate::pyjson::{self, Dict, Value};
use crate::run::retry::{machine_key, Attempt};
use crate::vast::Mode;

/// Lines older than this are pruned on the next write.
pub(crate) const RETENTION_SECONDS: i64 = 30 * 86400;
/// How long a machine that failed before its job started is skipped.
pub(crate) const BAD_HOST_SECONDS: i64 = 86400;
/// How long a start in a mode makes a machine known-good in that mode.
pub(crate) const KNOWN_GOOD_SECONDS: i64 = 7 * 86400;
/// The `known_good_margin` config default: a known-good machine is preferred
/// at up to 25% above the cheapest eligible offer.
pub(crate) const DEFAULT_MARGIN: f64 = 0.25;
/// The `event` of a line that forgets a machine's earlier lines.
const FORGET: &str = "forget";

pub(crate) fn path(env: &Env) -> PathBuf {
    crate::spend::ledger_path(env).with_file_name("launches.jsonl")
}

/// When a line was written; `None` for a line that does not parse.
fn written(line: &Dict) -> Option<i64> {
    match line.get("time") {
        Some(Value::Str(time)) => time.parse::<Timestamp>().ok().map(|t| t.as_second()),
        _ => None,
    }
}

/// The log as one command sees it. It reports its first problem and stays
/// quiet about the rest.
pub(crate) struct Log {
    path: PathBuf,
    warned: Cell<bool>,
}

/// What a read found: the lines that parse, oldest first, and how many did not.
pub(crate) struct Lines {
    pub(crate) entries: Vec<Dict>,
    pub(crate) damaged: usize,
}

impl Log {
    pub(crate) fn new(ctx: &Ctx) -> Log {
        Log {
            path: path(&ctx.env),
            warned: Cell::new(false),
        }
    }

    fn warn(&self, ctx: &Ctx, problem: &str) {
        if !self.warned.replace(true) {
            let _ = ctx.eprintln(&format!(
                "Launch log {}: {problem}; ignoring it.",
                self.path.display()
            ));
        }
    }

    /// Every line that parses. A missing log is empty; one that cannot be
    /// read is reported and treated as empty.
    pub(crate) fn read(&self, ctx: &Ctx) -> Lines {
        match self.read_strict() {
            Ok(lines) => {
                if lines.damaged > 0 {
                    self.warn(ctx, &format!("{} damaged line(s) skipped", lines.damaged));
                }
                lines
            }
            Err(e) => {
                self.warn(ctx, &format!("cannot be read ({e})"));
                Lines {
                    entries: Vec::new(),
                    damaged: 0,
                }
            }
        }
    }

    /// Every line that parses; a missing log is empty, one that cannot be
    /// read is the error.
    fn read_strict(&self) -> std::io::Result<Lines> {
        let text = match std::fs::read(&self.path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let mut lines = Lines {
            entries: Vec::new(),
            damaged: 0,
        };
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            match pyjson::loads(line).ok().and_then(|v| v.as_dict().cloned()) {
                Some(entry) if written(&entry).is_some() => lines.entries.push(entry),
                _ => lines.damaged += 1,
            }
        }
        Ok(lines)
    }

    /// What the log says about each machine now.
    pub(crate) fn hosts(&self, ctx: &Ctx) -> Hosts {
        Hosts::from_lines(&self.read(ctx).entries, ctx.clock.now().as_second())
    }

    /// Append one attempt, pruning lines older than 30 days. A failure is
    /// reported and otherwise ignored.
    pub(crate) fn record(&self, ctx: &Ctx, line: &Dict) {
        if let Err(error) = self.append(ctx, line) {
            self.warn(ctx, &format!("cannot be written ({})", error.text()));
        }
    }

    /// Append `line`, pruning lines older than 30 days.
    fn append(&self, ctx: &Ctx, line: &Dict) -> Result<()> {
        let now = ctx.clock.now().as_second();
        let text = pyjson::dumps(&Value::Dict(line.clone()), None);
        crate::atomic_file::update(&self.path, |old| {
            let old = String::from_utf8_lossy(old);
            let mut kept = String::new();
            for existing in old.lines().filter(|line| !line.trim().is_empty()) {
                let at = pyjson::loads(existing)
                    .ok()
                    .and_then(|v| v.as_dict().and_then(written));
                // A damaged line is kept: it may be the only record of an attempt.
                if at.is_none_or(|at| at >= now - RETENTION_SECONDS) {
                    kept.push_str(existing);
                    kept.push('\n');
                }
            }
            kept.push_str(&text);
            kept.push('\n');
            Ok(kept.into_bytes())
        })
    }
}

/// What the lines since a machine's latest `forget` line say about it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Machine {
    /// Any attempt on it is on record.
    recorded: bool,
    /// When its latest attempt failed before its job started.
    failed_at: Option<i64>,
    /// When it last started a job or instance in a mode, with no host
    /// failure after: `[container, vm]`.
    started_at: [Option<i64>; 2],
}

fn slot(mode: Mode) -> usize {
    match mode {
        Mode::Container => 0,
        Mode::Vm => 1,
    }
}

impl Machine {
    fn bad(&self, now: i64) -> bool {
        self.failed_at
            .is_some_and(|at| at >= now - BAD_HOST_SECONDS)
    }

    fn known_good(&self, mode: Mode, now: i64) -> bool {
        self.started_at[slot(mode)].is_some_and(|at| at >= now - KNOWN_GOOD_SECONDS)
    }
}

/// One log line as the host memory reads it.
enum Event {
    Forget,
    Attempt {
        /// Its mode; `None` on lines written before the mode was logged,
        /// which then never make a machine known-good.
        mode: Option<Mode>,
        /// It reached `started` and ended `ok`: a `gpu job start` whose job
        /// runs, a `gpu run` whose command exited 0, a `gpu up` instance
        /// that answered SSH.
        started: bool,
        host_failed: bool,
    },
}

/// The machine and event of a line; `None` for a line about no machine
/// (Modal, AMD) or an event this version does not know.
fn event(line: &Dict) -> Option<(String, Event)> {
    let named = |key: &str| line.get(key).is_some_and(|v| !matches!(v, Value::Null));
    if !named("machine_id") && !named("offer_id") {
        return None;
    }
    let mut offer = Dict::new();
    for (from, to) in [("machine_id", "machine_id"), ("offer_id", "id")] {
        if let Some(value) = line.get(from) {
            offer.insert(to, value.clone());
        }
    }
    let machine = machine_key(&offer);
    let text = |key: &str| line.get(key).and_then(Value::as_str);
    match text("event") {
        Some(FORGET) => return Some((machine, Event::Forget)),
        Some(_) => return None,
        None => {}
    }
    let started = text("phase") == Some("started")
        && text("outcome") == Some("ok")
        && text("provider") == Some(Provider::Vast.key());
    Some((
        machine,
        Event::Attempt {
            mode: text("mode").and_then(|m| Mode::try_from(m).ok()),
            started,
            host_failed: line.get("host_failed") == Some(&Value::Bool(true)),
        },
    ))
}

/// What the log says about each machine at `now`.
#[derive(Debug, Default)]
pub(crate) struct Hosts {
    now: i64,
    machines: Vec<(String, Machine)>,
}

impl Hosts {
    /// Fold the lines in file order: an attempt that failed before its job
    /// started ends the machine's known-good starts, a start records itself
    /// in its mode, and a `forget` line starts the machine over.
    pub(crate) fn from_lines(lines: &[Dict], now: i64) -> Hosts {
        let mut hosts = Hosts {
            now,
            machines: Vec::new(),
        };
        for line in lines {
            let (Some(at), Some((machine, event))) = (written(line), event(line)) else {
                continue;
            };
            let index = match hosts.machines.iter().position(|(m, _)| *m == machine) {
                Some(index) => index,
                None => {
                    hosts.machines.push((machine, Machine::default()));
                    hosts.machines.len() - 1
                }
            };
            let state = &mut hosts.machines[index].1;
            match event {
                Event::Forget => *state = Machine::default(),
                Event::Attempt {
                    mode,
                    started,
                    host_failed,
                } => {
                    state.recorded = true;
                    if host_failed {
                        state.failed_at = Some(at);
                        state.started_at = [None; 2];
                    } else if let (true, Some(mode)) = (started, mode) {
                        state.started_at[slot(mode)] = Some(at);
                    }
                }
            }
        }
        hosts
    }

    /// One machine, as `retry::machine_key` names it.
    pub(crate) fn machine(&self, key: &str) -> Machine {
        self.machines
            .iter()
            .find(|(m, _)| m == key)
            .map(|(_, state)| *state)
            .unwrap_or_default()
    }

    /// Machines whose attempt failed before its job started in the last 24
    /// hours.
    pub(crate) fn bad(&self) -> Vec<String> {
        self.machines
            .iter()
            .filter(|(_, state)| state.bad(self.now))
            .map(|(m, _)| m.clone())
            .collect()
    }

    /// Machines that started a job or instance in `mode` in the last 7 days
    /// with no host failure since.
    pub(crate) fn known_good(&self, mode: Mode) -> Vec<String> {
        self.machines
            .iter()
            .filter(|(_, state)| state.known_good(mode, self.now))
            .map(|(m, _)| m.clone())
            .collect()
    }
}

/// `known_good_margin` from config: a number at least 0, the default when
/// absent.
pub(crate) fn margin(cfg: &Dict) -> Result<f64> {
    let margin = match cfg.get("known_good_margin") {
        None => return Ok(DEFAULT_MARGIN),
        Some(Value::Int(n)) => *n as f64,
        Some(Value::Float(f)) => *f,
        Some(_) => f64::NAN,
    };
    if margin.is_finite() && margin >= 0.0 {
        Ok(margin)
    } else {
        Err(Error::msg(
            "Config 'known_good_margin' must be a number at least 0, such as 0.25 (25% above the cheapest offer).",
        ))
    }
}

/// `margin` as a percentage, such as `25%`.
pub(crate) fn margin_text(margin: f64) -> String {
    format!("{}%", crate::pyfmt::general(margin * 100.0))
}

/// How a launch that picks its own offer chooses among the eligible ones.
#[derive(Debug, Clone, Default)]
pub(crate) struct Preference {
    known_good: Vec<String>,
    margin: f64,
}

/// The offer a [`Preference`] took.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Pick {
    pub(crate) index: usize,
    pub(crate) known_good: bool,
}

impl Preference {
    /// No known-good machines: the cheapest offer, as before.
    pub(crate) fn none() -> Preference {
        Preference::default()
    }

    pub(crate) fn new(known_good: Vec<String>, margin: f64) -> Preference {
        Preference { known_good, margin }
    }

    /// The preference for a `mode` launch from config and the log.
    pub(crate) fn load(ctx: &Ctx, cfg: &Dict, mode: Mode) -> Result<Preference> {
        let margin = margin(cfg)?;
        Ok(Preference::new(
            Log::new(ctx).hosts(ctx).known_good(mode),
            margin,
        ))
    }

    pub(crate) fn is_known_good(&self, offer: &Dict) -> bool {
        self.known_good.contains(&machine_key(offer))
    }

    /// Among `offers` (eligible, cheapest first): the cheapest on a
    /// known-good machine whose price is at most the margin above the
    /// cheapest offer's, the earlier one on a tie; else the first offer.
    pub(crate) fn pick(&self, offers: &[Dict]) -> Result<Pick> {
        let mut prices = Vec::with_capacity(offers.len());
        for offer in offers {
            prices.push(crate::vast::offers::offer_price(offer)?);
        }
        let cheapest = prices.iter().copied().fold(f64::INFINITY, f64::min);
        // A hair of slack so a price exactly at the margin is within it.
        let limit = cheapest * (1.0 + self.margin) + 1e-9;
        let mut best: Option<usize> = None;
        for (index, offer) in offers.iter().enumerate() {
            if prices[index] <= limit
                && self.is_known_good(offer)
                && best.is_none_or(|b| prices[index] < prices[b])
            {
                best = Some(index);
            }
        }
        Ok(match best {
            Some(index) => Pick {
                index,
                known_good: true,
            },
            None => Pick {
                index: 0,
                known_good: offers.first().is_some_and(|o| self.is_known_good(o)),
            },
        })
    }

    /// [`pick`](Self::pick), reported: `known_good` in the result, and a
    /// line when it passed over a cheaper offer.
    pub(crate) fn choose(&self, ctx: &Ctx, offers: &[Dict]) -> Result<usize> {
        let pick = self.pick(offers)?;
        if offers.is_empty() {
            return Ok(pick.index);
        }
        ctx.result("known_good", Value::Bool(pick.known_good));
        if pick.index > 0 {
            let offer = &offers[pick.index];
            let price = crate::vast::offers::offer_price(offer)?;
            let cheapest = crate::vast::offers::offer_price(&offers[0])?;
            ctx.eprintln(&format!(
                "Chose known-good machine {} (offer {}, ${}/hr): it started a job or instance in this mode in the last 7 days, and its price is within {} of the cheapest offer (${}/hr). gpu launches --forget {} stops preferring it.",
                machine_key(offer),
                offer.get("id").map(crate::pyfmt::py_str).unwrap_or_default(),
                crate::pyfmt::fixed(price, 3),
                margin_text(self.margin),
                crate::pyfmt::fixed(cheapest, 3),
                machine_key(offer),
            ))?;
        }
        Ok(pick.index)
    }
}

/// One attempt as a log line. Only where it ran and how it ended: nothing
/// from the command, its files or its environment.
pub(crate) fn line(
    ctx: &Ctx,
    owner: Option<String>,
    provider: Provider,
    mode: Mode,
    attempt: &Attempt,
    host_failed: bool,
) -> Dict {
    let Value::Dict(fields) = attempt.to_value() else {
        unreachable!("an attempt is a JSON object")
    };
    let mut line = Dict::new();
    line.insert("time", Value::str(ctx.clock.now().to_string()));
    line.insert("owner", owner.map_or(Value::Null, Value::Str));
    line.insert("provider", Value::str(provider.key()));
    line.insert("mode", Value::str(mode.as_str()));
    for (key, value) in fields.iter() {
        if key == "error" {
            continue;
        }
        line.insert(key.clone(), value.clone());
    }
    line.insert(
        "outcome",
        attempt
            .error
            .as_ref()
            .map_or(Value::str("ok"), |error| Value::str(error.code_name())),
    );
    line.insert("host_failed", Value::Bool(host_failed));
    line
}

/// `gpu launches`: the most recent attempts, newest first.
pub fn list(ctx: &Ctx, limit: usize) -> Result<()> {
    let log = Log::new(ctx);
    let lines = log.read(ctx);
    let recent: Vec<&Dict> = lines.entries.iter().rev().take(limit).collect();
    ctx.result(
        "launches",
        Value::List(recent.iter().map(|e| Value::Dict((*e).clone())).collect()),
    );
    ctx.result("damaged_lines", Value::Int(lines.damaged as i64));
    if ctx.json() {
        return Ok(());
    }
    if recent.is_empty() {
        return ctx.println("No launches recorded.");
    }
    let text = |entry: &Dict, key: &str| match entry.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(value) => crate::pyfmt::py_str(value),
    };
    let money = |entry: &Dict, key: &str, places: usize| match entry.get(key) {
        Some(Value::Float(amount)) => format!("${}", crate::pyfmt::fixed(*amount, places)),
        Some(Value::Int(amount)) => format!("${amount}"),
        _ => String::new(),
    };
    let mut rows = vec![[
        "Time", "Machine", "Location", "GPU", "Price", "Phase", "Outcome", "Cost", "Job",
    ]
    .map(String::from)];
    for entry in &recent {
        rows.push([
            text(entry, "time"),
            text(entry, "machine_id"),
            text(entry, "location"),
            text(entry, "gpu"),
            money(entry, "price_per_hour", 3),
            text(entry, "phase"),
            match entry.get("event") {
                Some(Value::Str(event)) => event.clone(),
                _ => text(entry, "outcome"),
            },
            money(entry, "cost", 4),
            text(entry, "job_id"),
        ]);
    }
    use crate::table::Column::{Left, Plain, Right};
    for row in crate::table::aligned_rows(
        &rows,
        [Left, Left, Left, Left, Right, Left, Left, Right, Plain],
    ) {
        ctx.println(&row)?;
    }
    Ok(())
}

/// `gpu launches --forget MACHINE`: append a `forget` line so the machine's
/// earlier lines no longer make a launch skip or prefer it. Nothing is
/// removed. Unlike a launch, a log that cannot be read or written fails it.
pub fn forget(ctx: &Ctx, machine: i64) -> Result<()> {
    let log = Log::new(ctx);
    let lines = log
        .read_strict()
        .map_err(|e| crate::error::os_error(&e, &log.path))?;
    let now = ctx.clock.now().as_second();
    let state = Hosts::from_lines(&lines.entries, now).machine(&machine.to_string());
    let was_bad = state.bad(now);
    let was_known_good = [Mode::Container, Mode::Vm]
        .into_iter()
        .any(|mode| state.known_good(mode, now));
    ctx.result("machine_id", Value::Int(machine));
    ctx.result("forgotten", Value::Bool(state.recorded));
    ctx.result("was_bad", Value::Bool(was_bad));
    ctx.result("was_known_good", Value::Bool(was_known_good));
    if !state.recorded {
        return ctx.println(&format!(
            "Machine {machine} has no launch record to forget."
        ));
    }
    log.append(ctx, &forget_line(ctx, machine))?;
    let mut was = Vec::new();
    if was_bad {
        was.push("skipped as a bad host");
    }
    if was_known_good {
        was.push("preferred as known good");
    }
    let was = if was.is_empty() {
        String::new()
    } else {
        format!(" It was {}.", was.join(" and "))
    };
    ctx.println(&format!(
        "Forgot machine {machine}: launches no longer skip or prefer it for its earlier attempts, which stay in the log.{was}"
    ))
}

fn forget_line(ctx: &Ctx, machine: i64) -> Dict {
    let mut line = Dict::new();
    line.insert("time", Value::str(ctx.clock.now().to_string()));
    line.insert("event", Value::str(FORGET));
    line.insert("machine_id", Value::Int(machine));
    line
}

/// Log lines for tests, written as gpu writes them.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    fn at(seconds: i64) -> Value {
        Value::str(Timestamp::from_second(seconds).unwrap().to_string())
    }

    fn attempt(seconds: i64, machine: i64, mode: Mode, phase: &str, outcome: &str) -> Dict {
        let mut line = Dict::new();
        line.insert("time", at(seconds));
        line.insert("owner", Value::Null);
        line.insert("provider", Value::str("vast"));
        line.insert("mode", Value::str(mode.as_str()));
        line.insert("machine_id", Value::Int(machine));
        line.insert("offer_id", Value::Int(machine - 10));
        line.insert("phase", Value::str(phase));
        line.insert("outcome", Value::str(outcome));
        line.insert("host_failed", Value::Bool(outcome != "ok"));
        line
    }

    /// An attempt that started its job on `machine` at `seconds`.
    pub(crate) fn started(seconds: i64, machine: i64, mode: Mode) -> Dict {
        attempt(seconds, machine, mode, "started", "ok")
    }

    /// An attempt whose host failed before its job started.
    pub(crate) fn failed(seconds: i64, machine: i64, mode: Mode) -> Dict {
        attempt(seconds, machine, mode, "booting", "wait_timeout")
    }

    pub(crate) fn forgot(seconds: i64, machine: i64) -> Dict {
        let mut line = Dict::new();
        line.insert("time", at(seconds));
        line.insert("event", Value::str(FORGET));
        line.insert("machine_id", Value::Int(machine));
        line
    }

    /// Append `lines` to the log, as written.
    pub(crate) fn seed(env: &Env, lines: &[Dict]) {
        let path = path(env);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut text = std::fs::read_to_string(&path).unwrap_or_default();
        for line in lines {
            text.push_str(&pyjson::dumps(&Value::Dict(line.clone()), None));
            text.push('\n');
        }
        std::fs::write(&path, text).unwrap();
    }

    /// Every line of the log that parses.
    pub(crate) fn lines(env: &Env) -> Vec<Dict> {
        std::fs::read_to_string(path(env))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| pyjson::loads(line).ok()?.as_dict().cloned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{failed, forgot, started};
    use super::*;
    use crate::vast::Mode::{Container, Vm};

    const NOW: i64 = 1_800_000_000;
    const DAY: i64 = 86400;

    fn hosts(lines: &[Dict]) -> Hosts {
        Hosts::from_lines(lines, NOW)
    }

    #[test]
    fn a_host_failure_is_bad_for_a_day_and_ends_known_good_in_every_mode() {
        let h = hosts(&[
            started(NOW - 3 * DAY, 11, Vm),
            started(NOW - 3 * DAY, 11, Container),
            failed(NOW - DAY + 60, 11, Container),
        ]);
        assert_eq!(h.bad(), ["11"]);
        assert!(h.known_good(Vm).is_empty() && h.known_good(Container).is_empty());
        let h = hosts(&[failed(NOW - DAY - 1, 11, Container)]);
        assert!(h.bad().is_empty());
    }

    #[test]
    fn a_start_is_known_good_for_seven_days_in_its_own_mode() {
        let h = hosts(&[
            started(NOW - 7 * DAY, 11, Vm),
            started(NOW - 7 * DAY - 1, 12, Vm),
            started(NOW - DAY, 13, Container),
        ]);
        assert_eq!(h.known_good(Vm), ["11"]);
        assert_eq!(h.known_good(Container), ["13"]);
        // A start after a failure counts again, though the failure still skips.
        let h = hosts(&[failed(NOW - 60, 11, Vm), started(NOW - 30, 11, Vm)]);
        assert_eq!(h.known_good(Vm), ["11"]);
        assert_eq!(h.bad(), ["11"]);
    }

    #[test]
    fn only_lines_after_the_latest_forget_count() {
        let h = hosts(&[
            failed(NOW - 60, 11, Vm),
            started(NOW - 60, 12, Vm),
            forgot(NOW - 30, 11),
            forgot(NOW - 30, 12),
        ]);
        assert!(h.bad().is_empty() && h.known_good(Vm).is_empty());
        assert!(!h.machine("11").recorded);
        let h = hosts(&[forgot(NOW - 30, 12), started(NOW - 10, 12, Vm)]);
        assert_eq!(h.known_good(Vm), ["12"]);
        // File order decides, not the times written.
        let h = hosts(&[started(NOW - 10, 12, Vm), forgot(NOW - 30, 12)]);
        assert!(h.known_good(Vm).is_empty());
    }

    #[test]
    fn lines_without_a_mode_a_machine_or_a_known_event_never_make_a_machine_known_good() {
        let mut legacy = started(NOW - 60, 11, Vm);
        legacy.remove("mode");
        let mut modal = started(NOW - 60, 12, Vm);
        modal.insert("machine_id", Value::Null);
        modal.insert("offer_id", Value::Null);
        let mut future = forgot(NOW - 30, 11);
        future.insert("event", Value::str("something_new"));
        let mut lost = started(NOW - 60, 13, Vm);
        lost.insert("outcome", Value::str("instance_lost"));
        let mut other = started(NOW - 60, 14, Vm);
        other.insert("provider", Value::str("modal"));
        let h = hosts(&[legacy.clone(), modal, future, lost, other]);
        assert!(h.known_good(Vm).is_empty() && h.known_good(Container).is_empty());
        // A failure on a line without a mode still skips the machine.
        let mut legacy_failure = failed(NOW - 60, 15, Vm);
        legacy_failure.remove("mode");
        assert_eq!(hosts(&[legacy_failure]).bad(), ["15"]);
    }

    #[test]
    fn the_margin_is_a_number_at_least_zero() {
        let cfg = |text: &str| crate::testing::dict(text);
        assert_eq!(margin(&cfg("{}")).unwrap(), DEFAULT_MARGIN);
        assert_eq!(margin(&cfg(r#"{"known_good_margin": 0}"#)).unwrap(), 0.0);
        assert_eq!(margin(&cfg(r#"{"known_good_margin": 1}"#)).unwrap(), 1.0);
        assert_eq!(margin(&cfg(r#"{"known_good_margin": 0.1}"#)).unwrap(), 0.1);
        for bad in ["-1", "-0.01", "\"0.25\"", "true", "null", "[]", "1e999"] {
            let text = format!(r#"{{"known_good_margin": {bad}}}"#);
            assert!(margin(&cfg(&text)).is_err(), "{bad}");
        }
        assert_eq!(margin_text(0.25), "25%");
        assert_eq!(margin_text(0.125), "12.5%");
    }

    fn offers(prices: &[f64]) -> Vec<Dict> {
        prices
            .iter()
            .enumerate()
            .map(|(n, price)| {
                let mut offer = Dict::new();
                offer.insert("id", Value::Int(n as i64 + 1));
                offer.insert("machine_id", Value::Int(n as i64 + 11));
                offer.insert("dph_total", Value::Float(*price));
                offer
            })
            .collect()
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(1000))]

        /// The pick is the first offer unless a known-good one is priced
        /// within the margin of the cheapest; then it is the cheapest such
        /// one, never dearer than the cheapest times one plus the margin.
        #[test]
        fn the_pick_is_the_cheapest_known_good_offer_within_the_margin(
            cents in proptest::collection::vec(1u32..200, 1..8),
            good in proptest::collection::vec(proptest::bool::ANY, 8),
            margin_pct in 0u32..100,
        ) {
            let mut cents = cents;
            cents.sort_unstable();
            let prices: Vec<f64> = cents.iter().map(|c| f64::from(*c) / 100.0).collect();
            let offers = offers(&prices);
            let margin = f64::from(margin_pct) / 100.0;
            let known: Vec<String> = (0..prices.len())
                .filter(|n| good[*n])
                .map(|n| (n + 11).to_string())
                .collect();
            let pick = Preference::new(known, margin).pick(&offers).unwrap();
            let limit = prices[0] * (1.0 + margin) + 1e-9;
            let eligible: Vec<usize> = (0..prices.len())
                .filter(|n| good[*n] && prices[*n] <= limit)
                .collect();
            match eligible.first() {
                Some(first) => {
                    proptest::prop_assert_eq!(pick.index, *first);
                    proptest::prop_assert!(pick.known_good);
                    proptest::prop_assert!(prices[pick.index] <= limit);
                }
                None => {
                    proptest::prop_assert_eq!(pick.index, 0);
                    proptest::prop_assert_eq!(pick.known_good, good[0]);
                }
            }
            // Without known-good machines the pick is always the cheapest.
            proptest::prop_assert_eq!(Preference::none().pick(&offers).unwrap().index, 0);
        }
    }
}

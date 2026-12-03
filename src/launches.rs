//! The launch log: one JSON line per launch attempt of `gpu run` and
//! `gpu job start`, in `launches.jsonl` next to `spend.json`
//! (`$XDG_STATE_HOME/gpu/`).
//!
//! A line says where an attempt ran and how it ended, never what it ran: no
//! command, arguments, file names, environment or secrets. Each write is a
//! locked whole-file rename (`atomic_file::update`), so a line is either all
//! there or absent, and it also drops lines older than 30 days. The log is a
//! convenience: a write or read that fails, or a damaged line, is reported
//! once per command and ignored, and never fails or blocks a launch.
//!
//! A new launch skips machines whose attempt failed before its job started
//! (`host_failed`) in the last 24 hours, unless `--retry-bad-hosts`.
use std::cell::Cell;
use std::path::PathBuf;

use jiff::Timestamp;

use crate::ctx::{Ctx, Env};
use crate::error::Result;
use crate::provider::Provider;
use crate::pyjson::{self, Dict, Value};
use crate::run::retry::Attempt;

/// Lines older than this are pruned on the next write.
pub(crate) const RETENTION_SECONDS: i64 = 30 * 86400;
/// How long a machine that failed before its job started is skipped.
pub(crate) const BAD_HOST_SECONDS: i64 = 86400;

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
        let text = match std::fs::read(&self.path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                self.warn(ctx, &format!("cannot be read ({e})"));
                return Lines {
                    entries: Vec::new(),
                    damaged: 0,
                };
            }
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
        if lines.damaged > 0 {
            self.warn(ctx, &format!("{} damaged line(s) skipped", lines.damaged));
        }
        lines
    }

    /// Machines whose attempt failed before its job started in the last 24
    /// hours, as `retry::machine_key` names them.
    pub(crate) fn bad_machines(&self, ctx: &Ctx) -> Vec<String> {
        let since = ctx.clock.now().as_second() - BAD_HOST_SECONDS;
        let mut machines: Vec<String> = Vec::new();
        for entry in self.read(ctx).entries {
            if entry.get("host_failed") != Some(&Value::Bool(true))
                || written(&entry).is_none_or(|at| at < since)
            {
                continue;
            }
            let key = crate::run::retry::machine_key(&{
                let mut offer = Dict::new();
                for (from, to) in [("machine_id", "machine_id"), ("offer_id", "id")] {
                    if let Some(value) = entry.get(from) {
                        offer.insert(to, value.clone());
                    }
                }
                offer
            });
            if !machines.contains(&key) {
                machines.push(key);
            }
        }
        machines
    }

    /// Append one attempt, pruning lines older than 30 days. A failure is
    /// reported and otherwise ignored.
    pub(crate) fn record(&self, ctx: &Ctx, line: &Dict) {
        let now = ctx.clock.now().as_second();
        let text = pyjson::dumps(&Value::Dict(line.clone()), None);
        let outcome: Result<()> = crate::atomic_file::update(&self.path, |old| {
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
        });
        if let Err(error) = outcome {
            self.warn(ctx, &format!("cannot be written ({})", error.text()));
        }
    }
}

/// One attempt as a log line. Only where it ran and how it ended: nothing
/// from the command, its files or its environment.
pub(crate) fn line(
    ctx: &Ctx,
    owner: Option<String>,
    provider: Provider,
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
            text(entry, "outcome"),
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

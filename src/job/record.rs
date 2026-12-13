//! The job record: what `gpu job start` saved, and what later commands
//! learned about the job, its instance and its outputs.
//!
//! The state is three separate fields, each of which only moves forward:
//! what the supervisor reported ([`Job`]), whether the instance still exists
//! ([`Instance`]) and whether the outputs were downloaded ([`Outputs`]). The
//! state label that `status` and `ls` print is computed from them
//! ([`Record::state`]) and never stored. Two copies of a record merge by
//! taking the later value of each field, so a command working from an older
//! copy cannot undo what another command saved.
use std::path::PathBuf;

use jiff::Timestamp;

use crate::pyjson::{Dict, Value};
use crate::vast::Mode;

use super::valid_id;

pub(crate) const BOOTING: &str = "booting";
pub(crate) const RUNNING: &str = "running";
pub(crate) const SUCCEEDED: &str = "succeeded";
pub(crate) const FAILED: &str = "failed";
pub(crate) const CANCELLED: &str = "cancelled";
pub(crate) const EXPIRED: &str = "expired";
pub(crate) const LOST: &str = "lost";
/// A destroy was asked for and not confirmed: the instance may still bill.
pub(crate) const DESTROYING: &str = "destroying";

/// The record format this version writes. Version 1 (or no version) is the
/// earlier shape with a state string and flags, and version 2 has no
/// `mode`; both are still read, as container jobs. Version 3 adds `mode`.
const VERSION: i64 = 3;

/// How the job's command ended, as its supervisor reported it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Exit {
    pub(crate) code: i32,
    pub(crate) timed_out: bool,
}

/// What the job's supervisor last reported. Ordered: `Booting < Running <
/// SupervisorLost < Exited < Cancelled`, and a later value never gives way
/// to an earlier one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Job {
    Booting,
    Running,
    /// The supervisor process is gone, so the job will not finish.
    SupervisorLost,
    Exited(Exit),
    /// `gpu job cancel` stopped it, keeping an exit the supervisor reported.
    Cancelled(Option<Exit>),
}

impl Job {
    fn rank(self) -> u8 {
        match self {
            Job::Booting => 0,
            Job::Running => 1,
            Job::SupervisorLost => 2,
            Job::Exited(_) => 3,
            Job::Cancelled(_) => 4,
        }
    }

    pub(crate) fn exit(self) -> Option<Exit> {
        match self {
            Job::Exited(exit) => Some(exit),
            Job::Cancelled(exit) => exit,
            _ => None,
        }
    }

    /// The supervisor reported an end: the job runs nothing any more.
    pub(crate) fn ended(self) -> bool {
        self.rank() >= Job::SupervisorLost.rank()
    }

    /// The later of two reports. A cancelled job keeps an exit either side
    /// recorded; otherwise the higher rank wins, and on a tie the first.
    pub(crate) fn later(self, other: Job) -> Job {
        match (self, other) {
            (Job::Cancelled(mine), other) | (other, Job::Cancelled(mine)) => {
                Job::Cancelled(mine.or(other.exit()))
            }
            (mine, other) if other.rank() > mine.rank() => other,
            (mine, _) => mine,
        }
    }
}

/// What is known about the instance. Ordered: `Up < Stopped < Destroying <
/// Gone`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Instance {
    Up,
    /// Vast reports it stopped or exited: it runs nothing but still bills.
    Stopped,
    /// A destroy was asked for and not confirmed. `gpu job outputs`,
    /// `cancel` and `ls` retry it.
    Destroying,
    /// It no longer exists; billing stopped at `at`.
    Gone {
        at: i64,
    },
}

impl Instance {
    fn rank(self) -> u8 {
        match self {
            Instance::Up => 0,
            Instance::Stopped => 1,
            Instance::Destroying => 2,
            Instance::Gone { .. } => 3,
        }
    }

    /// The later of two; of two `Gone`, the earlier time billing stopped.
    pub(crate) fn later(self, other: Instance) -> Instance {
        match (self, other) {
            (Instance::Gone { at: a }, Instance::Gone { at: b }) => Instance::Gone { at: a.min(b) },
            (mine, other) if other.rank() > mine.rank() => other,
            (mine, _) => mine,
        }
    }

    pub(crate) fn gone(self) -> bool {
        matches!(self, Instance::Gone { .. })
    }
}

/// Whether `gpu job outputs` downloaded the outputs. `Pending < Collected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Outputs {
    Pending,
    Collected,
}

/// What `gpu job start` saved: everything a later process needs to find, read,
/// collect and destroy the job without the flags it started with.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Record {
    pub(crate) job_id: String,
    pub(crate) provider: String,
    /// The provider's instance ID.
    pub(crate) instance: String,
    pub(crate) owner: Option<String>,
    pub(crate) gpu: Option<String>,
    pub(crate) command: Vec<String>,
    /// The git repository and exact commit the code came from, if any.
    pub(crate) source: Option<crate::source::SourceInfo>,
    pub(crate) rate: f64,
    pub(crate) created_at: i64,
    pub(crate) expires_at: i64,
    pub(crate) linger: i64,
    /// The outputs folder, relative to the job directory.
    pub(crate) outputs: String,
    pub(crate) local: PathBuf,
    pub(crate) root: String,
    pub(crate) jobdir: String,
    /// Whether the instance is a container or a VM.
    pub(crate) mode: Mode,
    pub(crate) job: Job,
    pub(crate) instance_state: Instance,
    pub(crate) collection: Outputs,
    /// When each launch phase was reached, as far as known. Optional in
    /// every version: a record without it has no timings.
    pub(crate) timings: crate::run::timings::Timings,
}

impl Record {
    pub(crate) fn collected(&self) -> bool {
        self.collection == Outputs::Collected
    }

    /// No instance is left to bill or to ask.
    pub(crate) fn done(&self) -> bool {
        self.instance_state.gone()
    }

    /// When the instance stopped billing, once known.
    pub(crate) fn ended_at(&self) -> Option<i64> {
        match self.instance_state {
            Instance::Gone { at } => Some(at),
            _ => None,
        }
    }

    /// The state label `status` and `ls` print, from the three fields.
    /// An instance that is gone or going is never labelled booting or
    /// running, and a destroy still owed is never labelled ended.
    pub(crate) fn state(&self) -> &'static str {
        if self.instance_state == Instance::Destroying {
            return DESTROYING;
        }
        if let Job::Cancelled(_) = self.job {
            return CANCELLED;
        }
        if let Instance::Gone { at } = self.instance_state {
            // Outputs that were never collected are gone with the instance.
            if !self.collected() || !self.job.ended() {
                return if at >= self.expires_at.saturating_sub(60) {
                    EXPIRED
                } else {
                    LOST
                };
            }
        }
        match self.job {
            Job::Exited(exit) if exit.code == 0 => SUCCEEDED,
            Job::Exited(_) => FAILED,
            Job::SupervisorLost => LOST,
            _ if self.instance_state == Instance::Stopped => LOST,
            Job::Booting => BOOTING,
            _ => RUNNING,
        }
    }

    /// Keep what another command already recorded: each field takes the
    /// later of the two copies, so a command working from an older copy
    /// never undoes an exit, a cancel, a destroy or a collection.
    pub(crate) fn merge(&mut self, stored: &Record) {
        self.job = self.job.later(stored.job);
        self.instance_state = self.instance_state.later(stored.instance_state);
        self.collection = self.collection.max(stored.collection);
        self.timings.merge(&stored.timings);
    }

    pub(crate) fn deadline(&self) -> crate::error::Result<Timestamp> {
        Timestamp::from_second(self.expires_at)
            .map_err(|_| crate::error::Error::msg("Invalid job expiry."))
    }

    /// Seconds the instance has billed: until it was destroyed, else until
    /// now. Saturates, so a damaged record with extreme times cannot overflow.
    pub(crate) fn elapsed(&self, now: i64) -> i64 {
        self.ended_at()
            .unwrap_or(now)
            .saturating_sub(self.created_at)
            .max(0)
    }

    /// Compute estimate at the rented hourly price; billing stops at destroy.
    pub(crate) fn cost(&self, now: i64) -> f64 {
        self.rate * self.elapsed(now) as f64 / 3600.0
    }

    pub(crate) fn to_value(&self) -> Value {
        let text = |value: &Option<String>| value.as_deref().map_or(Value::Null, Value::str);
        let mut d = Dict::new();
        d.insert("version", Value::Int(VERSION));
        d.insert("job_id", Value::str(&self.job_id));
        d.insert("provider", Value::str(&self.provider));
        d.insert("instance", Value::str(&self.instance));
        d.insert("owner", text(&self.owner));
        d.insert("gpu", text(&self.gpu));
        d.insert(
            "command",
            Value::List(self.command.iter().map(Value::str).collect()),
        );
        self.insert_source(&mut d);
        d.insert("price_per_hour", Value::Float(self.rate));
        d.insert("created_at", Value::Int(self.created_at));
        d.insert("expires_at", Value::Int(self.expires_at));
        d.insert("linger_seconds", Value::Int(self.linger));
        d.insert("outputs", Value::str(&self.outputs));
        d.insert("local_dir", Value::str(self.local.to_string_lossy()));
        d.insert("remote_root", Value::str(&self.root));
        d.insert("remote_jobdir", Value::str(&self.jobdir));
        d.insert("mode", Value::str(self.mode.as_str()));
        let (job, exit) = match self.job {
            Job::Booting => ("booting", None),
            Job::Running => ("running", None),
            Job::SupervisorLost => ("supervisor_lost", None),
            Job::Exited(exit) => ("exited", Some(exit)),
            Job::Cancelled(exit) => ("cancelled", exit),
        };
        d.insert("job", Value::str(job));
        d.insert(
            "exit_code",
            exit.map_or(Value::Null, |e| Value::Int(e.code.into())),
        );
        d.insert("timed_out", Value::Bool(exit.is_some_and(|e| e.timed_out)));
        d.insert(
            "instance_state",
            Value::str(match self.instance_state {
                Instance::Up => "up",
                Instance::Stopped => "stopped",
                Instance::Destroying => "destroying",
                Instance::Gone { .. } => "gone",
            }),
        );
        d.insert("ended_at", self.ended_at().map_or(Value::Null, Value::Int));
        d.insert("outputs_collected", Value::Bool(self.collected()));
        d.insert("timings", self.timings.to_record());
        Value::Dict(d)
    }

    pub(crate) fn insert_source(&self, d: &mut Dict) {
        if let Some(source) = &self.source {
            d.insert("source_repo", Value::str(&source.repo));
            d.insert("source_ref", Value::str(&source.git_ref));
            d.insert("source_commit", Value::str(&source.commit));
        }
    }

    /// A record of either version, or `None` when it is damaged.
    pub(crate) fn from_value(value: &Value) -> Option<Record> {
        let d = value.as_dict()?;
        let text = |key: &str| d.get(key).and_then(Value::as_str).map(String::from);
        let int = |key: &str| match d.get(key) {
            Some(Value::Int(v)) => Some(*v),
            _ => None,
        };
        let flag = |key: &str| matches!(d.get(key), Some(Value::Bool(true)));
        let rate = match d.get("price_per_hour")? {
            Value::Float(v) => *v,
            Value::Int(v) => *v as f64,
            _ => return None,
        };
        let Some(Value::List(command)) = d.get("command") else {
            return None;
        };
        let exit = int("exit_code")
            .and_then(|c| i32::try_from(c).ok())
            .map(|code| Exit {
                code,
                timed_out: flag("timed_out"),
            });
        let collection = if flag("outputs_collected") {
            Outputs::Collected
        } else {
            Outputs::Pending
        };
        let linger = int("linger_seconds")?;
        let expires_at = int("expires_at")?;
        let version = version(value)?;
        // Before version 3 every job ran in a container; from 3 the mode is
        // required, so a damaged one is never read as a container.
        let mode = if version < 3 {
            Mode::Container
        } else {
            Mode::try_from(text("mode")?.as_str()).ok()?
        };
        let (job, instance_state) = match version {
            1 => from_flags(
                &text("state")?,
                exit,
                flag("destroyed").then(|| int("ended_at").unwrap_or(expires_at)),
                collection,
                linger,
            )?,
            _ => {
                let job = match (text("job")?.as_str(), exit) {
                    ("booting", None) => Job::Booting,
                    ("running", None) => Job::Running,
                    ("supervisor_lost", None) => Job::SupervisorLost,
                    ("exited", Some(exit)) => Job::Exited(exit),
                    ("cancelled", exit) => Job::Cancelled(exit),
                    _ => return None,
                };
                let instance_state = match text("instance_state")?.as_str() {
                    "up" => Instance::Up,
                    "stopped" => Instance::Stopped,
                    "destroying" => Instance::Destroying,
                    "gone" => Instance::Gone {
                        at: int("ended_at")?,
                    },
                    _ => return None,
                };
                (job, instance_state)
            }
        };
        let record = Record {
            job_id: text("job_id")?,
            provider: text("provider")?,
            instance: text("instance")?,
            owner: text("owner"),
            gpu: text("gpu"),
            command: command
                .iter()
                .map(|c| c.as_str().map(String::from))
                .collect::<Option<_>>()?,
            source: match (
                text("source_repo"),
                text("source_ref"),
                text("source_commit"),
            ) {
                (Some(repo), Some(git_ref), Some(commit)) => Some(crate::source::SourceInfo {
                    repo,
                    git_ref,
                    commit,
                }),
                _ => None,
            },
            rate,
            created_at: int("created_at")?,
            expires_at,
            linger,
            outputs: text("outputs")?,
            local: PathBuf::from(text("local_dir")?),
            root: text("remote_root")?,
            jobdir: text("remote_jobdir")?,
            mode,
            job,
            instance_state,
            collection,
            timings: crate::run::timings::Timings::from_record(d.get("timings")),
        };
        (valid_id(&record.job_id) && rate.is_finite() && rate >= 0.0).then_some(record)
    }

    pub(crate) fn entry(&self, now: i64) -> Dict {
        let exit = self.job.exit();
        let mut d = Dict::new();
        d.insert("job_id", Value::str(&self.job_id));
        d.insert("state", Value::str(self.state()));
        d.insert(
            "exit_code",
            exit.map_or(Value::Null, |e| Value::Int(e.code.into())),
        );
        d.insert("timed_out", Value::Bool(exit.is_some_and(|e| e.timed_out)));
        d.insert("elapsed_seconds", Value::Int(self.elapsed(now)));
        d.insert("cost_usd", Value::Float(self.cost(now)));
        d.insert("price_per_hour", Value::Float(self.rate));
        d.insert("provider", Value::str(&self.provider));
        d.insert("mode", Value::str(self.mode.as_str()));
        d.insert("id", Value::str(&self.instance));
        d.insert(
            "owner",
            self.owner.as_deref().map_or(Value::Null, Value::str),
        );
        d.insert("gpu", self.gpu.as_deref().map_or(Value::Null, Value::str));
        d.insert(
            "expires_at",
            Value::str(
                Timestamp::from_second(self.expires_at)
                    .map(|t| t.to_string())
                    .unwrap_or_default(),
            ),
        );
        d.insert("outputs_collected", Value::Bool(self.collected()));
        d.insert("destroyed", Value::Bool(self.done()));
        d.insert(
            "destroy_pending",
            Value::Bool(self.instance_state == Instance::Destroying),
        );
        d.insert(
            "outputs_dir",
            if self.collected() {
                Value::str(self.local.join(&self.outputs).to_string_lossy())
            } else {
                Value::Null
            },
        );
        d.insert("results_dir", Value::str(self.local.to_string_lossy()));
        d.insert(
            "command",
            Value::List(self.command.iter().map(Value::str).collect()),
        );
        self.insert_source(&mut d);
        d.insert("timings", self.timings.to_value());
        d
    }
}

/// The record's format version: 1 when absent. `None` for a version this
/// build does not know.
pub(crate) fn version(value: &Value) -> Option<i64> {
    match value.as_dict()?.get("version") {
        None => Some(1),
        Some(Value::Int(v)) if (1..=VERSION).contains(v) => Some(*v),
        _ => None,
    }
}

/// A version 1 record's state string and flags as the typed fields.
///
/// Version 1 saved `cancelled` before it destroyed and kept it when the
/// destroy failed, and saved `collected` when a destroy after the download
/// failed. Both are read as a destroy still owed, so the next `gpu job
/// outputs`, `cancel` or `ls` retries it.
fn from_flags(
    state: &str,
    exit: Option<Exit>,
    gone_at: Option<i64>,
    collection: Outputs,
    linger: i64,
) -> Option<(Job, Instance)> {
    let job = match (state, exit) {
        ("cancelled", exit) => Job::Cancelled(exit),
        (_, Some(exit)) => Job::Exited(exit),
        ("booting", None) => Job::Booting,
        // A destroyed record that read `running` was left so by a stale
        // save (INV-1); the instance is gone either way.
        ("running" | "expired", None) => Job::Running,
        ("lost", None) => Job::SupervisorLost,
        _ => return None,
    };
    let instance = match gone_at {
        Some(at) => Instance::Gone { at },
        None if matches!(job, Job::Cancelled(_)) => Instance::Destroying,
        None if collection == Outputs::Collected && linger == 0 => Instance::Destroying,
        None => Instance::Up,
    };
    Some((job, instance))
}

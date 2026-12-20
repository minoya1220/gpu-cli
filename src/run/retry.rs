//! Retrying a launch on another machine when its host fails before the
//! user's command starts.
//!
//! A failed attempt is retried only when all of these hold:
//! - gpu chose the offer itself (`--yes`, no `--offer`) on Vast;
//! - the attempt owned an instance and had not sent the start request
//!   (`Stage::Booting` or `Stage::Uploading`), so the command never ran;
//! - the failure came from the host: it never answered SSH, stayed loading,
//!   vanished, dropped the connection while arming expiry or uploading,
//!   loaded the image but never started a VM, or could not create it. An
//!   image Vast cannot pull fails on every host, so it is not retried.
//!   Refusals, provider rejections, provider API trouble and cancellation
//!   are never retried;
//! - the failed instance's destroy was confirmed, so no two attempts ever
//!   bill at once.
//!
//! Each retry searches again with the same flags and caps, without every
//! machine that already failed in this launch.
use crate::error::{Error, ExitCode};
use crate::pyfmt::py_str;
use crate::pyjson::{Dict, Value};
use crate::run::Stage;

/// Retries a launch makes by default after its first attempt.
pub(crate) const DEFAULT_RETRIES: u32 = 2;

/// Whether an attempt that ended at `stage` with `error` failed because of
/// its host, before the user's command could start.
pub(crate) fn host_failed_before_start(stage: &Stage, error: &Error) -> bool {
    if !matches!(stage, Stage::Booting(_) | Stage::Uploading(_)) || error.is_rejection() {
        return false;
    }
    match error {
        Error::Status(ExitCode::LaunchFailed, _) => error.is_host_failure(),
        Error::Status(code, _) => matches!(
            code,
            ExitCode::WaitTimeout | ExitCode::NotFound | ExitCode::InstanceLost
        ),
        // A remote step (SSH probe, expiry arming, upload) failed.
        Error::Msg(_) | Error::Remote(_) => true,
        Error::ProviderUnavailable(_)
        | Error::Timeout(_)
        | Error::Interrupted(_)
        | Error::Cancelled(_)
        | Error::Usage(_) => false,
    }
}

/// The machine an offer runs on; the offer itself when Vast names no machine.
pub(crate) fn machine_key(offer: &Dict) -> String {
    match offer.get("machine_id") {
        Some(machine) if !matches!(machine, Value::Null) => py_str(machine),
        _ => format!("offer:{}", offer.get("id").map(py_str).unwrap_or_default()),
    }
}

/// `offers` without those on an excluded machine, in the same order.
pub(crate) fn without(offers: Vec<Dict>, excluded: &[String]) -> Vec<Dict> {
    offers
        .into_iter()
        .filter(|offer| !excluded.contains(&machine_key(offer)))
        .collect()
}

/// One launch attempt, as reported afterwards.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Attempt {
    /// The offer it rented, when the provider has offers (Vast).
    pub(crate) offer: Option<Dict>,
    pub(crate) rate: f64,
    pub(crate) stage: Stage,
    /// Why it failed; `None` when it succeeded.
    pub(crate) error: Option<Error>,
    /// From create to the confirmed destroy; `None` while the instance
    /// lives or when its destroy is not confirmed.
    pub(crate) billed_seconds: Option<i64>,
    /// The job record a started `gpu job start` saved.
    pub(crate) job_id: Option<String>,
    /// The results folder whose `result.json` is still to be written, once
    /// the attempt was cleaned up.
    pub(crate) results: Option<std::path::PathBuf>,
}

impl Attempt {
    pub(crate) fn machine(&self) -> Option<String> {
        self.offer.as_ref().map(machine_key)
    }

    /// What the attempt cost: its rate over its billed time, once known.
    pub(crate) fn cost(&self) -> Option<f64> {
        self.billed_seconds
            .map(|seconds| crate::spend::at_rate(self.rate, seconds))
    }

    fn offer_field(&self, key: &str) -> Value {
        self.offer
            .as_ref()
            .and_then(|offer| offer.get(key))
            .cloned()
            .unwrap_or(Value::Null)
    }

    /// The attempt as one entry of the JSON `attempts` list.
    pub(crate) fn to_value(&self) -> Value {
        let mut entry = Dict::new();
        entry.insert("machine_id", self.offer_field("machine_id"));
        entry.insert("offer_id", self.offer_field("id"));
        entry.insert("id", self.stage.id().map_or(Value::Null, Value::str));
        entry.insert("gpu", self.offer_field("gpu_name"));
        entry.insert("location", self.offer_field("geolocation"));
        entry.insert("price_per_hour", Value::Float(self.rate));
        entry.insert("phase", Value::str(self.stage.name()));
        entry.insert(
            "error",
            self.error
                .as_ref()
                .map_or(Value::Null, |error| Value::str(error.code_name())),
        );
        entry.insert(
            "billed_seconds",
            self.billed_seconds.map_or(Value::Null, Value::Int),
        );
        entry.insert("cost", self.cost().map_or(Value::Null, Value::Float));
        entry.insert(
            "job_id",
            self.job_id.as_deref().map_or(Value::Null, Value::str),
        );
        Value::Dict(entry)
    }

    /// One line for a failed attempt: where it ran, how far it got, why it
    /// failed and what it cost. `n` counts from 1.
    pub(crate) fn summary(&self, n: usize) -> String {
        let mut host = match self.machine() {
            Some(machine) if !machine.starts_with("offer:") => format!("machine {machine}"),
            _ => format!("offer {}", py_str(&self.offer_field("id"))),
        };
        if let Value::Str(location) = self.offer_field("geolocation") {
            host.push_str(&format!(" in {location}"));
        }
        let why = self.error.as_ref().map_or("", Error::text);
        let why = why.lines().next().unwrap_or("").trim_end_matches('.');
        let mut why: String = why.chars().take(160).collect();
        if why.is_empty() {
            why = self.error.as_ref().map_or("", Error::code_name).into();
        }
        let cost = match (self.billed_seconds, self.cost()) {
            (Some(seconds), Some(cost)) => {
                format!("billed {seconds} s, ${}", crate::pyfmt::fixed(cost, 4))
            }
            _ => "bill unknown".into(),
        };
        format!(
            "Attempt {n} failed before the command started, {} on {host} at ${}/hr: {why}. It was destroyed; {cost}.",
            self.stage.name(),
            crate::pyfmt::fixed(self.rate, 3),
        )
    }
}

/// The JSON `attempts` list.
pub(crate) fn report(attempts: &[Attempt]) -> Value {
    Value::List(attempts.iter().map(Attempt::to_value).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_host_failures_after_create_and_before_start_are_retried() {
        let id = || "123".to_string();
        let timeout = Error::status(ExitCode::WaitTimeout, "boot");
        let upload = Error::msg("Upload failed; instance will be destroyed. Exit status 255.");
        for stage in [Stage::Booting(id()), Stage::Uploading(id())] {
            assert!(host_failed_before_start(&stage, &timeout));
            assert!(host_failed_before_start(&stage, &upload));
            assert!(host_failed_before_start(&stage, &Error::Remote(255)));
            for refused in [
                Error::status(ExitCode::SpendLimit, "cap"),
                Error::status(ExitCode::AuthExpired, "auth"),
                Error::status(ExitCode::NotSetup, "setup"),
                Error::status(ExitCode::CleanupUnverified, "cleanup"),
                Error::status(ExitCode::CommandTimeout, "helper"),
                Error::msg("account refused").rejected(),
                Error::usage("bad flag"),
                Error::Cancelled(130),
                Error::unavailable("Vast API down"),
                Error::timeout("Vast did not answer in time"),
            ] {
                assert!(!host_failed_before_start(&stage, &refused), "{refused:?}");
            }
        }
        for stage in [
            Stage::Searching,
            Stage::Requested,
            Stage::Created(id()),
            Stage::Started(id()),
        ] {
            assert!(!host_failed_before_start(&stage, &timeout), "{stage:?}");
            assert!(!host_failed_before_start(&stage, &upload), "{stage:?}");
        }
    }

    #[test]
    fn offers_on_excluded_machines_are_dropped_in_order() {
        let offers = crate::testing::dicts(
            r#"[{"id":1,"machine_id":10},{"id":2,"machine_id":20},{"id":3},{"id":4,"machine_id":10}]"#,
        );
        let kept = without(offers, &["10".into(), "offer:3".into()]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].get("id"), Some(&Value::Int(2)));
    }
}

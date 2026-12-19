//! Where one launch attempt is, from choosing an offer to the start request.
//!
//! A launch moves through these stages in order and never back:
//!
//! | Stage | What is true |
//! |-------|--------------|
//! | `Searching` | Nothing is rented and no create request has gone out. |
//! | `Requested` | The create request went out; the answer is not known yet. |
//! | `Created(id)` | The provider created instance `id`; it bills from here. |
//! | `Booting(id)` | The run owns `id` and waits for it to answer SSH and arm its expiry. |
//! | `Uploading(id)` | `id` answers SSH; the job's files are going up. |
//! | `Started(id)` | The start request went out, so the user's command may be running. |
//!
//! On the boot path (`crate::run::boot`) the instance starts the job itself
//! and there is no upload: `Booting` goes straight to `Started` once the CLI
//! sees the job's state on the instance.
//!
//! Only `Started` can have run the user's command, so a failure in any other
//! stage is a launch failure, never a job failure. Each transition checks
//! its predecessor, and stages after `Created` take the instance ID from the
//! stage before, so the ID cannot change once known. After `Started` the job
//! record's own states (`src/job/record.rs`) take over.

use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stage {
    Searching,
    Requested,
    Created(String),
    Booting(String),
    Uploading(String),
    Started(String),
}

impl Stage {
    /// The stage's name, as reported in an attempt's `phase` field.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Stage::Searching => "searching",
            Stage::Requested => "requested",
            Stage::Created(_) => "created",
            Stage::Booting(_) => "booting",
            Stage::Uploading(_) => "uploading",
            Stage::Started(_) => "started",
        }
    }

    /// The instance this attempt owns, once the provider created one.
    pub(crate) fn id(&self) -> Option<&str> {
        match self {
            Stage::Searching | Stage::Requested => None,
            Stage::Created(id) | Stage::Booting(id) | Stage::Uploading(id) | Stage::Started(id) => {
                Some(id)
            }
        }
    }

    /// Whether the user's command may have started: the start request went
    /// out. False means it certainly did not run.
    pub(crate) fn started(&self) -> bool {
        matches!(self, Stage::Started(_))
    }

    fn illegal(&self, to: &str) -> Error {
        Error::msg(format!(
            "Internal error: a launch cannot move from {} to {to}.",
            self.name()
        ))
    }

    /// `Searching` to `Requested`, just before the create request.
    pub(crate) fn request(&mut self) -> Result<()> {
        match self {
            Stage::Searching => {
                *self = Stage::Requested;
                Ok(())
            }
            _ => Err(self.illegal("requested")),
        }
    }

    /// `Requested` to `Created(id)`, as soon as the provider names the instance.
    pub(crate) fn created(&mut self, id: &str) -> Result<()> {
        match self {
            Stage::Requested => {
                *self = Stage::Created(id.into());
                Ok(())
            }
            _ => Err(self.illegal("created")),
        }
    }

    /// `Created` to `Booting`, once the run has recorded that it owns the instance.
    pub(crate) fn booting(&mut self) -> Result<()> {
        match self {
            Stage::Created(id) => {
                *self = Stage::Booting(std::mem::take(id));
                Ok(())
            }
            _ => Err(self.illegal("booting")),
        }
    }

    /// `Booting` to `Uploading`, once the instance answers and its expiry is armed.
    pub(crate) fn uploading(&mut self) -> Result<()> {
        match self {
            Stage::Booting(id) => {
                *self = Stage::Uploading(std::mem::take(id));
                Ok(())
            }
            _ => Err(self.illegal("uploading")),
        }
    }

    /// `Booting` to `Started` on the boot path, once the instance reports
    /// that its boot script started the job or gave up on it.
    pub(crate) fn boot_started(&mut self) -> Result<()> {
        match self {
            Stage::Booting(id) => {
                *self = Stage::Started(std::mem::take(id));
                Ok(())
            }
            _ => Err(self.illegal("started")),
        }
    }

    /// `Uploading` to `Started`, immediately before the start request.
    pub(crate) fn start(&mut self) -> Result<()> {
        match self {
            Stage::Uploading(id) => {
                *self = Stage::Started(std::mem::take(id));
                Ok(())
            }
            _ => Err(self.illegal("started")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(stage: &mut Stage, n: u8) -> Result<()> {
        match n {
            0 => stage.request(),
            1 => stage.created("123"),
            2 => stage.booting(),
            3 => stage.uploading(),
            4 => stage.start(),
            _ => stage.boot_started(),
        }
    }

    #[test]
    fn the_happy_path_names_each_stage_and_keeps_the_id() {
        let mut stage = Stage::Searching;
        let mut names = vec![stage.name()];
        for n in 0..5 {
            step(&mut stage, n).unwrap();
            names.push(stage.name());
        }
        assert_eq!(
            names,
            [
                "searching",
                "requested",
                "created",
                "booting",
                "uploading",
                "started"
            ]
        );
        assert_eq!(stage, Stage::Started("123".into()));
        assert!(stage.started());
    }

    #[test]
    fn only_the_started_stage_may_have_run_the_command() {
        let mut stage = Stage::Searching;
        for n in 0..4 {
            assert!(!stage.started());
            step(&mut stage, n).unwrap();
        }
        assert!(!stage.started());
        assert_eq!(stage.id(), Some("123"));
    }

    #[test]
    fn the_boot_path_goes_from_booting_to_started_without_an_upload() {
        let mut stage = Stage::Searching;
        for n in 0..3 {
            step(&mut stage, n).unwrap();
        }
        stage.boot_started().unwrap();
        assert_eq!(stage, Stage::Started("123".into()));
        assert!(stage.started());
        // From any other stage it refuses and changes nothing.
        for mut other in [
            Stage::Searching,
            Stage::Requested,
            Stage::Created("1".into()),
            Stage::Uploading("1".into()),
            Stage::Started("1".into()),
        ] {
            let before = other.clone();
            assert!(other.boot_started().is_err());
            assert_eq!(other, before);
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(500))]

        /// Any sequence of transition calls moves the stage forward one step
        /// at a time or refuses and leaves it unchanged; the ID never changes.
        #[test]
        fn transitions_only_move_forward(calls in proptest::collection::vec(0u8..6, 0..12)) {
            let order = ["searching", "requested", "created", "booting", "uploading", "started"];
            let rank = |s: &Stage| order.iter().position(|n| *n == s.name()).unwrap();
            let mut stage = Stage::Searching;
            for n in calls {
                let before = stage.clone();
                match step(&mut stage, n) {
                    // The boot path skips the upload: booting to started.
                    Ok(()) if n == 5 => {
                        proptest::prop_assert_eq!(before.name(), "booting");
                        proptest::prop_assert_eq!(stage.name(), "started");
                    }
                    Ok(()) => {
                        proptest::prop_assert_eq!(rank(&stage), rank(&before) + 1);
                        proptest::prop_assert_eq!(rank(&stage), n as usize + 1);
                    }
                    Err(_) => proptest::prop_assert_eq!(&stage, &before),
                }
                if let (Some(a), Some(b)) = (before.id(), stage.id()) {
                    proptest::prop_assert_eq!(a, b);
                }
            }
        }
    }
}

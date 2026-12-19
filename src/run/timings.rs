//! When each phase of a launch was reached, so the time between creating
//! an instance and starting its command can be measured.
//!
//! The launching side records the first four marks with its own clock. The
//! instance records the last three (`remote/run_remote.sh` writes them to
//! `times` in the job's state directory), so they read the instance's clock:
//! offsets that mix the two include any difference between the clocks.
//! Every value is epoch seconds; a mark keeps the first time it was reached.
use crate::pyjson::{Dict, Value};

/// A launch phase, in the order a launch reaches them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mark {
    /// The provider answered the create request with an instance ID.
    Created,
    /// The instance first answered SSH.
    SshReachable,
    /// The launching side armed (or confirmed) the instance's expiry over SSH.
    ExpiryArmed,
    /// The job's files finished uploading over SSH.
    UploadDone,
    /// The instance's boot setup (uv, VM tools) had finished.
    SetupReady,
    /// The user's command started, after the job's own setup command.
    CommandStarted,
    /// The user's command ended.
    CommandFinished,
}

impl Mark {
    pub(crate) const ALL: [Mark; 7] = [
        Mark::Created,
        Mark::SshReachable,
        Mark::ExpiryArmed,
        Mark::UploadDone,
        Mark::SetupReady,
        Mark::CommandStarted,
        Mark::CommandFinished,
    ];

    pub(crate) fn key(self) -> &'static str {
        match self {
            Mark::Created => "created",
            Mark::SshReachable => "ssh_reachable",
            Mark::ExpiryArmed => "expiry_armed",
            Mark::UploadDone => "upload_done",
            Mark::SetupReady => "setup_ready",
            Mark::CommandStarted => "command_started",
            Mark::CommandFinished => "command_finished",
        }
    }

    /// Marks the instance records itself.
    fn remote(self) -> bool {
        matches!(
            self,
            Mark::SetupReady | Mark::CommandStarted | Mark::CommandFinished
        )
    }

    fn index(self) -> usize {
        Mark::ALL.iter().position(|m| *m == self).unwrap_or(0)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Timings {
    /// When the create request went out.
    requested: Option<f64>,
    at: [Option<f64>; 7],
}

/// The clock's time as epoch seconds with millisecond precision.
pub(crate) fn epoch(now: jiff::Timestamp) -> f64 {
    now.as_millisecond() as f64 / 1000.0
}

fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

impl Timings {
    /// The create request goes out now; earlier marks are cleared, since a
    /// timing describes one instance.
    pub(crate) fn requested(&mut self, at: f64) {
        *self = Timings {
            requested: finite(at),
            ..Timings::default()
        };
    }

    /// Record `mark` at `at`, unless it was already reached.
    pub(crate) fn mark(&mut self, mark: Mark, at: f64) {
        let slot = &mut self.at[mark.index()];
        if slot.is_none() {
            *slot = finite(at);
        }
    }

    pub(crate) fn get(&self, mark: Mark) -> Option<f64> {
        self.at[mark.index()]
    }

    /// Fill in what `other` knows and this does not.
    pub(crate) fn merge(&mut self, other: &Timings) {
        self.requested = self.requested.or(other.requested);
        for mark in Mark::ALL {
            if let Some(at) = other.get(mark) {
                self.mark(mark, at);
            }
        }
    }

    /// Whether the instance has nothing left to report.
    pub(crate) fn finished(&self) -> bool {
        self.get(Mark::CommandFinished).is_some()
    }

    /// The instance's marks from the runner's `times` output: lines of a
    /// mark name and epoch seconds. Anything else is ignored.
    pub(crate) fn remote(text: &str) -> Timings {
        let mut timings = Timings::default();
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let (Some(name), Some(at), None) = (fields.next(), fields.next(), fields.next()) else {
                continue;
            };
            let Some(mark) = Mark::ALL
                .into_iter()
                .find(|m| m.remote() && m.key() == name)
            else {
                continue;
            };
            if at.bytes().all(|b| b.is_ascii_digit()) && at.len() <= 12 {
                if let Ok(at) = at.parse::<f64>() {
                    timings.mark(mark, at);
                }
            }
        }
        timings
    }

    /// Seconds from the create request to `mark`, to a tenth of a second.
    fn offset(&self, mark: Mark) -> Option<f64> {
        let (start, at) = (self.requested?, self.get(mark)?);
        Some(((at - start) * 10.0).round() / 10.0)
    }

    /// The JSON `timings` field: when the create request went out, then
    /// seconds from it to each mark (null until reached, or when the path
    /// skips it), and `create_to_command_start`.
    pub(crate) fn to_value(&self) -> Value {
        let mut d = Dict::new();
        d.insert(
            "requested_at",
            self.requested
                .and_then(|at| jiff::Timestamp::from_millisecond((at * 1000.0) as i64).ok())
                .map_or(Value::Null, |t| Value::str(t.to_string())),
        );
        for mark in Mark::ALL {
            d.insert(
                mark.key(),
                self.offset(mark).map_or(Value::Null, Value::Float),
            );
        }
        d.insert(
            "create_to_command_start",
            self.offset(Mark::CommandStarted)
                .map_or(Value::Null, Value::Float),
        );
        Value::Dict(d)
    }

    /// The epoch seconds as a job record stores them.
    pub(crate) fn to_record(&self) -> Value {
        let mut d = Dict::new();
        d.insert(
            "requested",
            self.requested.map_or(Value::Null, Value::Float),
        );
        for mark in Mark::ALL {
            d.insert(mark.key(), self.get(mark).map_or(Value::Null, Value::Float));
        }
        Value::Dict(d)
    }

    /// A job record's timings; anything missing or not a number is unknown.
    pub(crate) fn from_record(value: Option<&Value>) -> Timings {
        let d = value.and_then(Value::as_dict);
        let number = |key: &str| match d.and_then(|d| d.get(key)) {
            Some(Value::Float(v)) => finite(*v),
            Some(Value::Int(v)) => Some(*v as f64),
            _ => None,
        };
        let mut timings = Timings {
            requested: number("requested"),
            ..Timings::default()
        };
        for mark in Mark::ALL {
            if let Some(at) = number(mark.key()) {
                timings.mark(mark, at);
            }
        }
        timings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_count_from_the_create_request_and_unreached_marks_are_null() {
        let mut t = Timings::default();
        t.requested(1000.0);
        t.mark(Mark::Created, 1002.04);
        t.mark(Mark::SshReachable, 1095.0);
        t.mark(Mark::CommandStarted, 1130.0);
        let v = t.to_value();
        assert_eq!(
            v.get("requested_at"),
            Some(&Value::str("1970-01-01T00:16:40Z"))
        );
        assert_eq!(v.get("created"), Some(&Value::Float(2.0)));
        assert_eq!(v.get("ssh_reachable"), Some(&Value::Float(95.0)));
        assert_eq!(v.get("upload_done"), Some(&Value::Null));
        assert_eq!(v.get("create_to_command_start"), Some(&Value::Float(130.0)));
        let keys: Vec<_> = v
            .as_dict()
            .unwrap()
            .iter()
            .map(|(k, _)| k.clone())
            .collect();
        assert_eq!(
            keys,
            [
                "requested_at",
                "created",
                "ssh_reachable",
                "expiry_armed",
                "upload_done",
                "setup_ready",
                "command_started",
                "command_finished",
                "create_to_command_start"
            ]
        );
    }

    #[test]
    fn a_mark_keeps_its_first_time_and_a_new_request_starts_over() {
        let mut t = Timings::default();
        t.requested(10.0);
        t.mark(Mark::Created, 11.0);
        t.mark(Mark::Created, 50.0);
        assert_eq!(t.get(Mark::Created), Some(11.0));
        t.requested(100.0);
        assert_eq!(t.get(Mark::Created), None);
    }

    #[test]
    fn the_instance_reports_only_its_own_marks() {
        let t = Timings::remote(
            "setup_ready 1700000000\ncreated 5\ncommand_started 1700000009\nbogus\ncommand_finished x\n",
        );
        assert_eq!(t.get(Mark::SetupReady), Some(1_700_000_000.0));
        assert_eq!(t.get(Mark::CommandStarted), Some(1_700_000_009.0));
        assert_eq!(t.get(Mark::Created), None);
        assert_eq!(t.get(Mark::CommandFinished), None);
    }

    #[test]
    fn a_record_round_trips_and_merge_only_fills_gaps() {
        let mut t = Timings::default();
        t.requested(1.0);
        t.mark(Mark::UploadDone, 9.5);
        let back = Timings::from_record(Some(&t.to_record()));
        assert_eq!(back, t);
        let mut other = Timings::remote("command_started 20\n");
        other.mark(Mark::UploadDone, 99.0);
        let mut merged = t.clone();
        merged.merge(&other);
        assert_eq!(merged.get(Mark::UploadDone), Some(9.5));
        assert_eq!(merged.get(Mark::CommandStarted), Some(20.0));
        assert_eq!(Timings::from_record(None), Timings::default());
    }
}

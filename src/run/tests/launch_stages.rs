//! The launch stages as `gpu run` and `gpu job start` move through them.
use super::fake_vast::{flags, offer, Fake, Host};

#[test]
fn a_launch_that_uses_up_the_job_time_while_uploading_never_starts_the_command() {
    // An 11 minute lifetime leaves 60 seconds for the job after the 10 minutes
    // kept for results; a 2 minute upload uses them up.
    let fake = Fake::new(&[offer(1, 11, 0.3, Host::SlowUpload(120))]);
    let ctx = fake.ctx("{}");
    let (outcome, envelope) = fake.run(&ctx, &flags(&["--expire", "11m"]), false);
    let error = outcome.unwrap_err();
    assert_eq!(error.exit_code(), 14, "{}", error.text());
    assert!(error.text().contains("the command was not started"));
    let state = fake.state();
    assert!(state.started.is_empty());
    assert!(state.live().is_empty());
    let result = super::fake_vast::result(&envelope);
    assert_eq!(
        result.get("destroyed"),
        Some(&crate::pyjson::Value::Bool(true))
    );
}

#[test]
fn a_host_that_fails_before_the_start_request_never_runs_the_command() {
    for host in [Host::NeverBoots, Host::DropsUpload] {
        let fake = Fake::new(&[offer(1, 11, 0.3, host)]);
        let ctx = fake.ctx("{}");
        let (outcome, envelope) = fake.run(&ctx, &flags(&["--expire", "1h"]), false);
        assert!(outcome.is_err(), "{host:?}");
        let state = fake.state();
        assert!(state.started.is_empty(), "{host:?}");
        assert_eq!(state.live(), Vec::<i64>::new(), "{host:?}");
        let result = super::fake_vast::result(&envelope);
        assert_eq!(
            result.get("destroyed"),
            Some(&crate::pyjson::Value::Bool(true)),
            "{host:?}"
        );
    }
}

#[test]
fn a_good_host_gets_exactly_one_start_request() {
    let fake = Fake::new(&[offer(1, 11, 0.3, Host::Good)]);
    let ctx = fake.ctx("{}");
    let (outcome, _) = fake.run(&ctx, &flags(&["--expire", "1h"]), false);
    outcome.unwrap();
    let state = fake.state();
    assert_eq!(state.started, [1001]);
    assert!(state.live().is_empty());
}

/// The `timings` object of a result, as seconds per mark (None when null).
fn timings(result: &crate::pyjson::Dict) -> Vec<(&'static str, Option<f64>)> {
    let timings = result.get("timings").and_then(|v| v.as_dict()).unwrap();
    crate::run::timings::Mark::ALL
        .iter()
        .map(|mark| {
            let value = match timings.get(mark.key()) {
                Some(crate::pyjson::Value::Float(v)) => Some(*v),
                Some(crate::pyjson::Value::Null) => None,
                other => panic!("{}: {other:?}", mark.key()),
            };
            (mark.key(), value)
        })
        .collect()
}

#[test]
fn a_finished_run_reports_every_launch_phase_in_order() {
    let fake = Fake::new(&[offer(1, 11, 0.3, Host::SlowUpload(30))]);
    let ctx = fake.ctx("{}");
    let (outcome, envelope) = fake.run(&ctx, &flags(&["--expire", "1h"]), false);
    outcome.unwrap();
    let result = super::fake_vast::result(&envelope);
    let marks = timings(result);
    // The boot setup runs while the CLI connects and uploads, so setup_ready
    // is not ordered against the launching side's marks.
    let mut last = 0.0;
    for (key, at) in marks.iter().filter(|(key, _)| *key != "setup_ready") {
        let at = at.unwrap_or_else(|| panic!("{key} missing: {marks:?}"));
        assert!(at >= last, "{key} before the previous mark: {marks:?}");
        last = at;
    }
    assert!(marks[4].1.unwrap() <= marks[5].1.unwrap(), "{marks:?}");
    // The 30 second upload sits between expiry armed and upload done.
    assert!(
        marks[3].1.unwrap() - marks[2].1.unwrap() >= 30.0,
        "{marks:?}"
    );
    let total = result
        .get("timings")
        .and_then(|v| v.get("create_to_command_start"));
    assert_eq!(
        total,
        Some(&crate::pyjson::Value::Float(marks[5].1.unwrap()))
    );
}

#[test]
fn a_started_job_reports_the_launch_phases_and_its_status_adds_the_instance_marks() {
    let fake = Fake::new(&[offer(1, 11, 0.3, Host::Good)]);
    let ctx = fake.ctx("{}");
    let (outcome, envelope) = fake.run(&ctx, &flags(&["--expire", "1h"]), true);
    outcome.unwrap();
    let result = super::fake_vast::result(&envelope);
    let marks = timings(result);
    assert!(marks[..4].iter().all(|(_, at)| at.is_some()), "{marks:?}");
    assert!(marks[4..].iter().all(|(_, at)| at.is_none()), "{marks:?}");
    let id = result
        .get("job_id")
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();

    let ctx = fake.ctx("{}");
    let outcome = crate::job::status(&ctx, &id);
    let envelope = crate::output::envelope(&ctx, "job", &outcome);
    outcome.unwrap();
    let status = timings(super::fake_vast::result(&envelope));
    assert!(status.iter().all(|(_, at)| at.is_some()), "{status:?}");
    assert_eq!(status[..4], marks[..4]);
}

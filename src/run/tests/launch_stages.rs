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

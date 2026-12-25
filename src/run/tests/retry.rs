//! Retrying a launch on another machine when its host fails before the
//! user's command starts.
use super::fake_vast::{flags, offer, result, Fake, Host};
use crate::pyjson::Value;

/// The offers instances were created from, in order.
fn rented(fake: &Fake) -> Vec<i64> {
    fake.state().created.values().copied().collect()
}

#[test]
fn a_host_that_never_boots_is_replaced_by_another_machine() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 12, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    let (outcome, envelope) = fake.run(&ctx, &flags(&["--expire", "1h"]), false);
    outcome.unwrap();
    assert_eq!(rented(&fake), [1, 2]);
    let state = fake.state();
    assert_eq!(state.started, [1002]);
    assert!(state.live().is_empty());
    assert_eq!(state.searches, 2);
    let result = result(&envelope);
    assert_eq!(result.get("id"), Some(&Value::str("1002")));
    assert_eq!(result.get("exit_code"), Some(&Value::Int(0)));
}

#[test]
fn a_dropped_upload_is_retried_on_another_machine() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::DropsUpload),
        offer(2, 12, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    let (outcome, _) = fake.run(&ctx, &flags(&["--expire", "1h"]), true);
    outcome.unwrap();
    assert_eq!(rented(&fake), [1, 2]);
    let state = fake.state();
    assert_eq!(state.started, [1002]);
    // `gpu job start` leaves the started job running; the failed host is gone.
    assert_eq!(state.live(), [1002]);
}

#[test]
fn when_every_attempt_fails_nothing_is_left_running_and_the_last_failure_is_reported() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 12, 0.31, Host::DropsUpload),
        offer(3, 13, 0.32, Host::NeverBoots),
        offer(4, 14, 0.33, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    let (outcome, _) = fake.run(&ctx, &flags(&["--expire", "1h"]), false);
    let error = outcome.unwrap_err();
    assert_eq!(error.exit_code(), 14, "{}", error.text());
    // The first attempt and two retries; the fourth offer is never rented.
    assert_eq!(rented(&fake), [1, 2, 3]);
    let state = fake.state();
    assert!(state.started.is_empty());
    assert!(state.live().is_empty());
}

#[test]
fn a_retry_keeps_the_power_bounds() {
    // The cheaper second machine is outside the bound or has no known limit;
    // the retry passes over them for the one inside.
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots).power(Some(350.0)),
        offer(2, 12, 0.31, Host::Good).power(Some(250.0)),
        offer(3, 13, 0.32, Host::Good).power(None),
        offer(4, 14, 0.4, Host::Good).power(Some(350.0)),
    ]);
    let ctx = fake.ctx("{}");
    let bounds = [
        "--expire",
        "1h",
        "--min-gpu-power",
        "300",
        "--max-gpu-power",
        "400",
    ];
    let (outcome, _) = fake.run(&ctx, &flags(&bounds), false);
    outcome.unwrap();
    assert_eq!(rented(&fake), [1, 4]);
    assert_eq!(fake.state().started, [1002]);
}

#[test]
fn a_retry_skips_every_offer_on_a_machine_that_already_failed() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 11, 0.31, Host::NeverBoots),
        offer(3, 12, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    let (outcome, _) = fake.run(&ctx, &flags(&["--expire", "1h"]), false);
    outcome.unwrap();
    assert_eq!(rented(&fake), [1, 3]);
}

#[test]
fn without_another_machine_the_launch_stops_with_the_hosts_failure() {
    let fake = Fake::new(&[offer(1, 11, 0.3, Host::NeverBoots)]);
    let ctx = fake.ctx("{}");
    let (outcome, _) = fake.run(&ctx, &flags(&["--expire", "1h"]), false);
    assert_eq!(outcome.unwrap_err().exit_code(), 14);
    assert_eq!(rented(&fake), [1]);
    assert_eq!(fake.state().searches, 2);
}

#[test]
fn a_job_that_started_is_never_retried() {
    for host in [Host::JobFails, Host::LostMidRun] {
        let fake = Fake::new(&[offer(1, 11, 0.3, host), offer(2, 12, 0.4, Host::Good)]);
        let ctx = fake.ctx("{}");
        let (outcome, _) = fake.run(&ctx, &flags(&["--expire", "1h"]), false);
        assert!(outcome.is_err(), "{host:?}");
        assert_eq!(rented(&fake), [1], "{host:?}");
        let state = fake.state();
        assert_eq!(state.started, [1001], "{host:?}");
        assert!(state.live().is_empty(), "{host:?}");
    }
}

#[test]
fn a_launch_with_an_explicit_offer_is_not_retried() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 12, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    let (outcome, _) = fake.run(&ctx, &flags(&["--expire", "1h", "--offer", "1"]), false);
    assert_eq!(outcome.unwrap_err().exit_code(), 14);
    assert_eq!(rented(&fake), [1]);
    assert!(fake.state().live().is_empty());
    let stderr = crate::testing::err(&ctx);
    assert!(stderr.contains("drop --offer"), "{stderr}");
}

#[test]
fn a_refusal_before_create_is_not_retried() {
    let fake = Fake::new(&[offer(1, 11, 0.3, Host::Good), offer(2, 12, 0.4, Host::Good)]);
    let ctx = fake.ctx(r#"{"max_session_spend": 0.01}"#);
    let (outcome, _) = fake.run(&ctx, &flags(&["--expire", "1h"]), false);
    assert_eq!(outcome.unwrap_err().exit_code(), 15);
    assert!(rented(&fake).is_empty());
    assert_eq!(fake.state().searches, 1);
}

#[test]
fn a_wrong_key_on_create_is_failed_authentication_and_tries_no_other_machine() {
    for detached in [false, true] {
        let fake = Fake::new(&[
            offer(1, 11, 0.3, Host::WrongKey),
            offer(2, 12, 0.4, Host::Good),
        ]);
        let ctx = fake.ctx("{}");
        let (outcome, envelope) = fake.run(&ctx, &flags(&["--expire", "1h"]), detached);
        let error = outcome.unwrap_err();
        assert_eq!(error.code_name(), "auth_expired", "{}", error.text());
        assert_eq!(error.exit_code(), 13);
        assert_eq!(fake.state().creates, 1);
        assert!(rented(&fake).is_empty());
        assert_eq!(result(&envelope).get("created"), Some(&Value::Bool(false)));
    }
}

#[test]
fn a_destroy_that_cannot_be_confirmed_stops_the_retries() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::DropsUploadAndDestroyFails),
        offer(2, 12, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    let (outcome, _) = fake.run(&ctx, &flags(&["--expire", "1h"]), false);
    assert_eq!(outcome.unwrap_err().exit_code(), 19);
    assert_eq!(rented(&fake), [1]);
}

#[test]
fn a_retry_that_would_pass_the_daily_cap_is_refused() {
    // The first attempt reserves 0.3 x 0.5 h = $0.15 of a $0.16 cap. Its
    // bill for over a minute of boot wait, plus the second offer's estimate
    // over what is left of the lifetime ($0.33 x under 29 minutes, under
    // $0.16 alone), passes the cap.
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 12, 0.33, Host::Good),
    ]);
    let ctx = fake.ctx(r#"{"max_daily_spend": 0.16}"#);
    let (outcome, envelope) = fake.run(&ctx, &flags(&["--expire", "30m"]), false);
    let error = outcome.unwrap_err();
    assert_eq!(error.exit_code(), 15, "{}", error.text());
    assert_eq!(rented(&fake), [1]);
    assert!(fake.state().live().is_empty());
    let spent = crate::spend::window_total(&ctx).unwrap();
    assert!(spent > 0.0 && spent < 0.01, "{spent}");
    assert_eq!(result(&envelope).get("destroyed"), Some(&Value::Bool(true)));
}

#[test]
fn a_retry_counts_earlier_bills_against_the_session_cap() {
    // Same numbers as the daily cap test, with the session cap instead.
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 12, 0.33, Host::Good),
    ]);
    let ctx = fake.ctx(r#"{"max_session_spend": 0.16}"#);
    let (outcome, _) = fake.run(&ctx, &flags(&["--expire", "30m"]), false);
    assert_eq!(outcome.unwrap_err().exit_code(), 15);
    assert_eq!(rented(&fake), [1]);
}

#[test]
fn retries_zero_turns_retrying_off() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 12, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    let (outcome, envelope) = fake.run(&ctx, &flags(&["--expire", "1h", "--retries", "0"]), false);
    assert_eq!(outcome.unwrap_err().exit_code(), 14);
    assert_eq!(rented(&fake), [1]);
    assert_eq!(fake.state().searches, 1);
    let attempts = result(&envelope)
        .get("attempts")
        .and_then(Value::as_list)
        .unwrap();
    assert_eq!(attempts.len(), 1);
}

#[test]
fn retries_sets_how_many_more_attempts_a_launch_makes() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 12, 0.31, Host::NeverBoots),
        offer(3, 13, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    let (outcome, _) = fake.run(&ctx, &flags(&["--expire", "1h", "--retries", "1"]), false);
    assert_eq!(outcome.unwrap_err().exit_code(), 14);
    assert_eq!(rented(&fake), [1, 2]);
}

#[test]
fn every_attempt_is_reported_in_the_envelope_and_on_stderr() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 12, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    let (outcome, envelope) = fake.run(&ctx, &flags(&["--expire", "1h"]), false);
    outcome.unwrap();
    let attempts = result(&envelope)
        .get("attempts")
        .and_then(Value::as_list)
        .unwrap();
    assert_eq!(attempts.len(), 2);
    let failed = attempts[0].as_dict().unwrap();
    assert_eq!(failed.get("machine_id"), Some(&Value::Int(11)));
    assert_eq!(failed.get("offer_id"), Some(&Value::Int(1)));
    assert_eq!(failed.get("id"), Some(&Value::str("1001")));
    assert_eq!(failed.get("location"), Some(&Value::str("Region 11, ZZ")));
    assert_eq!(failed.get("phase"), Some(&Value::str("booting")));
    assert_eq!(failed.get("error"), Some(&Value::str("wait_timeout")));
    let Some(Value::Int(billed)) = failed.get("billed_seconds") else {
        panic!("{failed:?}");
    };
    assert!(*billed >= 60, "{billed}");
    let Some(Value::Float(cost)) = failed.get("cost") else {
        panic!("{failed:?}");
    };
    assert!((cost - 0.3 * *billed as f64 / 3600.0).abs() < 1e-9);
    let good = attempts[1].as_dict().unwrap();
    assert_eq!(good.get("machine_id"), Some(&Value::Int(12)));
    assert_eq!(good.get("phase"), Some(&Value::str("started")));
    assert_eq!(good.get("error"), Some(&Value::Null));
    assert!(matches!(good.get("billed_seconds"), Some(Value::Int(_))));
    let stderr = crate::testing::err(&ctx);
    let line = stderr
        .lines()
        .find(|line| line.starts_with("Attempt 1 failed"))
        .unwrap_or_else(|| panic!("{stderr}"));
    for part in ["machine 11", "Region 11, ZZ", "booting", "$0.0"] {
        assert!(line.contains(part), "{line}");
    }
}

#[test]
fn a_vm_host_that_loads_the_image_but_never_starts_it_is_replaced() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::StuckAfterLoad),
        offer(2, 12, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    let run = flags(&[
        "--mode",
        "vm",
        "--disk",
        "100",
        "--expire",
        "45m",
        "--timeout",
        "1200",
    ]);
    let (outcome, envelope) = fake.run(&ctx, &run, false);
    outcome.unwrap();
    assert_eq!(rented(&fake), [1, 2]);
    let state = fake.state();
    assert_eq!(state.started, [1002]);
    assert!(state.live().is_empty());
    // It gave up on the first host 8 minutes after the image loaded, not
    // after the whole boot wait.
    let first = state.destroyed_at[&1001] - state.created_at[&1001];
    assert!((480.0..600.0).contains(&first), "{first}");
    let attempts = result(&envelope)
        .get("attempts")
        .and_then(Value::as_list)
        .unwrap();
    let first = attempts[0].as_dict().unwrap();
    assert_eq!(first.get("error"), Some(&Value::str("launch_failed")));
    assert_eq!(first.get("billed_seconds"), Some(&Value::Int(480)));
}

#[test]
fn an_image_vast_cannot_pull_is_not_retried_on_another_machine() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::BadImage),
        offer(2, 12, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    let (outcome, envelope) = fake.run(&ctx, &flags(&["--expire", "1h"]), false);
    assert_eq!(outcome.unwrap_err().exit_code(), 21);
    assert_eq!(rented(&fake), [1]);
    assert!(fake.state().live().is_empty());
    assert_eq!(result(&envelope).get("destroyed"), Some(&Value::Bool(true)));
}

#[test]
fn a_vm_image_download_that_never_finishes_is_given_up_after_fifteen_minutes() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::StuckPull),
        offer(2, 12, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    let run = flags(&[
        "--mode",
        "vm",
        "--disk",
        "100",
        "--expire",
        "45m",
        "--timeout",
        "1800",
    ]);
    let (outcome, envelope) = fake.run(&ctx, &run, false);
    outcome.unwrap();
    assert_eq!(rented(&fake), [1, 2]);
    let state = fake.state();
    assert_eq!(state.started, [1002]);
    assert!(state.live().is_empty());
    let first = state.destroyed_at[&1001] - state.created_at[&1001];
    assert!((900.0..1000.0).contains(&first), "{first}");
    let attempts = result(&envelope)
        .get("attempts")
        .and_then(Value::as_list)
        .unwrap();
    let first = attempts[0].as_dict().unwrap();
    assert_eq!(first.get("error"), Some(&Value::str("launch_failed")));
}

#[test]
fn an_instance_that_vanishes_while_booting_is_a_host_failure_and_is_retried() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::Vanishes),
        offer(2, 12, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    let (outcome, envelope) = fake.run(&ctx, &flags(&["--expire", "1h"]), false);
    outcome.unwrap();
    assert_eq!(rented(&fake), [1, 2]);
    assert_eq!(fake.state().started, [1002]);
    assert!(fake.state().live().is_empty());
    let attempts = result(&envelope)
        .get("attempts")
        .and_then(Value::as_list)
        .unwrap();
    let first = attempts[0].as_dict().unwrap();
    assert_eq!(first.get("error"), Some(&Value::str("not_found")));
    // Billed from create to the confirmed destroy on gpu's clock, never
    // longer than the attempt lived.
    let billed = first.get("billed_seconds").and_then(|v| match v {
        Value::Int(n) => Some(*n),
        _ => None,
    });
    assert!(billed.is_some_and(|n| (0..60).contains(&n)), "{first:?}");
}

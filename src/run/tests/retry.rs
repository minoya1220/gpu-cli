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

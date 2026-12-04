//! Known-good machines: a launch that picks its own offer prefers a machine
//! the launch log saw start a job in the same mode in the last 7 days, when
//! its price is within the margin of the cheapest eligible offer.
use super::fake_vast::{flags, offer, result, Fake, Host};
use crate::ctx::Clock;
use crate::launches::fixtures::{failed, forgot, seed, started};
use crate::pyjson::Value;
use crate::vast::Mode::{Container, Vm};

const DAY: i64 = 86400;

fn rented(fake: &Fake) -> Vec<i64> {
    fake.state().created.values().copied().collect()
}

fn now(fake: &Fake) -> i64 {
    fake.clock.now().as_second()
}

/// A dry run's hourly price: the offer it would rent.
fn dry_price(fake: &Fake, config: &str, extra: &[&str]) -> Value {
    let envelope = run(fake, config, &[extra, &["--dry-run"]].concat());
    result(&envelope).get("price_per_hour").cloned().unwrap()
}

fn run(fake: &Fake, config: &str, extra: &[&str]) -> Value {
    let ctx = fake.ctx(config);
    let mut options = vec!["--expire", "1h"];
    options.extend_from_slice(extra);
    let (outcome, envelope) = fake.run(&ctx, &flags(&options), false);
    outcome.unwrap();
    envelope
}

#[test]
fn a_known_good_machine_within_the_margin_is_preferred_over_the_cheapest() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::Good),
        offer(2, 12, 0.36, Host::Good),
    ]);
    seed(
        &fake.env.env(),
        &[started(now(&fake) - 2 * DAY, 12, Container)],
    );
    let envelope = run(&fake, "{}", &[]);
    assert_eq!(rented(&fake), [2]);
    assert_eq!(
        result(&envelope).get("known_good"),
        Some(&Value::Bool(true))
    );
}

#[test]
fn the_margin_is_inclusive_and_configurable() {
    // 0.375 is exactly 25% above 0.3.
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::Good),
        offer(2, 12, 0.375, Host::Good),
    ]);
    seed(&fake.env.env(), &[started(now(&fake) - DAY, 12, Container)]);
    run(&fake, "{}", &[]);
    assert_eq!(rented(&fake), [2]);

    let fake = Fake::new(&[offer(1, 11, 0.3, Host::Good), offer(2, 12, 0.4, Host::Good)]);
    seed(&fake.env.env(), &[started(now(&fake) - DAY, 12, Container)]);
    let envelope = run(&fake, "{}", &["--dry-run"]);
    assert_eq!(
        result(&envelope).get("known_good"),
        Some(&Value::Bool(false))
    );
    assert_eq!(
        dry_price(&fake, "{}", &[]),
        Value::Float(0.3),
        "0.4 is beyond 25% of 0.3"
    );
    let wide = r#"{"known_good_margin": 0.5}"#;
    assert_eq!(dry_price(&fake, wide, &[]), Value::Float(0.4));
    // A margin of 0 prefers a known-good machine only at the cheapest price.
    assert_eq!(
        dry_price(&fake, r#"{"known_good_margin": 0}"#, &[]),
        Value::Float(0.3)
    );
    assert!(rented(&fake).is_empty());
}

#[test]
fn the_cheapest_known_good_machine_within_the_margin_wins() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::Good),
        offer(2, 12, 0.33, Host::Good),
        offer(3, 13, 0.36, Host::Good),
    ]);
    let at = now(&fake) - DAY;
    seed(
        &fake.env.env(),
        &[started(at, 13, Container), started(at, 12, Container)],
    );
    run(&fake, "{}", &[]);
    assert_eq!(rented(&fake), [2]);
}

#[test]
fn known_good_is_per_mode_and_lasts_seven_days() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::Good),
        offer(2, 12, 0.36, Host::Good),
    ]);
    // A VM start says nothing about a container launch.
    seed(&fake.env.env(), &[started(now(&fake) - DAY, 12, Vm)]);
    run(&fake, "{}", &[]);
    assert_eq!(rented(&fake), [1]);

    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::Good),
        offer(2, 12, 0.36, Host::Good),
    ]);
    seed(
        &fake.env.env(),
        &[started(now(&fake) - 8 * DAY, 12, Container)],
    );
    run(&fake, "{}", &[]);
    assert_eq!(rented(&fake), [1], "a start 8 days ago is too old");
}

#[test]
fn a_host_failure_after_the_start_ends_known_good() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::Good),
        offer(2, 12, 0.36, Host::Good),
    ]);
    let now = now(&fake);
    seed(
        &fake.env.env(),
        &[
            started(now - 5 * DAY, 12, Container),
            // Two days ago, so it is no longer skipped as a bad host.
            failed(now - 2 * DAY, 12, Vm),
        ],
    );
    run(&fake, "{}", &[]);
    assert_eq!(rented(&fake), [1]);
}

#[test]
fn the_price_cap_and_the_bad_host_skip_apply_first() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::Good),
        offer(2, 12, 0.36, Host::Good),
    ]);
    seed(&fake.env.env(), &[started(now(&fake) - DAY, 12, Container)]);
    run(&fake, "{}", &["--max-price", "0.35"]);
    assert_eq!(
        rented(&fake),
        [1],
        "the known-good offer is over --max-price"
    );

    // Started, then failed in the last day: skipped, never preferred.
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::Good),
        offer(2, 12, 0.31, Host::Good),
        offer(3, 13, 0.36, Host::Good),
    ]);
    let now = now(&fake);
    seed(
        &fake.env.env(),
        &[
            started(now - 2 * DAY, 11, Container),
            failed(now - 3600, 11, Container),
            started(now - DAY, 13, Container),
        ],
    );
    run(&fake, "{}", &[]);
    // The margin is measured from 0.31, the cheapest offer left after the skip.
    assert_eq!(rented(&fake), [3]);
}

#[test]
fn a_named_offer_is_never_overridden() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::Good),
        offer(2, 12, 0.36, Host::Good),
    ]);
    seed(&fake.env.env(), &[started(now(&fake) - DAY, 12, Container)]);
    run(&fake, "{}", &["--offer", "1"]);
    assert_eq!(rented(&fake), [1]);
}

#[test]
fn a_retry_prefers_a_known_good_machine_within_the_margin_of_what_is_left() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 12, 0.36, Host::Good),
        offer(3, 13, 0.44, Host::Good),
    ]);
    seed(&fake.env.env(), &[started(now(&fake) - DAY, 13, Container)]);
    // 0.44 is beyond 25% of 0.3 but within 25% of 0.36.
    run(&fake, "{}", &[]);
    assert_eq!(rented(&fake), [1, 3]);
}

#[test]
fn a_started_launch_makes_its_machine_known_good_in_its_mode() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::Good),
        offer(2, 12, 0.36, Host::Good),
    ]);
    run(&fake, "{}", &["--offer", "2"]);
    run(&fake, "{}", &[]);
    assert_eq!(rented(&fake), [2, 2]);
    // A VM launch has no VM start on record.
    run(&fake, "{}", &["--mode", "vm", "--disk", "50"]);
    assert_eq!(rented(&fake), [2, 2, 1]);
    let modes: Vec<_> = crate::launches::fixtures::lines(&fake.env.env())
        .iter()
        .map(|line| line.get("mode").cloned())
        .collect();
    assert_eq!(
        modes,
        [
            Some(Value::str("container")),
            Some(Value::str("container")),
            Some(Value::str("vm"))
        ]
    );
}

#[test]
fn a_run_that_did_not_end_ok_does_not_make_its_machine_known_good() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::Good),
        offer(2, 12, 0.36, Host::LostMidRun),
    ]);
    let ctx = fake.ctx("{}");
    assert!(fake
        .run(&ctx, &flags(&["--expire", "1h", "--offer", "2"]), false)
        .0
        .is_err());
    assert_eq!(dry_price(&fake, "{}", &[]), Value::Float(0.3));
    assert_eq!(rented(&fake), [2]);
}

#[test]
fn a_forgotten_machine_is_neither_skipped_nor_preferred() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::Good),
        offer(2, 12, 0.36, Host::Good),
    ]);
    let now = now(&fake);
    seed(
        &fake.env.env(),
        &[
            failed(now - 3600, 11, Container),
            started(now - DAY, 12, Container),
            forgot(now - 60, 11),
            forgot(now - 60, 12),
        ],
    );
    assert_eq!(dry_price(&fake, "{}", &[]), Value::Float(0.3));
    // Machine 11 is no longer skipped.
    let ctx = fake.ctx("{}");
    let (outcome, _) = fake.run(&ctx, &flags(&["--expire", "1h", "--dry-run"]), false);
    outcome.unwrap();
    assert!(!crate::testing::err(&ctx).contains("Skipped"));
    // A start after the forget counts again.
    seed(&fake.env.env(), &[started(now - 30, 12, Container)]);
    assert_eq!(dry_price(&fake, "{}", &[]), Value::Float(0.36));
    assert!(rented(&fake).is_empty());
}

#[test]
fn a_dry_run_names_the_known_good_offer_it_would_rent() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::Good),
        offer(2, 12, 0.36, Host::Good),
    ]);
    seed(&fake.env.env(), &[started(now(&fake) - DAY, 12, Container)]);
    let ctx = fake.ctx("{}");
    let (outcome, envelope) = fake.run(&ctx, &flags(&["--expire", "1h", "--dry-run"]), false);
    outcome.unwrap();
    assert!(rented(&fake).is_empty());
    let result = result(&envelope);
    assert_eq!(result.get("known_good"), Some(&Value::Bool(true)));
    assert_eq!(result.get("price_per_hour"), Some(&Value::Float(0.36)));
    let stderr = crate::testing::err(&ctx);
    assert!(stderr.contains("known-good machine 12"), "{stderr}");
}

#[test]
fn a_bad_margin_is_refused_before_anything_is_rented() {
    for margin in ["-0.1", "\"0.25\"", "true", "null"] {
        let fake = Fake::new(&[offer(1, 11, 0.3, Host::Good)]);
        let ctx = fake.ctx(&format!(r#"{{"known_good_margin": {margin}}}"#));
        let error = fake
            .run(&ctx, &flags(&["--expire", "1h"]), false)
            .0
            .unwrap_err();
        assert!(
            error.text().contains("known_good_margin"),
            "{}",
            error.text()
        );
        assert!(rented(&fake).is_empty());
    }
}

//! The launch log `gpu run` and `gpu job start` append to, and the machines
//! it makes a later launch skip.
use super::fake_vast::{flags, offer, Fake, Host};
use crate::ctx::Clock;
use crate::pyjson::{self, Dict, Value};

fn log_lines(fake: &Fake) -> Vec<Dict> {
    let text = std::fs::read_to_string(crate::launches::path(&fake.env.env())).unwrap_or_default();
    text.lines()
        .filter_map(|line| pyjson::loads(line).ok()?.as_dict().cloned())
        .collect()
}

fn rented(fake: &Fake) -> Vec<i64> {
    fake.state().created.values().copied().collect()
}

#[test]
fn each_attempt_appends_one_line_without_the_command_or_its_secrets() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 12, 0.4, Host::Good),
    ]);
    std::fs::write(fake.cwd.join("secret_name.py"), "x").unwrap();
    let ctx = fake.ctx(r#"{"owner": "alice"}"#);
    let flags = crate::testing::run_flags(
        &[
            "--gpu",
            "RTX 4090",
            "--yes",
            "--timeout",
            "60",
            "--expire",
            "1h",
        ],
        &["python", "secret_name.py", "--token=hunter2-abc"],
    );
    let (outcome, _) = fake.run(&ctx, &flags, false);
    outcome.unwrap();
    let lines = log_lines(&fake);
    assert_eq!(lines.len(), 2);
    let failed = &lines[0];
    assert_eq!(failed.get("machine_id"), Some(&Value::Int(11)));
    assert_eq!(failed.get("offer_id"), Some(&Value::Int(1)));
    assert_eq!(failed.get("provider"), Some(&Value::str("vast")));
    assert_eq!(failed.get("gpu"), Some(&Value::str("RTX 4090")));
    assert_eq!(failed.get("location"), Some(&Value::str("Region 11, ZZ")));
    assert_eq!(failed.get("price_per_hour"), Some(&Value::Float(0.3)));
    assert_eq!(failed.get("phase"), Some(&Value::str("booting")));
    assert_eq!(failed.get("outcome"), Some(&Value::str("wait_timeout")));
    assert_eq!(failed.get("host_failed"), Some(&Value::Bool(true)));
    assert!(matches!(failed.get("billed_seconds"), Some(Value::Int(s)) if *s > 0));
    assert!(matches!(failed.get("cost"), Some(Value::Float(c)) if *c > 0.0));
    assert!(matches!(failed.get("time"), Some(Value::Str(_))));
    let good = &lines[1];
    assert_eq!(good.get("phase"), Some(&Value::str("started")));
    assert_eq!(good.get("outcome"), Some(&Value::str("ok")));
    assert_eq!(good.get("host_failed"), Some(&Value::Bool(false)));
    let text = std::fs::read_to_string(crate::launches::path(&fake.env.env())).unwrap();
    for leaked in [
        "python",
        "secret_name",
        "hunter2",
        "--token",
        "train.py",
        "project",
    ] {
        assert!(!text.contains(leaked), "{leaked} in {text}");
    }
}

#[test]
fn a_job_start_line_names_its_job() {
    let fake = Fake::new(&[offer(1, 11, 0.3, Host::Good)]);
    let ctx = fake.ctx("{}");
    let (outcome, envelope) = fake.run(&ctx, &flags(&["--expire", "1h"]), true);
    outcome.unwrap();
    let job_id = super::fake_vast::result(&envelope).get("job_id").cloned();
    assert!(job_id.is_some());
    assert_eq!(log_lines(&fake)[0].get("job_id"), job_id.as_ref());
}

#[test]
fn a_machine_that_failed_in_the_last_day_is_skipped_unless_asked() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 12, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    fake.run(&ctx, &flags(&["--expire", "1h"]), false)
        .0
        .unwrap();
    assert_eq!(rented(&fake), [1, 2]);
    // A later launch goes straight to machine 12.
    let ctx = fake.ctx("{}");
    fake.run(&ctx, &flags(&["--expire", "1h"]), false)
        .0
        .unwrap();
    assert_eq!(rented(&fake), [1, 2, 2]);
    let stderr = crate::testing::err(&ctx);
    assert!(stderr.contains("--retry-bad-hosts"), "{stderr}");
    // --retry-bad-hosts tries machine 11 again (and retries on 12 when it fails).
    let ctx = fake.ctx("{}");
    fake.run(
        &ctx,
        &flags(&["--expire", "1h", "--retry-bad-hosts"]),
        false,
    )
    .0
    .unwrap();
    assert_eq!(rented(&fake), [1, 2, 2, 1, 2]);
    // A day later machine 11 is no longer skipped.
    fake.clock.sleep(25.0 * 3600.0);
    let ctx = fake.ctx("{}");
    fake.run(&ctx, &flags(&["--expire", "1h"]), false)
        .0
        .unwrap();
    assert_eq!(rented(&fake), [1, 2, 2, 1, 2, 1, 2]);
}

#[test]
fn when_every_match_failed_recently_the_launch_says_how_to_use_them() {
    let fake = Fake::new(&[offer(1, 11, 0.3, Host::NeverBoots)]);
    let ctx = fake.ctx("{}");
    assert!(fake
        .run(&ctx, &flags(&["--expire", "1h"]), false)
        .0
        .is_err());
    let ctx = fake.ctx("{}");
    let error = fake
        .run(&ctx, &flags(&["--expire", "1h"]), false)
        .0
        .unwrap_err();
    assert_eq!(error.exit_code(), 10);
    assert!(
        error.text().contains("--retry-bad-hosts"),
        "{}",
        error.text()
    );
    assert_eq!(rented(&fake), [1]);
}

#[test]
fn a_named_offer_is_never_skipped() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 12, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    fake.run(&ctx, &flags(&["--expire", "1h"]), false)
        .0
        .unwrap();
    let ctx = fake.ctx("{}");
    let _ = fake.run(&ctx, &flags(&["--expire", "1h", "--offer", "1"]), false);
    assert_eq!(rented(&fake), [1, 2, 1]);
}

#[test]
fn lines_older_than_thirty_days_are_pruned() {
    let fake = Fake::new(&[offer(1, 11, 0.3, Host::Good)]);
    let path = crate::launches::path(&fake.env.env());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let now = fake.clock.now().as_second();
    let at = |days: i64| {
        jiff::Timestamp::from_second(now - days * 86400)
            .unwrap()
            .to_string()
    };
    std::fs::write(
        &path,
        format!(
            "{{\"time\":\"{}\",\"machine_id\":1,\"host_failed\":false}}\n{{\"time\":\"{}\",\"machine_id\":2,\"host_failed\":false}}\n",
            at(31),
            at(29)
        ),
    )
    .unwrap();
    let ctx = fake.ctx("{}");
    fake.run(&ctx, &flags(&["--expire", "1h"]), false)
        .0
        .unwrap();
    let machines: Vec<_> = log_lines(&fake)
        .iter()
        .map(|line| line.get("machine_id").cloned())
        .collect();
    assert_eq!(machines, [Some(Value::Int(2)), Some(Value::Int(11))]);
}

#[test]
fn a_damaged_log_is_reported_once_and_does_not_block_a_launch() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 12, 0.4, Host::Good),
    ]);
    let path = crate::launches::path(&fake.env.env());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "not json\n{\"time\": 5}\n").unwrap();
    let ctx = fake.ctx("{}");
    fake.run(&ctx, &flags(&["--expire", "1h"]), false)
        .0
        .unwrap();
    let stderr = crate::testing::err(&ctx);
    assert_eq!(stderr.matches("Launch log").count(), 1, "{stderr}");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("not json\n"), "{text}");
    assert_eq!(log_lines(&fake).len(), 3);
}

#[test]
fn a_log_that_cannot_be_read_or_written_does_not_block_a_launch() {
    let fake = Fake::new(&[offer(1, 11, 0.3, Host::Good)]);
    // A folder where the file should be: every read and write fails.
    std::fs::create_dir_all(crate::launches::path(&fake.env.env())).unwrap();
    let ctx = fake.ctx("{}");
    fake.run(&ctx, &flags(&["--expire", "1h"]), false)
        .0
        .unwrap();
    let stderr = crate::testing::err(&ctx);
    assert_eq!(stderr.matches("Launch log").count(), 1, "{stderr}");
}

#[test]
fn gpu_launches_lists_recent_attempts_newest_first() {
    let fake = Fake::new(&[
        offer(1, 11, 0.3, Host::NeverBoots),
        offer(2, 12, 0.4, Host::Good),
    ]);
    let ctx = fake.ctx("{}");
    fake.run(&ctx, &flags(&["--expire", "1h"]), false)
        .0
        .unwrap();
    let ctx = fake.ctx("{}");
    crate::launches::list(&ctx, 20).unwrap();
    let envelope = crate::output::envelope(&ctx, "launches", &Ok(()));
    let launches = super::fake_vast::result(&envelope)
        .get("launches")
        .and_then(Value::as_list)
        .unwrap();
    let machines: Vec<_> = launches
        .iter()
        .map(|l| l.as_dict().unwrap().get("machine_id").cloned())
        .collect();
    assert_eq!(machines, [Some(Value::Int(12)), Some(Value::Int(11))]);
    let human = fake.env.ctx().clock(&fake.clock).build();
    crate::launches::list(&human, 1).unwrap();
    let out = crate::testing::out(&human);
    assert!(out.contains("Machine") && out.contains("12"), "{out}");
    assert!(!out.contains("wait_timeout"), "{out}");
}

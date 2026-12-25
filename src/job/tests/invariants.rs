//! Invariants of the job record. See docs/invariants-and-state-machines.md.

use super::*;
use crate::testing::{http, instances_page, out, routed, strs, words, FakeRunner};
use proptest::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;

/// What one `refresh` can find, by number, so proptest can pick it.
fn seen(n: u8) -> Seen {
    match n % 10 {
        0 => live("setup", None, false),
        1 => live("job", None, false),
        2 => live("job", Some(0), false),
        3 => live("job", Some(1), true),
        4 => live("lost", None, false),
        5 => Seen::Gone,
        6 => Seen::Down("stopped".into()),
        7 => Seen::Down("loading".into()),
        _ => Seen::Unreachable(Error::msg("no answer")),
    }
}

/// One step of a command on the copy in memory: `refresh`, which does
/// nothing once destroyed, or (step 9) `gpu job outputs` finishing a
/// download, which it only starts after the supervisor reported an exit
/// or was found lost on a running instance.
/// `last` is the supervisor's final word once it gave one: an exit stays
/// in its status file and a lost supervisor does not come back, so later
/// observations repeat it rather than report the job running again.
fn refreshed(record: &mut Record, last: &mut Option<Option<i32>>, n: u8, now: i64) {
    if n % 10 == 9 {
        if !record.done() && last.is_some() {
            record.collection = Outputs::Collected;
        }
        return;
    }
    if record.done() {
        return;
    }
    let mut observed = seen(n);
    if let Seen::Live(_, status) = &observed {
        match *last {
            Some(Some(code)) => observed = live("job", Some(code), status.timed),
            Some(None) => observed = live("lost", None, false),
            None if status.exit.is_some() => *last = Some(status.exit),
            None if status.phase == "lost" => *last = Some(None),
            None => {}
        }
    }
    apply(record, &observed, now);
}

/// An instance that is gone or going runs nothing, so the record must not
/// say so.
fn settled(record: &Record) -> bool {
    record.instance_state == Instance::Up
        || record.instance_state == Instance::Stopped
        || (record.state() != BOOTING && record.state() != RUNNING)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    /// INV-1, one process: any sequence of observations, each saved,
    /// leaves a destroyed record in an ended state, and never undoes
    /// destroyed, collected or an exit code.
    #[test]
    fn one_process_never_leaves_a_destroyed_job_running(
        steps in prop::collection::vec(any::<u8>(), 0..12),
    ) {
        let env = TestEnv::new();
        let ctx = env.ctx().build();
        let mut r = record();
        let mut last = None;
        for (i, n) in steps.iter().enumerate() {
            let before = r.clone();
            refreshed(&mut r, &mut last, *n, 2_000 + 100 * i as i64);
            save(&ctx, &mut r).unwrap();
            prop_assert!(settled(&r), "{:?}", r);
            prop_assert!(r.done() >= before.done());
            prop_assert!(r.collected() >= before.collected());
            prop_assert!(r.job.exit().is_some() >= before.job.exit().is_some());
        }
    }

    /// `merge` keeps what either copy recorded: destroyed, collected,
    /// cancelled and the exit code are never lost.
    #[test]
    fn merging_never_forgets_what_either_copy_recorded(
        mine in prop::collection::vec(any::<u8>(), 0..8),
        theirs in prop::collection::vec(any::<u8>(), 0..8),
    ) {
        let mut a = record();
        let mut b = record();
        let (mut last_a, mut last_b) = (None, None);
        for (i, n) in mine.iter().enumerate() {
            refreshed(&mut a, &mut last_a, *n, 2_000 + 100 * i as i64);
        }
        for (i, n) in theirs.iter().enumerate() {
            refreshed(&mut b, &mut last_b, *n, 2_050 + 100 * i as i64);
        }
        let mut merged = a.clone();
        merged.merge(&b);
        prop_assert_eq!(merged.done(), a.done() || b.done());
        prop_assert_eq!(merged.collected(), a.collected() || b.collected());
        prop_assert!(merged.job.exit().is_some() == (a.job.exit().is_some() || b.job.exit().is_some()));
        if b.state() == CANCELLED {
            prop_assert_eq!(merged.state(), CANCELLED);
        }
        prop_assert!(settled(&merged), "{:?}", merged);
    }
}

/// INV-1, two processes. `status` A connects and sees the job running;
/// meanwhile `status` B, working from the same older copy, finds the
/// instance gone and saves `expired`. A then saves. Each field merges to
/// the later value, and the label comes from the instance being gone, so
/// the job never reads `running` again.
#[test]
fn a_destroyed_job_never_reads_running_after_two_saves() {
    let env = TestEnv::new();
    let ctx = env.ctx().build();
    let stored = record();
    save(&ctx, &mut stored.clone()).unwrap();
    let mut a = stored.clone();
    apply(&mut a, &live("job", None, false), 8_100);
    let mut b = stored.clone();
    apply(&mut b, &Seen::Gone, 8_200);
    assert_eq!(b.state(), EXPIRED);
    save(&ctx, &mut b).unwrap();
    save(&ctx, &mut a).unwrap();
    // `gpu job status` runs no command for a destroyed record.
    status(&ctx, &stored.job_id).unwrap();
    let shown = out(&ctx);
    assert!(a.done());
    assert!(settled(&a), "saved as {} and destroyed", a.state());
    assert!(!shown.contains(": running"), "{shown}");
}

/// A Vast whose destroy fails until `heal` is set. The instance stays
/// listed, and so billing, until a destroy goes through.
fn breaking_vast() -> (Arc<FakeRunner>, Arc<AtomicBool>) {
    let healed = Arc::new(AtomicBool::new(false));
    let gone = Arc::new(AtomicBool::new(false));
    let (h, g) = (healed.clone(), gone.clone());
    let runner = FakeRunner::new(move |cmd| match strs(&words(cmd))[..] {
        ["DELETE", "/api/v0/instances/123/"] if h.load(Relaxed) => {
            g.store(true, Relaxed);
            http(200, "{}")
        }
        ["GET", "/api/v1/instances/"] if g.load(Relaxed) => instances_page("[]"),
        ["GET", "/api/v1/instances/"] => {
            instances_page(r#"[{"id":123,"actual_status":"running"}]"#)
        }
        _ => Err(crate::process::RunError::TimedOut),
    });
    (runner, healed)
}

fn destroys(runner: &FakeRunner) -> usize {
    routed(runner, "DELETE /api/v0/instances/").len()
}

/// INV-2. A job whose outputs were collected but whose destroy failed is
/// saved with the destroy still owed, reads `destroying`, and the next
/// `gpu job outputs` and `gpu job ls` retry the destroy until it works.
#[test]
fn collected_outputs_never_leave_a_billing_instance_unnoticed() {
    let env = TestEnv::new();
    let (runner, healed) = breaking_vast();
    let ctx = env.ctx().runner(&runner).build();
    let mut r = record();
    r.job = Job::Exited(Exit {
        code: 0,
        timed_out: false,
    });
    r.collection = Outputs::Collected;
    r.instance_state = Instance::Destroying;
    save(&ctx, &mut r).unwrap();
    assert_eq!(r.state(), DESTROYING);

    let again = outputs(&ctx, &r.job_id).unwrap_err();
    assert!(again.text().contains("may still bill"), "{}", again.text());
    assert!(destroys(&runner) > 0, "outputs did not retry the destroy");
    let before = destroys(&runner);
    ls(&ctx, None).unwrap();
    assert!(destroys(&runner) > before, "ls did not retry the destroy");
    assert_eq!(load(&ctx, &r.job_id).unwrap().state(), DESTROYING);

    healed.store(true, Relaxed);
    ls(&ctx, None).unwrap();
    let saved = load(&ctx, &r.job_id).unwrap();
    assert!(saved.done(), "{saved:?}");
    assert_eq!(saved.state(), SUCCEEDED);
    let before = destroys(&runner);
    outputs(&ctx, &r.job_id).unwrap();
    assert_eq!(
        destroys(&runner),
        before,
        "a destroyed instance is not destroyed twice"
    );
}

/// INV-C. `gpu job cancel` never saves `cancelled` while the destroy is
/// unconfirmed: the record reads `destroying`, `gpu job outputs` retries
/// the destroy, and the label becomes `cancelled` once it went through.
#[test]
fn a_cancelled_job_has_no_billing_instance() {
    let env = TestEnv::new();
    let (runner, healed) = breaking_vast();
    let ctx = env.ctx().runner(&runner).build();
    let mut r = record();
    r.job = Job::Running;
    save(&ctx, &mut r).unwrap();
    let error = cancel(&ctx, &r.job_id).unwrap_err();
    assert!(error.text().contains("may still bill"), "{}", error.text());
    let saved = load(&ctx, &r.job_id).unwrap();
    assert!(
        saved.state() != CANCELLED || saved.done(),
        "saved as {} with the instance not destroyed",
        saved.state()
    );
    assert_eq!(saved.state(), DESTROYING);

    healed.store(true, Relaxed);
    let refused = outputs(&ctx, &r.job_id).unwrap_err();
    assert!(
        refused.text().contains("was cancelled"),
        "{}",
        refused.text()
    );
    let saved = load(&ctx, &r.job_id).unwrap();
    assert!(saved.done());
    assert_eq!(saved.state(), CANCELLED);
}

/// INV-L1. Destroying a job's instance settles its launch in the spend
/// ledger at the rented rate times the time it ran, so a finished job
/// stops holding its whole estimate for 24 hours.
#[test]
fn a_destroyed_job_settles_its_spend_at_the_time_it_billed() {
    let env = TestEnv::new();
    let (runner, healed) = breaking_vast();
    healed.store(true, Relaxed);
    let ctx = env.ctx().runner(&runner).build();
    let now = ctx.clock.now().as_second();
    let path = crate::spend::ledger_path(&ctx.env);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        format!(
            r#"{{"launches":[{{"key":"vast:123","at":{},"usd":2.0}}]}}"#,
            now - 1800
        ),
    )
    .unwrap();
    let mut r = record();
    r.created_at = now - 1800;
    r.expires_at = now + 7200;
    r.job = Job::Running;
    save(&ctx, &mut r).unwrap();
    cancel(&ctx, &r.job_id).unwrap();
    // Half an hour at $0.36 an hour.
    let total = crate::spend::window_total(&ctx).unwrap();
    assert!((total - 0.18).abs() < 0.01, "{total}");
}

/// INV-L1, found gone. A job whose instance another command destroyed
/// settles the first time a refresh sees it gone.
#[test]
fn a_job_found_gone_settles_its_spend() {
    let env = TestEnv::new();
    let runner = FakeRunner::new(|cmd| match strs(&words(cmd))[..] {
        ["GET", "/api/v1/instances/"] => instances_page("[]"),
        _ => Err(crate::process::RunError::TimedOut),
    });
    let ctx = env.ctx().runner(&runner).build();
    let now = ctx.clock.now().as_second();
    let path = crate::spend::ledger_path(&ctx.env);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        format!(
            r#"{{"launches":[{{"key":"vast:123","at":{},"usd":2.0}}]}}"#,
            now - 3600
        ),
    )
    .unwrap();
    let mut r = record();
    r.created_at = now - 3600;
    r.expires_at = now + 7200;
    r.job = Job::Running;
    save(&ctx, &mut r).unwrap();
    ls(&ctx, None).unwrap();
    assert!(load(&ctx, &r.job_id).unwrap().done());
    let total = crate::spend::window_total(&ctx).unwrap();
    assert!((total - 0.36).abs() < 0.01, "{total}");
}

/// INV-B: a record never reports more billed time than from its creation to
/// its deadline, where the instance's own expiry destroys it. A destroy
/// that is confirmed only after the deadline (a retry of one owed) records
/// billing as stopped at the deadline, as a refresh that finds the instance
/// gone already does.
#[test]
fn a_destroy_confirmed_after_the_deadline_bills_until_the_deadline() {
    let env = TestEnv::new();
    let (runner, healed) = breaking_vast();
    let ctx = env.ctx().runner(&runner).build();
    let now = ctx.clock.now().as_second();
    let mut r = record();
    r.created_at = now - 10 * 3600;
    r.expires_at = now - 9 * 3600;
    r.job = Job::Exited(Exit {
        code: 0,
        timed_out: false,
    });
    r.collection = Outputs::Collected;
    r.instance_state = Instance::Destroying;
    save(&ctx, &mut r).unwrap();
    healed.store(true, Relaxed);
    ls(&ctx, None).unwrap();
    let saved = load(&ctx, &r.job_id).unwrap();
    assert_eq!(saved.ended_at(), Some(r.expires_at), "{saved:?}");
    assert_eq!(saved.elapsed(now), 3600);
}

/// INV-B for a record that is not gone yet: an instance that is up, stopped
/// or owed a destroy bills until its deadline at most, so `status`, `ls`
/// and the MCP server never report a cost that grows past it.
#[test]
fn a_live_record_reports_billing_only_until_its_deadline() {
    for instance in [Instance::Up, Instance::Stopped, Instance::Destroying] {
        let mut r = record();
        r.instance_state = instance;
        assert_eq!(r.elapsed(99_999), 7_200, "{instance:?}");
        assert!((r.cost(99_999) - 0.72).abs() < 1e-9, "{instance:?}");
    }
    // A record saved by an earlier gpu with billing stopped after the
    // deadline reads the same.
    let mut r = record();
    r.instance_state = Instance::Gone { at: 99_000 };
    assert_eq!(r.elapsed(99_999), 7_200);
}

/// INV-B and INV-L1 for `--linger`: a collected job whose instance was kept
/// is refreshed by `gpu job ls` from the instance list alone, so once its
/// instance is gone the record says so and its spend is settled.
#[test]
fn a_lingering_instance_found_gone_by_ls_is_recorded_and_settled() {
    let env = TestEnv::new();
    let runner = FakeRunner::new(|cmd| match strs(&words(cmd))[..] {
        ["GET", "/api/v1/instances/"] => instances_page("[]"),
        _ => Err(crate::process::RunError::TimedOut),
    });
    let ctx = env.ctx().runner(&runner).build();
    let now = ctx.clock.now().as_second();
    let path = crate::spend::ledger_path(&ctx.env);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        format!(
            r#"{{"launches":[{{"key":"vast:123","at":{},"usd":2.0}}]}}"#,
            now - 3600
        ),
    )
    .unwrap();
    let mut r = record();
    r.created_at = now - 3600;
    r.expires_at = now + 7200;
    r.linger = 600;
    r.job = Job::Exited(Exit {
        code: 0,
        timed_out: false,
    });
    r.collection = Outputs::Collected;
    save(&ctx, &mut r).unwrap();
    ls(&ctx, None).unwrap();
    let saved = load(&ctx, &r.job_id).unwrap();
    assert!(saved.done(), "{saved:?}");
    assert_eq!(saved.state(), SUCCEEDED);
    let total = crate::spend::window_total(&ctx).unwrap();
    assert!((total - 0.36).abs() < 0.01, "{total}");
}

/// A lingering instance that is listed but stopped or exited still bills
/// and cannot expire: `ls` records it stopped and reports its provider
/// status, as it does for a job not collected yet. A list it cannot read
/// counts as unreachable.
#[test]
fn ls_reports_a_lingering_instance_that_stopped_and_a_list_it_cannot_read() {
    for (reply, provider, unreachable) in [
        (
            r#"[{"id":123,"actual_status":"exited"}]"#,
            Some("exited"),
            0,
        ),
        ("not a list", None, 1),
    ] {
        let env = TestEnv::new();
        let runner = FakeRunner::new(move |cmd| match strs(&words(cmd))[..] {
            ["GET", "/api/v1/instances/"] => instances_page(reply),
            _ => Err(crate::process::RunError::TimedOut),
        });
        let ctx = env.ctx().runner(&runner).build();
        let mut r = record();
        r.linger = 600;
        r.job = Job::Exited(Exit {
            code: 0,
            timed_out: false,
        });
        r.collection = Outputs::Collected;
        save(&ctx, &mut r).unwrap();
        ls(&ctx, None).unwrap();
        let result = ctx.result_snapshot();
        let entry = match result.get("jobs") {
            Some(Value::List(jobs)) => jobs[0].as_dict().unwrap().clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            entry.get("provider_status").and_then(Value::as_str),
            provider,
            "{reply}"
        );
        assert_eq!(result.get("unreachable"), Some(&Value::Int(unreachable)));
        let saved = load(&ctx, &r.job_id).unwrap();
        let state = if provider.is_some() {
            Instance::Stopped
        } else {
            r.instance_state
        };
        assert_eq!(saved.instance_state, state, "{reply}");
    }
}

/// The same refresh never connects to a lingering instance that is still
/// listed: its job is over and its outputs are local, so `ls` stays fast and
/// the record keeps its state.
#[test]
fn ls_does_not_connect_to_a_lingering_instance_that_is_still_up() {
    let env = TestEnv::new();
    let runner = FakeRunner::new(|cmd| match strs(&words(cmd))[..] {
        ["GET", "/api/v1/instances/"] => {
            instances_page(r#"[{"id":123,"actual_status":"running"}]"#)
        }
        _ => Err(crate::process::RunError::TimedOut),
    });
    let ctx = env.ctx().runner(&runner).build();
    let mut r = record();
    r.linger = 600;
    r.job = Job::Exited(Exit {
        code: 0,
        timed_out: false,
    });
    r.collection = Outputs::Collected;
    save(&ctx, &mut r).unwrap();
    ls(&ctx, None).unwrap();
    assert_eq!(load(&ctx, &r.job_id).unwrap(), r);
    for call in runner.calls() {
        let route = crate::testing::vast_call(&call).unwrap().route();
        assert_eq!(route, "GET /api/v1/instances/");
    }
}

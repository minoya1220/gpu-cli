//! Invariants of the job record. See docs/invariants-and-state-machines.md.

use super::*;
use crate::testing::{out, FakeRunner};
use proptest::prelude::*;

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
            record.collected = true;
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

/// A destroyed instance runs nothing, so the record must not say so.
fn settled(record: &Record) -> bool {
    !record.destroyed || (record.state != BOOTING && record.state != RUNNING)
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
            prop_assert!(r.destroyed >= before.destroyed);
            prop_assert!(r.collected >= before.collected);
            prop_assert!(r.exit_code.is_some() >= before.exit_code.is_some());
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
        prop_assert_eq!(merged.destroyed, a.destroyed || b.destroyed);
        prop_assert_eq!(merged.collected, a.collected || b.collected);
        prop_assert!(merged.exit_code.is_some() == (a.exit_code.is_some() || b.exit_code.is_some()));
        if b.state == CANCELLED {
            prop_assert_eq!(merged.state.as_str(), CANCELLED);
        }
    }
}

/// INV-1, two processes. `status` A connects and sees the job running;
/// meanwhile `status` B, working from the same older copy, finds the
/// instance gone and saves `expired`, destroyed. A then saves. The merge
/// keeps destroyed but takes A's `running`, and `refresh` never looks at
/// a destroyed record again, so the job reads `running` for good.
#[test]
#[ignore = "INV-1 is broken: see docs/invariants-and-state-machines.md"]
fn a_destroyed_job_never_reads_running_after_two_saves() {
    let env = TestEnv::new();
    let ctx = env.ctx().build();
    let stored = record();
    save(&ctx, &mut stored.clone()).unwrap();
    let mut a = stored.clone();
    apply(&mut a, &live("job", None, false), 8_100);
    let mut b = stored.clone();
    apply(&mut b, &Seen::Gone, 8_200);
    assert_eq!(b.state, EXPIRED);
    save(&ctx, &mut b).unwrap();
    save(&ctx, &mut a).unwrap();
    // `gpu job status` runs no command for a destroyed record.
    status(&ctx, &stored.job_id).unwrap();
    let shown = out(&ctx);
    assert!(a.destroyed);
    assert!(settled(&a), "saved as {} and destroyed", a.state);
    assert!(!shown.contains(": running"), "{shown}");
}

/// INV-2. `gpu job outputs` downloads, sets collected, then fails to
/// destroy (linger 0) and saves collected and not destroyed. A second
/// `gpu job outputs` returns at once ("collecting twice is harmless")
/// and `gpu job ls` skips collected records, so nothing retries the
/// destroy or reports that the instance still bills.
#[test]
#[ignore = "INV-2 is broken: see docs/invariants-and-state-machines.md"]
fn collected_outputs_never_leave_a_billing_instance_unnoticed() {
    let env = TestEnv::new();
    let mut r = record();
    r.state = SUCCEEDED.into();
    r.exit_code = Some(0);
    r.collected = true;
    let runner = FakeRunner::new(|_| Err(crate::process::RunError::TimedOut));
    let ctx = env.ctx().runner(&runner).build();
    save(&ctx, &mut r).unwrap();
    let again = outputs(&ctx, &r.job_id);
    ls(&ctx, None).unwrap();
    assert!(
        again.is_err() || !runner.calls().is_empty(),
        "outputs reported success for an instance nobody destroyed"
    );
}

/// INV-C. `gpu job cancel` saves `cancelled` before it knows the destroy
/// worked, and keeps it when the destroy fails. The MCP server counts
/// `cancelled` as ended, and `gpu job outputs` refuses a cancelled job, so
/// the record reads ended while the instance bills until its deadline.
#[test]
#[ignore = "INV-C is broken: see docs/invariants-and-state-machines.md"]
fn a_cancelled_job_has_no_billing_instance() {
    let env = TestEnv::new();
    let runner = FakeRunner::new(|_| Err(crate::process::RunError::TimedOut));
    let ctx = env.ctx().runner(&runner).build();
    let mut r = record();
    r.state = RUNNING.into();
    save(&ctx, &mut r).unwrap();
    assert!(cancel(&ctx, &r.job_id).is_err(), "the destroy failed");
    let saved = load(&ctx, &r.job_id).unwrap();
    assert!(
        saved.state != CANCELLED || saved.destroyed,
        "saved as {} with the instance not destroyed",
        saved.state
    );
}

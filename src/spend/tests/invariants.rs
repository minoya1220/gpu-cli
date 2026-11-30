//! Invariants of the launch spend ledger. See
//! docs/invariants-and-state-machines.md.

use super::*;
use proptest::prelude::*;

#[derive(Debug, Clone)]
enum Op {
    Reserve(f64),
    Claim(usize),
    Release(usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0.0..3.0f64).prop_map(Op::Reserve),
        any::<usize>().prop_map(Op::Claim),
        any::<usize>().prop_map(Op::Release),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    /// INV-L1: reserve, claim and release never take the 24-hour total
    /// over the cap, and a refused reserve writes nothing.
    #[test]
    fn reserve_claim_and_release_keep_the_total_under_the_cap(
        cap in 0.5..10.0f64,
        seeded in 0.0..10.0f64,
        ops in prop::collection::vec(op(), 0..12),
    ) {
        let t = TestEnv::new();
        let ctx = t.ctx().build();
        let now = ctx.clock.now().as_second();
        // An earlier launch, possibly already over the cap after settling.
        seed(&ctx, &[("vast:0", now - 60, seeded)]);
        let mut held: Vec<Option<Reservation>> = Vec::new();
        let mut claimed = 0;
        for op in ops {
            let before = window_total(&ctx).unwrap();
            match op {
                Op::Reserve(estimate) => match reserve(&ctx, budget(cap, estimate)) {
                    Ok(r) => {
                        held.push(r);
                        prop_assert!(window_total(&ctx).unwrap() <= cap);
                    }
                    Err(e) => {
                        prop_assert_eq!(e.exit_code(), 15);
                        prop_assert!(before + estimate > cap);
                        prop_assert_eq!(window_total(&ctx).unwrap(), before);
                    }
                },
                Op::Claim(i) if !held.is_empty() => {
                    let i = i % held.len();
                    claimed += 1;
                    claim_best_effort(&ctx, held[i].take(), &format!("vast:c{claimed}"));
                    prop_assert_eq!(window_total(&ctx).unwrap(), before);
                }
                Op::Release(i) if !held.is_empty() => {
                    let i = i % held.len();
                    release_best_effort(&ctx, held[i].take());
                    prop_assert!(window_total(&ctx).unwrap() <= before);
                }
                _ => {}
            }
            prop_assert!(window_total(&ctx).unwrap() <= cap.max(seeded));
        }
        for r in held.iter_mut() {
            release_best_effort(&ctx, r.take());
        }
    }
}

/// INV-L2. `gpu down` replaces a launch's estimate with what Vast billed,
/// and nothing rechecks the cap, so a bill above the estimate (storage or
/// bandwidth on top of the hourly rate) leaves the 24-hour total over
/// `max_daily_spend`. The next launch is then refused, which is the safe
/// side, but the stated rule "the total never exceeds the cap" does not
/// hold.
#[test]
#[ignore = "INV-L2 is broken: see docs/invariants-and-state-machines.md"]
fn the_total_never_exceeds_the_cap_after_settling() {
    let t = TestEnv::new();
    let ctx = t.ctx().build();
    let r = reserve(&ctx, budget(1.0, 0.9)).unwrap();
    claim_best_effort(&ctx, r, "vast:7");
    settle(&ctx, "vast:7", 1.2).unwrap();
    let total = window_total(&ctx).unwrap();
    assert!(total <= 1.0, "total {total} over the cap 1.0");
}

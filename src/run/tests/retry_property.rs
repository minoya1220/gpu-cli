//! Whatever each host does, a retried launch leaves nothing billing that it
//! does not report, and runs the user's command at most once.
use super::fake_vast::{flags, offer, result, Fake, Host};
use crate::pyjson::Value;

const HOSTS: [Host; 6] = [
    Host::Good,
    Host::NeverBoots,
    Host::DropsUpload,
    Host::JobFails,
    Host::LostMidRun,
    Host::DropsUploadAndDestroyFails,
];

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(64))]

    #[test]
    fn every_instance_ends_destroyed_or_owed_and_the_command_runs_at_most_once(
        hosts in proptest::collection::vec(0usize..HOSTS.len(), 1..6),
        retries in 0u32..4,
        detached in proptest::bool::ANY,
    ) {
        // One offer per machine, cheapest first, in the order generated.
        let offers: Vec<_> = hosts
            .iter()
            .enumerate()
            .map(|(n, &h)| offer(n as i64 + 1, n as i64 + 11, 0.3 + 0.01 * n as f64, HOSTS[h]))
            .collect();
        let fake = Fake::new(&offers);
        let ctx = fake.ctx("{}");
        let retries = retries.to_string();
        let (outcome, envelope) =
            fake.run(&ctx, &flags(&["--expire", "1h", "--retries", &retries]), detached);
        let state = fake.state();
        proptest::prop_assert!(state.started.len() <= 1, "{:?}", state.started);
        // Attempts never overlap.
        proptest::prop_assert!(state.max_live <= 1);
        proptest::prop_assert!(state.created.len() <= retries.parse::<usize>().unwrap() + 1);
        let code = outcome.as_ref().err().map(|e| e.exit_code());
        for id in state.live() {
            // Alive only as a started `gpu job start` job, or reported as
            // owed a destroy (exit 19) by the last attempt.
            let job = detached && outcome.is_ok() && state.started == [id];
            let owed = code == Some(19) && state.created.keys().last() == Some(&id);
            proptest::prop_assert!(job || owed, "{id} live; outcome {code:?}");
        }
        let attempts = result(&envelope)
            .get("attempts")
            .and_then(Value::as_list)
            .map_or(0, Vec::len);
        proptest::prop_assert_eq!(attempts, state.created.len());
    }
}

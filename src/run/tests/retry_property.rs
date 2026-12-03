//! Whatever each host does, a retried launch leaves nothing billing that it
//! does not report, runs the user's command at most once, and bills at most
//! its `--max-price` times its lifetime across all its attempts.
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
        cap_step in 0usize..6,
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
        // A price cap at or above some of the offers.
        let max_price = 0.3 + 0.01 * cap_step as f64;
        let cap = crate::pyfmt::float_repr(max_price);
        let (outcome, envelope) = fake.run(
            &ctx,
            &flags(&["--expire", "1h", "--retries", &retries, "--max-price", &cap]),
            detached,
        );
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
        // Every attempt rents at most --max-price, and the attempts bill one
        // after another until the launch's one deadline, an hour after it
        // began (an instance still live bills until then). So together they
        // bill at most --max-price times the lifetime: what the MCP server
        // reserves for the launch.
        let lifetime = 3600.0;
        let mut billed = 0.0;
        for (id, offer_id) in &state.created {
            let price = offers.iter().find(|o| o.id == *offer_id).unwrap().price;
            proptest::prop_assert!(price <= max_price, "{id} rented at {price} over {max_price}");
            let start = state.created_at[id];
            let end = state.destroyed_at.get(id).copied().unwrap_or(lifetime);
            proptest::prop_assert!(start >= 0.0 && end <= lifetime, "{id} billed {start}..{end}");
            billed += price * (end - start) / 3600.0;
        }
        proptest::prop_assert!(
            billed <= max_price * lifetime / 3600.0 + 1e-9,
            "billed {billed} over {}", max_price * lifetime / 3600.0
        );
    }
}

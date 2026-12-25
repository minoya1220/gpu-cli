//! `--min-gpu-power` and `--max-gpu-power`: inclusive bounds on the GPU's
//! power limit, Vast's `gpu_max_power` in whole watts per GPU. The fake
//! Vast ignores the bounds, so every check here is gpu's own, as if Vast
//! did not filter; nothing can rent.
use crate::pyjson::Value;
use crate::testing::*;
use std::sync::Arc;

/// Cheapest first: a power limit Vast reports as null, a 250 W card, one
/// with no power field at all, and a 350 W card.
const OFFERS: &[&str] = &[
    r#"{"id": 41, "machine_id": 4, "gpu_name": "RTX 3090", "num_gpus": 1, "gpu_ram": 24576, "gpu_max_power": null, "dph_total": 0.04, "reliability": 0.99, "verification": "verified"}"#,
    r#"{"id": 25, "machine_id": 2, "gpu_name": "RTX 3090", "num_gpus": 1, "gpu_ram": 24576, "gpu_max_power": 250.0, "dph_total": 0.05, "reliability": 0.99, "verification": "verified"}"#,
    r#"{"id": 40, "machine_id": 3, "gpu_name": "RTX 3090", "num_gpus": 1, "gpu_ram": 24576, "dph_total": 0.06, "reliability": 0.99, "verification": "verified"}"#,
    r#"{"id": 35, "machine_id": 1, "gpu_name": "RTX 3090", "num_gpus": 1, "gpu_ram": 24576, "gpu_max_power": 350.0, "dph_total": 0.09, "reliability": 0.99, "verification": "verified"}"#,
];

fn fake_vast() -> Arc<FakeRunner> {
    FakeRunner::new(|cmd| match strs(&words(cmd))[..] {
        ["POST", "/api/v0/bundles/"] => offers_reply(&format!("[{}]", OFFERS.join(", "))),
        _ => panic!("unexpected command: {:?}", cmd.argv),
    })
}

/// A runner that fails the test on any command at all.
fn no_commands() -> Arc<FakeRunner> {
    FakeRunner::new(|cmd| panic!("unexpected command: {:?}", cmd.argv))
}

const UP: &[&str] = &[
    "up",
    "--no-repo",
    "--mode",
    "container",
    "--gpu",
    "RTX 3090",
    "--expire",
    "2h",
    "--dry-run",
];

fn up(extra: &[&'static str]) -> Vec<&'static str> {
    let mut args = UP.to_vec();
    args.extend_from_slice(extra);
    args
}

/// Whether every command `runner` saw was an offer search, so nothing rented.
fn only_searched(runner: &FakeRunner) -> bool {
    vast_calls(runner)
        .iter()
        .all(|call| call.route() == "POST /api/v0/bundles/")
}

/// The offer ID in the dry run's create request.
fn dry_run_offer(output: &str) -> String {
    super::cli::dry_run_request(output).offer
}

#[test]
fn bounds_must_be_positive_whole_watts_with_min_at_most_max_before_any_query() {
    let t = TestEnv::new();
    let runner = no_commands();
    let ctx = t.ctx().runner(&runner).build();
    let launches: [&[&str]; 3] = [
        UP,
        &["offers", "--provider", "vast", "--gpu", "RTX 3090"],
        &["run", "--gpu", "RTX 3090", "--expire", "30m", "--dry-run"],
    ];
    let cases: [(&[&str], &str); 5] = [
        (
            &["--min-gpu-power", "0"],
            "--min-gpu-power must be a whole number of watts greater than 0",
        ),
        (
            &["--min-gpu-power", "-300"],
            "--min-gpu-power must be a whole number of watts greater than 0",
        ),
        (
            &["--max-gpu-power", "0"],
            "--max-gpu-power must be a whole number of watts greater than 0",
        ),
        (
            &["--min-gpu-power", "400", "--max-gpu-power", "300"],
            "--min-gpu-power 400 is above --max-gpu-power 300",
        ),
        (&["--min-gpu-power", "300.5"], "300.5"),
    ];
    for launch in launches {
        for (bounds, message) in cases {
            let mut args = launch.to_vec();
            args.extend_from_slice(bounds);
            if launch[0] == "run" {
                args.extend(["--", "true"]);
            }
            assert_eq!(main(&ctx, &args), 2, "{args:?}: {}", err(&ctx));
            let error = err(&ctx);
            assert!(error.contains(message), "{args:?}: {error}");
        }
    }
    assert!(runner.argvs().is_empty(), "{:?}", runner.argvs());
}

#[test]
fn bounds_go_into_the_vast_query() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    let args = up(&["--yes", "--min-gpu-power", "300", "--max-gpu-power", "400"]);
    assert_eq!(main(&ctx, &args), 0, "{}", err(&ctx));
    let power = |runner: &FakeRunner| {
        searches(runner)
            .last()
            .unwrap()
            .get("gpu_max_power")
            .cloned()
    };
    assert_eq!(
        power(&runner),
        Some(json(r#"{"gte": "300", "lte": "400"}"#))
    );
    assert_eq!(
        searches(&runner).last().unwrap().get("gpu_name"),
        Some(&json(r#"{"eq": "RTX 3090"}"#))
    );
    assert_eq!(main(&ctx, &up(&["--yes", "--max-gpu-power", "300"])), 0);
    assert_eq!(power(&runner), Some(json(r#"{"lte": "300"}"#)));
    assert_eq!(main(&ctx, &up(&["--yes"])), 0);
    assert_eq!(power(&runner), None);
}

#[test]
fn the_cheapest_pick_stays_inside_the_bounds_even_if_vast_does_not_filter() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    // Without a bound the null-power card is cheapest.
    assert_eq!(main(&ctx, &up(&["--yes"])), 0, "{}", err(&ctx));
    assert_eq!(dry_run_offer(&out(&ctx)), "41");

    assert_eq!(main(&ctx, &up(&["--yes", "--min-gpu-power", "300"])), 0);
    assert_eq!(dry_run_offer(&out(&ctx)), "35");

    // The cheaper cards without a known limit are skipped, not trusted.
    assert_eq!(main(&ctx, &up(&["--yes", "--max-gpu-power", "300"])), 0);
    assert_eq!(dry_run_offer(&out(&ctx)), "25");

    // Bounds equal to a card's limit include it.
    let exact = up(&["--yes", "--min-gpu-power", "350", "--max-gpu-power", "350"]);
    assert_eq!(main(&ctx, &exact), 0);
    assert_eq!(dry_run_offer(&out(&ctx)), "35");

    // Nothing inside the bounds: the existing no-capacity exit, no create.
    let none = up(&["--yes", "--min-gpu-power", "260", "--max-gpu-power", "340"]);
    assert_eq!(main(&ctx, &none), 10, "{}", out(&ctx));
    let error = err(&ctx) + &out(&ctx);
    assert!(error.contains("none meets these flags"), "{error}");
    assert!(only_searched(&runner));
}

#[test]
fn a_named_offer_outside_the_bounds_is_refused_before_renting() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    let low = up(&["--offer", "25", "--min-gpu-power", "300"]);
    assert_eq!(main(&ctx, &low), 1);
    let error = err(&ctx) + &out(&ctx);
    assert!(
        error.contains(
            "Offer 25 does not match these flags: it has a 250 W GPU power limit, below --min-gpu-power 300"
        ),
        "{error}"
    );
    assert!(!out(&ctx).contains("DRY RUN"));

    let high = up(&["--offer", "35", "--max-gpu-power", "300"]);
    assert_eq!(main(&ctx, &high), 1);
    let error = err(&ctx) + &out(&ctx);
    assert!(
        error.contains("it has a 350 W GPU power limit, above --max-gpu-power 300"),
        "{error}"
    );
    assert!(only_searched(&runner));

    // An offer inside the bounds is accepted.
    let inside = up(&["--offer", "35", "--min-gpu-power", "300"]);
    assert_eq!(main(&ctx, &inside), 0, "{}", err(&ctx));
    assert_eq!(dry_run_offer(&out(&ctx)), "35");
}

#[test]
fn an_offer_without_a_power_limit_never_matches_a_power_bound() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    for offer in ["40", "41"] {
        let args = up(&["--offer", offer, "--max-gpu-power", "1000"]);
        assert_eq!(main(&ctx, &args), 1, "{offer}");
        let error = err(&ctx) + &out(&ctx);
        assert!(
            error.contains(
                "its GPU power limit is not listed, so it cannot meet --max-gpu-power 1000"
            ),
            "{error}"
        );
        assert!(!out(&ctx).contains("DRY RUN"));
        // Without a bound the same offer is fine.
        assert_eq!(main(&ctx, &up(&["--offer", offer])), 0, "{}", err(&ctx));
    }
    assert!(only_searched(&runner));
}

#[test]
fn power_bounds_are_vast_only() {
    let t = TestEnv::new();
    let ctx = t.ctx().runner(&no_commands()).build();
    let modal = [
        "run",
        "--provider",
        "modal",
        "--gpu",
        "T4",
        "--expire",
        "30m",
        "--max-gpu-power",
        "300",
        "--dry-run",
        "--",
        "true",
    ];
    assert_eq!(main(&ctx, &modal), 2);
    let e = err(&ctx);
    assert!(
        e.contains("--max-gpu-power is not supported with --provider modal"),
        "{e}"
    );
    let tpu = [
        "up",
        "--tpu",
        "v5litepod-1",
        "--zone",
        "us-west4-a",
        "--min-gpu-power",
        "300",
        "--no-repo",
        "--expire",
        "2h",
        "--dry-run",
    ];
    assert_ne!(main(&ctx, &tpu), 0);
    assert!(err(&ctx).contains("do not apply to TPUs"), "{}", err(&ctx));
    let amd = [
        "up",
        "--provider",
        "runpod",
        "--gpu",
        "MI300X",
        "--min-gpu-power",
        "300",
        "--dry-run",
    ];
    assert_eq!(main(&ctx, &amd), 2);
    assert!(
        err(&ctx).contains("AMD providers do not support"),
        "{}",
        err(&ctx)
    );
    let amd_offers = ["offers", "--provider", "runpod", "--min-gpu-power", "300"];
    assert_ne!(main(&ctx, &amd_offers), 0);
    assert!(err(&ctx).contains("--min-gpu-power"), "{}", err(&ctx));
}

#[test]
fn a_bound_is_kept_in_the_typed_launch_arguments() {
    let bounds = crate::launch::PowerBounds {
        min: Some(300),
        max: Some(400),
    };
    assert!(bounds.admits(Some(300.0)));
    assert!(bounds.admits(Some(400.0)));
    assert!(!bounds.admits(Some(299.9)));
    assert!(!bounds.admits(Some(400.5)));
    assert!(!bounds.admits(None));
    assert!(!bounds.admits(Some(f64::NAN)));
    assert!(crate::launch::PowerBounds::default().admits(None));
    let power = |json: &str| crate::vast::offers::gpu_power_w(&dict(json));
    assert_eq!(power(r#"{"gpu_max_power": 350}"#), Some(350.0));
    assert_eq!(power(r#"{"gpu_max_power": "450.5"}"#), Some(450.5));
    for missing in [
        "{}",
        r#"{"gpu_max_power": null}"#,
        r#"{"gpu_max_power": true}"#,
        r#"{"gpu_max_power": "n/a"}"#,
    ] {
        assert_eq!(power(missing), None, "{missing}");
    }
    let flags = run_flags(
        &["--min-gpu-power", "300", "--max-gpu-power", "400"],
        &["true"],
    );
    let args = crate::launch::UpArgs::from(&flags);
    assert_eq!(args.gpu_power, bounds);
    assert_eq!(
        args.gpu_power.query_terms(),
        ["gpu_max_power>=300", "gpu_max_power<=400"]
    );
}

#[test]
fn gpu_offers_shows_the_power_limit_and_json_rows_carry_it() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    let offers = |extra: &[&str]| {
        let mut args = vec!["offers", "--provider", "vast", "--gpu", "RTX 3090"];
        args.extend_from_slice(extra);
        main(&ctx, &args)
    };
    let rows = |ctx: &crate::ctx::Ctx| -> Vec<crate::pyjson::Dict> {
        let object = dict(&out(ctx));
        let result = object.get("result").unwrap().as_dict().unwrap().clone();
        assert!(result.get("query").unwrap().as_str().is_some());
        result
            .get("offers")
            .unwrap()
            .as_list()
            .unwrap()
            .iter()
            .map(|o| o.as_dict().unwrap().clone())
            .collect()
    };
    let power = |row: &crate::pyjson::Dict| row.get("gpu_max_power_w").cloned();

    // Without a bound every offer is listed; an unknown limit is null.
    assert_eq!(offers(&["--json"]), 0, "{}", err(&ctx));
    let all = rows(&ctx);
    let listed: Vec<_> = all.iter().map(power).collect();
    assert_eq!(
        listed,
        [
            Some(Value::Null),
            Some(Value::Float(250.0)),
            Some(Value::Null),
            Some(Value::Float(350.0)),
        ]
    );

    // Every row is inside the bound.
    assert_eq!(offers(&["--min-gpu-power", "300", "--json"]), 0);
    let inside = rows(&ctx);
    assert_eq!(inside.len(), 1);
    assert_eq!(power(&inside[0]), Some(Value::Float(350.0)));
    assert_eq!(offers(&["--max-gpu-power", "300", "--json"]), 0);
    let inside = rows(&ctx);
    assert_eq!(inside.len(), 1);
    assert_eq!(power(&inside[0]), Some(Value::Float(250.0)));

    // The table has a power column, and the launch hint keeps the bound.
    assert_eq!(offers(&["--max-gpu-power", "300"]), 0);
    let text = out(&ctx);
    assert!(text.contains(" Pwr "), "{text}");
    assert!(text.contains(" 250W "), "{text}");
    assert!(text.contains("--offer 25 --max-gpu-power 300"), "{text}");
    assert_eq!(offers(&[]), 0);
    let text = out(&ctx);
    assert!(text.contains(" 350W "), "{text}");
    // An unknown limit shows as "?" in the power column.
    let unknown: Vec<&str> = text
        .lines()
        .find(|l| l.starts_with("41 "))
        .unwrap()
        .split_whitespace()
        .collect();
    assert_eq!(unknown[7], "?", "{text}");
}

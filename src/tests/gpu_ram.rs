//! `--min-gpu-ram`: the Vast query term, the `--offer` refusal and the shown
//! memory. The fake Vast honors the `gpu_ram` filter as Vast does (MB in the
//! search body, as in the offers); nothing can rent.
use crate::pyjson::Value;
use crate::testing::*;
use std::sync::Arc;

/// An 8 GB and a 16 GB RTX 5060 Ti; the 8 GB card is cheaper.
const SMALL: &str = r#"{"id": 8, "gpu_name": "RTX 5060 Ti", "num_gpus": 1, "gpu_ram": 8151, "dph_total": 0.05, "reliability": 0.99, "geolocation": "A", "verification": "verified"}"#;
const LARGE: &str = r#"{"id": 16, "gpu_name": "RTX 5060 Ti", "num_gpus": 1, "gpu_ram": 16311, "dph_total": 0.09, "reliability": 0.99, "geolocation": "B", "verification": "verified"}"#;

fn fake_vast() -> Arc<FakeRunner> {
    FakeRunner::new(|cmd| match strs(&words(cmd))[..] {
        ["POST", "/api/v0/bundles/"] => {
            let body = vast_call(cmd).unwrap().body.unwrap();
            let minimum = match body.get("gpu_ram").and_then(|ram| ram.get("gte")) {
                Some(Value::Float(mb)) => Some(*mb),
                _ => None,
            };
            let offers: Vec<&str> = [(SMALL, 8151.0), (LARGE, 16311.0)]
                .into_iter()
                .filter(|(_, mb)| minimum.is_none_or(|min| *mb >= min))
                .map(|(offer, _)| offer)
                .collect();
            offers_reply(&format!("[{}]", offers.join(", ")))
        }
        _ => panic!("unexpected command: {:?}", cmd.argv),
    })
}

const UP: &[&str] = &[
    "up",
    "--no-repo",
    "--mode",
    "container",
    "--gpu",
    "RTX 5060 Ti",
    "--expire",
    "2h",
    "--dry-run",
];

fn up(extra: &[&'static str]) -> Vec<&'static str> {
    let mut args = UP.to_vec();
    args.extend_from_slice(extra);
    args
}

/// The `gpu_ram` filter of each offer search.
fn ram_filters(runner: &FakeRunner) -> Vec<Option<Value>> {
    searches(runner)
        .iter()
        .map(|body| body.get("gpu_ram").cloned())
        .collect()
}

#[test]
fn minimum_goes_into_the_vast_query_and_the_cheapest_pick_respects_it() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(main(&ctx, &up(&["--yes"])), 0, "{}", err(&ctx));
    let output = out(&ctx);
    assert!(output.contains("1. id=8 RTX 5060 Ti x1 gpu_ram=8.2GB $0.050/hr"));
    assert_eq!(dry_run_offer(&output), "8");

    assert_eq!(
        main(&ctx, &up(&["--yes", "--min-gpu-ram", "15"])),
        0,
        "{}",
        err(&ctx)
    );
    let output = out(&ctx);
    assert_eq!(
        ram_filters(&runner).last().unwrap(),
        &Some(json(r#"{"gte": 15000.0}"#))
    );
    assert!(output.contains("1. id=16 RTX 5060 Ti x1 gpu_ram=16.3GB $0.090/hr"));
    assert!(!output.contains("id=8 "));
    assert_eq!(dry_run_offer(&output), "16");
}

/// The offer ID in the dry run's create request.
fn dry_run_offer(output: &str) -> String {
    super::cli::dry_run_request(output).offer
}

#[test]
fn an_offer_below_the_minimum_is_refused_with_its_memory() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(main(&ctx, &up(&["--offer", "8", "--min-gpu-ram", "15"])), 1);
    let error = err(&ctx);
    assert!(
        error.contains("Offer 8 has 8.2 GB of GPU RAM, below --min-gpu-ram 15.0"),
        "{error}"
    );
    assert!(!out(&ctx).contains("DRY RUN"));
    // The explanation reads the same search without the minimum; no create.
    let filters = ram_filters(&runner);
    assert_eq!(filters[0], Some(json(r#"{"gte": 15000.0}"#)));
    assert_eq!(filters[1], None);
    assert_eq!(routed(&runner, "POST ").len(), runner.calls().len());

    // An offer that meets the minimum is accepted.
    assert_eq!(
        main(&ctx, &up(&["--offer", "16", "--min-gpu-ram", "15"])),
        0,
        "{}",
        err(&ctx)
    );
    assert_eq!(dry_run_offer(&out(&ctx)), "16");

    // An ID that matches nothing keeps the existing message.
    assert_eq!(
        main(&ctx, &up(&["--offer", "99", "--min-gpu-ram", "15"])),
        1
    );
    assert!(err(&ctx).contains("Offer 99 does not match the current search"));
}

#[test]
fn json_results_carry_the_offer_gpu_ram_in_gb() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    let args = up(&["--yes", "--min-gpu-ram", "15", "--json"]);
    assert_eq!(main(&ctx, &args), 0, "{}", err(&ctx));
    let object = dict(&out(&ctx));
    let result = object.get("result").unwrap().as_dict().unwrap();
    assert_eq!(result.get("gpu_ram_gb"), Some(&Value::Float(16.311)));
}

#[test]
fn offer_rows_show_gpu_ram() {
    let offers = vec![dict(SMALL), dict(LARGE)];
    let rows = crate::vast::offers::offer_rows(&offers).unwrap();
    assert!(rows[0].contains(" 8.2 GB "), "{rows:?}");
    assert!(rows[1].contains("16.3 GB "), "{rows:?}");
}

#[test]
fn minimum_must_be_positive_and_is_vast_only() {
    let t = TestEnv::new();
    let ctx = t.ctx().build();
    for bad in ["0", "-1", "nan", "inf"] {
        assert_eq!(
            main(&ctx, &up(&["--yes", "--min-gpu-ram", bad])),
            2,
            "{bad}"
        );
        assert!(err(&ctx).contains("--min-gpu-ram must be greater than 0"));
    }
    let modal = [
        "run",
        "--provider",
        "modal",
        "--gpu",
        "T4",
        "--expire",
        "30m",
        "--min-gpu-ram",
        "15",
        "--dry-run",
        "--",
        "true",
    ];
    assert_eq!(main(&ctx, &modal), 2);
    let e = err(&ctx);
    assert!(
        e.contains("--min-gpu-ram is not supported with --provider modal"),
        "{e}"
    );
    let tpu = [
        "up",
        "--tpu",
        "v5litepod-1",
        "--zone",
        "us-west4-a",
        "--min-gpu-ram",
        "15",
        "--no-repo",
        "--expire",
        "2h",
        "--dry-run",
    ];
    assert_ne!(main(&ctx, &tpu), 0);
    assert!(err(&ctx).contains("do not apply to TPUs"));
}

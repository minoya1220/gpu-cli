//! `--min-gpu-power` and `--max-gpu-power`: inclusive bounds on the GPU's
//! power limit, Vast's `gpu_max_power` in whole watts per GPU. The fake
//! `vastai` ignores the bounds, so every check here is gpu's own, as if Vast
//! did not filter; nothing can rent.
use crate::testing::*;
use std::sync::Arc;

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

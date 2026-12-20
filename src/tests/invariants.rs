//! Invariants of offer choice and secret redaction. See
//! docs/invariants-and-state-machines.md.
use crate::testing::*;
use proptest::prelude::*;
use std::sync::Arc;

const SMALL: &str = r#"{"id": 8, "machine_id": 80, "gpu_name": "RTX 5060 Ti", "num_gpus": 1, "gpu_ram": 8151, "dph_total": 0.05, "reliability": 0.99, "verification": "verified"}"#;
const LARGE: &str = r#"{"id": 16, "machine_id": 160, "gpu_name": "RTX 5060 Ti", "num_gpus": 1, "gpu_ram": 16311, "dph_total": 0.09, "reliability": 0.99, "verification": "verified"}"#;

/// A Vast that answers every search with both cards, as a stale cache, a
/// changed query syntax or a server-side bug would. Nothing can rent.
fn unfiltered_vast() -> Arc<FakeRunner> {
    FakeRunner::new(|cmd| match strs(&words(cmd))[..] {
        ["POST", "/api/v0/bundles/"] => offers_reply(&format!("[{SMALL}, {LARGE}]")),
        _ => panic!("unexpected command: {:?}", cmd.argv),
    })
}

fn up(extra: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = [
        "up",
        "--no-repo",
        "--mode",
        "container",
        "--gpu",
        "RTX 5060 Ti",
        "--expire",
        "2h",
        "--dry-run",
        "--min-gpu-ram",
        "15",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.extend(extra.iter().map(|s| s.to_string()));
    args
}

fn launched(extra: &[&str]) -> String {
    let t = TestEnv::new();
    let runner = unfiltered_vast();
    let ctx = t.ctx().runner(&runner).build();
    let args = up(extra);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    assert_eq!(main(&ctx, &args), 0, "{}", err(&ctx));
    super::cli::dry_run_request(&out(&ctx)).offer
}

/// INV-O1. `gpu up` passes `--min-gpu-ram` (and the GPU name, count,
/// reliability and disk) to Vast and checks only the price itself, so an
/// offer Vast returns is launched whether or not it meets them.
#[test]
fn the_cheapest_pick_meets_min_gpu_ram_even_if_vast_does_not_filter() {
    assert_eq!(launched(&["--yes"]), "16");
}

/// INV-O1, `--offer`: the named offer is checked for its ID and price only.
#[test]
fn a_named_offer_meets_min_gpu_ram_even_if_vast_does_not_filter() {
    let t = TestEnv::new();
    let runner = unfiltered_vast();
    let ctx = t.ctx().runner(&runner).build();
    let args = up(&["--offer", "8"]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    assert_ne!(
        main(&ctx, &args),
        0,
        "launched an 8 GB card for --min-gpu-ram 15"
    );
}

/// INV-O1: when every offer Vast lists fails a requested filter, the launch
/// is refused with the filter it fails and what to do, and nothing is
/// planned.
#[test]
fn offers_that_all_fail_a_filter_are_refused_by_name() {
    let t = TestEnv::new();
    let runner = FakeRunner::new(|cmd| match strs(&words(cmd))[..] {
        ["POST", "/api/v0/bundles/"] => offers_reply(&format!("[{SMALL}]")),
        _ => panic!("unexpected command: {:?}", cmd.argv),
    });
    let ctx = t.ctx().runner(&runner).build();
    let args = up(&["--yes"]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    assert_ne!(main(&ctx, &args), 0);
    let message = err(&ctx);
    assert!(message.contains("none meets these flags"), "{message}");
    assert!(message.contains("below --min-gpu-ram 15"), "{message}");
    assert!(message.contains("relax the flag"), "{message}");
}

/// INV-O1, `--offer`: a listed offer that fails a filter is refused with
/// that filter, not swapped for another card.
#[test]
fn a_named_offer_that_fails_a_filter_is_refused_by_name() {
    let t = TestEnv::new();
    let runner = unfiltered_vast();
    let ctx = t.ctx().runner(&runner).build();
    let args = up(&["--offer", "8"]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    assert_ne!(main(&ctx, &args), 0);
    let message = err(&ctx);
    assert!(message.contains("below --min-gpu-ram 15"), "{message}");
}

fn key() -> impl Strategy<Value = String> {
    prop::sample::select(
        &[
            "api_key",
            "API-KEY",
            "token",
            "VAST_TOKEN",
            "secret",
            "client_secret",
            "password",
            "passwd",
            "authorization",
        ][..],
    )
    .prop_map(String::from)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    /// INV-S1: a secret-named key assigned one token (`k=v`, `k: v`,
    /// `"k": "v"`, `k: Bearer v`) never keeps that token, in any text.
    #[test]
    fn a_one_token_secret_assignment_is_always_redacted(
        key in key(),
        value in "[A-Za-z0-9_./+-]{6,24}",
        before in "[a-z ]{0,12}",
        after in "[a-z ]{0,12}",
        style in 0..4usize,
    ) {
        let assignment = match style {
            0 => format!("{key}={value}"),
            1 => format!("{key}: {value}"),
            2 => format!("\"{key}\": \"{value}\""),
            _ => format!("{key}: Bearer {value}"),
        };
        let text = format!("{before} {assignment} {after}");
        let shown = crate::redact::redact_text(&text);
        prop_assert!(!shown.contains(&value), "{text} -> {shown}");
    }

    /// INV-S2: a value registered with `protect_secret` never survives
    /// `safe_diagnostic`, wherever it sits in the text.
    #[test]
    fn a_protected_secret_never_survives_a_diagnostic(
        secrets in prop::collection::vec("[a-z0-9]{3,16}", 1..4),
        pieces in prop::collection::vec("[a-z0-9 :=]{0,10}", 1..6),
    ) {
        let t = TestEnv::new();
        let ctx = t.ctx().build();
        for secret in &secrets {
            ctx.protect_secret(secret);
        }
        let mut text = String::new();
        for (i, piece) in pieces.iter().enumerate() {
            text.push_str(piece);
            text.push_str(&secrets[i % secrets.len()]);
        }
        let shown = ctx.safe_diagnostic(&text);
        for secret in &secrets {
            prop_assert!(!shown.contains(secret.as_str()), "{text} -> {shown}");
        }
    }
}

/// INV-S1 counterexamples: a value after a scheme other than `Bearer`,
/// and the rest of a quoted value with a space in it.
#[test]
fn a_basic_auth_or_quoted_secret_is_redacted() {
    let basic = crate::redact::redact_text("Authorization: Basic dXNlcjpodW50ZXIy");
    assert!(!basic.contains("dXNlcjpodW50ZXIy"), "{basic}");
    let quoted = crate::redact::redact_text(r#"password="correct horse battery""#);
    assert!(!quoted.contains("horse battery"), "{quoted}");
    // The scheme word stays, so the text still says what kind of credential it was.
    for (text, shown) in [
        (
            "Authorization: Basic dXNlcjpodW50ZXIy",
            "Authorization: Basic REDACTED",
        ),
        (
            "authorization: Negotiate YIIGhgYJKoZ tail",
            "authorization: Negotiate REDACTED tail",
        ),
        (
            r#"password="correct horse battery"; next=1"#,
            r#"password="REDACTED"; next=1"#,
        ),
        ("secret='two words' x", "secret='REDACTED' x"),
        (
            r#""authorization": "Bearer abc def""#,
            r#""authorization": "Bearer REDACTED""#,
        ),
        ("token=abc secret=def", "token=REDACTED secret=REDACTED"),
        (r#"password="""#, r#"password="""#),
    ] {
        assert_eq!(crate::redact::redact_text(text), shown, "{text}");
        assert_eq!(crate::redact::redact_text(shown), shown, "{shown}");
    }
}

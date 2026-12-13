//! `gpu up` against Vast: the boot-time expiry guard in the onstart script,
//! `--cancel-unavail` refusals, and what an interrupted launch reports. All
//! provider calls are fakes; nothing rents an instance.

use std::process::Command;
use std::sync::Arc;

use jiff::Timestamp;

use super::cli::bash_n;
use super::instances::{editor_stubs, ssh_ready};
use crate::ctx::Clock;
use crate::expiry::local_time;
use crate::process::{Output, RunError};
use crate::pyjson::{Dict, Value};
use crate::redact::redact_text;
use crate::repos::Repo;
use crate::testing::fixture_config as defaults;
use crate::testing::*;
use crate::vast::expiry::GUARD_SOURCE;
use crate::vast::startup::{startup_script, ONSTART_LIMIT};

const DEADLINE: i64 = 4_102_444_800;
const CREATED: &str =
    r#"{"success": true, "new_contract": 123, "instance_api_key": "private-sentinel"}"#;
const ARMED: &str = r#"{"status": "armed", "deadline": 4102444800}"#;
const REFUSED: &str = r#"{"error": true, "status_code": 410, "msg": "error 410/3907: no_such_ask Instance type 42 is no longer available."}"#;
const UP: [&str; 11] = [
    "up",
    "--no-repo",
    "--mode",
    "container",
    "--gpu",
    "Tesla T4",
    "--offer",
    "42",
    "--yes",
    "--expire",
    "2h",
];

fn deadline() -> Timestamp {
    Timestamp::from_second(DEADLINE).unwrap()
}

fn script(mode: &str) -> String {
    startup_script(
        &Repo::from_arg("gpu-kernels"),
        mode,
        &defaults(),
        Some(deadline()),
    )
    .map(|script| unpack_onstart(&script))
    .unwrap()
}

/// The guard in an unpacked onstart script: its code (gzip+base64 on the
/// guard line in a plain script, a here-document in one packed whole), the
/// deadline its `boot` word starts it with, and the lines after it.
fn guard(script: &str) -> (String, String, Vec<&str>) {
    let lines: Vec<&str> = script.lines().collect();
    let line = lines[2];
    let deadline = line
        .split_once(" boot ")
        .unwrap()
        .1
        .split(' ')
        .next()
        .unwrap();
    let start = format!(
        r#"(setsid bash "$GPU_EXPIRE/guard.sh" boot {deadline} </dev/null >/dev/null 2>&1 &)"#
    );
    let install = line
        .strip_prefix(r#"mkdir -p "$GPU_EXPIRE" && chmod 700 "$GPU_EXPIRE" && "#)
        .and_then(|rest| rest.strip_suffix(&format!(" && {start}")))
        .unwrap();
    if let Some(packed) = install
        .strip_prefix("echo ")
        .and_then(|rest| rest.strip_suffix(r#" | base64 -d | gunzip >"$GPU_EXPIRE/guard.sh""#))
    {
        return (decode_packed(packed), deadline.into(), lines[3..].to_vec());
    }
    assert_eq!(install, r#"cat >"$GPU_EXPIRE/guard.sh" <<'GPU_GUARD_END'"#);
    let end = lines.iter().position(|l| *l == "GPU_GUARD_END").unwrap();
    let code = lines[3..end].iter().map(|l| format!("{l}\n")).collect();
    (code, deadline.into(), lines[end + 1..].to_vec())
}

#[test]
fn test_expire_script_starts_guard_first_with_absolute_deadline() {
    for mode in ["container", "vm"] {
        let script = script(mode);
        let lines: Vec<&str> = script.lines().collect();
        assert_eq!(lines[0], "#!/bin/bash");
        assert_eq!(
            lines[1],
            "GPU_EXPIRE=${HOME:-/root}/.local/state/gpu-expire"
        );
        let (_, deadline, rest) = guard(&script);
        assert_eq!(deadline, DEADLINE.to_string());
        assert_eq!(rest[0], if mode == "container" { "(" } else { "set -e" });
        // Everything after the guard is the script without a deadline.
        let plain = unpack_onstart(
            &startup_script(&Repo::from_arg("gpu-kernels"), mode, &defaults(), None).unwrap(),
        );
        assert_eq!(format!("{}\n{}", lines[0], rest.join("\n")) + "\n", plain);
        let result = bash_n(&script);
        assert!(result.status.success(), "{mode}: {result:?}");
    }
}

#[test]
fn test_guard_payload_is_the_guard_without_comment_lines() {
    let expected: String = GUARD_SOURCE
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .map(|line| format!("{line}\n"))
        .collect();
    // Both encodings: a plain script carries it gzip+base64, one packed whole
    // carries it as text.
    let mut encodings = Vec::new();
    for mode in ["container", "vm"] {
        let script = script(mode);
        encodings.push(script.lines().nth(2).unwrap().contains("<<'GPU_GUARD_END'"));
        let (decoded, _, _) = guard(&script);
        assert_eq!(decoded, expected, "{mode}");
        assert!(bash_n(&decoded).status.success());
    }
    assert_eq!(encodings, [false, true], "the vm script is packed whole");
    // Comments are the only thing dropped: every code line survives.
    assert_eq!(
        expected.lines().count(),
        GUARD_SOURCE
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .count()
    );
}

#[test]
fn test_both_guard_encodings_install_the_guard() {
    let expected: String = GUARD_SOURCE
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .map(|line| format!("{line}\n"))
        .collect();
    for mode in ["container", "vm"] {
        let env = TestEnv::new();
        let script = script(mode);
        let (_, _, rest) = guard(&script);
        // The script up to the guard, with the guard installed but not started.
        let head = &script[..script.len() - rest.join("\n").len() - 1];
        let head = head.replace(
            &format!(r#"(setsid bash "$GPU_EXPIRE/guard.sh" boot {DEADLINE} </dev/null >/dev/null 2>&1 &)"#),
            "true",
        );
        let out = Command::new("bash")
            .args(["-c", &head])
            .env("HOME", &env.home)
            .output()
            .unwrap();
        assert!(out.status.success(), "{mode}: {out:?}");
        let installed =
            std::fs::read_to_string(env.home.join(".local/state/gpu-expire/guard.sh")).unwrap();
        assert_eq!(installed, expected, "{mode}");
    }
}

#[test]
fn test_deadline_rounds_up_to_whole_seconds() {
    let at = Timestamp::from_second(DEADLINE).unwrap() + jiff::SignedDuration::from_millis(1);
    let script =
        startup_script(&Repo::from_arg("gpu-kernels"), "vm", &defaults(), Some(at)).unwrap();
    assert_eq!(
        guard(&unpack_onstart(&script)).1,
        (DEADLINE + 1).to_string()
    );
}

#[test]
fn test_guard_scripts_fit_vast_onstart_limit_with_room_for_long_repos() {
    let long_repo = format!("https://github.com/{}/{}", "o".repeat(39), "r".repeat(100));
    for mode in ["container", "vm"] {
        let script = startup_script(
            &Repo::from_arg(&long_repo),
            mode,
            &defaults(),
            Some(deadline()),
        )
        .unwrap();
        assert!(script.len() < ONSTART_LIMIT, "{mode}: {}", script.len());
    }
    // The longest generated script (VM) keeps a margin for configuration.
    assert!(
        startup_script(&Repo::NoRepo, "vm", &defaults(), Some(deadline()))
            .unwrap()
            .len()
            < ONSTART_LIMIT
    );
}

#[test]
fn test_oversized_script_fails_before_any_request() {
    let mut cfg = defaults();
    let identity: String = (0..ONSTART_LIMIT)
        .map(|i| format!("{:x}", i * 1664525 + 1013904223))
        .collect();
    cfg.insert("git_name", Value::Str(identity));
    let error = startup_script(&Repo::NoRepo, "container", &cfg, None).unwrap_err();
    assert!(error
        .text()
        .contains(&format!("{ONSTART_LIMIT} character onstart limit")));
}

#[test]
fn test_guard_survives_dry_run_redaction_unchanged() {
    for mode in ["container", "vm"] {
        let script = script(mode);
        let guard = script.lines().take(3).collect::<Vec<_>>().join("\n");
        assert_eq!(redact_text(&guard), guard, "{mode}");
    }
}

/// A launch that answers create with `create` and the expiry SSH with ARMED.
fn launch(create: Result<Output, RunError>) -> Arc<FakeRunner> {
    FakeRunner::new(move |cmd| match strs(&cmd.argv)[..] {
        ["vastai", "search", "offers", ..] => {
            ok(r#"[{"id": 42, "gpu_name": "Tesla T4", "num_gpus": 1, "dph_total": 0.1}]"#)
        }
        ["vastai", "create", "instance", ..] => create.clone(),
        ["vastai", "show", "instances", "--raw"] => ok(
            r#"[{"id": 123, "actual_status": "running", "ssh_host": "ssh1.vast.ai", "ssh_port": 22}]"#,
        ),
        ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", ..] => ok(ARMED),
        _ => ssh_ready(cmd),
    })
}

/// vastai 1.8.2 under `--raw`: the refusal on stderr, exit 0, no stdout.
fn refused(stderr: &str) -> Result<Output, RunError> {
    Ok(Output {
        code: 0,
        stdout: String::new(),
        stderr: stderr.into(),
    })
}

fn create_calls(runner: &FakeRunner) -> Vec<Vec<String>> {
    runner
        .argvs()
        .into_iter()
        .filter(|a| a.starts_with(&["vastai".into(), "create".into()]))
        .collect()
}

#[test]
fn test_create_passes_cancel_unavail_and_the_guard() {
    let t = TestEnv::new();
    let runner = launch(ok(CREATED));
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(main(&ctx, &UP), 0, "{}", err(&ctx));
    let create = &create_calls(&runner)[0];
    assert!(create.contains(&"--cancel-unavail".to_string()));
    let onstart = &create[create.iter().position(|a| a == "--onstart-cmd").unwrap() + 1];
    assert!(onstart.contains("/guard.sh\" boot "));
}

#[test]
fn test_cancel_unavail_refusal_is_no_capacity_and_creates_nothing() {
    for json in [false, true] {
        let t = TestEnv::new();
        let runner = launch(refused(&format!(
            "Update available: vastai 1.9.0\n{REFUSED}\n"
        )));
        let ctx = t.ctx().runner(&runner).build();
        let mut argv = UP.to_vec();
        if json {
            argv.push("--json");
        }
        assert_eq!(main(&ctx, &argv), 10, "{}", err(&ctx));
        assert!(runner.argvs().iter().all(|a| a[0] != "ssh"));
        assert_eq!(ctx.interrupt_notice(), None);
        if json {
            let envelope = dict(out(&ctx).trim());
            let result = envelope.get("result").and_then(Value::as_dict).unwrap();
            assert_eq!(result.get("created"), Some(&Value::Bool(false)));
            assert_eq!(result.get("id"), Some(&Value::Null));
            let error = envelope.get("error").and_then(Value::as_dict).unwrap();
            assert_eq!(error.get("code"), Some(&Value::str("no_capacity")));
        } else {
            let error = err(&ctx);
            assert!(
                error.contains("Vast has no capacity for this offer: error 410/3907"),
                "{error}"
            );
            assert!(error.contains("Next: gpu up with another --gpu model or --offer ID"));
            assert!(!error.contains("unreadable"), "{error}");
        }
    }
}

#[test]
fn test_other_create_refusals_report_vast_message() {
    let t = TestEnv::new();
    let runner = launch(refused(
        r#"{"error": true, "status_code": 400, "msg": "Insufficient credit; api_key=secret-sentinel"}"#,
    ));
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(main(&ctx, &UP), 1);
    let error = err(&ctx);
    assert!(
        error.contains("Vast did not create the instance: Insufficient credit"),
        "{error}"
    );
    assert!(!error.contains("secret-sentinel"), "{error}");
    assert_eq!(ctx.interrupt_notice(), None);
}

#[test]
fn test_unreadable_create_reply_without_refusal_still_points_to_ls() {
    let t = TestEnv::new();
    let runner = launch(refused("Update available: vastai 1.9.0\n"));
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(main(&ctx, &UP), 1);
    assert!(out(&ctx).contains("response was unreadable; run `gpu ls`"));
    assert!(err(&ctx).contains("no ID returned; expiry NOT verified. Its boot guard"));
    // An instance may exist, so an interrupt must still say so.
    let notice = ctx.interrupt_notice().unwrap();
    assert!(notice.starts_with("Vast may have created an instance; if so, it self-destroys at "));
    assert!(notice.ends_with(". Check: gpu ls"), "{notice}");
}

/// The boot deadline the create request carried.
fn boot_deadline(runner: &FakeRunner) -> Timestamp {
    let create = &create_calls(runner)[0];
    let onstart = &create[create.iter().position(|a| a == "--onstart-cmd").unwrap() + 1];
    Timestamp::from_second(guard(onstart).1.parse().unwrap()).unwrap()
}

#[test]
fn test_interrupt_after_create_names_instance_and_self_destroy_time() {
    let t = TestEnv::new();
    let runner = launch(ok(CREATED));
    let clock = FakeClock::now_real();
    let ctx = t.ctx().runner(&runner).clock(&clock).build();
    let now = clock.now().as_second();
    assert_eq!(main(&ctx, &UP), 0, "{}", err(&ctx));
    let at = boot_deadline(&runner);
    assert!((7199..=7201).contains(&(at.as_second() - now)));
    assert_eq!(
        ctx.interrupt_notice().unwrap(),
        format!(
            "Instance 123 keeps running; it self-destroys at {}. Check: gpu expire 123 show. Stop billing now: gpu down 123",
            local_time(&ctx, at)
        )
    );
}

#[test]
fn test_interrupt_without_expire_says_no_auto_destroy() {
    let t = TestEnv::new();
    let runner = launch(ok(CREATED));
    // Without --expire, past the non-terminal guardrail that requires it.
    let ctx = t.ctx().runner(&runner).build();
    let args = crate::launch::UpArgs {
        repo: Some(Repo::NoRepo),
        mode: Some("container".into()),
        gpu: Some("Tesla T4".into()),
        num_gpus: 1,
        offer: Some(42),
        yes: true,
        ..Default::default()
    };
    crate::launch::launch(&ctx, &args, &defaults(), None).unwrap();
    let create = &create_calls(&runner)[0];
    let onstart = &create[create.iter().position(|a| a == "--onstart-cmd").unwrap() + 1];
    assert!(!onstart.contains("guard.sh"));
    assert_eq!(
        ctx.interrupt_notice().unwrap(),
        "Instance 123 keeps running and billing, with no auto-destroy. Stop billing: gpu down 123"
    );
}

#[test]
fn test_dry_run_sets_no_interrupt_notice() {
    let t = TestEnv::new();
    let runner = launch(ok(CREATED));
    let ctx = t.ctx().runner(&runner).build();
    let mut argv = UP.to_vec();
    argv.push("--dry-run");
    assert_eq!(main(&ctx, &argv), 0, "{}", err(&ctx));
    assert!(create_calls(&runner).is_empty());
    assert_eq!(ctx.interrupt_notice(), None);
}

#[test]
fn test_ctrl_c_in_editor_picker_after_up_reports_running_instance() {
    let t = TestEnv::new();
    editor_stubs(&t);
    let runner = launch(ok(CREATED));
    let ctx = t
        .ctx()
        .runner(&runner)
        .interactive(true)
        .pickers(&["\x03"])
        .build();
    assert_eq!(main(&ctx, &UP), 130);
    assert!(out(&ctx).contains("Cancelled."));
    let error = err(&ctx);
    let at = local_time(&ctx, boot_deadline(&runner));
    assert!(
        error.contains(&format!(
            "Instance 123 keeps running; it self-destroys at {at}. Check: gpu expire 123 show. Stop billing now: gpu down 123"
        )),
        "{error}"
    );
}

#[test]
fn test_ssh_arm_failure_names_boot_guard_time() {
    let t = TestEnv::new();
    let runner = FakeRunner::new(move |cmd| match strs(&cmd.argv)[..] {
        ["vastai", "search", "offers", ..] => {
            ok(r#"[{"id": 42, "gpu_name": "Tesla T4", "num_gpus": 1, "dph_total": 0.1}]"#)
        }
        ["vastai", "create", "instance", ..] => ok(CREATED),
        ["vastai", "show", "instances", "--raw"] => ok(
            r#"[{"id": 123, "actual_status": "running", "ssh_host": "ssh1.vast.ai", "ssh_port": 22}]"#,
        ),
        ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", ..] => {
            ok(r#"{"error": "verification"}"#)
        }
        _ => ssh_ready(cmd),
    });
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(main(&ctx, &UP), 1);
    let at = local_time(&ctx, boot_deadline(&runner));
    let error = err(&ctx);
    assert!(
        error.contains(&format!(
            "Instance 123 created but expiry NOT verified; billing continues. Its boot guard should still destroy it at {at}.\n"
        )),
        "{error}"
    );
}

#[test]
fn test_request_dict_shape_for_refusal_is_redacted() {
    let ctx = TestEnv::new()
        .ctx()
        .runner(&FakeRunner::new(|_| {
            refused(r#"{"error": true, "status_code": 400, "msg": "token=abc"}"#)
        }))
        .build();
    let reply = crate::vast::Vast::new(&ctx)
        .create(&[Value::str("vastai"), Value::str("create")])
        .unwrap()
        .unwrap();
    let expected: Dict = Dict::from_iter([
        ("success".into(), Value::Bool(false)),
        ("msg".into(), Value::str("token=REDACTED")),
    ]);
    assert_eq!(reply, expected);
}

const PICK: [&str; 8] = [
    "up",
    "--no-repo",
    "--mode",
    "container",
    "--gpu",
    "Tesla T4",
    "--expire",
    "2h",
];

/// The first create is refused as gone; later ones succeed.
fn gone_then_created() -> Arc<FakeRunner> {
    gone_for(1)
}

/// The first `refusals` creates are refused as gone; later ones succeed.
fn gone_for(refusals: usize) -> Arc<FakeRunner> {
    let creates = std::sync::atomic::AtomicUsize::new(0);
    FakeRunner::new(move |cmd| match strs(&cmd.argv)[..] {
        ["vastai", "search", "offers", ..] => {
            ok(r#"[{"id": 42, "gpu_name": "Tesla T4", "num_gpus": 1, "dph_total": 0.1}]"#)
        }
        ["gh", "repo", "list", ..] => ok(&format!(
            "[{}]",
            (1..=8)
                .map(|i| format!(r#"{{"name": "project-{i}"}}"#))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        ["git", "-C", _, "rev-parse", "--show-toplevel"] => {
            Ok(Output::failed(128, "fatal: not a git repository"))
        }
        ["vastai", "create", "instance", ..] => {
            if creates.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < refusals {
                refused(REFUSED)
            } else {
                ok(CREATED)
            }
        }
        ["vastai", "show", "instances", "--raw"] => ok(
            r#"[{"id": 123, "actual_status": "running", "ssh_host": "ssh1.vast.ai", "ssh_port": 22}]"#,
        ),
        ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", ..] => ok(ARMED),
        _ => ssh_ready(cmd),
    })
}

#[test]
fn test_picker_returns_to_the_offer_list_when_the_offer_is_gone() {
    let t = TestEnv::new();
    let runner = gone_then_created();
    let ctx = t
        .ctx()
        .runner(&runner)
        .interactive(true)
        .pickers(&["\0\r\0yes\r", "\0\r\0yes\r", "2"])
        .build();
    let code = main(&ctx, &PICK);
    assert_eq!(code, 0, "{}", err(&ctx));
    // Offers are searched again, and the second create succeeded.
    assert_eq!(create_calls(&runner).len(), 2);
    let searches = runner
        .argvs()
        .iter()
        .filter(|a| a[..3] == ["vastai", "search", "offers"])
        .count();
    assert!(searches >= 2, "{searches}");
    assert!(!err(&ctx).contains("no capacity"), "{}", err(&ctx));
    let notice = "Vast has no capacity for this offer: error 410/3907: no_such_ask Instance type 42 is no longer available.";
    let shown = ctx.ui.shown();
    assert!(
        shown
            .iter()
            .any(|s| s.notice == notice && s.body.iter().any(|line| line.contains(notice))),
        "{shown:#?}"
    );
}

#[test]
fn test_picker_does_not_retry_once_the_instance_exists() {
    let t = TestEnv::new();
    let runner = FakeRunner::new(move |cmd| match strs(&cmd.argv)[..] {
        ["vastai", "search", "offers", ..] => {
            ok(r#"[{"id": 42, "gpu_name": "Tesla T4", "num_gpus": 1, "dph_total": 0.1}]"#)
        }
        ["vastai", "create", "instance", ..] => ok(CREATED),
        ["vastai", "show", "instances", "--raw"] => Ok(Output {
            code: 1,
            stdout: String::new(),
            stderr: "error: instance 123 host is no longer available\n".into(),
        }),
        _ => ssh_ready(cmd),
    });
    let ctx = t
        .ctx()
        .runner(&runner)
        .interactive(true)
        .pickers(&["\0\r\0yes\r"])
        .build();
    assert_ne!(main(&ctx, &PICK), 0);
    assert_eq!(create_calls(&runner).len(), 1);
    let stderr = err(&ctx);
    assert!(
        stderr.contains("Instance 123 created but expiry NOT verified; billing continues."),
        "{stderr}"
    );
}

#[test]
fn test_picker_cancel_after_the_offer_is_gone_exits_cancelled() {
    let t = TestEnv::new();
    let runner = gone_then_created();
    let ctx = t
        .ctx()
        .runner(&runner)
        .interactive(true)
        .pickers(&["\0\r\0yes\r", "\0\x03"])
        .build();
    assert_ne!(main(&ctx, &PICK), 0);
    assert_eq!(create_calls(&runner).len(), 1);
}

#[test]
fn test_explicit_offer_failure_still_exits_in_a_terminal() {
    let t = TestEnv::new();
    let runner = launch(refused(REFUSED));
    let ctx = t.ctx().runner(&runner).interactive(true).build();
    assert_eq!(main(&ctx, &UP), 10, "{}", err(&ctx));
    assert_eq!(create_calls(&runner).len(), 1);
    assert!(err(&ctx).contains("Vast has no capacity for this offer"));
}

#[test]
fn test_back_from_the_resumed_offer_list_returns_to_the_gpu_list() {
    let t = TestEnv::new();
    let runner = gone_then_created();
    let ctx = t
        .ctx()
        .runner(&runner)
        .interactive(true)
        .pickers(&[
            "\0Tesla T4\r\0\r\0yes\r",
            "\0\x1b[D\0Tesla T4\r\0\r\0yes\r",
            "2",
        ])
        .build();
    let args = ["up", "--no-repo", "--mode", "container", "--expire", "2h"];
    assert_eq!(main(&ctx, &args), 0, "{}", err(&ctx));
    assert_eq!(create_calls(&runner).len(), 2);
    let shown = ctx.ui.shown();
    let notice = shown
        .iter()
        .rposition(|s| !s.notice.is_empty())
        .expect("offer-gone notice shown");
    assert_eq!(shown[notice].title, "Offer: Tesla T4", "{shown:#?}");
    assert_eq!(shown[notice + 1].title, "GPU", "{shown:#?}");
}

#[test]
fn test_back_from_the_resumed_offer_list_with_a_gpu_flag_quits() {
    let t = TestEnv::new();
    let runner = gone_then_created();
    let ctx = t
        .ctx()
        .runner(&runner)
        .interactive(true)
        .pickers(&["\0\r\0yes\r", "\0\x1b[D\x1b[D"])
        .build();
    assert_ne!(main(&ctx, &PICK), 0);
    assert_eq!(create_calls(&runner).len(), 1);
    let titles: Vec<String> = ctx.ui.shown().into_iter().map(|s| s.title).collect();
    assert!(titles.iter().all(|t| t != "GPU"), "{titles:?}");
}

#[test]
fn test_back_from_the_resumed_offer_list_returns_through_the_gpu_category() {
    let t = TestEnv::new();
    let runner = gone_then_created();
    let ctx = t
        .ctx()
        .runner(&runner)
        .interactive(true)
        .pickers(&[
            "\0\x1b[B\0\r\0Tesla T4\r\0\r\0yes\r",
            "\0\x1b[D\0\x1b[D\0\x03",
        ])
        .build();
    let args = ["up", "--no-repo", "--mode", "container", "--expire", "2h"];
    assert_ne!(main(&ctx, &args), 0);
    assert_eq!(create_calls(&runner).len(), 1);
    let shown = ctx.ui.shown();
    let notice = shown
        .iter()
        .rposition(|s| !s.notice.is_empty())
        .expect("offer-gone notice shown");
    let titles: Vec<&str> = shown[notice..].iter().map(|s| s.title.as_str()).collect();
    let mut steps = titles.clone();
    steps.dedup();
    assert_eq!(
        steps,
        ["Offer: Tesla T4", "Datacenter Ampere/Ada/older", "GPU"],
        "{titles:?}"
    );
}

/// `gpu up` with no `--repo`: the repository is chosen in the picker.
const PICK_REPO: [&str; 7] = [
    "up",
    "--mode",
    "container",
    "--gpu",
    "Tesla T4",
    "--expire",
    "2h",
];

/// Screen titles from the first offer-gone notice on, without repeats.
fn steps_after_notice(ctx: &crate::ctx::Ctx) -> Vec<String> {
    let shown = ctx.ui.shown();
    let notice = shown
        .iter()
        .position(|s| !s.notice.is_empty())
        .expect("offer-gone notice shown");
    let mut steps: Vec<String> = shown[notice..].iter().map(|s| s.title.clone()).collect();
    steps.dedup();
    steps
}

#[test]
fn test_back_from_the_resumed_offer_list_returns_to_the_repository_subscreen() {
    for (keys, screen) in [
        ("\x009\x00owner/external\r", "Clone from URL"),
        ("\x008\x00project-8\r", "All repositories"),
    ] {
        let t = TestEnv::new();
        write_config(&t, &defaults());
        let runner = gone_then_created();
        let first = format!("{keys}\0\r\0yes\r");
        let ctx = t
            .ctx()
            .runner(&runner)
            .interactive(true)
            .pickers(&[&first, "\0\x1b[D\0\x1b[D\0\x03"])
            .build();
        assert_ne!(main(&ctx, &PICK_REPO), 0, "{screen}");
        assert_eq!(create_calls(&runner).len(), 1, "{screen}");
        assert_eq!(
            steps_after_notice(&ctx),
            ["Offer: Tesla T4", screen, "Repository"],
            "{screen}"
        );
    }
}

#[test]
fn test_back_from_the_resumed_offer_list_returns_to_the_local_directory() {
    let t = TestEnv::new();
    let dir = t.home.join("proj");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.display().to_string();
    let runner = gone_for(2);
    let first = format!("\x007\x00{path}\r\0\r\0yes\r");
    let again = format!("\0\x1b[D\0{path}\r\0\r\0yes\r");
    let ctx = t
        .ctx()
        .runner(&runner)
        .interactive(true)
        .pickers(&[&first, "no\r", &again, "\0\x03"])
        .build();
    assert_ne!(main(&ctx, &PICK_REPO), 0);
    assert_eq!(create_calls(&runner).len(), 2);
    let steps = steps_after_notice(&ctx);
    assert_eq!(
        steps[..2],
        ["Offer: Tesla T4", "From local directory"],
        "{steps:?}"
    );
    let mut titles: Vec<String> = ctx.ui.shown().into_iter().map(|s| s.title).collect();
    titles.dedup();
    let asked = titles.iter().filter(|t| t.starts_with("Keep ")).count();
    assert_eq!(asked, 1, "{titles:?}");
}

#[test]
fn test_a_definite_launch_error_destroys_the_new_instance_and_settles_it() {
    for (json, args) in [(false, UP.to_vec()), (true, UP.to_vec())] {
        let t = TestEnv::new();
        let destroyed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gone = destroyed.clone();
        let runner = FakeRunner::new(move |cmd| match strs(&cmd.argv)[..] {
            ["vastai", "search", "offers", ..] => {
                ok(r#"[{"id": 42, "gpu_name": "Tesla T4", "num_gpus": 1, "dph_total": 0.1}]"#)
            }
            ["vastai", "create", "instance", ..] => ok(CREATED),
            ["vastai", "destroy", "instance", "123", ..] => {
                gone.store(true, std::sync::atomic::Ordering::SeqCst);
                ok("")
            }
            ["vastai", "show", "instances", "--raw"] => {
                if gone.load(std::sync::atomic::Ordering::SeqCst) {
                    ok("[]")
                } else {
                    ok(
                        r#"[{"id": 123, "actual_status": "loading", "status_msg": "Error response from daemon: manifest for vastai/kvm:latest not found: manifest unknown"}]"#,
                    )
                }
            }
            _ => panic!("unexpected {:?}", cmd.argv),
        });
        let ctx = t.ctx().runner(&runner).build();
        let mut args = args.clone();
        if json {
            args.push("--json");
        }
        assert_eq!(main(&ctx, &args), 21, "{}", err(&ctx));
        assert!(destroyed.load(std::sync::atomic::Ordering::SeqCst));
        let text = if json { out(&ctx) } else { err(&ctx) };
        assert!(text.contains("Vast could not start instance 123"), "{text}");
        assert!(
            text.contains("manifest for vastai/kvm:latest not found"),
            "{text}"
        );
        assert!(text.contains("Instance 123 was destroyed."), "{text}");
        assert!(!text.contains("billing continues"), "{text}");
        if json {
            let object = crate::testing::dict(&text);
            let result = object.get("result").unwrap().as_dict().unwrap();
            assert_eq!(result.get("destroyed"), Some(&Value::Bool(true)));
            assert!(matches!(result.get("billed_seconds"), Some(Value::Int(_))));
            assert_eq!(
                object.get("error").unwrap().as_dict().unwrap().get("code"),
                Some(&Value::str("launch_failed"))
            );
        }
    }
}

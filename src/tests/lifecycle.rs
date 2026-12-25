//! Port of tests/test_lifecycle.py: lifecycle verification uses only fake
//! provider state and a fake clock.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::ctx::Clock;
use crate::testing::*;
use crate::vast::instance::wait_for_lifecycle;
use crate::vast::ssh_config::update_host;

#[test]
fn test_lifecycle_verifies_before_reporting() {
    for action in ["stop", "destroy"] {
        for outcome in ["success", "timeout", "failure", "poll_failure"] {
            let t = TestEnv::new();
            let clock = FakeClock::now_real();
            let started = clock.now().as_second() - 7200;
            let polls = Arc::new(AtomicUsize::new(0));
            let requested = Arc::new(AtomicBool::new(false));
            let (counter, asked) = (polls.clone(), requested.clone());
            let runner = FakeRunner::new(move |cmd| {
                let timeout = cmd.timeout.expect("every call has a timeout");
                assert!(0.0 < timeout && timeout <= 60.0);
                let method = if action == "destroy" { "DELETE" } else { "PUT" };
                if words(cmd) == [method, "/api/v0/instances/12/"] {
                    asked.store(true, Ordering::SeqCst);
                    if outcome == "failure" {
                        return http(400, r#"{"msg": "provider refused request"}"#);
                    }
                    return http(200, r#"{"success": true}"#);
                }
                assert_eq!(words(cmd), ["GET", "/api/v1/instances/"]);
                if asked.load(Ordering::SeqCst) {
                    counter.fetch_add(1, Ordering::SeqCst);
                    if outcome == "poll_failure" {
                        return http(503, "provider unavailable");
                    }
                }
                let status = if outcome == "success" && counter.load(Ordering::SeqCst) >= 3 {
                    if action == "destroy" {
                        return instances_page("[]");
                    }
                    "stopped"
                } else {
                    "running"
                };
                instances_page(&format!(
                    r#"[{{"id": 12, "gpu_name": "RTX 4090", "actual_status": "{status}", "dph_total": 0.36, "start_date": {started}}}]"#
                ))
            });
            // A managed alias that only a verified destroy may remove.
            update_host(
                &t.env(),
                &crate::testing::default_ssh_key(),
                &dict(r#"{"id": 12, "ssh_host": "ssh6.vast.ai", "ssh_port": 2222}"#),
            )
            .unwrap();
            let managed = t.home.join(".ssh").join("vst_config");
            let ctx = t.ctx().runner(&runner).clock(&clock).build();
            let args: &[&str] = if action == "destroy" {
                &["down", "12", "--yes"]
            } else {
                &["stop", "12"]
            };
            let expected = if outcome == "success" { 0 } else { 1 };
            assert_eq!(main(&ctx, args), expected, "{action} {outcome}");
            let (stdout, stderr) = (out(&ctx), err(&ctx));
            let removed = !read(&managed).contains("Host vast-12\n");
            if outcome == "success" {
                assert_eq!(polls.load(Ordering::SeqCst), 3);
                assert!(stdout.contains("Instance 12 (RTX 4090)"));
                let done = if action == "destroy" {
                    "destroyed after 2h00m; billed about $0.72 (estimate)."
                } else {
                    "stopped; storage charges may continue."
                };
                assert!(stdout.contains(done));
                assert_eq!(removed, action == "destroy");
            } else {
                assert!(stdout.is_empty(), "{action} {outcome}: {stdout}");
                assert!(stderr.contains("Instance 12"));
                assert!(!removed);
                if outcome == "timeout" {
                    assert_eq!(clock.elapsed(), 60.0);
                    assert!(stderr.contains("not verified"));
                }
                if outcome == "failure" {
                    assert_eq!(polls.load(Ordering::SeqCst), 0);
                    assert!(stderr.contains("failed"));
                }
            }
        }
    }
}

/// A key revoked between the ownership check and the destroy, or before the
/// check, gets a 404. Neither may read as "the instance is gone".
#[test]
fn a_wrong_key_on_destroy_or_stop_never_reads_as_done() {
    for refused_from in ["GET", "mutation", "verification"] {
        for args in [
            ["down", "12", "--yes", "--json"],
            ["stop", "12", "--json", ""],
        ] {
            let t = TestEnv::new();
            update_host(
                &t.env(),
                &default_ssh_key(),
                &dict(r#"{"id": 12, "ssh_host": "ssh6.vast.ai", "ssh_port": 2222}"#),
            )
            .unwrap();
            let mutated = AtomicBool::new(false);
            let runner = FakeRunner::new(move |cmd| {
                let read = words(cmd)[0] == "GET";
                let after = mutated.load(Ordering::SeqCst);
                if !read {
                    mutated.store(true, Ordering::SeqCst);
                }
                match (refused_from, read) {
                    ("GET", _) | ("mutation", false) => wrong_key(),
                    ("verification", true) if after => wrong_key(),
                    (_, true) => instances_page(r#"[{"id": 12, "actual_status": "running"}]"#),
                    (_, false) => http(200, r#"{"success": true}"#),
                }
            });
            let ctx = t
                .ctx()
                .runner(&runner)
                .clock(&FakeClock::now_real())
                .build();
            let args: Vec<&str> = args.into_iter().filter(|arg| !arg.is_empty()).collect();
            let code = main(&ctx, &args);
            let text = out(&ctx);
            if refused_from == "verification" {
                assert_ne!(code, 0, "{text}");
            } else {
                assert_eq!(code, 13, "{refused_from} {args:?}: {text}");
            }
            let reply = dict(&text);
            assert_eq!(reply.get("ok"), Some(&crate::pyjson::Value::Bool(false)));
            let result = reply.get("result").unwrap().as_dict().unwrap();
            assert!(result.get("state").is_none(), "{text}");
            assert!(crate::vast::ssh_config::has_host(&t.env(), "12").unwrap());
        }
    }
}

fn down_once(record: &str, json: bool) -> String {
    let t = TestEnv::new();
    let asked = Arc::new(AtomicBool::new(false));
    let flag = asked.clone();
    let listed = format!("[{record}]");
    let runner = FakeRunner::new(move |cmd| {
        if words(cmd)[0] == "DELETE" {
            flag.store(true, Ordering::SeqCst);
            return http(200, r#"{"success": true}"#);
        }
        if flag.load(Ordering::SeqCst) {
            return instances_page("[]");
        }
        instances_page(&listed)
    });
    let ctx = t
        .ctx()
        .runner(&runner)
        .clock(&FakeClock::now_real())
        .build();
    let mut args = vec!["down", "12", "--yes"];
    if json {
        args.push("--json");
    }
    assert_eq!(main(&ctx, &args), 0, "{}", err(&ctx));
    out(&ctx)
}

#[test]
fn test_destroy_without_a_running_estimate_keeps_the_plain_message() {
    for record in [
        r#"{"id": 12, "gpu_name": "RTX 4090", "actual_status": "running"}"#,
        r#"{"id": 12, "gpu_name": "RTX 4090", "actual_status": "stopped", "dph_total": 0.36, "start_date": 1}"#,
    ] {
        assert!(
            down_once(record, false).contains("Instance 12 (RTX 4090) destroyed; billing stopped.")
        );
        let reply = dict(&down_once(record, true));
        let result = reply.get("result").unwrap().as_dict().unwrap();
        assert_eq!(
            result.get("state"),
            Some(&crate::pyjson::Value::str("destroyed"))
        );
        assert!(result.get("billed_usd").is_none(), "{record}");
    }
}

/// Vast lists a stopped container as `exited`, as it does one that ended by
/// itself, so `exited` counts only once Vast accepted the stop.
#[test]
fn an_exited_container_is_stopped_only_after_an_accepted_stop() {
    for (accepted, before) in [(true, "running"), (true, "exited"), (false, "exited")] {
        let t = TestEnv::new();
        let asked = AtomicBool::new(false);
        let runner = FakeRunner::new(move |cmd| {
            if words(cmd)[0] == "PUT" {
                asked.store(true, Ordering::SeqCst);
                return if accepted {
                    http(200, r#"{"success": true}"#)
                } else {
                    http(400, r#"{"msg": "provider refused request"}"#)
                };
            }
            let status = if asked.load(Ordering::SeqCst) {
                "exited"
            } else {
                before
            };
            instances_page(&format!(r#"[{{"id": 12, "actual_status": "{status}"}}]"#))
        });
        let clock = FakeClock::now_real();
        let ctx = t.ctx().runner(&runner).clock(&clock).build();
        let code = main(&ctx, &["stop", "12", "--json"]);
        let reply = dict(&out(&ctx));
        let result = reply.get("result").unwrap().as_dict().unwrap();
        let state = accepted.then(|| crate::pyjson::Value::str("stopped"));
        assert_eq!(code, i32::from(!accepted));
        assert_eq!(result.get("state"), state.as_ref());
        assert_eq!(clock.elapsed(), 0.0);
    }
}

#[test]
fn test_stop_disappearance_is_not_stopped() {
    let t = TestEnv::new();
    let runner = FakeRunner::new(|_| instances_page("[]"));
    let ctx = t
        .ctx()
        .runner(&runner)
        .clock(&FakeClock::now_real())
        .build();
    let error = wait_for_lifecycle(&ctx, "12", "stop", 2.0).unwrap_err();
    assert!(error.text().contains("stop not verified"));
}

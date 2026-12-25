//! The Vast transport, against a fake curl. Nothing reaches Vast.
use std::sync::Arc;

use super::*;
use crate::ctx::Clock;
use crate::testing::{self, http, vast_call, FakeClock, FakeRunner, TestEnv, VAST_KEY};

fn ctx_with(env: &TestEnv, runner: &Arc<FakeRunner>) -> Ctx {
    env.ctx()
        .runner(runner)
        .clock(&FakeClock::now_real())
        .build()
}

fn search_body() -> Dict {
    crate::vast::search_body("num_gpus=1", false, "20").unwrap()
}

#[test]
fn the_key_comes_from_vast_api_key_then_the_saved_file() {
    let env = TestEnv::new();
    let file = env.config.join("vastai/vast_api_key");
    let without = env.env().without("VAST_API_KEY");
    assert_eq!(api_key(&without).unwrap(), None);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "  saved-sentinel\n").unwrap();
    assert_eq!(
        api_key(&without).unwrap().as_deref(),
        Some("saved-sentinel")
    );
    assert_eq!(api_key(&env.env()).unwrap().as_deref(), Some(VAST_KEY));
    // An empty variable counts as unset; XDG_CONFIG_HOME unset means ~/.config.
    let home_file = env.home.join(".config/vastai/vast_api_key");
    std::fs::create_dir_all(home_file.parent().unwrap()).unwrap();
    std::fs::write(&home_file, "home-sentinel").unwrap();
    let home = env
        .env()
        .with("VAST_API_KEY", "")
        .without("XDG_CONFIG_HOME");
    assert_eq!(api_key(&home).unwrap().as_deref(), Some("home-sentinel"));
    std::fs::write(&file, "two words").unwrap();
    let error = api_key(&without).unwrap_err();
    assert_eq!(error.code_name(), "not_setup");
    assert!(!error.text().contains("two words"), "{}", error.text());
}

#[test]
fn without_a_key_account_calls_fail_before_curl_and_searches_send_none() {
    let env = TestEnv::new();
    let none = env.env().without("VAST_API_KEY");
    let forbid = FakeRunner::forbid();
    let ctx = env.ctx().env(none.clone()).runner(&forbid).build();
    for result in [
        instances(&ctx, 60.0).map(|_| ()),
        destroy(&ctx, "12", 30.0),
        ssh_keys(&ctx).map(|_| ()),
    ] {
        let error = result.unwrap_err();
        assert_eq!(error.code_name(), "not_setup");
        assert!(error.text().contains("VAST_API_KEY"), "{}", error.text());
    }
    let runner = FakeRunner::new(|cmd| {
        assert_eq!(vast_call(cmd).unwrap().key, None);
        testing::offers_reply("[]")
    });
    let ctx = env.ctx().env(none).runner(&runner).build();
    assert_eq!(
        search(&ctx, &search_body()).unwrap(),
        Value::List(Vec::new())
    );
}

#[test]
fn the_key_reaches_curl_only_on_stdin_and_never_output_or_errors() {
    let env = TestEnv::new();
    let runner = FakeRunner::new(|cmd| match vast_call(cmd).unwrap().route().as_str() {
        "GET /api/v1/instances/" => http(
            401,
            &format!(r#"{{"success": false, "error": "auth_error", "msg": "bad key {VAST_KEY}"}}"#),
        ),
        route => panic!("unexpected {route}"),
    });
    let ctx = ctx_with(&env, &runner);
    let error = crate::vast::list_instances(&ctx, None).unwrap_err();
    assert_eq!(error.code_name(), "auth_expired");
    let calls = runner.calls();
    assert_eq!(vast_call(&calls[0]).unwrap().key.as_deref(), Some(VAST_KEY));
    for cmd in &calls {
        assert!(
            cmd.argv.iter().all(|arg| !arg.contains(VAST_KEY)),
            "{:?}",
            cmd.argv
        );
    }
    assert!(!error.text().contains(VAST_KEY), "{}", error.text());
    assert!(!format!("{error:?}").contains(VAST_KEY));
    assert!(!testing::out(&ctx).contains(VAST_KEY));
    assert!(!testing::err(&ctx).contains(VAST_KEY));
}

#[test]
fn http_statuses_and_error_bodies_map_to_typed_errors() {
    // (status, body, create, exit code name, rejected)
    let cases = [
        // Seen in real replies: a rented offer, and a wrong key on any call.
        (
            404,
            r#"{"success":false,"error":"no_such_ask","msg":"Instance type by id 7 is not available."}"#,
            true,
            "no_capacity",
            true,
        ),
        (
            404,
            r#"{"success":false,"error":"auth_error","msg":"Invalid user key"}"#,
            true,
            "auth_expired",
            true,
        ),
        (
            404,
            r#"{"success":false,"error":"auth_error","msg":"Invalid user key"}"#,
            false,
            "auth_expired",
            false,
        ),
        // Assumed.
        (
            410,
            r#"{"error": "no_such_ask", "msg": "gone"}"#,
            true,
            "no_capacity",
            true,
        ),
        (
            404,
            r#"{"error": "invalid_args", "msg": "no_such_ask 7"}"#,
            true,
            "no_capacity",
            true,
        ),
        (
            400,
            r#"{"error": "invalid_price", "msg": "too low"}"#,
            true,
            "error",
            true,
        ),
        (
            401,
            r#"{"error": "auth_error", "msg": "Invalid user key"}"#,
            false,
            "auth_expired",
            false,
        ),
        (
            404,
            r#"{"error": "no_such_instance"}"#,
            false,
            "not_found",
            false,
        ),
        (
            429,
            r#"{"detail": "API requests too frequent endpoint threshold=4.5"}"#,
            false,
            "provider_unavailable",
            false,
        ),
        (
            429,
            r#"{"detail": "too frequent"}"#,
            true,
            "provider_unavailable",
            true,
        ),
        (
            502,
            "<html>bad gateway</html>",
            true,
            "provider_unavailable",
            false,
        ),
        (503, "", false, "provider_unavailable", false),
    ];
    for (status, body, create, code, rejected) in cases {
        let env = TestEnv::new();
        let runner = FakeRunner::new(move |_| http(status, body));
        let ctx = ctx_with(&env, &runner);
        let error = if create {
            crate::vast::api::create(&ctx, "7", &Dict::new()).unwrap_err()
        } else {
            destroy(&ctx, "12", 30.0).unwrap_err()
        };
        assert_eq!(error.code_name(), code, "{status} {body}: {}", error.text());
        assert_eq!(error.is_rejection(), rejected, "{status} {body}");
        assert_eq!(error.is_throttled(), status == 429);
        if create && status >= 500 {
            assert!(
                error.text().contains("completion unverified"),
                "{}",
                error.text()
            );
        }
    }
}

#[test]
fn a_wrong_key_is_failed_authentication_on_every_call() {
    let env = TestEnv::new();
    let runner = FakeRunner::new(|_| testing::wrong_key());
    let ctx = ctx_with(&env, &runner);
    let results = [
        search(&ctx, &search_body()).map(|_| ()),
        instances(&ctx, 30.0).map(|_| ()),
        crate::vast::api::create(&ctx, "7", &Dict::new()).map(|_| ()),
        destroy(&ctx, "12", 30.0),
        stop(&ctx, "12", 30.0),
        ssh_keys(&ctx).map(|_| ()),
    ];
    let calls = results.len();
    for result in results {
        let error = result.unwrap_err();
        assert_eq!(error.code_name(), "auth_expired", "{}", error.text());
        assert_eq!(error.exit_code(), 13);
        assert!(!error.text().contains("not found"), "{}", error.text());
    }
    assert_eq!(runner.calls().len(), calls, "a refused key is not retried");
}

#[test]
fn ssh_keys_reads_live_public_keys_and_refuses_rows_it_cannot_read() {
    let env = TestEnv::new();
    let read = |reply: std::result::Result<crate::process::Output, RunError>| {
        let runner = FakeRunner::new(move |_| reply.clone());
        ssh_keys(&ctx_with(&env, &runner))
    };
    let (a, b) = (r#""ssh-ed25519 AAAA a""#, r#""ssh-ed25519 BBBB b""#);
    let deleted = "1700000001.5";
    for (rows, keys) in [
        (vec![], vec![]),
        (vec![(a, "null"), (b, deleted)], vec!["ssh-ed25519 AAAA a"]),
        (vec![(b, deleted)], vec![]),
        (
            vec![("null", "null"), (a, "null")],
            vec!["ssh-ed25519 AAAA a"],
        ),
    ] {
        assert_eq!(read(testing::ssh_keys_reply(&rows)).unwrap(), keys);
    }
    for reply in [
        testing::ssh_keys_reply(&[("null", "null")]),
        testing::ssh_keys_reply(&[(r#""  ""#, "null")]),
        testing::ssh_keys_reply(&[(b, deleted), ("7", "null")]),
        // The field gpu read before it was checked against a real reply.
        http(200, r#"[{"id": 1, "key": "ssh-ed25519 AAAA a"}]"#),
        http(200, r#"{"keys": []}"#),
    ] {
        let error = read(reply).unwrap_err();
        assert_eq!(error.code_name(), "provider_unavailable");
        assert!(error.text().contains("unreadable SSH key list"));
    }
}

#[test]
fn gateway_errors_and_lost_connections_retry_except_on_create() {
    for (reply, create, attempts) in [
        (http(502, ""), false, 3),
        (http(502, ""), true, 1),
        (
            Ok(crate::process::Output::failed(7, "connection refused")),
            false,
            3,
        ),
        (
            Ok(crate::process::Output::failed(7, "connection refused")),
            true,
            1,
        ),
        (http(429, r#"{"detail": "too frequent"}"#), true, 3),
        (http(400, r#"{"error": "invalid_args"}"#), false, 1),
    ] {
        let env = TestEnv::new();
        let runner = FakeRunner::new(move |_| reply.clone());
        let ctx = ctx_with(&env, &runner);
        let result = if create {
            crate::vast::api::create(&ctx, "7", &Dict::new()).map(|_| ())
        } else {
            stop(&ctx, "12", 30.0)
        };
        assert!(result.is_err());
        assert_eq!(runner.calls().len(), attempts, "{create}");
    }
}

#[test]
fn each_request_is_bounded_and_a_timeout_never_reads_as_success() {
    let max_time = |cmd: &Cmd| {
        let at = cmd.argv.iter().position(|a| a == "--max-time").unwrap();
        cmd.argv[at + 1].clone()
    };
    let env = TestEnv::new();
    // curl exits 28 when --max-time runs out.
    let runner = FakeRunner::new(|_| Ok(crate::process::Output::failed(28, "timed out")));
    let ctx = ctx_with(&env, &runner);
    let error = instances(&ctx, 60.0).unwrap_err();
    assert_eq!(error.code_name(), "timeout");
    let calls = runner.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(max_time(&calls[0]), "30.0");
    assert_eq!(calls[0].timeout, Some(35.0));

    let runner = FakeRunner::new(|_| Err(RunError::TimedOut));
    let ctx = ctx_with(&env, &runner);
    let error = crate::vast::api::create(&ctx, "7", &Dict::new()).unwrap_err();
    assert_eq!(error.code_name(), "timeout");
    assert!(!error.is_rejection());
    assert!(
        error.text().contains("completion unverified"),
        "{}",
        error.text()
    );
    assert_eq!(runner.calls().len(), 1);
    assert_eq!(max_time(&runner.calls()[0]), "120.0");

    // A caller's shorter deadline bounds the request.
    let runner = FakeRunner::new(|_| testing::instances_page("[]"));
    let ctx = ctx_with(&env, &runner);
    instances(&ctx, 12.0).unwrap();
    assert_eq!(max_time(&runner.calls()[0]), "12.0");

    // A 2xx body that is not JSON is unreadable, never an empty success.
    let runner = FakeRunner::new(|_| http(200, "<html>"));
    let ctx = ctx_with(&env, &runner);
    assert_eq!(
        instances(&ctx, 60.0).unwrap_err().code_name(),
        "provider_unavailable"
    );
    assert_eq!(
        crate::vast::api::create(&ctx, "7", &Dict::new()).unwrap(),
        None
    );
}

#[test]
fn instances_are_read_page_by_page_and_shaped_as_the_cli_printed_them() {
    let env = TestEnv::new();
    let clock = FakeClock::at("2026-01-01T00:00:00Z".parse().unwrap());
    let start = clock.now().as_second() - 90;
    let runner = FakeRunner::new(move |cmd| {
        let call = vast_call(cmd).unwrap();
        assert_eq!(call.route(), "GET /api/v1/instances/");
        assert!(call.path.contains("limit=25"), "{}", call.path);
        if call.path.contains("after_token=next%2F1") {
            http(200, r#"{"instances": [{"id": 2}], "next_token": null}"#)
        } else {
            http(
                200,
                &format!(
                    r#"{{"instances": [{{"id": 1, "label": " repo ", "start_date": {start}, "extra_env": [["A", "1"]]}}], "next_token": "next/1"}}"#
                ),
            )
        }
    });
    let ctx = env.ctx().runner(&runner).clock(&clock).build();
    let rows = crate::vast::list_instances(&ctx, None).unwrap();
    assert_eq!(runner.calls().len(), 2);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get("label"), Some(&Value::str("repo")));
    assert_eq!(rows[0].get("duration"), Some(&Value::Float(90.0)));
    assert_eq!(
        rows[0].get("extra_env"),
        Some(&Value::Dict(Dict::from_iter([(
            "A".into(),
            Value::str("1")
        )])))
    );

    // A token Vast repeats would loop forever; it is an unreadable list.
    let runner = FakeRunner::new(|_| http(200, r#"{"instances": [], "next_token": "same"}"#));
    let ctx = ctx_with(&env, &runner);
    assert_eq!(
        instances(&ctx, 60.0).unwrap_err().code_name(),
        "provider_unavailable"
    );
    assert_eq!(runner.calls().len(), 2);
}

#[test]
fn requests_name_only_digit_ids() {
    let env = TestEnv::new();
    let ctx = env.ctx().build();
    let error = destroy(&ctx, "12/../../ssh", 30.0).unwrap_err();
    assert!(error.text().contains("Invalid Vast ID"), "{}", error.text());
}

/// Vast's live 429 body, with `retry_after` as given.
fn too_many(retry_after: &str) -> std::result::Result<crate::process::Output, RunError> {
    http(
        429,
        &format!(
            r#"{{"error":"HTTPTooManyRequests","msg":"API requests too frequent",{retry_after}"limit":10.0,"remaining":0}}"#
        ),
    )
}

#[test]
fn a_rate_limited_call_waits_as_long_as_vast_asks_and_then_succeeds() {
    for (retry_after, waited) in [
        (r#""retry_after":3,"#, 3.0),
        (r#""retry_after":7.5,"#, 7.5),
        // Missing or not a positive number.
        ("", 3.0),
        (r#""retry_after":null,"#, 3.0),
        (r#""retry_after":"soon","#, 3.0),
        (r#""retry_after":0,"#, 3.0),
        (r#""retry_after":-5,"#, 3.0),
        (r#""retry_after":NaN,"#, 3.0),
    ] {
        for create in [false, true] {
            let env = TestEnv::new();
            let clock = FakeClock::now_real();
            let refused = std::sync::atomic::AtomicBool::new(false);
            let runner = FakeRunner::new(move |_| {
                if refused.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    http(200, r#"{"success": true}"#)
                } else {
                    too_many(retry_after)
                }
            });
            let ctx = env.ctx().runner(&runner).clock(&clock).build();
            if create {
                crate::vast::api::create(&ctx, "7", &Dict::new()).unwrap();
            } else {
                stop(&ctx, "12", 30.0).unwrap();
            }
            assert_eq!(clock.elapsed(), waited, "{retry_after} {create}");
            assert_eq!(runner.calls().len(), 2);
        }
    }
}

#[test]
fn rate_limit_waits_are_bounded_by_attempts_and_the_deadline() {
    // (retry_after, create, deadline of the other calls, requests, waited)
    for (seconds, create, deadline, requests, waited) in [
        ("3", false, 30.0, 3, 6.0),
        ("3", true, 0.0, 3, 6.0),
        // The second wait would pass the deadline.
        ("3", false, 5.0, 2, 3.0),
        // The first one would, or would leave no time for a request.
        ("3", false, 2.0, 1, 0.0),
        ("3", false, 3.5, 1, 0.0),
        ("45", false, 30.0, 1, 0.0),
        ("1e12", false, 30.0, 1, 0.0),
        ("1e12", true, 0.0, 1, 0.0),
        ("Infinity", false, 30.0, 1, 0.0),
        ("Infinity", true, 0.0, 1, 0.0),
        ("1e999", false, 30.0, 1, 0.0),
        (r#""inf""#, false, 30.0, 1, 0.0),
        // A create keeps at least half its 120 s for the request itself.
        ("40", true, 0.0, 2, 40.0),
        ("61", true, 0.0, 1, 0.0),
    ] {
        let env = TestEnv::new();
        let clock = FakeClock::now_real();
        let runner = FakeRunner::new(move |_| too_many(&format!(r#""retry_after":{seconds},"#)));
        let ctx = env.ctx().runner(&runner).clock(&clock).build();
        let error = if create {
            crate::vast::api::create(&ctx, "7", &Dict::new()).unwrap_err()
        } else {
            stop(&ctx, "12", deadline).unwrap_err()
        };
        let case = format!("{seconds} {create} {deadline}");
        assert!(error.is_throttled(), "{case}: {}", error.text());
        assert_eq!(error.is_rejection(), create, "{case}");
        assert_eq!(runner.calls().len(), requests, "{case}");
        assert_eq!(clock.elapsed(), waited, "{case}");
    }
}

/// Ctrl-C while a create waits out a rate limit must not rent afterwards; a
/// cleanup's destroy must still go through.
#[test]
fn an_interrupt_during_a_rate_limit_wait_ends_a_create_but_not_a_destroy() {
    let env = TestEnv::new();
    for (create, requests) in [(true, 1), (false, 3)] {
        let runner = FakeRunner::new(|_| too_many(r#""retry_after":3,"#));
        let ctx = ctx_with(&env, &runner);
        ctx.begin_run();
        ctx.interrupt();
        let error = if create {
            crate::vast::api::create(&ctx, "7", &Dict::new()).unwrap_err()
        } else {
            destroy(&ctx, "12", 30.0).unwrap_err()
        };
        assert!(error.is_throttled(), "{}", error.text());
        assert_eq!(error.is_rejection(), create);
        assert_eq!(runner.calls().len(), requests);
    }
}

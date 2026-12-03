use super::*;
use crate::testing::{self, FakeRunner, TestEnv};

#[test]
fn unreadable_instances_reply_has_retry_hint_without_raw_output() {
    for output in ["", "Please log in: secret-token", "{broken secret-token"] {
        let env = TestEnv::new();
        let runner = FakeRunner::new(move |cmd| {
            assert_eq!(cmd.argv, ["vastai", "show", "instances", "--raw"]);
            testing::ok(output)
        });
        let ctx = env.ctx().runner(&runner).build();
        let expected =
            "Vast returned no readable data; the provider may be temporarily unavailable. Retry: gpu ls";
        assert_eq!(list_instances(&ctx, None).unwrap_err().text(), expected);
        for json in [false, true] {
            assert_eq!(
                crate::provider::ls(
                    &ctx,
                    &Dict::new(),
                    json,
                    false,
                    Some(crate::provider::Provider::Vast),
                    false,
                    None
                )
                .unwrap_err()
                .text(),
                expected
            );
            assert!(testing::out(&ctx).is_empty());
        }
        assert_eq!(
            Vast::new(&ctx)
                .json(&["show", "instances"])
                .unwrap_err()
                .text(),
            expected
        );
    }
}

#[test]
fn only_definite_provider_launch_errors_end_the_boot_wait() {
    let status = |actual: &str, message: &str| {
        let mut d = crate::pyjson::Dict::new();
        d.insert("id", Value::Int(123));
        d.insert("actual_status", Value::str(actual));
        d.insert("status_msg", Value::str(message));
        d
    };
    for message in [
        "Error response from daemon: manifest for vastai/kvm:latest not found: manifest unknown: manifest unknown",
        "Error response from daemon: pull access denied for acme/private, repository does not exist or may require 'docker login'",
        "docker: Error response from daemon: OCI runtime create failed: unable to start container process",
        "Error response from daemon: invalid reference format",
        "VM creation failed: could not allocate the GPU",
    ] {
        let found = instance::launch_error(&status("loading", message));
        assert!(found.is_some(), "{message}");
        assert!(found.unwrap().contains(message.split(':').next().unwrap()));
    }
    for (actual, message) in [
        (
            "loading",
            "Pulling image vastai/kvm:cuda-12.8.1-auto: 3.1GB/10GB",
        ),
        ("loading", "Status: Downloaded newer image"),
        ("loading", ""),
        (
            "running",
            "success, running docker.io/vastai/kvm:cuda-12.8.1-auto",
        ),
        (
            "created",
            "Error response from daemon: toomanyrequests: retrying",
        ),
    ] {
        assert_eq!(
            instance::launch_error(&status(actual, message)),
            None,
            "{actual}: {message}"
        );
    }
    let mut none = status("loading", "");
    none.insert("status_msg", Value::Null);
    assert_eq!(instance::launch_error(&none), None);
}

#[test]
fn the_ssh_wait_ends_with_the_provider_message_on_a_launch_error() {
    let env = TestEnv::new();
    let clock = crate::testing::FakeClock::now_real();
    let runner = FakeRunner::new(|cmd| match cmd.argv.get(1).map(String::as_str) {
        Some("show") => testing::ok(
            r#"[{"id":123,"actual_status":"loading","status_msg":"Error response from daemon: pull access denied for acme/private, repository does not exist (api_key=abc123secret)"}]"#,
        ),
        _ => panic!("{:?}", cmd.argv),
    });
    let ctx = env.ctx().runner(&runner).clock(&clock).build();
    let error = instance::wait_for_ssh(&ctx, "123", 1200.0).unwrap_err();
    assert_eq!(error.exit_code(), 21, "{}", error.text());
    assert!(
        error.text().contains("Vast could not start instance 123"),
        "{}",
        error.text()
    );
    assert!(
        error.text().contains("pull access denied"),
        "{}",
        error.text()
    );
    assert!(!error.text().contains("abc123secret"), "{}", error.text());
    assert!(clock.elapsed() < 1.0, "no waiting: {}", clock.elapsed());
    assert_eq!(runner.calls().len(), 1);
}

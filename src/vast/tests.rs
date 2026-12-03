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
    use instance::Fault::{Host, Image};
    for (message, fault) in [
        ("Error response from daemon: manifest for vastai/kvm:latest not found: manifest unknown: manifest unknown", Image),
        ("Error response from daemon: pull access denied for acme/private, repository does not exist or may require 'docker login'", Image),
        ("docker: Error response from daemon: OCI runtime create failed: unable to start container process", Host),
        ("Error response from daemon: invalid reference format", Image),
        ("VM creation failed: could not allocate the GPU", Host),
    ] {
        let found = instance::launch_error(&status("loading", message));
        let (text, found_fault) = found.unwrap_or_else(|| panic!("{message}"));
        assert!(text.contains(message.split(':').next().unwrap()));
        assert_eq!(found_fault, fault, "{message}");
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
        !error.is_host_failure(),
        "an image error fails on every host"
    );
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

#[test]
fn a_readiness_timeout_reports_the_last_status_ssh_endpoint_and_read_failures() {
    let env = TestEnv::new();
    let clock = crate::testing::FakeClock::now_real();
    let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = reads.clone();
    let runner = FakeRunner::new(move |cmd| match cmd.program() {
        "vastai" => match counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => testing::ok(
                r#"[{"id":123,"actual_status":"loading","status_msg":"491bb8f50d39: Download complete"}]"#,
            ),
            // A slow provider read now and then must not end the wait or
            // hide what was seen before it.
            n if n % 3 == 1 => Err(crate::process::RunError::TimedOut),
            _ => testing::ok(
                r#"[{"id":123,"actual_status":"running","status_msg":"success, running docker.io/vastai/kvm:cuda-12.8.1-auto",
                "image_uuid":"docker.io/vastai/kvm:cuda-12.8.1-auto","ssh_host":"ssh2.vast.ai","ssh_port":18736,
                "public_ipaddr":"203.0.113.67","ports":{"22/tcp":[{"HostIp":"0.0.0.0","HostPort":"40055"}]}}]"#,
            ),
        },
        "ssh" => Ok(crate::process::Output {
            code: 255,
            stdout: String::new(),
            stderr: "ssh: connect to host 203.0.113.67 port 40055: Connection refused\n".into(),
        }),
        _ => panic!("{:?}", cmd.argv),
    });
    let ctx = env
        .ctx()
        .runner(&runner)
        .clock(&clock)
        .build()
        .for_command(true);
    let error = instance::wait_for_ssh(&ctx, "123", 120.0).unwrap_err();
    assert_eq!(error.exit_code(), 14, "{}", error.text());
    let text = error.text();
    for part in [
        "after 120s",
        "provider status: running (success, running docker.io/vastai/kvm:cuda-12.8.1-auto)",
        "SSH to 203.0.113.67:40055 (direct) failed: exit status 255: ssh: connect to host 203.0.113.67 port 40055: Connection refused",
        "provider reads failed",
        "Timed out running vastai",
    ] {
        assert!(text.contains(part), "missing {part:?} in {text}");
    }
    let snapshot = ctx.result_snapshot();
    let readiness = snapshot.get("readiness").and_then(Value::as_dict).unwrap();
    assert_eq!(readiness.get("actual_status"), Some(&Value::str("running")));
    assert_eq!(
        readiness.get("ssh_endpoint"),
        Some(&Value::str("203.0.113.67:40055"))
    );
    assert_eq!(readiness.get("ssh_route"), Some(&Value::str("direct")));
    assert!(matches!(readiness.get("ssh_attempts"), Some(Value::Int(n)) if *n > 1));
    assert!(matches!(readiness.get("provider_read_failures"), Some(Value::Int(n)) if *n >= 1));
    assert!(
        reads.load(std::sync::atomic::Ordering::SeqCst) > 3,
        "the wait went on after a failed read"
    );
}

#[test]
fn a_wait_that_never_reads_the_provider_says_so() {
    let env = TestEnv::new();
    let clock = crate::testing::FakeClock::now_real();
    let runner = FakeRunner::new(|cmd| match cmd.program() {
        "vastai" => Err(crate::process::RunError::TimedOut),
        _ => panic!("{:?}", cmd.argv),
    });
    let ctx = env
        .ctx()
        .runner(&runner)
        .clock(&clock)
        .build()
        .for_command(true);
    let text = instance::wait_for_ssh(&ctx, "123", 60.0)
        .unwrap_err()
        .text()
        .to_string();
    assert!(text.contains("no provider status seen"), "{text}");
    assert!(text.contains("provider reads failed"), "{text}");
}

fn listed_vm(status: &str, message: &str, image: &str) -> String {
    format!(
        r#"[{{"id":123,"actual_status":"{status}","status_msg":"{message}","image_uuid":"{image}",
        "ssh_host":"ssh2.vast.ai","ssh_port":18736}}]"#
    )
}

#[test]
fn a_vm_host_that_loaded_the_image_but_never_starts_it_fails_after_eight_minutes() {
    let env = TestEnv::new();
    let clock = crate::testing::FakeClock::now_real();
    let runner = FakeRunner::new(|cmd| match cmd.program() {
        "vastai" => testing::ok(&listed_vm(
            "created",
            "Successfully loaded docker.io/vastai/kvm:cuda-12.8.1-auto",
            "docker.io/vastai/kvm:cuda-12.8.1-auto",
        )),
        _ => panic!("{:?}", cmd.argv),
    });
    let ctx = env.ctx().runner(&runner).clock(&clock).build();
    let error = instance::wait_for_ssh(&ctx, "123", 1800.0).unwrap_err();
    assert_eq!(error.exit_code(), 21, "{}", error.text());
    assert!(error.is_host_failure(), "another machine may start it");
    let text = error.text();
    assert!(
        text.contains("Vast loaded the image but did not start instance 123"),
        "{text}"
    );
    assert!(text.contains("created (Successfully loaded"), "{text}");
    let elapsed = clock.elapsed();
    assert!(
        (480.0..500.0).contains(&elapsed),
        "gave up after {elapsed}s"
    );
}

#[test]
fn a_vm_still_pulling_or_a_container_after_load_keeps_waiting() {
    for (status, message, image) in [
        // Still pulling: not loaded yet.
        (
            "loading",
            "491bb8f50d39: Downloading 2.1GB/9.8GB",
            "docker.io/vastai/kvm:cuda-12.8.1-auto",
        ),
        // A container keeps its whole boot wait.
        (
            "created",
            "Successfully loaded vastai/base-image:tag",
            "vastai/base-image:@vastai-automatic-tag",
        ),
    ] {
        let env = TestEnv::new();
        let clock = crate::testing::FakeClock::now_real();
        let reply = listed_vm(status, message, image);
        let runner = FakeRunner::new(move |cmd| match cmd.program() {
            "vastai" => testing::ok(&reply),
            _ => panic!("{:?}", cmd.argv),
        });
        let ctx = env.ctx().runner(&runner).clock(&clock).build();
        let error = instance::wait_for_ssh(&ctx, "123", 900.0).unwrap_err();
        assert_eq!(error.exit_code(), 14, "{status}: {}", error.text());
        assert!(clock.elapsed() >= 900.0);
    }
}

#[test]
fn rate_limited_provider_reads_back_off_and_are_not_counted_as_failures() {
    let env = TestEnv::new();
    let clock = crate::testing::FakeClock::now_real();
    let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = reads.clone();
    let runner = FakeRunner::new(move |cmd| match cmd.program() {
        "vastai" => match counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) % 2 {
            // vastai prints Vast's refusal as JSON, or fails with the HTTP error.
            0 => testing::ok(
                r#"{"success": false, "error": "rate_limited", "msg": "API requests too frequent endpoint threshold=4.0"}"#,
            ),
            _ => Ok(crate::process::Output {
                code: 1,
                stdout: String::new(),
                stderr:
                    "requests.exceptions.HTTPError: 429 Client Error: Too Many Requests for url\n"
                        .into(),
            }),
        },
        _ => panic!("{:?}", cmd.argv),
    });
    let ctx = env
        .ctx()
        .runner(&runner)
        .clock(&clock)
        .build()
        .for_command(true);
    let error = instance::wait_for_ssh(&ctx, "123", 300.0).unwrap_err();
    assert_eq!(error.exit_code(), 14);
    assert!(
        error.text().contains("rate-limited (HTTP 429)"),
        "{}",
        error.text()
    );
    assert!(
        !error.text().contains("provider reads failed"),
        "{}",
        error.text()
    );
    let snapshot = ctx.result_snapshot();
    let readiness = snapshot.get("readiness").and_then(Value::as_dict).unwrap();
    assert_eq!(
        readiness.get("provider_read_failures"),
        Some(&Value::Int(0))
    );
    assert!(matches!(readiness.get("provider_rate_limited"), Some(Value::Int(n)) if *n >= 3));
    // Backing off: far fewer reads than one every 3 seconds.
    let n = reads.load(std::sync::atomic::Ordering::SeqCst);
    assert!(n <= 12, "{n} reads in 300s");
}

#[test]
fn vast_rate_limit_replies_are_throttled_unavailable_errors() {
    for detail in [
        "API requests too frequent endpoint threshold=4.0",
        "requests.exceptions.HTTPError: 429 Client Error: Too Many Requests for url",
    ] {
        let error = crate::provider_errors::vast(detail).expect(detail);
        assert!(error.retryable() && error.is_throttled(), "{detail}");
    }
    assert!(crate::provider_errors::vast("instance 64290429 is loading").is_none());
}

#[test]
fn a_changed_host_key_of_an_existing_instance_ends_the_ssh_wait_at_once() {
    let env = TestEnv::new();
    let clock = crate::testing::FakeClock::now_real();
    let runner = FakeRunner::new(|cmd| {
        match cmd.program() {
        "vastai" => testing::ok(&listed_vm(
            "running",
            "success, running vastai/base-image",
            "vastai/base-image:@vastai-automatic-tag",
        )),
        "ssh" => Ok(crate::process::Output {
            code: 255,
            stdout: String::new(),
            stderr: "@@@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@@@@\nHost key verification failed.\n".into(),
        }),
        _ => panic!("{:?}", cmd.argv),
    }
    });
    let ctx = env.ctx().runner(&runner).clock(&clock).build();
    let error = instance::wait_for_ssh(&ctx, "123", 1800.0).unwrap_err();
    assert_eq!(error.exit_code(), 14, "{}", error.text());
    assert!(
        error.text().contains("Host key verification failed"),
        "{}",
        error.text()
    );
    assert!(
        error.text().contains("ssh2.vast.ai:18736"),
        "{}",
        error.text()
    );
    assert!(clock.elapsed() < 30.0, "no waiting: {}", clock.elapsed());
    let probes = runner
        .calls()
        .iter()
        .filter(|c| c.program() == "ssh")
        .count();
    assert_eq!(probes, 1);
}

#[test]
fn a_booting_instance_records_a_changed_host_key_again_and_keeps_probing() {
    let env = TestEnv::new();
    let clock = crate::testing::FakeClock::now_real();
    let probes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = probes.clone();
    let runner = FakeRunner::new(move |cmd| match cmd.program() {
        "vastai" => testing::ok(&listed_vm(
            "running",
            "success, running docker.io/vastai/kvm:cuda-12.8.1-auto",
            "vastai/base-image:@vastai-automatic-tag",
        )),
        "ssh" => {
            if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Ok(crate::process::Output {
                    code: 255,
                    stdout: String::new(),
                    stderr: "Host key verification failed.\n".into(),
                })
            } else {
                testing::ok("")
            }
        }
        _ => panic!("{:?}", cmd.argv),
    });
    let ctx = env.ctx().runner(&runner).clock(&clock).build();
    let known = crate::vast::ssh_config::known_hosts(&ctx.env, "123");
    std::fs::create_dir_all(known.parent().unwrap()).unwrap();
    std::fs::write(
        &known,
        "[ssh2.vast.ai]:18736 ssh-ed25519 AAAA-early-boot-key\n",
    )
    .unwrap();
    let (alias, _) = instance::wait_for_ssh_with_hint(
        &ctx,
        "123",
        1800.0,
        "Next: retry.",
        instance::HostKeys::Booting,
    )
    .unwrap();
    assert_eq!(alias, "vast-123");
    assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(
        !known.exists(),
        "the early key was dropped so ssh records the final one"
    );
}

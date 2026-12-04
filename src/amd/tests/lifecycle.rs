use super::*;

const PUBLIC: &str = "ssh-ed25519 c3ludGhldGlj fixture\n";

fn public_key(t: &TestEnv) {
    std::fs::create_dir_all(t.home.join(".ssh")).unwrap();
    std::fs::write(t.home.join(".ssh/id_ed25519.pub"), PUBLIC).unwrap();
}

fn ready(cmd: &Cmd) -> std::result::Result<Output, crate::process::RunError> {
    if cmd.argv.get(1).map(String::as_str) == Some("version") {
        return testing::ok(if cmd.program() == "runpodctl" {
            "runpodctl v3.1.1\n"
        } else {
            "doctl version 2.4.0\n"
        });
    }
    if cmd.argv.contains(&"list-keys".into()) {
        return testing::ok(
            r#"{"keys":[{"name":"fixture","type":"ssh-ed25519","key":"ssh-ed25519 c3ludGhldGlj\n","fingerprint":"SHA256:fixture"}]}"#,
        );
    }
    if cmd.argv.get(2).map(String::as_str) == Some("ssh-key") {
        return testing::ok(
            r#"[{"id":123,"public_key":"ssh-ed25519 c3ludGhldGlj fixture","fingerprint":"ab:cd"}]"#,
        );
    }
    fixture(cmd)
}

#[test]
fn setup_checks_cli_version_auth_and_actual_public_key_registration() {
    for provider in [Provider::Runpod, Provider::DigitalOcean] {
        let t = TestEnv::new();
        public_key(&t);
        let runner = FakeRunner::new(ready);
        let ctx = t.ctx().runner(&runner).build().for_command(true);
        check(&ctx, provider).unwrap();
        assert_eq!(ctx.result_snapshot().get("ready"), Some(&Value::Bool(true)));
        assert_eq!(
            ctx.result_snapshot().get("expiry_supported"),
            Some(&Value::Bool(false))
        );
        assert!(runner
            .calls()
            .iter()
            .all(|c| !c.argv.contains(&"create".into())));
    }
}

#[test]
fn stale_cli_or_unregistered_key_fails_before_create() {
    for provider in [Provider::Runpod, Provider::DigitalOcean] {
        for stale in [true, false] {
            let t = TestEnv::new();
            public_key(&t);
            let runner = FakeRunner::new(move |cmd| {
                if stale && cmd.argv[1] == "version" {
                    return testing::ok("v0.0.1 synthetic-private-canary");
                }
                if cmd.argv.contains(&"list-keys".into()) {
                    return testing::ok(r#"{"keys":[]}"#);
                }
                if cmd.argv.get(2).map(String::as_str) == Some("ssh-key") {
                    return testing::ok("[]");
                }
                ready(cmd)
            });
            let ctx = t.ctx().runner(&runner).build();
            let error = check(&ctx, provider).unwrap_err();
            assert_eq!(error.exit_code(), 12);
            assert!(!error.text().contains("synthetic-private-canary"));
            assert!(runner
                .calls()
                .iter()
                .all(|c| !c.argv.contains(&"create".into())));
        }
    }
}

#[test]
fn paid_create_is_once_and_records_ownership_before_readiness() {
    for provider in ["runpod", "do"] {
        let t = TestEnv::new();
        public_key(&t);
        let runner = FakeRunner::new(|cmd| {
            if cmd.argv.contains(&"create".into()) {
                assert!(!cmd.argv.contains(&"--wait".into()));
                if cmd.program() == "runpodctl" {
                    assert!(!cmd.argv.iter().any(|a| a.starts_with("--docker")));
                    return testing::ok(r#"{"id":"pod-test"}"#);
                }
                let path = &cmd.argv[cmd
                    .argv
                    .iter()
                    .position(|a| a == "--user-data-file")
                    .unwrap()
                    + 1];
                let script = std::fs::read_to_string(path).unwrap();
                assert!(script.contains(".gpu-setup"));
                assert!(!script.contains("ACCESS_TOKEN"));
                // Region may be omitted in a partial but accepted create reply.
                return testing::ok(r#"[{"id":42}]"#);
            }
            ready(cmd)
        });
        let ctx = t.ctx().runner(&runner).build().for_command(true);
        let mut f = flags(provider, &[]);
        f.dry_run = false;
        f.yes = true;
        let launched = up(&ctx, &f, &cfg()).unwrap();
        assert_eq!(
            launched.id.as_deref(),
            Some(if provider == "runpod" {
                "runpod:pod-test"
            } else {
                "do:atl1:42"
            })
        );
        assert_eq!(
            ctx.result_snapshot().get("created"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            ctx.result_snapshot().get("expiry_armed"),
            Some(&Value::Bool(false))
        );
        assert!(ctx.interrupt_notice().unwrap().contains("gpu down"));
        assert_eq!(
            runner
                .calls()
                .iter()
                .filter(|c| c.argv.contains(&"create".into()))
                .count(),
            1
        );
        assert_eq!(launched.ready_alias, None);
        assert!(runner.calls().iter().all(|c| c.program() != "ssh"
            && (!c.argv.contains(&"get".into()) || c.argv.contains(&"image".into()))));
        assert_eq!(
            t.state.join("gpu/amd-setup/runpod-pod-test").is_file(),
            provider == "runpod"
        );
    }
}

fn runpod_up(t: &TestEnv, runner: &std::sync::Arc<FakeRunner>) {
    public_key(t);
    let ctx = t.ctx().runner(runner).build().for_command(true);
    let mut f = flags("runpod", &[]);
    f.dry_run = false;
    f.yes = true;
    up(&ctx, &f, &cfg()).unwrap();
}

fn setup_starts(runner: &FakeRunner) -> usize {
    runner
        .calls()
        .iter()
        .filter(|c| c.program() == "ssh" && c.argv.last().unwrap().contains("nohup bash -c"))
        .count()
}

#[test]
fn runpod_setup_survives_ssh_wait_timeout_and_starts_once_on_next_connection() {
    let t = TestEnv::new();
    let booted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = booted.clone();
    let runner = FakeRunner::new(move |cmd| {
        if cmd.argv.contains(&"create".into()) {
            return testing::ok(r#"{"id":"pod-test"}"#);
        }
        if cmd.argv.contains(&"get".into()) && !seen.load(std::sync::atomic::Ordering::SeqCst) {
            return testing::ok(r#"{"id":"pod-test","runtimeStatus":"initializing"}"#);
        }
        ready(cmd)
    });
    runpod_up(&t, &runner);
    let ctx = t.ctx().runner(&runner).build();
    let error = crate::remote::wait_with_setup(&ctx, "runpod:pod-test", 5.0, true).unwrap_err();
    assert_eq!(error.exit_code(), ExitCode::WaitTimeout as i32);
    assert!(error.text().contains("still starting"));
    assert!(error
        .text()
        .contains("gpu wait runpod:pod-test --wait-setup"));
    assert_eq!(setup_starts(&runner), 0);
    assert!(t.state.join("gpu/amd-setup/runpod-pod-test").is_file());

    booted.store(true, std::sync::atomic::Ordering::SeqCst);
    crate::remote::exec(&ctx, "runpod:pod-test", &["true".into()], 5.0).unwrap();
    assert_eq!(setup_starts(&runner), 1);
    let start = runner
        .calls()
        .into_iter()
        .find(|c| c.program() == "ssh" && c.argv.last().unwrap().contains("nohup"))
        .unwrap();
    let remote = start.argv.last().unwrap();
    assert!(remote.find("printf pending").unwrap() < remote.find("nohup").unwrap());
    assert!(!t.state.join("gpu/amd-setup/runpod-pod-test").exists());

    crate::remote::exec(&ctx, "runpod:pod-test", &["true".into()], 5.0).unwrap();
    assert_eq!(setup_starts(&runner), 1);
}

#[test]
fn runpod_setup_start_failure_is_retried_on_the_next_connection() {
    let t = TestEnv::new();
    let failures = std::sync::Arc::new(AtomicUsize::new(1));
    let left = failures.clone();
    let runner = FakeRunner::new(move |cmd| {
        if cmd.argv.contains(&"create".into()) {
            return testing::ok(r#"{"id":"pod-test"}"#);
        }
        if cmd.program() == "ssh"
            && cmd.argv.last().unwrap().contains("nohup")
            && left
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
        {
            return Ok(Output::status(255));
        }
        ready(cmd)
    });
    runpod_up(&t, &runner);
    let ctx = t.ctx().runner(&runner).build();
    let error = crate::remote::wait(&ctx, "runpod:pod-test", 5.0).unwrap_err();
    assert!(error
        .text()
        .contains("gpu wait runpod:pod-test --wait-setup"));
    assert!(t.state.join("gpu/amd-setup/runpod-pod-test").is_file());
    crate::remote::wait(&ctx, "runpod:pod-test", 5.0).unwrap();
    assert_eq!(setup_starts(&runner), 2);
    assert!(!t.state.join("gpu/amd-setup/runpod-pod-test").exists());
}

#[test]
fn uncertain_create_is_not_retried_and_does_not_expose_cli_responses() {
    for provider in ["runpod", "do"] {
        for reply in [
            Ok(Output::ok("synthetic-private-canary")),
            Ok(Output::failed(1, "synthetic-private-canary")),
            Err(crate::process::RunError::TimedOut),
        ] {
            let t = TestEnv::new();
            public_key(&t);
            let runner = FakeRunner::new(move |cmd| {
                if cmd.argv.contains(&"create".into()) {
                    return reply.clone();
                }
                ready(cmd)
            });
            let ctx = t.ctx().runner(&runner).build().for_command(true);
            let mut f = flags(provider, &[]);
            f.dry_run = false;
            f.yes = true;
            let error = up(&ctx, &f, &cfg()).unwrap_err();
            assert!(!error.text().contains("synthetic-private-canary"));
            assert_eq!(
                runner
                    .calls()
                    .iter()
                    .filter(|c| c.argv.contains(&"create".into()))
                    .count(),
                1
            );
            assert_eq!(ctx.result_snapshot().get("created"), Some(&Value::Null));
            assert!(ctx.interrupt_notice().unwrap().contains("inspect gpu ls"));
        }
    }
}

#[test]
fn selected_do_key_must_match_local_identity_before_any_paid_request() {
    let t = TestEnv::new();
    public_key(&t);
    let runner = FakeRunner::new(ready);
    let ctx = t.ctx().runner(&runner).build();
    let wrong = testing::dict(r#"{"do":{"ssh_keys":"999"}}"#);
    let mut f = flags("do", &[]);
    f.dry_run = false;
    f.yes = true;
    assert_eq!(up(&ctx, &f, &wrong).unwrap_err().exit_code(), 12);
    assert!(!runner
        .calls()
        .iter()
        .any(|c| c.argv.contains(&"create".into())));
}

#[test]
fn dispatcher_routes_new_ids_and_rejects_configured_expiry_before_calls() {
    let t = TestEnv::new();
    let runner = FakeRunner::forbid();
    let ctx = t.ctx().runner(&runner).build();
    let mut configured = cfg();
    configured.insert("default_expire", Value::str("30m"));
    testing::write_config(&t, &configured);
    for args in [
        vec![
            "gpu",
            "up",
            "--provider",
            "runpod",
            "--gpu",
            "MI300X",
            "--no-repo",
            "--dry-run",
            "--json",
        ],
        vec!["gpu", "expire", "runpod:pod-test", "30m", "--json"],
        vec!["gpu", "expire", "do:atl1:42", "show", "--json"],
    ] {
        assert_eq!(
            crate::main_with(
                &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                &ctx
            ),
            2
        );
    }
    assert!(runner.calls().is_empty());
}

/// An RSA key named by the `ssh_key` setting, with no Ed25519 key at all.
fn configured_key(t: &TestEnv, private: bool) {
    use std::os::unix::fs::PermissionsExt;
    let ssh = t.home.join(".ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    if private {
        std::fs::write(ssh.join("id_rsa_gpu"), "never read by gpu\n").unwrap();
        std::fs::set_permissions(
            ssh.join("id_rsa_gpu"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    std::fs::write(ssh.join("id_rsa_gpu.pub"), "ssh-rsa UlNBZml4dHVyZQ== gpu\n").unwrap();
    let mut config = cfg();
    config.insert("ssh_key", Value::str("~/.ssh/id_rsa_gpu"));
    testing::write_config(t, &config);
}

fn rsa_registered(cmd: &Cmd) -> std::result::Result<Output, crate::process::RunError> {
    if cmd.argv.contains(&"list-keys".into()) {
        return testing::ok(r#"{"keys":[{"name":"rsa","key":"ssh-rsa UlNBZml4dHVyZQ==\n"}]}"#);
    }
    if cmd.argv.get(2).map(String::as_str) == Some("ssh-key") {
        return testing::ok(
            r#"[{"id":123,"public_key":"ssh-rsa UlNBZml4dHVyZQ== x","fingerprint":"ab:cd"}]"#,
        );
    }
    ready(cmd)
}

#[test]
fn setup_checks_the_configured_key_instead_of_ed25519() {
    for provider in [Provider::Runpod, Provider::DigitalOcean] {
        let t = TestEnv::new();
        configured_key(&t, true);
        let runner = FakeRunner::new(rsa_registered);
        let ctx = t.ctx().runner(&runner).build().for_command(true);
        check(&ctx, provider).unwrap();

        // Registered under the provider, but the old Ed25519 key is what
        // the provider lists: the configured key is not registered.
        let runner = FakeRunner::new(ready);
        let ctx = t.ctx().runner(&runner).build();
        let error = check(&ctx, provider).unwrap_err();
        assert_eq!(error.exit_code(), 12);
        assert!(
            error.text().contains("~/.ssh/id_rsa_gpu.pub"),
            "{}",
            error.text()
        );
        assert!(!error.text().contains("id_ed25519"), "{}", error.text());
    }
}

#[test]
fn a_configured_key_without_its_private_key_fails_setup_and_launch_before_create() {
    for provider in [Provider::Runpod, Provider::DigitalOcean] {
        let t = TestEnv::new();
        configured_key(&t, false);
        let runner = FakeRunner::new(rsa_registered);
        let ctx = t.ctx().runner(&runner).build();
        let error = check(&ctx, provider).unwrap_err();
        assert_eq!(error.exit_code(), 12);
        assert!(
            error.text().contains("SSH key ~/.ssh/id_rsa_gpu "),
            "{}",
            error.text()
        );
        for dry_run in [true, false] {
            let mut f = flags(provider.key(), &[]);
            f.dry_run = dry_run;
            f.yes = true;
            let mut config = cfg();
            config.insert("ssh_key", Value::str("~/.ssh/id_rsa_gpu"));
            assert_eq!(up(&ctx, &f, &config).unwrap_err().exit_code(), 12);
        }
        assert!(!runner
            .calls()
            .iter()
            .any(|c| c.argv.contains(&"create".into())));
    }
}

#[test]
fn do_key_hints_name_the_configured_public_key() {
    let t = TestEnv::new();
    configured_key(&t, true);
    let runner = FakeRunner::new(rsa_registered);
    let ctx = t.ctx().runner(&runner).build();
    let mut config = testing::dict(r#"{"do":{"ssh_keys":"999"}}"#);
    config.insert("ssh_key", Value::str("~/.ssh/id_rsa_gpu"));
    let mut f = flags("do", &[]);
    f.dry_run = false;
    f.yes = true;
    let error = up(&ctx, &f, &config).unwrap_err();
    assert_eq!(error.exit_code(), 12);
    assert!(
        error.text().contains("~/.ssh/id_rsa_gpu.pub"),
        "{}",
        error.text()
    );
    config.insert("do", Value::Dict(Dict::new()));
    let error = up(&ctx, &flags("do", &[]), &config).unwrap_err();
    assert!(
        error.text().contains("~/.ssh/id_rsa_gpu.pub"),
        "{}",
        error.text()
    );
}

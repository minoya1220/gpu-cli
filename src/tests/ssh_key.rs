//! The `ssh_key` setting: parsing, file checks and the upload secret filter.
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::error::ExitCode;
use crate::pyjson::{Dict, Value};
use crate::run_files::secret_path;
use crate::ssh_key::{SshKey, DEFAULT};
use crate::testing::TestEnv;

fn configured(value: Value) -> Dict {
    let mut cfg = crate::config::defaults();
    cfg.insert("ssh_key", value);
    cfg
}

fn key_files(t: &TestEnv, name: &str, private_mode: u32) {
    let ssh = t.home.join(".ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    std::fs::write(ssh.join(name), "never read by gpu\n").unwrap();
    std::fs::set_permissions(
        ssh.join(name),
        std::fs::Permissions::from_mode(private_mode),
    )
    .unwrap();
    std::fs::write(ssh.join(format!("{name}.pub")), "ssh-rsa AAAA fixture\n").unwrap();
}

#[test]
fn unset_setting_is_the_ed25519_default_and_keeps_the_old_unchecked_behavior() {
    let t = TestEnv::new();
    let key = SshKey::from_config(&crate::config::defaults(), &t.env()).unwrap();
    assert_eq!(DEFAULT, "~/.ssh/id_ed25519");
    assert_eq!(key.text(), "~/.ssh/id_ed25519");
    assert_eq!(key.identity_file(), "~/.ssh/id_ed25519");
    assert_eq!(key.public_text(), "~/.ssh/id_ed25519.pub");
    assert_eq!(key.public(), t.home.join(".ssh/id_ed25519.pub"));
    assert!(!key.is_configured());
    // No key files at all: an existing setup that never set ssh_key (for
    // example one whose key lives only in an agent) is not newly refused.
    key.check().unwrap();
}

#[test]
fn configured_paths_expand_home_and_keep_their_written_form() {
    let t = TestEnv::new();
    let env = t.env();
    let key = SshKey::from_config(&configured(Value::str("~/.ssh/id_rsa_gpu")), &env).unwrap();
    assert!(key.is_configured());
    assert_eq!(key.text(), "~/.ssh/id_rsa_gpu");
    assert_eq!(key.identity_file(), "~/.ssh/id_rsa_gpu");
    assert_eq!(key.public(), t.home.join(".ssh/id_rsa_gpu.pub"));
    assert_eq!(key.public_text(), "~/.ssh/id_rsa_gpu.pub");
    let absolute = t.root.join("keys/id_ecdsa_p384");
    let key =
        SshKey::from_config(&configured(Value::str(absolute.to_str().unwrap())), &env).unwrap();
    assert_eq!(key.identity_file(), absolute.to_str().unwrap());
    assert_eq!(key.public(), t.root.join("keys/id_ecdsa_p384.pub"));
    // ssh_config splits unquoted arguments on whitespace.
    let key = SshKey::from_config(&configured(Value::str("~/keys/gpu key")), &env).unwrap();
    assert_eq!(key.identity_file(), "\"~/keys/gpu key\"");
}

#[test]
fn malformed_settings_are_setup_errors_naming_the_setting() {
    let t = TestEnv::new();
    for value in [
        Value::Null,
        Value::Int(1),
        Value::Bool(true),
        Value::str(""),
        Value::str("id_rsa"),
        Value::str("./id_rsa"),
        Value::str("~"),
        Value::str("~/"),
        Value::str("~other/.ssh/id_rsa"),
        Value::str("~/.ssh/"),
        Value::str("/"),
        Value::str("~/.ssh/id_rsa.pub"),
        Value::str("~/.ssh/id\"rsa"),
        Value::str("~/.ssh/id_%h"),
        Value::str("~/.ssh/${KEY}"),
        Value::str("~/.ssh/id\\rsa"),
        Value::str("~/.ssh/id_rsa\n  ProxyCommand x"),
        Value::str("~/.ssh/id_rsa\t"),
    ] {
        let error = SshKey::from_config(&configured(value.clone()), &t.env())
            .map(|_| ())
            .unwrap_err();
        assert_eq!(error.exit_code(), ExitCode::NotSetup as i32, "{value:?}");
        assert!(
            error.text().contains("ssh_key"),
            "{value:?}: {}",
            error.text()
        );
    }
}

#[test]
fn a_configured_key_must_exist_with_its_public_key() {
    let t = TestEnv::new();
    let env = t.env();
    let key = SshKey::from_config(&configured(Value::str("~/.ssh/id_rsa_gpu")), &env).unwrap();
    let error = key.check().unwrap_err();
    assert_eq!(error.exit_code(), ExitCode::NotSetup as i32);
    assert!(
        error
            .text()
            .starts_with("SSH key ~/.ssh/id_rsa_gpu is unusable"),
        "{}",
        error.text()
    );

    key_files(&t, "id_rsa_gpu", 0o600);
    key.check().unwrap();

    std::fs::remove_file(t.home.join(".ssh/id_rsa_gpu.pub")).unwrap();
    let error = key.check().unwrap_err();
    assert_eq!(error.exit_code(), ExitCode::NotSetup as i32);
    assert!(
        error
            .text()
            .starts_with("SSH key ~/.ssh/id_rsa_gpu.pub is unusable"),
        "{}",
        error.text()
    );

    // A directory is not a key.
    std::fs::create_dir(t.home.join(".ssh/id_rsa_gpu.pub")).unwrap();
    assert_eq!(
        key.check().unwrap_err().exit_code(),
        ExitCode::NotSetup as i32
    );
}

#[test]
fn a_configured_private_key_others_can_read_is_refused_as_ssh_would() {
    let t = TestEnv::new();
    key_files(&t, "id_ecdsa_gpu", 0o644);
    let key =
        SshKey::from_config(&configured(Value::str("~/.ssh/id_ecdsa_gpu")), &t.env()).unwrap();
    let error = key.check().unwrap_err();
    assert_eq!(error.exit_code(), ExitCode::NotSetup as i32);
    assert!(
        error.text().ends_with("Run: chmod 600 ~/.ssh/id_ecdsa_gpu"),
        "{}",
        error.text()
    );
}

#[test]
fn a_configured_private_key_gpu_cannot_open_is_refused() {
    if rustix::process::geteuid().is_root() {
        return; // root reads every file
    }
    let t = TestEnv::new();
    key_files(&t, "id_rsa_gpu", 0o200);
    let key = SshKey::from_config(&configured(Value::str("~/.ssh/id_rsa_gpu")), &t.env()).unwrap();
    let error = key.check().unwrap_err();
    assert_eq!(error.exit_code(), ExitCode::NotSetup as i32);
    assert!(error.text().contains("readable"), "{}", error.text());
}

#[test]
fn load_reads_the_setting_from_config_json() {
    let t = TestEnv::new();
    std::fs::create_dir_all(t.config.join("gpu")).unwrap();
    std::fs::write(
        t.config.join("gpu/config.json"),
        r#"{"ssh_key": "~/.ssh/id_rsa_gpu"}"#,
    )
    .unwrap();
    assert_eq!(SshKey::load(&t.env()).unwrap().text(), "~/.ssh/id_rsa_gpu");
}

#[test]
fn uploads_refuse_common_key_names_and_the_configured_key() {
    let t = TestEnv::new();
    let default = SshKey::from_config(&crate::config::defaults(), &t.env()).unwrap();
    let custom = SshKey::from_config(&configured(Value::str("~/keys/GpuKey")), &t.env()).unwrap();
    for key in [&default, &custom] {
        for path in [
            "id_rsa",
            "id_rsa.pub",
            "keys/id_ecdsa",
            "id_ecdsa.pub",
            "id_ecdsa_sk",
            "id_ed25519",
            "id_ed25519.pub",
            "id_dsa",
            ".ssh/anything",
        ] {
            assert!(secret_path(Path::new(path), key), "{path}");
        }
        assert!(!secret_path(Path::new("src/main.rs"), key));
    }
    for path in ["GpuKey", "deploy/GpuKey.pub", "deploy/gpukey"] {
        assert!(secret_path(Path::new(path), &custom), "{path}");
        assert!(!secret_path(Path::new(path), &default), "{path}");
    }
    // Only the file itself is the key; a directory of that name is not.
    assert!(!secret_path(Path::new("GpuKey/notes.txt"), &custom));
}

const OFFER: &str = r#"[{"id": 42, "gpu_name": "RTX 4090", "num_gpus": 1, "dph_total": 0.4, "reliability": 0.99, "geolocation": "Test, XX", "verification": "verified"}]"#;

/// Configure `~/.ssh/id_rsa_gpu`; `files` also creates the key pair.
fn rsa_config(t: &TestEnv, files: bool) -> Dict {
    if files {
        key_files(t, "id_rsa_gpu", 0o600);
    }
    let mut cfg = crate::testing::fixture_config();
    cfg.insert("ssh_key", Value::str("~/.ssh/id_rsa_gpu"));
    crate::testing::write_config(t, &cfg);
    cfg
}

fn no_create(runner: &crate::testing::FakeRunner) {
    assert!(crate::testing::routed(runner, "PUT /api/v0/asks/").is_empty());
}

#[test]
fn the_vast_alias_names_the_configured_key() {
    let t = TestEnv::new();
    let env = t.env();
    let instance = crate::testing::dict(r#"{"id":12,"ssh_host":"ssh6.vast.ai","ssh_port":2222}"#);
    let key = SshKey::from_config(&configured(Value::str("~/.ssh/id_rsa_gpu")), &env).unwrap();
    crate::vast::ssh_config::update_host(&env, &key, &instance).unwrap();
    let alias = std::fs::read_to_string(t.home.join(".ssh/vst_config")).unwrap();
    assert!(
        alias.contains("  IdentityFile ~/.ssh/id_rsa_gpu\n"),
        "{alias}"
    );
    assert!(!alias.contains("id_ed25519"));
    // A changed setting rewrites the alias on the next readiness check.
    let key = SshKey::from_config(&configured(Value::str("~/keys/p384 key")), &env).unwrap();
    crate::vast::ssh_config::update_host(&env, &key, &instance).unwrap();
    let alias = std::fs::read_to_string(t.home.join(".ssh/vst_config")).unwrap();
    assert!(
        alias.contains("  IdentityFile \"~/keys/p384 key\"\n"),
        "{alias}"
    );
    assert_eq!(alias.matches("Host vast-12\n").count(), 1);
}

#[test]
fn waiting_for_a_vast_instance_writes_the_alias_with_the_configured_key() {
    let t = TestEnv::new();
    rsa_config(&t, true);
    let runner = crate::tests::instances::fake_vast(
        vec![crate::tests::instances::instances()[0].clone()],
        |cmd| match cmd.program() {
            "ssh" => crate::testing::ok(""),
            _ => panic!("{:?}", cmd.argv),
        },
    );
    let ctx = t.ctx().runner(&runner).build();
    crate::vast::instance::wait_for_ssh(&ctx, "12", 5.0).unwrap();
    let alias = std::fs::read_to_string(t.home.join(".ssh/vst_config")).unwrap();
    assert!(
        alias.contains("  IdentityFile ~/.ssh/id_rsa_gpu\n"),
        "{alias}"
    );
}

#[test]
fn vast_up_refuses_a_missing_configured_key_before_create_even_in_a_dry_run() {
    for dry_run in [true, false] {
        let t = TestEnv::new();
        let cfg = rsa_config(&t, false);
        let runner = crate::testing::FakeRunner::new(|cmd| {
            match crate::testing::strs(&crate::testing::words(cmd))[..] {
                ["POST", "/api/v0/bundles/"] => crate::testing::offers_reply(OFFER),
                _ => panic!("unexpected command: {:?}", cmd.argv),
            }
        });
        let ctx = t.ctx().runner(&runner).build();
        let args = crate::launch::UpArgs {
            gpu: Some("RTX 4090".into()),
            max_price: Some(0.5),
            offer: Some(42),
            dry_run,
            yes: true,
            ..crate::tests::cli::up_args()
        };
        let error = crate::launch::launch(&ctx, &args, &cfg, None).unwrap_err();
        assert_eq!(
            error.exit_code(),
            ExitCode::NotSetup as i32,
            "{}",
            error.text()
        );
        assert!(
            error.text().contains("~/.ssh/id_rsa_gpu"),
            "{}",
            error.text()
        );
        no_create(&runner);
    }
}

#[test]
fn a_vast_dry_run_names_the_key_the_alias_will_use() {
    let t = TestEnv::new();
    let cfg = rsa_config(&t, true);
    let runner = crate::testing::FakeRunner::new(|cmd| {
        match crate::testing::strs(&crate::testing::words(cmd))[..] {
            ["POST", "/api/v0/bundles/"] => crate::testing::offers_reply(OFFER),
            _ => panic!("unexpected command: {:?}", cmd.argv),
        }
    });
    let ctx = t.ctx().runner(&runner).build();
    let args = crate::launch::UpArgs {
        gpu: Some("RTX 4090".into()),
        max_price: Some(0.5),
        offer: Some(42),
        dry_run: true,
        ..crate::tests::cli::up_args()
    };
    crate::launch::launch(&ctx, &args, &cfg, None).unwrap();
    assert!(
        crate::testing::out(&ctx).contains("SSH alias IdentityFile: ~/.ssh/id_rsa_gpu\n"),
        "{}",
        crate::testing::out(&ctx)
    );
    assert_eq!(
        ctx.result_snapshot().get("ssh_key"),
        Some(&Value::str("~/.ssh/id_rsa_gpu"))
    );
    no_create(&runner);
}

#[test]
fn vast_run_refuses_a_missing_configured_key_before_create() {
    for options in [&["--yes", "--dry-run"][..], &["--yes"][..]] {
        let t = TestEnv::new();
        let cfg = rsa_config(&t, false);
        let cwd = t.root.join("project");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(cwd.join("train.py"), b"pass").unwrap();
        let runner = crate::testing::FakeRunner::new(|cmd| match cmd.program() {
            "git" => crate::testing::status(128),
            "curl" if crate::testing::words(cmd) == ["POST", "/api/v0/bundles/"] => {
                crate::testing::offers_reply(
                    r#"[{"id":42,"gpu_name":"T4","dph_total":0.1,"num_gpus":1}]"#,
                )
            }
            _ => panic!("{:?}", cmd.argv),
        });
        let ctx = t.ctx().runner(&runner).build().for_command(true);
        let flags = crate::testing::run_flags(options, &["true"]);
        let error = crate::run::run(&ctx, &flags, &cfg, &cwd).unwrap_err();
        assert_eq!(
            error.exit_code(),
            ExitCode::NotSetup as i32,
            "{}",
            error.text()
        );
        no_create(&runner);
    }
}

#[test]
fn vast_setup_checks_a_configured_key_and_that_vast_has_it() {
    let t = TestEnv::new();
    rsa_config(&t, false);
    let keys = std::sync::Arc::new(std::sync::Mutex::new(vec![(
        r#""ssh-rsa AAAA added-in-the-console""#,
        "null",
    )]));
    let account = keys.clone();
    let runner = crate::testing::FakeRunner::new(move |cmd| {
        match crate::testing::strs(&crate::testing::words(cmd))[..] {
            ["GET", "/api/v0/ssh/"] => crate::testing::ssh_keys_reply(&account.lock().unwrap()),
            _ => panic!("unexpected command: {:?}", cmd.argv),
        }
    });
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(
        crate::testing::main(&ctx, &["setup", "--provider", "vast"]),
        ExitCode::NotSetup as i32
    );
    assert!(
        crate::testing::err(&ctx).contains("SSH key ~/.ssh/id_rsa_gpu is unusable"),
        "{}",
        crate::testing::err(&ctx)
    );
    key_files(&t, "id_rsa_gpu", 0o600);
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(
        crate::testing::main(&ctx, &["setup", "--provider", "vast"]),
        0
    );
    assert!(
        crate::testing::out(&ctx).contains("~/.ssh/id_rsa_gpu.pub is registered with Vast"),
        "{}",
        crate::testing::out(&ctx)
    );
    // A key Vast does not have, or no longer has, would be refused by every
    // instance.
    for account in [
        vec![],
        vec![(r#""ssh-ed25519 BBBB other""#, "null")],
        vec![(r#""ssh-rsa AAAA deleted""#, "1700000001.5")],
    ] {
        *keys.lock().unwrap() = account;
        let ctx = t.ctx().runner(&runner).build();
        assert_eq!(
            crate::testing::main(&ctx, &["setup", "--provider", "vast"]),
            ExitCode::NotSetup as i32
        );
        assert!(
            crate::testing::err(&ctx).contains("Vast has no copy of SSH key ~/.ssh/id_rsa_gpu.pub"),
            "{}",
            crate::testing::err(&ctx)
        );
    }
    // Rows gpu cannot read say nothing about which keys Vast has.
    *keys.lock().unwrap() = vec![("null", "null")];
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(
        crate::testing::main(&ctx, &["setup", "--provider", "vast"]),
        1
    );
    let error = crate::testing::err(&ctx);
    assert!(error.contains("unreadable SSH key list"), "{error}");
    assert!(!error.contains("no copy"), "{error}");
}

#[test]
fn vast_setup_reports_a_wrong_api_key_as_failed_authentication() {
    let t = TestEnv::new();
    rsa_config(&t, true);
    let runner = crate::testing::FakeRunner::new(|_| crate::testing::wrong_key());
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(
        crate::testing::main(&ctx, &["setup", "--provider", "vast"]),
        ExitCode::AuthExpired as i32
    );
    let error = crate::testing::err(&ctx);
    assert!(
        error.contains("authentication failed or expired: Invalid user key"),
        "{error}"
    );
    assert!(error.contains("Set VAST_API_KEY"), "{error}");
    assert!(error.contains("~/.config/vastai/vast_api_key"), "{error}");
    assert!(!error.contains("not found"), "{error}");
}

#[test]
fn vast_setup_reports_other_failures_as_themselves() {
    use crate::process::{Output, RunError};
    let timed_out = Output {
        code: 28,
        ..Output::ok("")
    };
    for (reply, code, text) in [
        (Ok(timed_out), 1, "did not answer in time"),
        (
            crate::testing::http(403, r#"{"error":"forbidden","msg":"no access"}"#),
            1,
            "Vast refused the request (HTTP 403): no access",
        ),
        (Err(RunError::NotFound), 12, "Install curl"),
        (Err(RunError::Os("pipe broke".into())), 1, "pipe broke"),
    ] {
        let t = TestEnv::new();
        rsa_config(&t, true);
        let runner = crate::testing::FakeRunner::new(move |_| reply.clone());
        let ctx = t.ctx().runner(&runner).build();
        assert_eq!(
            crate::testing::main(&ctx, &["setup", "--provider", "vast"]),
            code,
            "{text}"
        );
        let error = crate::testing::err(&ctx);
        assert!(error.contains(text), "{error}");
        assert!(!error.contains("VAST_API_KEY"), "{error}");
    }
}

#[test]
fn switching_keys_keeps_the_pinned_host_key_of_a_running_vast_instance() {
    let t = TestEnv::new();
    let env = t.env();
    let instance = crate::testing::dict(r#"{"id":12,"ssh_host":"ssh6.vast.ai","ssh_port":2222}"#);
    let old = crate::testing::default_ssh_key();
    crate::vast::ssh_config::update_host(&env, &old, &instance).unwrap();
    let pinned = crate::vast::ssh_config::known_hosts(&env, "12");
    std::fs::write(&pinned, "[ssh6.vast.ai]:2222 ssh-ed25519 AAAA-pinned\n").unwrap();
    let new = SshKey::from_config(&configured(Value::str("~/.ssh/id_rsa_gpu")), &env).unwrap();
    crate::vast::ssh_config::update_host(&env, &new, &instance).unwrap();
    assert!(std::fs::read_to_string(t.home.join(".ssh/vst_config"))
        .unwrap()
        .contains("IdentityFile ~/.ssh/id_rsa_gpu\n"));
    assert!(
        pinned.exists(),
        "a new key must not drop the pinned host key"
    );
    let mut moved = instance.clone();
    moved.insert("ssh_port", Value::Int(2223));
    crate::vast::ssh_config::update_host(&env, &new, &moved).unwrap();
    assert!(!pinned.exists());
}

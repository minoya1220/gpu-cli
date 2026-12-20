//! Port of tests/test_instances.py. No test here reaches the live Vast
//! account, SSH, or Cursor.

use std::sync::{Arc, Mutex};

use crate::instances::{instance_label, repo_name};
use crate::launch::{launch, UpArgs};
use crate::picker::testing::*;
use crate::picker::{Next, Opt, Outcome, Screen};
use crate::process::{Cmd, Output, RunError};
use crate::provider::{Instance, VastId};
use crate::pyfmt::py_str;
use crate::pyjson::{self, Dict, Value};
use crate::repos::Repo;
use crate::testing::fixture_config as defaults;
use crate::testing::*;
use crate::vast::ssh_config::{remove_host, update_host};

pub const INSTANCES: &str = r#"[
    {"id": 12, "gpu_name": "RTX 4090", "actual_status": "running", "dph_total": 0.5,
     "duration": 7342.81, "label": "ThunderKittens", "ssh_host": "ssh6.vast.ai", "ssh_port": 12345},
    {"id": 34, "gpu_name": "H100", "actual_status": "loading", "dph_total": 1.2,
     "duration": 60.5, "label": "no-repo", "ssh_host": "ssh7.vast.ai", "ssh_port": 2222}
]"#;

pub fn instances() -> Vec<Dict> {
    dicts(INSTANCES)
}

/// A stateful fake Vast API: the instance list shows the live instances,
/// destroy removes one, stop marks it stopped. `other` answers everything else.
pub fn fake_vast(
    live: Vec<Dict>,
    other: impl Fn(&Cmd) -> Result<Output, RunError> + Send + Sync + 'static,
) -> Arc<FakeRunner> {
    let live = Arc::new(Mutex::new(live));
    FakeRunner::new(move |cmd| {
        let Some(call) = vast_call(cmd) else {
            return other(cmd);
        };
        let mut live = live.lock().unwrap();
        if call.route() == "GET /api/v1/instances/" {
            let list = Value::List(live.iter().cloned().map(Value::Dict).collect());
            return instances_page(&pyjson::dumps(&list, None));
        }
        let id = call.path.trim_end_matches('/').rsplit('/').next().unwrap();
        let id_matches = |item: &Dict| py_str(item.get("id").unwrap()) == id;
        match call.method.as_str() {
            "DELETE" => live.retain(|item| !id_matches(item)),
            "PUT" => {
                for item in live.iter_mut().filter(|i| id_matches(i)) {
                    item.insert("actual_status", Value::str("stopped"));
                }
            }
            _ => panic!("unexpected {}", call.route()),
        }
        http(200, r#"{"success": true}"#)
    })
}

pub fn no_other(cmd: &Cmd) -> Result<Output, RunError> {
    panic!("unexpected command: {:?}", cmd.argv)
}

/// The SSH readiness probe succeeds and any GUI editor CLI accepts.
pub fn ssh_ready(cmd: &Cmd) -> Result<Output, RunError> {
    match strs(&words(cmd))[..] {
        ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", _, "true"] => {
            Ok(Output::status(0))
        }
        ["ssh", ..]
            if cmd
                .argv
                .last()
                .is_some_and(|s| s.starts_with("cat /workspace/.gpu-setup")) =>
        {
            ok("")
        }
        ["cursor" | "code" | "zed", ..] => Ok(Output::status(0)),
        _ => panic!("unexpected command: {:?}", cmd.argv),
    }
}

pub fn editor_stubs(t: &TestEnv) {
    for name in ["cursor", "code", "zed", "rsync"] {
        t.executable(name, "#!/bin/sh\nexit 0\n");
    }
}

#[test]
fn test_picker_zero_one_many() {
    for count in [0usize, 1, 2] {
        let t = TestEnv::new();
        let runner = fake_vast(instances()[..count].to_vec(), no_other);
        let keys = format!("{}{RIGHT}", DOWN.repeat(count.saturating_sub(1)));
        let pickers: Vec<&str> = if count == 0 {
            vec![]
        } else {
            vec![keys.as_str()]
        };
        let ctx = t
            .ctx()
            .runner(&runner)
            .interactive(true)
            .pickers(&pickers)
            .build();
        assert_eq!(main(&ctx, &["stop"]), 0, "{}", err(&ctx));
        let calls: Vec<Vec<String>> = runner.calls().iter().map(words).collect();
        if count == 0 {
            assert!(out(&ctx).contains("No instances"));
            assert_eq!(calls.len(), 1);
        } else {
            let label = instance_label(&instances()[0]).unwrap();
            assert!(label.contains("RTX 4090"));
            assert!(label.contains("running"));
            assert!(label.contains("$0.500/hr"));
            assert!(label.contains("2h 02m"));
            assert!(!label.contains("7342"));
            assert!(label.contains("ThunderKittens"));
            let id = py_str(instances()[count - 1].get("id").unwrap());
            assert_eq!(
                calls[calls.len() - 2],
                ["PUT", format!("/api/v0/instances/{id}/").as_str()]
            );
            assert_eq!(ctx.ui.remaining(), 0);
        }
    }
}

fn instance_screen(count: usize) -> Screen<String, String> {
    let options: Vec<Opt<String>> = instances()[..count]
        .iter()
        .map(|item| {
            Opt::new(
                py_str(item.get("id").unwrap()),
                instance_label(item).unwrap(),
            )
        })
        .collect();
    Screen::new("Instances", move || options.clone(), Next::Done)
}

#[test]
fn test_instance_picker_real_keys() {
    for count in [1usize, 2] {
        let cancelled = drive(instance_screen(count), move |keys| {
            keys.wait(|s| s.labels.len() == count);
            keys.press(BACK);
            keys.press(BACK);
        });
        assert!(matches!(cancelled, Outcome::Cancelled(_)));
        let selected = drive(instance_screen(count), move |keys| {
            keys.wait(|s| s.labels.len() == count);
            keys.press(RIGHT);
        });
        assert_eq!(selected, Outcome::Done("12".to_string()));
    }
}

#[test]
fn test_explicit_id_skips_picker() {
    let t = TestEnv::new();
    let runner = fake_vast(instances(), no_other);
    // No scripted pickers: opening one fails the test.
    for argv in [["ssh", "12"], ["stop", "12"]] {
        let ctx = t.ctx().runner(&runner).build();
        assert_eq!(main(&ctx, &argv), 0, "{}", err(&ctx));
    }
    assert_eq!(
        runner.calls().iter().map(words).collect::<Vec<_>>(),
        [
            ["GET", "/api/v1/instances/"],
            ["GET", "/api/v1/instances/"],
            ["PUT", "/api/v0/instances/12/"],
            ["GET", "/api/v1/instances/"],
        ]
    );
}

#[test]
fn test_down_selection_still_confirms_and_cancel_is_safe() {
    let t = TestEnv::new();
    let runner = fake_vast(instances(), no_other);
    let ctx = t
        .ctx()
        .runner(&runner)
        .interactive(true)
        .pickers(&[RIGHT, "no\r"])
        .build();
    assert_eq!(main(&ctx, &["down"]), 0);
    assert_eq!(runner.calls().len(), 2);
    assert!(!t.home.join(".ssh").exists());
    let managed = t.home.join(".ssh").join("vst_config");
    update_host(
        &t.env(),
        &crate::testing::default_ssh_key(),
        &instances()[0],
    )
    .unwrap();
    update_host(
        &t.env(),
        &crate::testing::default_ssh_key(),
        &instances()[1],
    )
    .unwrap();
    let ctx = t
        .ctx()
        .runner(&runner)
        .interactive(true)
        .pickers(&[RIGHT, "yes\r"])
        .build();
    assert_eq!(main(&ctx, &["down"]), 0, "{}", err(&ctx));
    let calls: Vec<Vec<String>> = runner.calls().iter().map(words).collect();
    assert_eq!(calls[calls.len() - 2], ["DELETE", "/api/v0/instances/12/"]);
    assert!(!read(&managed).contains("Host vast-12\n"));
    assert!(read(&managed).contains("Host vast-34\n"));
    let ctx = t
        .ctx()
        .runner(&runner)
        .interactive(true)
        .pickers(&[&format!("{BACK}{BACK}")])
        .build();
    assert_eq!(main(&ctx, &["down"]), 1);
    assert_eq!(runner.calls().len(), 7);
}

#[test]
fn test_managed_ssh_config_preserves_user_bytes() {
    let t = TestEnv::new();
    let env = t.env();
    let ssh = t.home.join(".ssh");
    std::fs::create_dir(&ssh).unwrap();
    let original =
        b"# user header\r\nHost *\r\n  User alice\r\nHost personal\r\n  HostName example.com\r\n";
    std::fs::write(ssh.join("config"), original).unwrap();
    assert_eq!(
        update_host(&env, &crate::testing::default_ssh_key(), &instances()[0]).unwrap(),
        "vast-12"
    );
    assert_eq!(
        update_host(&env, &crate::testing::default_ssh_key(), &instances()[0]).unwrap(),
        "vast-12"
    );
    assert_eq!(
        update_host(&env, &crate::testing::default_ssh_key(), &instances()[1]).unwrap(),
        "vast-34"
    );
    let mut expected = b"Include ~/.ssh/vst_config\n".to_vec();
    expected.extend_from_slice(original);
    assert_eq!(std::fs::read(ssh.join("config")).unwrap(), expected);
    let managed = ssh.join("vst_config");
    assert_eq!(read(&managed).matches("Host vast-12\n").count(), 1);
    assert!(read(&managed).contains("Host vast-34\n"));
    remove_host(&env, "12").unwrap();
    assert!(!read(&managed).contains("Host vast-12\n"));
    assert!(read(&managed).contains("Host vast-34\n"));
    assert_eq!(std::fs::read(ssh.join("config")).unwrap(), expected);
    assert!(!read(&managed).contains("token"));
}

#[test]
fn test_managed_ssh_config_with_crlf_replaces_stale_alias() {
    let t = TestEnv::new();
    let env = t.env();
    let ssh = t.home.join(".ssh");
    std::fs::create_dir(&ssh).unwrap();
    let managed = ssh.join("vst_config");
    std::fs::write(
        &managed,
        "Host vast-12\r\n  HostName old.example\r\n  Port 1\r\nHost vast-34\r\n  HostName ssh7.vast.ai\r\n  Port 2222\r\n",
    )
    .unwrap();
    let known = crate::vast::ssh_config::known_hosts(&env, "12");
    let entry = format!(
        "Host vast-12\n  HostName ssh6.vast.ai\n  Port 12345\n  User root\n  IdentityFile ~/.ssh/id_ed25519\n  \
        StrictHostKeyChecking accept-new\n  UserKnownHostsFile \"{}\"\n  ServerAliveInterval 15\n  ServerAliveCountMax 4\n  \
        ConnectTimeout 10\n",
        known.display()
    );
    assert_eq!(
        update_host(&env, &crate::testing::default_ssh_key(), &instances()[0]).unwrap(),
        "vast-12"
    );
    assert_eq!(
        read(&managed),
        format!("Host vast-34\n  HostName ssh7.vast.ai\n  Port 2222\n{entry}")
    );
    remove_host(&env, "34").unwrap();
    assert_eq!(read(&managed), entry);
}

#[test]
fn test_ssh_wait_timeout() {
    let t = TestEnv::new();
    editor_stubs(&t);
    let mut loading = instances()[0].clone();
    loading.insert("actual_status", Value::str("loading"));
    let runner = fake_vast(vec![loading], no_other);
    let ctx = t.ctx().runner(&runner).interactive(true).build();
    let error = VastId("12".into())
        .edit(&ctx, Some("cursor"), None)
        .unwrap_err();
    assert!(error.text().contains("Timed out waiting"));
    assert!(err(&ctx).contains("Waiting for instance"));
}

#[test]
fn test_ssh_probe_failure_times_out() {
    let t = TestEnv::new();
    editor_stubs(&t);
    let runner = fake_vast(vec![instances()[0].clone()], |cmd| match cmd.program() {
        "ssh" => Ok(Output::status(255)),
        _ => panic!("launched before SSH: {:?}", cmd.argv),
    });
    let ctx = t.ctx().runner(&runner).build();
    let error = VastId("12".into())
        .edit(&ctx, Some("cursor"), None)
        .unwrap_err();
    assert!(error.text().contains("Timed out waiting"));
}

#[test]
fn test_onstart_repo_and_untrusted_label() {
    let item = dict(
        r#"{"label": "../bad", "onstart": "git clone https://github.com/o/good /workspace/good\n"}"#,
    );
    assert_eq!(repo_name(&item).as_deref(), Some("good"));
    assert_eq!(repo_name(&dict(r#"{"label": "no-repo"}"#)), None);
}

#[test]
fn test_up_offers_editor_on_success() {
    for (editor, keys) in [
        ("code", format!("{RIGHT}{DOWN}{RIGHT}")),
        ("none", format!("{DOWN}{RIGHT}")),
    ] {
        let t = TestEnv::new();
        editor_stubs(&t);
        let instance = dict(
            r#"{"id": 12, "actual_status": "running", "label": "ThunderKittens", "ssh_host": "ssh6.vast.ai", "ssh_port": 12345}"#,
        );
        let runner = FakeRunner::new(move |cmd| match strs(&words(cmd))[..] {
            ["POST", "/api/v0/bundles/"] => {
                offers_reply(r#"[{"id": 9, "dph_total": 1, "gpu_name": "H100", "num_gpus": 1}]"#)
            }
            ["PUT", path] if path.starts_with("/api/v0/asks/") => {
                http(200, r#"{"success": true, "new_contract": 12}"#)
            }
            ["GET", "/api/v1/instances/"] => instances_page(&pyjson::dumps(
                &Value::List(vec![Value::Dict(instance.clone())]),
                None,
            )),
            _ => ssh_ready(cmd),
        });
        let ctx = t
            .ctx()
            .runner(&runner)
            .interactive(true)
            .pickers(&[&keys])
            .build();
        let args = UpArgs {
            repo: Some(Repo::from_arg("ThunderKittens")),
            mode: Some("container".into()),
            gpu: Some("H100".into()),
            num_gpus: 1,
            offer: Some(9),
            yes: true,
            ..UpArgs::default()
        };
        launch(&ctx, &args, &defaults(), None).unwrap();
        let opened: Vec<Vec<String>> = runner
            .argvs()
            .into_iter()
            .filter(|a| a[0] == "code")
            .collect();
        if editor == "none" {
            assert!(opened.is_empty());
        } else {
            assert_eq!(
                opened,
                [[
                    "code",
                    "--remote",
                    "ssh-remote+vast-12",
                    "/workspace/ThunderKittens"
                ]]
            );
        }
        assert_eq!(ctx.ui.remaining(), 0);
    }
}

/// A running instance as Vast lists it: proxy SSH
/// on `ssh_host:ssh_port`, direct SSH on `public_ipaddr` and the host port
/// mapped to 22 (fields from a live Vast VM, with documentation addresses).
fn listed(image: &str, ports: &str) -> Dict {
    crate::testing::dict(&format!(
        r#"{{"id": 63823488, "actual_status": "running", "image_uuid": "{image}",
        "image_runtype": "ssh_direc ssh_proxy", "ssh_host": "ssh2.vast.ai", "ssh_port": 18736,
        "public_ipaddr": "203.0.113.67", "ports": {ports}}}"#
    ))
}

const DIRECT_22: &str = r#"{"22/tcp": [{"HostIp": "0.0.0.0", "HostPort": "40055"}, {"HostIp": "::", "HostPort": "40055"}]}"#;

fn alias_endpoint(env: &crate::ctx::Env) -> (String, String) {
    let text = read(&env.home().join(".ssh/vst_config"));
    let value = |key: &str| {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(&format!("{key} ")).map(String::from))
            .unwrap()
    };
    (value("HostName"), value("Port"))
}

#[test]
fn test_a_vm_alias_uses_the_direct_endpoint_vast_ssh_url_names() {
    for image in [
        "docker.io/vastai/kvm:cuda-12.8.1-auto",
        "vastai/kvm:ubuntu_cli_22.04-2025-11-21",
        "docker.io/vastai/kvm@sha256:0123",
    ] {
        let t = TestEnv::new();
        let env = t.env();
        assert_eq!(
            update_host(
                &env,
                &crate::testing::default_ssh_key(),
                &listed(image, DIRECT_22)
            )
            .unwrap(),
            "vast-63823488"
        );
        assert_eq!(
            alias_endpoint(&env),
            ("203.0.113.67".into(), "40055".into()),
            "{image}"
        );
    }
}

#[test]
fn test_a_container_alias_keeps_the_proxy_even_with_a_direct_port() {
    for image in [
        "vastai/base-image:@vastai-automatic-tag",
        "docker.io/acme/kvm:latest",
        "vastai/kvmx:1",
    ] {
        let t = TestEnv::new();
        let env = t.env();
        update_host(
            &env,
            &crate::testing::default_ssh_key(),
            &listed(image, DIRECT_22),
        )
        .unwrap();
        assert_eq!(
            alias_endpoint(&env),
            ("ssh2.vast.ai".into(), "18736".into()),
            "{image}"
        );
    }
}

#[test]
fn test_a_vm_without_a_usable_direct_endpoint_is_not_ready_yet() {
    let t = TestEnv::new();
    let env = t.env();
    let vm = "docker.io/vastai/kvm:cuda-12.8.1-auto";
    for ports in [
        "{}",
        "null",
        r#"{"22/tcp": []}"#,
        r#"{"22/tcp": [{"HostIp": "0.0.0.0", "HostPort": "0"}]}"#,
        r#"{"22/tcp": [{"HostIp": "0.0.0.0", "HostPort": "22; rm -rf /"}]}"#,
    ] {
        assert!(
            matches!(
                update_host(&env, &crate::testing::default_ssh_key(), &listed(vm, ports)),
                Err(crate::vast::ssh_config::HostError::NotReady(_))
            ),
            "{ports}"
        );
    }
    let mut bad_ip = listed(vm, DIRECT_22);
    bad_ip.insert(
        "public_ipaddr",
        Value::str("203.0.113.67\nProxyCommand evil"),
    );
    assert!(matches!(
        update_host(&env, &crate::testing::default_ssh_key(), &bad_ip),
        Err(crate::vast::ssh_config::HostError::NotReady(_))
    ));
    assert!(!env.home().join(".ssh/vst_config").exists());
}

#[test]
fn test_each_alias_keeps_its_own_host_keys_outside_the_users_known_hosts() {
    use std::os::unix::fs::PermissionsExt;
    let t = TestEnv::new();
    let env = t.env();
    let vm = listed("docker.io/vastai/kvm:cuda-12.8.1-auto", DIRECT_22);
    update_host(&env, &crate::testing::default_ssh_key(), &vm).unwrap();
    let file = crate::vast::ssh_config::known_hosts(&env, "63823488");
    assert!(file.starts_with(&t.state), "{file:?}");
    let config = read(&env.home().join(".ssh/vst_config"));
    assert!(
        config.contains(&format!("  UserKnownHostsFile \"{}\"\n", file.display())),
        "{config}"
    );
    assert!(
        config.contains("  StrictHostKeyChecking accept-new\n"),
        "{config}"
    );
    // ssh creates the file; gpu made its private directory.
    let dir = file.parent().unwrap();
    assert_eq!(
        std::fs::metadata(dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    std::fs::write(&file, "[203.0.113.67]:40055 ssh-ed25519 AAAA-old\n").unwrap();
    // The same endpoint again keeps the key ssh recorded for this instance.
    update_host(&env, &crate::testing::default_ssh_key(), &vm).unwrap();
    assert!(file.exists());
    // A new endpoint for the instance starts without the old key.
    let mut moved = vm.clone();
    moved.insert("public_ipaddr", Value::str("198.51.100.4"));
    update_host(&env, &crate::testing::default_ssh_key(), &moved).unwrap();
    assert!(!file.exists());
    std::fs::write(&file, "x").unwrap();
    // Destroying the alias removes its host keys too.
    remove_host(&env, "63823488").unwrap();
    assert!(!file.exists());
    // The user's own known_hosts is never written.
    assert!(!env.home().join(".ssh/known_hosts").exists());
}

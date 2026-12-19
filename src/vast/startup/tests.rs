use super::*;
use crate::testing::TestEnv;
use std::io::Write;
use std::process::{Command, Stdio};

fn execute(env: &TestEnv, script: &str) -> std::process::Output {
    let mut child = Command::new("bash")
        .arg("-s")
        .env_clear()
        .env("HOME", &env.home)
        .env("PATH", format!("{}:/usr/bin:/bin", env.bin.display()))
        .env("MARKER", env.root.join("installed"))
        .current_dir(&env.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn checksum_tool(env: &TestEnv) {
    if !std::path::Path::new("/usr/bin/sha256sum").exists() {
        env.executable(
            "sha256sum",
            "#!/bin/sh\nexec /usr/bin/shasum -a256 \"$@\"\n",
        );
    }
}

#[test]
fn pinned_uv_checksum_failure_never_extracts_or_installs() {
    let env = TestEnv::new();
    checksum_tool(&env);
    env.executable("uname", "#!/bin/sh\necho x86_64\n");
    env.executable(
        "curl",
        "#!/bin/sh\nfor last; do :; done\nprintf corrupt >\"$last\"\n",
    );
    for tool in ["tar", "install"] {
        env.executable(tool, "#!/bin/sh\ntouch \"$MARKER\"\nexit 0\n");
    }
    let output = execute(&env, UV_INSTALL);
    assert!(!output.status.success());
    assert!(!env.root.join("installed").exists());
    assert!(String::from_utf8_lossy(&output.stdout).contains("FAILED"));
}

#[test]
fn vm_keyring_checksum_failure_never_reaches_dpkg_and_reports_failed_setup() {
    let env = TestEnv::new();
    checksum_tool(&env);
    env.executable(
        "wget",
        "#!/bin/sh\nprintf corrupt >cuda-keyring_1.1-1_all.deb\n",
    );
    env.executable("dpkg", "#!/bin/sh\ntouch \"$MARKER\"\nexit 0\n");
    let script = startup_script(&Repo::NoRepo, "vm", &config::defaults(), None)
        .unwrap()
        .replace("/workspace", &env.root.join("workspace").to_string_lossy())
        .replace("/root", &env.home.to_string_lossy())
        .replace("cd /tmp", &format!("cd {}", env.root.display()))
        .replace("source /etc/environment", "source /dev/null");
    let output = execute(&env, &script);
    assert!(!output.status.success());
    assert!(!env.root.join("installed").exists());
    assert_eq!(
        std::fs::read_to_string(env.root.join("workspace/.gpu-setup")).unwrap(),
        "failed\n"
    );
}

#[test]
fn failed_clone_is_recorded_without_claiming_setup_success() {
    let env = TestEnv::new();
    env.executable("apt", "#!/bin/sh\nexit 0\n");
    env.executable("entrypoint.sh", "#!/bin/sh\ntouch \"$MARKER\"\n");
    env.executable(
        "git",
        "#!/bin/sh\n[ \"$1\" != clone ] && exit 0\necho 'clone denied' >&2\nexit 128\n",
    );
    let script = startup_script(
        &Repo::from_arg("owner/project"),
        "container",
        &config::defaults(),
        None,
    )
    .unwrap()
    .replace("/workspace", &env.root.join("workspace").to_string_lossy())
    .replace("/root", &env.home.to_string_lossy())
    .replace("/venv", &env.root.join("venv").to_string_lossy())
    .replace("source /etc/environment", "source /dev/null");
    let output = execute(&env, &script);
    assert!(output.status.success());
    assert!(
        env.root.join("installed").exists(),
        "entrypoint must still start SSH/services"
    );
    assert_eq!(
        std::fs::read_to_string(env.root.join("workspace/.gpu-setup")).unwrap(),
        "failed\n"
    );
    assert!(!env.home.join(".works").exists());
}

#[test]
fn failed_gh_install_and_auth_still_clone_and_finish_setup() {
    let env = TestEnv::new();
    env.executable("apt", "#!/bin/sh\nexit 100\n");
    env.executable("gh", "#!/bin/sh\nexit 1\n");
    env.executable("sed", "#!/bin/sh\nexit 0\n");
    env.executable("entrypoint.sh", "#!/bin/sh\nexit 0\n");
    env.executable(
        "git",
        "#!/bin/sh\n[ \"$1\" = clone ] && mkdir -p \"$3\" && touch \"$MARKER\"\nexit 0\n",
    );
    let script = startup_script(
        &Repo::from_arg("owner/project"),
        "container",
        &config::defaults(),
        None,
    )
    .unwrap()
    .replace("/workspace", &env.root.join("workspace").to_string_lossy())
    .replace("/root", &env.home.to_string_lossy())
    .replace("/venv", &env.root.join("venv").to_string_lossy())
    .replace("source /etc/environment", "export GH_TOKEN=token; true");
    let output = execute(&env, &script);
    assert!(output.status.success());
    assert!(
        env.root.join("installed").exists(),
        "repository must be cloned"
    );
    assert_eq!(
        std::fs::read_to_string(env.root.join("workspace/.gpu-setup")).unwrap(),
        "done\n"
    );
    assert!(env.home.join(".works").exists());
}

#[test]
fn packed_script_body_is_not_readable_from_stdin() {
    let env = TestEnv::new();
    let marker = env.root.join("installed");
    let mut lines = vec!["#!/bin/bash".to_string(), "cat >/dev/null".to_string()];
    lines.extend((0..ONSTART_LIMIT / 4).map(|i| format!(": {i:x}")));
    lines.push(format!("touch {}", shell_quote(&marker.to_string_lossy())));
    let script = bounded_script(|_| lines.clone()).unwrap();
    assert!(script.len() <= ONSTART_LIMIT);
    let script_path = env.root.join("onstart.sh");
    std::fs::write(&script_path, script).unwrap();
    let output = Command::new("bash")
        .arg(&script_path)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(marker.exists(), "lines after a stdin reader must still run");
}

/// `gpu job start --mode vm` startup without its expiry guard, run with stubs.
fn vm_job_startup(env: &TestEnv) -> String {
    run_lines(None, Mode::Vm, GuardCode::Packed)
        .join("\n")
        .replace("/workspace", &env.root.join("workspace").to_string_lossy())
        .replace("/root", &env.home.to_string_lossy())
        .replace("cd /tmp", &format!("cd {}", env.root.display()))
}

#[test]
fn vm_job_startup_reuses_the_vm_tooling_and_never_starts_a_container_entrypoint() {
    let vm = run_lines(None, Mode::Vm, GuardCode::Packed).join("\n");
    let workspace = startup_script(&Repo::NoRepo, "vm", &config::defaults(), None).unwrap();
    // The profiler install and its PATH are the lines gpu up --mode vm runs.
    for line in vm_tools() {
        assert!(vm.contains(&line), "{line}");
        assert!(workspace.contains(&line), "{line}");
    }
    assert!(vm.contains("nsight-compute-2025.4.0"));
    assert!(!vm.contains("entrypoint.sh"), "{vm}");
    assert!(
        !vm.lines().any(|line| line == "("),
        "a VM has no container entrypoint to keep alive: {vm}"
    );
    // The container job startup is unchanged.
    let container = run_lines(None, Mode::Container, GuardCode::Packed).join("\n");
    assert!(container.ends_with(")\nentrypoint.sh"), "{container}");
    assert!(!container.contains("nsight"));
}

#[test]
fn vm_job_startup_fits_the_onstart_limit_with_its_guard() {
    let deadline = Timestamp::from_second(4_102_444_800).unwrap();
    for mode in [Mode::Container, Mode::Vm] {
        let script = run_script(deadline, mode, None).unwrap();
        assert!(script.len() <= ONSTART_LIMIT, "{}", script.len());
    }
}

#[test]
fn vm_job_startup_publishes_done_when_the_profiler_is_already_installed() {
    let env = TestEnv::new();
    for tool in ["ncu", "nvcc", "g++", "curl", "uv"] {
        env.executable(tool, "#!/bin/sh\nexit 0\n");
    }
    for tool in ["wget", "dpkg", "apt", "entrypoint.sh"] {
        env.executable(tool, "#!/bin/sh\ntouch \"$MARKER\"\nexit 0\n");
    }
    let output = execute(&env, &vm_job_startup(&env));
    assert!(output.status.success(), "{output:?}");
    assert!(
        !env.root.join("installed").exists(),
        "nothing installed or started"
    );
    assert_eq!(
        std::fs::read_to_string(env.root.join("workspace/.gpu-setup")).unwrap(),
        "done\n"
    );
    assert!(env.home.join(".works").exists());
}

#[test]
fn vm_job_startup_records_a_failed_profiler_install_and_never_claims_ready() {
    let env = TestEnv::new();
    checksum_tool(&env);
    env.executable("uv", "#!/bin/sh\nexit 0\n");
    env.executable(
        "wget",
        "#!/bin/sh\nprintf corrupt >cuda-keyring_1.1-1_all.deb\n",
    );
    env.executable("dpkg", "#!/bin/sh\ntouch \"$MARKER\"\nexit 0\n");
    let output = execute(&env, &vm_job_startup(&env));
    assert!(!output.status.success());
    assert!(!env.root.join("installed").exists());
    assert_eq!(
        std::fs::read_to_string(env.root.join("workspace/.gpu-setup")).unwrap(),
        "failed\n"
    );
    assert!(!env.home.join(".works").exists());
}

#[test]
fn vm_startup_finds_the_images_own_profiler_off_path_and_installs_nothing() {
    let env = TestEnv::new();
    let opt = env.root.join("opt-nvidia");
    let cuda = env.root.join("cuda-12.8");
    std::fs::create_dir_all(opt.join("nsight-compute/2025.4.0")).unwrap();
    std::fs::create_dir_all(cuda.join("bin")).unwrap();
    for path in [
        opt.join("nsight-compute/2025.4.0/ncu"),
        cuda.join("bin/nvcc"),
    ] {
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
    }
    for tool in ["g++", "curl", "uv"] {
        env.executable(tool, "#!/bin/sh\nexit 0\n");
    }
    for tool in ["wget", "dpkg", "apt-get"] {
        env.executable(tool, "#!/bin/sh\ntouch \"$MARKER\"\nexit 0\n");
    }
    for script in [
        vm_job_startup(&env),
        startup_script(&Repo::NoRepo, "vm", &config::defaults(), None)
            .unwrap()
            .replace("/workspace", &env.root.join("workspace").to_string_lossy())
            .replace("/root", &env.home.to_string_lossy())
            .replace("source /etc/environment", "source /dev/null"),
    ] {
        let script = script
            .replace("/opt/nvidia", &opt.to_string_lossy())
            .replace("/usr/local/cuda-12.8", &cuda.to_string_lossy());
        let _ = std::fs::remove_file(env.home.join(".works"));
        let output = execute(&env, &script);
        let log = std::fs::read_to_string(env.home.join("gpu-onstart.log")).unwrap_or_default();
        assert!(output.status.success(), "{output:?}\n{log}");
        assert!(
            !env.root.join("installed").exists(),
            "nothing installed: {log}"
        );
        assert_eq!(
            std::fs::read_to_string(env.root.join("workspace/.gpu-setup")).unwrap(),
            "done\n"
        );
        assert!(env.home.join(".works").exists());
    }
}

#[test]
fn a_failed_vm_startup_logs_the_command_that_failed() {
    let env = TestEnv::new();
    checksum_tool(&env);
    env.executable("uv", "#!/bin/sh\nexit 0\n");
    env.executable(
        "wget",
        "#!/bin/sh\nprintf corrupt >cuda-keyring_1.1-1_all.deb\n",
    );
    let output = execute(&env, &vm_job_startup(&env));
    assert!(!output.status.success());
    let log = std::fs::read_to_string(env.home.join("gpu-onstart.log")).unwrap();
    assert!(log.contains("gpu onstart failed at: "), "{log}");
    assert!(
        log.contains("FAILED"),
        "the checksum failure itself is logged: {log}"
    );
}

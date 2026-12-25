//! Real subprocess and signal semantics with forbidden-by-default cloud stubs.
mod common;
use common::Sandbox;
use gpu::pyjson::{self, Value};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

fn sandbox() -> Sandbox {
    let s = Sandbox::new();
    std::fs::create_dir(s.root.join("project")).unwrap();
    std::fs::create_dir(s.home.join("outputs")).unwrap();
    std::fs::write(s.home.join("outputs/checkpoint"), b"checkpoint").unwrap();
    std::fs::write(s.root.join("project/train.py"), b"print('hello')").unwrap();
    s.stub("vast-api", r#"#!/bin/sh
case "$1 $2" in
 'POST /api/v0/bundles/') printf '[{"id":100,"gpu_name":"RTX 4090","dph_total":0.3,"num_gpus":1,"reliability":0.99}]\n';;
 'PUT /api/v0/asks/'*) touch "$HOME/created"; printf '{"success":true,"new_contract":123}\n';;
 'GET /api/v1/instances/') if [ -e "$HOME/destroyed" ]; then echo '[]'; else echo '[{"id":123,"actual_status":"running","ssh_host":"fake","ssh_port":1234}]'; fi;;
 'DELETE /api/v0/instances/'*) touch "$HOME/destroyed"; echo '{"success": true}';;
 *) exit 97;;
esac
"#);
    s.stub("ssh", r#"#!/bin/sh
for last do :; done
case "$last" in
 true) exit 0;;
 *' -s -- arm '*) cat >/dev/null; printf '{"status":"armed","deadline":2000000000}\n';;
 'mkdir -p '*) cat >/dev/null;;
 *' -s -- start '*) cat >"$HOME/payload"; touch "$HOME/started"; echo started;;
 *' stop '*) touch "$HOME/stopped";;
 *' status '*) touch "$HOME/following"; if [ -e "$HOME/stopped" ]; then printf 'job\t130\t0\t0\n'; else printf 'job\t-\t0\t0\n'; fi;;
 'tar -C '*) touch "$HOME/downloading"; if [ -e "$HOME/slow-download" ]; then exec sleep 120; fi; export COPYFILE_DISABLE=1; exec tar --format=ustar -C "$HOME" -cf - outputs;;
 *) echo "unexpected ssh" >&2; exit 97;;
esac
"#);
    s
}
fn wait_file(s: &Sandbox, name: &str, child: &mut Child) {
    let until = Instant::now() + Duration::from_secs(20);
    while !s.home.join(name).exists() {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("child exited early: {status}");
        }
        assert!(Instant::now() < until, "waiting for {name}");
        std::thread::sleep(Duration::from_millis(20));
    }
}
fn signal(child: &Child, sig: rustix::process::Signal) {
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(child.id() as i32).unwrap(),
        sig,
    )
    .unwrap();
}

#[test]
fn dry_run_has_a_size_plan_but_never_creates() {
    let s = sandbox();
    let out = s
        .command(&[
            "run",
            "--gpu",
            "RTX 4090",
            "--expire",
            "30m",
            "--dry-run",
            "--json",
            "--",
            "python",
            "train.py",
        ])
        .current_dir(s.root.join("project"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let object = pyjson::loads(&String::from_utf8_lossy(&out.stdout)).unwrap();
    let result = object.get("result").unwrap();
    assert_eq!(result.get("dry_run"), Some(&Value::Bool(true)));
    assert_eq!(result.get("created"), Some(&Value::Bool(false)));
    assert_eq!(result.get("uploaded_files"), Some(&Value::Int(1)));
    assert!(!s.home.join("created").exists());
    for forbidden in ["--interruptible", "--detach", "--mode"] {
        let output = s
            .command(&["run", forbidden, "--json", "--", "true"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
    }
}

#[test]
fn dry_run_in_a_git_subdirectory_plans_only_that_subtree() {
    let s = sandbox();
    let project = s.root.join("project");
    let git = |args: &[&str]| {
        let status = std::process::Command::new("/usr/bin/git")
            .arg("-C")
            .arg(&project)
            .args(args)
            .env("HOME", &s.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success());
    };
    git(&["init", "-q"]);
    std::fs::create_dir(project.join("ncutest")).unwrap();
    std::fs::write(project.join("ncutest/k.cu"), b"// kernel").unwrap();
    std::fs::write(project.join("ncutest/run.sh"), b"ncu ./k").unwrap();
    git(&["add", "train.py", "ncutest/k.cu"]);
    let out = s
        .command(&[
            "run",
            "--gpu",
            "RTX 4090",
            "--expire",
            "30m",
            "--dry-run",
            "--json",
            "--",
            "bash",
            "run.sh",
        ])
        .current_dir(project.join("ncutest"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let object = pyjson::loads(&String::from_utf8_lossy(&out.stdout)).unwrap();
    let result = object.get("result").unwrap();
    assert_eq!(result.get("uploaded_files"), Some(&Value::Int(2)));
    assert_eq!(
        result.get("files"),
        Some(&Value::List(vec![Value::str("k.cu"), Value::str("run.sh")]))
    );
    assert!(!s.home.join("created").exists());
}

#[test]
fn first_interrupt_downloads_and_destroys_before_returning_one_json_object() {
    for sig in [
        rustix::process::Signal::INT,
        rustix::process::Signal::HUP,
        rustix::process::Signal::TERM,
    ] {
        let s = sandbox();
        let mut child = s
            .command(&[
                "run", "--gpu", "RTX 4090", "--expire", "30m", "--yes", "--json", "--", "python",
                "train.py",
            ])
            .current_dir(s.root.join("project"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_file(&s, "following", &mut child);
        signal(&child, sig);
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(130),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text.lines().count(), 1);
        let result = pyjson::loads(&text).unwrap();
        assert_eq!(
            result.get("result").unwrap().get("destroyed"),
            Some(&Value::Bool(true))
        );
        assert!(s.home.join("destroyed").exists());
        assert!(s.home.join("downloading").exists());
        let runs = std::fs::read_dir(s.root.join("project/gpu-runs")).unwrap();
        let path = runs.map(|d| d.unwrap().path()).next().unwrap();
        assert_eq!(
            std::fs::read(path.join("outputs/checkpoint")).unwrap_or_else(|e| panic!(
                "{e}; {text}; {}",
                String::from_utf8_lossy(&output.stderr)
            )),
            b"checkpoint"
        );
    }
}

/// INV-L1: a run that destroys its instance settles its launch in the spend
/// ledger at the rented rate times the time it ran, not its whole estimate.
#[test]
fn a_destroyed_run_settles_its_spend_below_the_estimate() {
    let s = sandbox();
    let config = s.root.join("config/gpu");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config.json"), r#"{"max_daily_spend":50}"#).unwrap();
    let mut child = s
        .command(&[
            "run", "--gpu", "RTX 4090", "--expire", "30m", "--yes", "--json", "--", "python",
            "train.py",
        ])
        .current_dir(s.root.join("project"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_file(&s, "following", &mut child);
    signal(&child, rustix::process::Signal::INT);
    let output = child.wait_with_output().unwrap();
    assert!(s.home.join("destroyed").exists());
    let ledger = std::fs::read_to_string(s.root.join("state/gpu/spend.json")).unwrap();
    let launch = pyjson::loads(&ledger).unwrap();
    let entry = &launch.get("launches").unwrap().as_list().unwrap()[0];
    assert_eq!(entry.get("key"), Some(&Value::str("vast:123")), "{ledger}");
    assert_eq!(entry.get("kind"), Some(&Value::str("billed")), "{ledger}");
    let usd = |name: &str| match entry.get(name) {
        Some(Value::Float(v)) => *v,
        other => panic!("{name}: {other:?} in {ledger}"),
    };
    // Seconds at $0.30 an hour, far below the 30-minute estimate of $0.15.
    assert!(
        usd("usd") < 0.01,
        "{ledger}; {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(usd("estimate") > 0.1, "{ledger}");
}

#[test]
fn second_interrupt_aborts_download_but_still_verifies_destroy() {
    let s = sandbox();
    std::fs::write(s.home.join("slow-download"), "").unwrap();
    let mut child = s
        .command(&[
            "run", "--gpu", "RTX 4090", "--expire", "30m", "--yes", "--json", "--", "sleep", "120",
        ])
        .current_dir(s.root.join("project"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_file(&s, "following", &mut child);
    signal(&child, rustix::process::Signal::INT);
    wait_file(&s, "downloading", &mut child);
    signal(&child, rustix::process::Signal::INT);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130));
    assert!(s.home.join("destroyed").exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Skipping download"));
}

#[test]
fn third_interrupt_exits_immediately_with_id_and_deadline_notice() {
    let s = sandbox();
    std::fs::write(s.home.join("slow-download"), "").unwrap();
    // Keep cleanup in progress long enough to deliver a third independent press.
    s.stub(
        "vast-api",
        r#"#!/bin/sh
case "$1 $2" in
 'POST /api/v0/bundles/') echo '[{"id":100,"gpu_name":"RTX 4090","dph_total":0.3,"num_gpus":1}]';;
 'PUT /api/v0/asks/'*) echo '{"success":true,"new_contract":123}';;
 'GET /api/v1/instances/') echo '[{"id":123,"actual_status":"running","ssh_host":"fake","ssh_port":1234}]';;
 'DELETE /api/v0/instances/'*) echo $$ >"$HOME/cleanup-pid"; touch "$HOME/cleanup"; exec sleep 120;;
 *) exit 97;;
esac
"#,
    );
    let mut child = s
        .command(&[
            "run", "--gpu", "RTX 4090", "--expire", "30m", "--yes", "--", "sleep", "120",
        ])
        .current_dir(s.root.join("project"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_file(&s, "following", &mut child);
    signal(&child, rustix::process::Signal::INT);
    wait_file(&s, "downloading", &mut child);
    signal(&child, rustix::process::Signal::INT);
    wait_file(&s, "cleanup", &mut child);
    signal(&child, rustix::process::Signal::INT);
    // The cleanup subprocess is an intentionally interrupted fake. Kill it so
    // no sleeping test helper remains after the parent CLI's immediate exit.
    let output = child.wait_with_output().unwrap();
    let pid: i32 = std::fs::read_to_string(s.home.join("cleanup-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _ = rustix::process::kill_process(
        rustix::process::Pid::from_raw(pid).unwrap(),
        rustix::process::Signal::KILL,
    );
    assert_eq!(output.status.code(), Some(130));
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(
        text.contains("Instance 123 may still be running; it self-destroys at"),
        "{text}"
    );
}

#[test]
fn interrupt_before_create_cancels_at_once_without_cleanup() {
    let s = sandbox();
    s.stub(
        "vast-api",
        r#"#!/bin/sh
case "$1 $2" in
 'POST /api/v0/bundles/') echo $$ >"$HOME/search-pid"; touch "$HOME/searching"; exec sleep 120;;
 *) touch "$HOME/unexpected"; exit 97;;
esac
"#,
    );
    let mut child = s
        .command(&[
            "run", "--gpu", "RTX 4090", "--expire", "30m", "--yes", "--", "python", "train.py",
        ])
        .current_dir(s.root.join("project"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_file(&s, "searching", &mut child);
    let started = Instant::now();
    signal(&child, rustix::process::Signal::INT);
    let output = child.wait_with_output().unwrap();
    let pid: i32 = std::fs::read_to_string(s.home.join("search-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _ = rustix::process::kill_process(
        rustix::process::Pid::from_raw(pid).unwrap(),
        rustix::process::Signal::KILL,
    );
    assert_eq!(output.status.code(), Some(130));
    assert!(started.elapsed() < Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("Stopping job"), "{stderr}");
    assert!(!s.home.join("unexpected").exists());
}

#[test]
fn interrupt_during_a_rate_limited_create_is_cancelled_and_releases_the_spend() {
    let s = sandbox();
    let config = s.root.join("config/gpu");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config.json"), r#"{"max_daily_spend":50}"#).unwrap();
    s.stub(
        "vast-api",
        r#"#!/bin/sh
case "$1 $2" in
 'POST /api/v0/bundles/') echo '[{"id":100,"gpu_name":"RTX 4090","dph_total":0.3,"num_gpus":1,"reliability":0.99}]';;
 'PUT /api/v0/asks/'*) echo create >>"$HOME/creates"; cp "$HOME/../state/gpu/spend.json" "$HOME/reserved.json"; touch "$HOME/limited"; echo '{"error":"HTTPTooManyRequests","msg":"API requests too frequent","retry_after":3}'; exit 129;;
 *) touch "$HOME/unexpected"; exit 97;;
esac
"#,
    );
    let mut child = s
        .command(&[
            "run", "--gpu", "RTX 4090", "--expire", "30m", "--yes", "--json", "--", "python",
            "train.py",
        ])
        .current_dir(s.root.join("project"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_file(&s, "limited", &mut child);
    signal(&child, rustix::process::Signal::INT);
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(130), "{stderr}");
    let reply = pyjson::loads(&String::from_utf8(output.stdout).unwrap()).unwrap();
    assert_eq!(
        reply.get("result").unwrap().get("created"),
        Some(&Value::Bool(false))
    );
    let creates = std::fs::read_to_string(s.home.join("creates")).unwrap();
    assert_eq!(creates.lines().count(), 1);
    assert!(!s.home.join("unexpected").exists());
    let launches = |path: std::path::PathBuf| {
        let ledger = pyjson::loads(&std::fs::read_to_string(path).unwrap()).unwrap();
        ledger.get("launches").unwrap().as_list().unwrap().len()
    };
    assert_eq!(launches(s.home.join("reserved.json")), 1);
    assert_eq!(launches(s.root.join("state/gpu/spend.json")), 0);
}

#[test]
fn terminal_interrupts_to_the_foreground_group_do_not_kill_cleanup() {
    use std::os::unix::process::CommandExt;
    let s = sandbox();
    s.stub(
        "vast-api",
        r#"#!/bin/sh
case "$1 $2" in
 'POST /api/v0/bundles/') printf '[{"id":100,"gpu_name":"RTX 4090","dph_total":0.3,"num_gpus":1,"reliability":0.99}]\n';;
 'PUT /api/v0/asks/'*) printf '{"success":true,"new_contract":123}\n';;
 'GET /api/v1/instances/') if [ -e "$HOME/destroyed" ]; then echo '[]'; else echo '[{"id":123,"actual_status":"running","ssh_host":"fake","ssh_port":1234}]'; fi;;
 'DELETE /api/v0/instances/'*) touch "$HOME/cleanup"; while [ ! -e "$HOME/proceed" ]; do sleep 0.05; done; touch "$HOME/destroyed"; echo '{"success": true}';;
 *) exit 97;;
esac
"#,
    );
    // Its own group stands in for the terminal's foreground process group.
    let mut child = s
        .command(&[
            "run", "--gpu", "RTX 4090", "--expire", "30m", "--yes", "--json", "--", "python",
            "train.py",
        ])
        .current_dir(s.root.join("project"))
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let group = rustix::process::Pid::from_raw(child.id() as i32).unwrap();
    wait_file(&s, "following", &mut child);
    rustix::process::kill_process_group(group, rustix::process::Signal::INT).unwrap();
    wait_file(&s, "cleanup", &mut child);
    rustix::process::kill_process_group(group, rustix::process::Signal::INT).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    std::fs::write(s.home.join("proceed"), "").unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(130), "{stderr}");
    let result = pyjson::loads(&String::from_utf8(output.stdout).unwrap()).unwrap();
    assert_eq!(
        result.get("result").unwrap().get("destroyed"),
        Some(&Value::Bool(true))
    );
    assert!(s.home.join("destroyed").exists());
}

//! `gpu job` across separate processes: every command is a fresh `gpu` binary
//! sharing only the sandbox HOME and state directories, with a stub Vast API
//! and `ssh` that keep the remote job's state in files. No cloud call is possible.
mod common;
use common::Sandbox;
use gpu::pyjson::{self, Dict, Value};
use std::process::Output;

fn sandbox() -> Sandbox {
    let s = Sandbox::new();
    std::fs::create_dir(s.root.join("project")).unwrap();
    std::fs::create_dir(s.home.join("outputs")).unwrap();
    std::fs::write(s.home.join("outputs/checkpoint"), b"checkpoint").unwrap();
    std::fs::write(s.root.join("project/train.py"), b"print('hello')").unwrap();
    s.stub(
        "vast-api",
        r#"#!/bin/sh
printf '%s %s %s\n' "$1" "$2" "$(cat)" >>"$HOME/vast-calls"
case "$1 $2" in
 'POST /api/v0/bundles/') printf '[{"id":100,"gpu_name":"RTX 4090","dph_total":0.3,"num_gpus":1,"reliability":0.99}]\n';;
 'PUT /api/v0/asks/'*) touch "$HOME/created"; printf '{"success":true,"new_contract":123}\n';;
 'GET /api/v1/instances/') if [ -e "$HOME/destroyed" ] || [ -e "$HOME/vanished" ]; then echo '[]'; elif [ -e "$HOME/exited" ]; then echo '[{"id":123,"actual_status":"exited","intended_status":"running"}]'; elif [ -e "$HOME/loading" ]; then echo '[{"id":123,"actual_status":"loading","intended_status":"running"}]'; else echo '[{"id":123,"actual_status":"running","ssh_host":"fake","ssh_port":1234}]'; fi;;
 'DELETE /api/v0/instances/'*) touch "$HOME/destroyed"; echo '{"success": true}';;
 *) exit 97;;
esac
"#,
    );
    // The remote supervisor's state lives in $HOME/remote-*: `status` is the
    // line the real one prints, `log` the job's output.
    s.stub(
        "ssh",
        r#"#!/bin/sh
for last do :; done
case "$last" in
 true) [ ! -e "$HOME/unreachable" ];;
 'nvidia-smi -L') echo 'GPU 0: NVIDIA GeForce RTX 4090 (UUID: GPU-0)';;
 *' -s -- arm '*) cat >/dev/null; echo arm >>"$HOME/arms"; printf '{"status":"armed","deadline":2000000000}\n';;
 'mkdir -p '*) cat >/dev/null;;
 *' -s -- start '*) if [ -e "$HOME/fail-start" ]; then cat >/dev/null; exit 1; fi
                    cat >"$HOME/payload"; touch "$HOME/started"; echo started;;
 *' stop '*) touch "$HOME/stopped"; printf 'job\t143\t0\t6\n' >"$HOME/remote-status";;
 *' status '*) touch "$HOME/asked"; cat "$HOME/remote-status";;
 'dd if='*) skip=${last#*skip=}; skip=${skip%% *}; count=${last#*count=}; count=${count%% *}
            tail -c +$((skip + 1)) "$HOME/remote-log" | head -c "$count";;
 'tar -C '*) touch "$HOME/downloading"; export COPYFILE_DISABLE=1; exec tar --format=ustar -C "$HOME" -cf - outputs;;
 *) echo "unexpected ssh" >&2; exit 97;;
esac
"#,
    );
    std::fs::write(s.home.join("remote-status"), "setup\t-\t0\t0\n").unwrap();
    std::fs::write(s.home.join("remote-log"), "step 1\nstep 2\n").unwrap();
    s
}

fn gpu(s: &Sandbox, args: &[&str]) -> Output {
    s.command(args)
        .current_dir(s.root.join("project"))
        .output()
        .unwrap()
}

fn json(out: &Output) -> Dict {
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(text.lines().count(), 1, "{text}");
    pyjson::loads(&text).unwrap().as_dict().unwrap().clone()
}

fn result(out: &Output) -> Dict {
    json(out).get("result").unwrap().as_dict().unwrap().clone()
}

fn start(s: &Sandbox, extra: &[&str]) -> String {
    let mut args = vec![
        "job", "start", "--gpu", "RTX 4090", "--expire", "30m", "--yes", "--json",
    ];
    args.extend_from_slice(extra);
    args.extend_from_slice(&["--", "python", "train.py"]);
    let out = gpu(s, &args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let envelope = json(&out);
    assert_eq!(
        envelope.get("command").and_then(Value::as_str),
        Some("job start")
    );
    result(&out)
        .get("job_id")
        .and_then(Value::as_str)
        .unwrap()
        .to_string()
}

fn finish(s: &Sandbox, code: i32) {
    std::fs::write(
        s.home.join("remote-status"),
        format!("job\t{code}\t0\t14\n"),
    )
    .unwrap();
}

fn state(s: &Sandbox, id: &str) -> Dict {
    let out = gpu(s, &["job", "status", id, "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    result(&out)
}

#[test]
fn start_returns_while_the_job_runs_and_status_follows_its_states() {
    let s = sandbox();
    let id = start(&s, &["--owner", "alice"]);
    // Rented, uploaded and launched detached; nothing waited, nothing destroyed.
    assert!(s.home.join("created").exists());
    assert!(s.home.join("started").exists());
    assert!(!s.home.join("destroyed").exists());
    assert!(!s.home.join("downloading").exists());
    let payload = std::fs::read_to_string(s.home.join("payload")).unwrap();
    assert!(payload.contains("DETACHED=1"), "{payload}");
    assert!(id.ends_with("-123"), "{id}");
    let record = s.root.join(format!("state/gpu/jobs/{id}.json"));
    assert!(record.exists());

    let status = state(&s, &id);
    assert_eq!(status.get("state"), Some(&Value::str("booting")));
    assert_eq!(status.get("exit_code"), Some(&Value::Null));
    assert_eq!(status.get("owner"), Some(&Value::str("alice")));
    assert_eq!(status.get("id"), Some(&Value::str("123")));

    std::fs::write(s.home.join("remote-status"), "job\t-\t0\t7\n").unwrap();
    assert_eq!(state(&s, &id).get("state"), Some(&Value::str("running")));

    finish(&s, 0);
    let done = state(&s, &id);
    assert_eq!(done.get("state"), Some(&Value::str("succeeded")));
    assert_eq!(done.get("exit_code"), Some(&Value::Int(0)));
    assert!(matches!(done.get("cost_usd"), Some(Value::Float(_))));
    // The exit code is kept in the record, not asked of the instance again.
    assert!(std::fs::read_to_string(&record)
        .unwrap()
        .contains("\"exit_code\": 0"));

    // A recorded exit is final: a later, different report does not rewrite it
    // (a_failed_job_still_hands_over_its_outputs_and_exit_code covers `failed`).
    finish(&s, 3);
    assert_eq!(state(&s, &id).get("state"), Some(&Value::str("succeeded")));
    // The instance is addressable by its Vast ID as well.
    assert_eq!(
        state(&s, "123").get("job_id").and_then(Value::as_str),
        Some(id.as_str())
    );
}

#[test]
fn logs_print_the_log_so_far_and_resume_from_an_offset() {
    let s = sandbox();
    let id = start(&s, &[]);
    std::fs::write(s.home.join("remote-status"), "job\t-\t0\t14\n").unwrap();
    let out = gpu(&s, &["job", "logs", &id]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "step 1\nstep 2\n");

    let out = gpu(&s, &["job", "logs", &id, "--json", "--offset", "7"]);
    let r = result(&out);
    assert_eq!(r.get("log"), Some(&Value::str("step 2\n")));
    assert_eq!(r.get("next_offset"), Some(&Value::Int(14)));

    // --follow ends when the job does and prints what it wrote.
    finish(&s, 0);
    let out = gpu(&s, &["job", "logs", &id, "--follow"]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "step 1\nstep 2\n");
}

#[test]
fn outputs_downloads_then_destroys_and_is_safe_to_repeat() {
    let s = sandbox();
    let id = start(&s, &[]);

    // A running job's outputs are not collected, and nothing is destroyed.
    std::fs::write(s.home.join("remote-status"), "job\t-\t0\t14\n").unwrap();
    let out = gpu(&s, &["job", "outputs", &id]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!(
            "gpu: Job {id} is still running; outputs can be collected once it finishes. \
             Next: gpu job logs {id} --follow\n"
        )
    );
    assert!(!s.home.join("destroyed").exists());
    assert!(!s.home.join("downloading").exists());

    finish(&s, 0);
    let out = gpu(&s, &["job", "outputs", &id, "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = result(&out);
    assert_eq!(r.get("destroyed"), Some(&Value::Bool(true)));
    assert_eq!(r.get("exit_code"), Some(&Value::Int(0)));
    assert!(s.home.join("downloading").exists());
    assert!(s.home.join("destroyed").exists());
    let local = s.root.join("project/gpu-runs").join(&id);
    assert_eq!(
        std::fs::read(local.join("outputs/checkpoint")).unwrap(),
        b"checkpoint"
    );
    assert_eq!(
        std::fs::read_to_string(local.join("log.txt")).unwrap(),
        "step 1\nstep 2\n"
    );
    assert!(local.join("result.json").exists());

    // Later calls answer from the record: the instance is gone.
    let calls = s.calls().len();
    let status = state(&s, &id);
    assert_eq!(status.get("state"), Some(&Value::str("succeeded")));
    assert_eq!(status.get("destroyed"), Some(&Value::Bool(true)));
    assert_eq!(status.get("outputs_collected"), Some(&Value::Bool(true)));
    let again = gpu(&s, &["job", "outputs", &id, "--json"]);
    assert!(again.status.success());
    let logs = gpu(&s, &["job", "logs", &id]);
    assert_eq!(String::from_utf8_lossy(&logs.stdout), "step 1\nstep 2\n");
    assert_eq!(s.calls().len(), calls, "no provider call after collecting");
}

#[test]
fn a_failed_job_still_hands_over_its_outputs_and_exit_code() {
    let s = sandbox();
    let id = start(&s, &[]);
    finish(&s, 3);
    let out = gpu(&s, &["job", "outputs", &id, "--json"]);
    assert!(out.status.success());
    let r = result(&out);
    assert_eq!(r.get("state"), Some(&Value::str("failed")));
    assert_eq!(r.get("exit_code"), Some(&Value::Int(3)));
    assert!(s.home.join("destroyed").exists());
}

#[test]
fn linger_keeps_the_instance_after_outputs_with_a_shorter_expiry() {
    let s = sandbox();
    let id = start(&s, &["--linger", "10m"]);
    finish(&s, 0);
    let arms = |s: &Sandbox| {
        std::fs::read_to_string(s.home.join("arms"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let before = arms(&s);
    let out = gpu(&s, &["job", "outputs", &id, "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = result(&out);
    assert_eq!(r.get("destroyed"), Some(&Value::Bool(false)));
    assert!(r.get("retained_until").is_some());
    assert!(!s.home.join("destroyed").exists());
    assert!(arms(&s) > before, "retention is armed on the instance");
}

#[test]
fn cancel_stops_the_job_and_destroys_the_instance() {
    let s = sandbox();
    let id = start(&s, &[]);
    std::fs::write(s.home.join("remote-status"), "job\t-\t0\t7\n").unwrap();
    let out = gpu(&s, &["job", "cancel", &id, "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(result(&out).get("state"), Some(&Value::str("cancelled")));
    assert!(s.home.join("stopped").exists());
    assert!(s.home.join("destroyed").exists());
    let status = state(&s, &id);
    assert_eq!(status.get("state"), Some(&Value::str("cancelled")));
    assert_eq!(status.get("destroyed"), Some(&Value::Bool(true)));
    // Cancelling again, or asking for outputs, is an answer, not a second destroy.
    assert!(gpu(&s, &["job", "cancel", &id]).status.success());
    assert_eq!(gpu(&s, &["job", "outputs", &id]).status.code(), Some(1));
}

#[test]
fn a_vanished_instance_is_reported_lost_with_its_exit_code_kept() {
    let s = sandbox();
    let id = start(&s, &[]);
    finish(&s, 0);
    assert_eq!(state(&s, &id).get("state"), Some(&Value::str("succeeded")));
    std::fs::write(s.home.join("vanished"), "").unwrap();
    let status = state(&s, &id);
    assert_eq!(status.get("state"), Some(&Value::str("lost")));
    assert_eq!(status.get("exit_code"), Some(&Value::Int(0)));
    assert_eq!(status.get("destroyed"), Some(&Value::Bool(true)));
    let out = gpu(&s, &["job", "outputs", &id]);
    assert_eq!(out.status.code(), Some(18));
}

#[test]
fn a_stopped_instance_is_reported_from_the_list_and_cancel_still_destroys_it() {
    let s = sandbox();
    let id = start(&s, &[]);
    std::fs::write(s.home.join("exited"), "").unwrap();
    let _ = std::fs::remove_file(s.home.join("asked"));
    let status = state(&s, &id);
    assert_eq!(status.get("state"), Some(&Value::str("lost")));
    assert_eq!(status.get("provider_status"), Some(&Value::str("exited")));
    assert_eq!(status.get("destroyed"), Some(&Value::Bool(false)));
    let out = gpu(&s, &["job", "ls", "--json"]);
    let jobs = result(&out).get("jobs").unwrap().as_list().unwrap().clone();
    assert_eq!(
        jobs[0].as_dict().unwrap().get("provider_status"),
        Some(&Value::str("exited"))
    );
    assert!(
        !s.home.join("asked").exists(),
        "no SSH to a stopped instance"
    );
    let text = gpu(&s, &["job", "status", &id]);
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains(&format!("gpu job cancel {id}")), "{text}");
    assert!(!text.contains("gpu job outputs"), "{text}");
    let out = gpu(&s, &["job", "logs", &id]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!(
            "gpu: Vast instance 123 is exited, not running, so the log of job {id} cannot be read. \
             Next: gpu job status {id}\n"
        )
    );
    let out = gpu(&s, &["job", "outputs", &id]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).ends_with(&format!(
            "gpu: Vast instance 123 is exited, not running, so the outputs of job {id} cannot be downloaded now. \
             Next: gpu job cancel {id}\n"
        )),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The stopped instance still bills: cancel destroys it.
    assert!(!s.home.join("destroyed").exists());
    let out = gpu(&s, &["job", "cancel", &id, "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(s.home.join("destroyed").exists());
    assert_eq!(result(&out).get("destroyed"), Some(&Value::Bool(true)));
}

#[test]
fn a_restarting_instance_keeps_its_state_and_is_not_marked_for_cancel() {
    let s = sandbox();
    let id = start(&s, &[]);
    std::fs::write(s.home.join("remote-status"), "job\t-\t0\t7\n").unwrap();
    assert_eq!(state(&s, &id).get("state"), Some(&Value::str("running")));
    std::fs::write(s.home.join("loading"), "").unwrap();
    let status = state(&s, &id);
    assert_eq!(status.get("state"), Some(&Value::str("running")));
    assert_eq!(status.get("provider_status"), Some(&Value::str("loading")));
    let out = gpu(&s, &["job", "status", &id]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("gpu job cancel"), "{text}");
    assert!(!s.home.join("destroyed").exists());
}

#[test]
fn an_unreachable_instance_answers_quickly_and_its_log_is_an_error() {
    let s = sandbox();
    let id = start(&s, &[]);
    std::fs::write(s.home.join("remote-status"), "job\t-\t0\t7\n").unwrap();
    assert_eq!(state(&s, &id).get("state"), Some(&Value::str("running")));
    std::fs::write(s.home.join("unreachable"), "").unwrap();
    let begun = std::time::Instant::now();
    let status = state(&s, &id);
    assert!(
        begun.elapsed() < std::time::Duration::from_secs(20),
        "status waited {:?}",
        begun.elapsed()
    );
    assert_eq!(status.get("stale"), Some(&Value::Bool(true)));
    assert_eq!(status.get("state"), Some(&Value::str("running")));
    // The empty placeholder log beside the outputs is not the job's log.
    // Exit 14 (readiness timeout) marks the failure as worth retrying.
    let out = gpu(&s, &["job", "logs", &id]);
    assert_eq!(out.status.code(), Some(14));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Could not reach the instance"));
    assert!(!s.home.join("destroyed").exists());
}

#[test]
fn a_finished_job_on_a_slow_host_gives_a_retryable_log_error_then_its_collected_log() {
    let s = sandbox();
    let id = start(&s, &[]);
    finish(&s, 0);
    assert_eq!(state(&s, &id).get("state"), Some(&Value::str("succeeded")));
    // The host stops answering SSH within the quick timeout.
    std::fs::write(s.home.join("unreachable"), "").unwrap();
    let out = gpu(&s, &["job", "logs", &id, "--json"]);
    assert_eq!(out.status.code(), Some(14));
    let envelope = json(&out);
    let error = envelope.get("error").unwrap().as_dict().unwrap();
    assert_eq!(error.get("code"), Some(&Value::str("wait_timeout")));
    // Once the outputs are collected, the log is read from them with no SSH.
    std::fs::remove_file(s.home.join("unreachable")).unwrap();
    assert!(gpu(&s, &["job", "outputs", &id, "--json"]).status.success());
    std::fs::write(s.home.join("unreachable"), "").unwrap();
    let out = gpu(&s, &["job", "logs", &id, "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        result(&out).get("log"),
        Some(&Value::str("step 1\nstep 2\n"))
    );
}

#[test]
fn outputs_of_a_job_whose_supervisor_is_gone_are_collected_anyway() {
    let s = sandbox();
    let id = start(&s, &[]);
    std::fs::write(s.home.join("remote-status"), "lost\n").unwrap();
    let status = gpu(&s, &["job", "status", &id]);
    assert!(String::from_utf8_lossy(&status.stdout).contains("will not finish"));
    let out = gpu(&s, &["job", "outputs", &id, "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("will not finish"));
    let r = result(&out);
    assert_eq!(r.get("state"), Some(&Value::str("lost")));
    assert_eq!(r.get("outputs_collected"), Some(&Value::Bool(true)));
    assert_eq!(r.get("destroyed"), Some(&Value::Bool(true)));
    assert!(s.home.join("destroyed").exists());
    let local = s.root.join("project/gpu-runs").join(&id);
    assert_eq!(
        std::fs::read(local.join("outputs/checkpoint")).unwrap(),
        b"checkpoint"
    );
}

#[test]
fn a_start_that_fails_after_create_reports_the_seconds_it_billed() {
    let s = sandbox();
    std::fs::write(s.home.join("fail-start"), "").unwrap();
    let out = gpu(
        &s,
        &[
            "job", "start", "--gpu", "RTX 4090", "--expire", "30m", "--yes", "--json", "--",
            "python", "train.py",
        ],
    );
    assert!(!out.status.success());
    let r = result(&out);
    assert_eq!(r.get("created"), Some(&Value::Bool(true)));
    assert_eq!(r.get("destroyed"), Some(&Value::Bool(true)));
    // From create to destroy: seconds here, never the whole lifetime.
    match r.get("billed_seconds") {
        Some(Value::Int(seconds)) => assert!((0..60).contains(seconds), "{seconds}"),
        other => panic!("billed_seconds: {other:?}"),
    }
    assert!(s.home.join("destroyed").exists());
}

#[test]
fn ls_lists_jobs_and_filters_by_owner() {
    let s = sandbox();
    let first = start(&s, &["--owner", "alice"]);
    let out = gpu(&s, &["job", "ls", "--json"]);
    let r = result(&out);
    let jobs = r.get("jobs").unwrap().as_list().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        jobs[0].as_dict().unwrap().get("job_id"),
        Some(&Value::str(&first))
    );
    let none = gpu(&s, &["job", "ls", "--owner", "bob", "--json"]);
    assert!(result(&none)
        .get("jobs")
        .unwrap()
        .as_list()
        .unwrap()
        .is_empty());
    let alice = gpu(&s, &["job", "ls", "--owner", "alice"]);
    let text = String::from_utf8_lossy(&alice.stdout);
    assert!(text.contains(&first) && text.contains("booting"), "{text}");
}

#[test]
fn start_keeps_every_run_rail() {
    let s = sandbox();
    // Required expiry, owner syntax and secret refusal come from the shared code.
    let out = gpu(
        &s,
        &["job", "start", "--gpu", "RTX 4090", "--yes", "--", "true"],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("gpu job start requires --expire"));
    let out = gpu(
        &s,
        &[
            "job",
            "start",
            "--gpu",
            "RTX 4090",
            "--expire",
            "30m",
            "--yes",
            "--owner",
            "Bad Owner",
            "--",
            "true",
        ],
    );
    assert_eq!(out.status.code(), Some(2));
    std::fs::write(s.root.join("project/.env"), "TOKEN=x").unwrap();
    let out = gpu(
        &s,
        &[
            "job",
            "start",
            "--gpu",
            "RTX 4090",
            "--expire",
            "30m",
            "--yes",
            "--include",
            ".env",
            "--",
            "true",
        ],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("secret-looking"));
    let out = gpu(
        &s,
        &[
            "job",
            "start",
            "--gpu",
            "RTX 4090",
            "--expire",
            "30m",
            "--yes",
            "--max-upload",
            "1",
            "--",
            "true",
        ],
    );
    assert!(!out.status.success());
    assert!(!s.home.join("created").exists());
    // Modal keeps its blocking path; the job commands are Vast only.
    let out = gpu(
        &s,
        &[
            "job",
            "start",
            "--provider",
            "modal",
            "--gpu",
            "T4",
            "--expire",
            "30m",
            "--yes",
            "--",
            "true",
        ],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Vast only"));
    std::fs::remove_file(s.root.join("project/.env")).unwrap();
    // A dry run plans without renting or saving a record.
    let out = gpu(
        &s,
        &[
            "job",
            "start",
            "--gpu",
            "RTX 4090",
            "--expire",
            "30m",
            "--dry-run",
            "--json",
            "--",
            "true",
        ],
    );
    assert!(
        out.status.success(),
        "{} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!s.home.join("created").exists());
    assert!(!s.root.join("state/gpu/jobs").exists());
}

#[test]
fn unknown_and_damaged_job_ids_are_clear_errors() {
    let s = sandbox();
    let out = gpu(&s, &["job", "status", "nope", "--json"]);
    assert_eq!(out.status.code(), Some(16));
    let out = gpu(&s, &["job", "status", "../../etc/passwd"]);
    assert_eq!(out.status.code(), Some(16));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "gpu: Job ../../etc/passwd not found on this machine. Next: gpu job ls\n"
    );
    std::fs::create_dir_all(s.root.join("state/gpu/jobs")).unwrap();
    std::fs::write(s.root.join("state/gpu/jobs/broken.json"), "{").unwrap();
    let out = gpu(&s, &["job", "status", "broken"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("damaged"));
    let out = gpu(&s, &["job", "ls", "--json"]);
    assert!(out.status.success());
    assert_eq!(
        result(&out)
            .get("damaged_records")
            .unwrap()
            .as_list()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn start_and_run_search_with_the_gpu_ram_minimum_and_report_the_offer_memory() {
    let s = sandbox();
    // Vast filters on `gpu_ram` itself; this stub records each search and
    // answers with the 8 GB card only when no minimum excludes it.
    s.stub(
        "vast-api",
        r#"#!/bin/sh
case "$1 $2" in
 'POST /api/v0/bundles/') body=$(cat); printf '%s\n' "$body" >>"$HOME/queries"
   case "$body" in
    *'"gpu_ram": {"gte": 15000.0}'*) printf '[{"id":16,"gpu_name":"RTX 5060 Ti","gpu_ram":16311,"dph_total":0.09,"num_gpus":1,"reliability":0.99}]\n';;
    *) printf '[{"id":8,"gpu_name":"RTX 5060 Ti","gpu_ram":8151,"dph_total":0.05,"num_gpus":1,"reliability":0.99}]\n';;
   esac;;
 *) exit 97;;
esac
"#,
    );
    for command in [&["job", "start"][..], &["run"]] {
        let mut args = command.to_vec();
        args.extend_from_slice(&[
            "--gpu",
            "RTX 5060 Ti",
            "--min-gpu-ram",
            "15",
            "--expire",
            "30m",
            "--dry-run",
            "--json",
            "--",
            "true",
        ]);
        let out = gpu(&s, &args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let result = result(&out);
        assert_eq!(result.get("gpu_ram_gb"), Some(&Value::Float(16.311)));
        let request = result.get("request").unwrap();
        assert_eq!(request.get("path"), Some(&Value::str("/api/v0/asks/16/")));
    }
    let queries = std::fs::read_to_string(s.home.join("queries")).unwrap();
    assert_eq!(queries.lines().count(), 2, "{queries}");
    assert!(queries
        .lines()
        .all(|q| q.contains(r#""gpu_name": {"eq": "RTX 5060 Ti"}, "gpu_ram": {"gte": 15000.0}"#)));
}

#[test]
fn start_and_run_search_with_the_power_bounds_and_launch_only_inside_them() {
    let s = sandbox();
    // This stub records each search and ignores the bounds, as if Vast did
    // not filter: the cheaper 250 W card must still be passed over.
    s.stub(
        "vast-api",
        r#"#!/bin/sh
case "$1 $2" in
 'POST /api/v0/bundles/') cat >>"$HOME/queries"; echo >>"$HOME/queries"
   printf '[{"id":25,"gpu_name":"RTX 3090","gpu_ram":24576,"gpu_max_power":250.0,"dph_total":0.05,"num_gpus":1,"reliability":0.99},{"id":35,"gpu_name":"RTX 3090","gpu_ram":24576,"gpu_max_power":350.0,"dph_total":0.09,"num_gpus":1,"reliability":0.99}]\n';;
 *) exit 97;;
esac
"#,
    );
    for command in [&["job", "start"][..], &["run"]] {
        let mut args = command.to_vec();
        args.extend_from_slice(&[
            "--gpu",
            "RTX 3090",
            "--min-gpu-power",
            "300",
            "--max-gpu-power",
            "400",
            "--expire",
            "30m",
            "--dry-run",
            "--json",
            "--",
            "true",
        ]);
        let out = gpu(&s, &args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let request = result(&out).get("request").unwrap().clone();
        assert_eq!(request.get("path"), Some(&Value::str("/api/v0/asks/35/")));
    }
    let queries = std::fs::read_to_string(s.home.join("queries")).unwrap();
    assert_eq!(queries.lines().count(), 2, "{queries}");
    assert!(queries.lines().all(|q| q.contains(
        r#""gpu_name": {"eq": "RTX 3090"}, "gpu_max_power": {"gte": "300", "lte": "400"}"#
    )));
}

#[test]
fn an_offer_listed_by_gpu_offers_is_accepted_by_run_and_job_start_with_the_same_flags() {
    let s = sandbox();
    // Vast filters on `gpu_ram` itself; this stub records each search.
    s.stub(
        "vast-api",
        r#"#!/bin/sh
case "$1 $2" in
 'POST /api/v0/bundles/') body=$(cat); printf '%s\n' "$body" >>"$HOME/queries"
   case "$body" in
    *'"gpu_ram": {"gte": 15000.0}'*) printf '[{"id":17,"gpu_name":"RTX 5060 Ti","gpu_ram":16311,"dph_total":0.11,"num_gpus":1,"reliability":0.99},{"id":16,"gpu_name":"RTX 5060 Ti","gpu_ram":16311,"dph_total":0.09,"num_gpus":1,"reliability":0.99}]\n';;
    *) printf '[{"id":8,"gpu_name":"RTX 5060 Ti","gpu_ram":8151,"dph_total":0.05,"num_gpus":1,"reliability":0.99}]\n';;
   esac;;
 *) exit 97;;
esac
"#,
    );
    let filters = ["--gpu", "RTX 5060 Ti", "--min-gpu-ram", "15"];
    let mut args = vec!["offers", "--provider", "vast", "--json"];
    args.extend(filters);
    let out = gpu(&s, &args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let offers = result(&out)
        .get("offers")
        .unwrap()
        .as_list()
        .unwrap()
        .clone();
    let ids: Vec<&Value> = offers
        .iter()
        .map(|o| o.as_dict().unwrap().get("id").unwrap())
        .collect();
    assert_eq!(ids, [&Value::Int(16), &Value::Int(17)]);
    // The second-cheapest offer, which --yes would not pick.
    for command in [&["job", "start"][..], &["run"]] {
        let mut args = command.to_vec();
        args.extend(filters);
        args.extend([
            "--offer",
            "17",
            "--expire",
            "30m",
            "--dry-run",
            "--json",
            "--",
            "true",
        ]);
        let out = gpu(&s, &args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let result = result(&out);
        assert_eq!(result.get("price_per_hour"), Some(&Value::Float(0.11)));
        let request = result.get("request").unwrap();
        assert_eq!(request.get("path"), Some(&Value::str("/api/v0/asks/17/")));
    }
    let queries = std::fs::read_to_string(s.home.join("queries")).unwrap();
    let queries: Vec<&str> = queries.lines().collect();
    assert_eq!(queries.len(), 3, "{queries:?}");
    assert!(queries.iter().all(|q| *q == queries[0]), "{queries:?}");
    assert!(!s.home.join("created").exists());
}

#[test]
fn a_vm_job_rents_a_vm_and_keeps_the_whole_job_flow() {
    let s = sandbox();
    let id = start(&s, &["--mode", "vm"]);
    let calls = std::fs::read_to_string(s.home.join("vast-calls")).unwrap();
    let search = calls
        .lines()
        .find(|line| line.starts_with("POST /api/v0/bundles/ "))
        .unwrap();
    assert!(
        search.contains(r#""vms_enabled": {"eq": true}"#),
        "{search}"
    );
    let create = calls
        .lines()
        .find(|line| line.starts_with("PUT /api/v0/asks/100/ "))
        .unwrap();
    assert!(
        create.contains(r#""image": "docker.io/vastai/kvm:cuda-12.8.1-auto""#),
        "{create}"
    );
    assert!(create.contains(r#""disk": 130.0"#), "{create}");
    // The record keeps the mode for every later command.
    let record = s.root.join(format!("state/gpu/jobs/{id}.json"));
    let saved = pyjson::loads(&std::fs::read_to_string(&record).unwrap()).unwrap();
    assert_eq!(
        saved.as_dict().unwrap().get("mode"),
        Some(&Value::str("vm"))
    );
    assert_eq!(state(&s, &id).get("mode"), Some(&Value::str("vm")));

    std::fs::write(s.home.join("remote-status"), "job\t-\t0\t14\n").unwrap();
    let logs = gpu(&s, &["job", "logs", &id]);
    assert_eq!(String::from_utf8_lossy(&logs.stdout), "step 1\nstep 2\n");
    finish(&s, 0);
    let out = gpu(&s, &["job", "outputs", &id, "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = result(&out);
    assert_eq!(r.get("destroyed"), Some(&Value::Bool(true)));
    let local = s.root.join("project/gpu-runs").join(&id);
    assert_eq!(
        std::fs::read(local.join("outputs/checkpoint")).unwrap(),
        b"checkpoint"
    );
    let listed = gpu(&s, &["job", "ls", "--json"]);
    let jobs = result(&listed);
    let jobs = jobs.get("jobs").unwrap().as_list().unwrap();
    assert_eq!(
        jobs[0].as_dict().unwrap().get("mode"),
        Some(&Value::str("vm"))
    );
}

#[test]
fn a_vm_job_that_never_boots_is_destroyed_and_reports_what_it_billed() {
    let s = sandbox();
    std::fs::write(s.home.join("loading"), "").unwrap();
    let out = gpu(
        &s,
        &[
            "job",
            "start",
            "--gpu",
            "RTX 4090",
            "--mode",
            "vm",
            "--expire",
            "30m",
            "--timeout",
            "1",
            "--yes",
            "--json",
            "--",
            "true",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(14),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = result(&out);
    assert_eq!(r.get("created"), Some(&Value::Bool(true)));
    assert_eq!(r.get("destroyed"), Some(&Value::Bool(true)));
    assert_eq!(r.get("mode"), Some(&Value::str("vm")));
    assert!(matches!(r.get("billed_seconds"), Some(Value::Int(_))));
    assert!(s.home.join("destroyed").exists());
    assert!(!s.home.join("started").exists());
    // Nothing is left to resume: no job record was saved.
    let jobs = s.root.join("state/gpu/jobs");
    assert!(std::fs::read_dir(&jobs).map_or(true, |mut d| d.next().is_none()));
}

#[test]
fn run_and_job_start_dry_runs_show_the_vm_request() {
    let s = sandbox();
    for command in [&["job", "start"][..], &["run"]] {
        let mut args = command.to_vec();
        args.extend_from_slice(&[
            "--gpu",
            "RTX 4090",
            "--mode",
            "vm",
            "--expire",
            "30m",
            "--dry-run",
            "--json",
            "--",
            "true",
        ]);
        let out = gpu(&s, &args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let r = result(&out);
        assert_eq!(r.get("mode"), Some(&Value::str("vm")));
        let body = r.get("request").unwrap().get("body").unwrap();
        assert_eq!(
            body.get("image"),
            Some(&Value::str("docker.io/vastai/kvm:cuda-12.8.1-auto"))
        );
        assert_eq!(body.get("disk"), Some(&Value::Float(130.0)));
        assert_eq!(body.get("env"), Some(&Value::Dict(Dict::new())));
    }
    assert!(!s.home.join("created").exists());
}

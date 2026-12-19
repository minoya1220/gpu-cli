//! The boot path: a job whose code comes from a repository and ref starts
//! from the instance's boot script, with no SSH upload or start request.
use super::fake_vast::{flags, offer, result, Fake, Host};
use crate::pyjson::Value;
use std::io::Read;

const REPO: [&str; 4] = ["--source-repo", "acme/widgets", "--ref", "main"];

fn with(extra: &[&str]) -> crate::cli::RunFlags {
    let mut all = vec!["--expire", "1h"];
    all.extend_from_slice(&REPO);
    all.extend_from_slice(extra);
    flags(&all)
}

/// The files of a kit, by name.
fn unpack(kit: &[u8]) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(kit));
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        files.insert(name, bytes);
    }
    files
}

fn kit_files(fake: &Fake) -> Vec<String> {
    std::fs::read_dir(&fake.kits)
        .map(|dir| {
            dir.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_repo_job_starts_from_the_boot_script_without_an_upload_or_start_request() {
    for detached in [true, false] {
        let fake = Fake::with_repo(&[offer(1, 11, 0.3, Host::Good)]);
        let ctx = fake.repo_ctx("{}", true);
        let (outcome, envelope) = fake.run(&ctx, &with(&[]), detached);
        outcome.unwrap();
        let result = result(&envelope);
        assert_eq!(result.get("launch_path"), Some(&Value::str("boot")));
        assert_eq!(result.get("launch_path_reason"), Some(&Value::Null));
        let run_id = result.get("run_id").and_then(Value::as_str).unwrap();
        let suffix = run_id.rsplit_once("-b").unwrap().1;
        assert!(suffix.len() == 8 && suffix.bytes().all(|b| b.is_ascii_hexdigit()));
        let state = fake.state();
        assert!(state.uploads.is_empty(), "no SSH upload");
        assert_eq!(state.started, [1001], "started once, by the boot script");
        // The kit holds the requested commit, its code and the start payload
        // with this run's ID; the onstart script pins both.
        let kit = unpack(&state.kits[&1001]);
        assert_eq!(kit["commit"], fake.commit.as_bytes());
        let start = String::from_utf8_lossy(&kit["start.sh"]);
        assert!(start.contains("GPU_RUN_SOURCE="));
        assert!(start.contains(&format!("gpu-run-{run_id}")));
        assert_eq!(start.contains("DETACHED=1"), detached);
        let code = unpack(&kit["code.tgz"]);
        assert_eq!(code["train.py"], b"print('v2')");
        let onstart = crate::testing::unpack_onstart(&state.onstart[&1001]);
        assert!(onstart.contains(&format!("exec bash \"$K/boot.sh\" {}", fake.commit)));
        assert!(onstart.find("guard.sh").unwrap() < onstart.find("setsid bash -c ").unwrap());
        assert!(onstart.contains("https://kits.example.com/job-kit/$s"));
        // The kit was served once and the record of it is gone.
        assert_eq!(kit_files(&fake), Vec::<String>::new());
        assert_eq!(state.live().is_empty(), !detached);
        let timings = result.get("timings").and_then(Value::as_dict).unwrap();
        assert_eq!(timings.get("upload_done"), Some(&Value::Null));
        assert!(matches!(
            timings.get("expiry_armed"),
            Some(Value::Float(_) | Value::Int(_))
        ));
    }
}

#[test]
fn a_local_folder_or_forwarded_env_keeps_the_ssh_upload() {
    for (extra, reason) in [
        (&[][..], "the code is a local folder"),
        (
            &["--env", "HOME"][..],
            "--env values are never put in a kit",
        ),
    ] {
        let fake = Fake::with_repo(&[offer(1, 11, 0.3, Host::Good)]);
        let ctx = fake.repo_ctx("{}", true);
        let mut all = vec!["--expire", "1h"];
        if !extra.is_empty() {
            all.extend_from_slice(&REPO);
        }
        all.extend_from_slice(extra);
        let (outcome, envelope) = fake.run(&ctx, &flags(&all), false);
        outcome.unwrap();
        let result = result(&envelope);
        assert_eq!(result.get("launch_path"), Some(&Value::str("ssh")));
        assert_eq!(result.get("launch_path_reason"), Some(&Value::str(reason)));
        let state = fake.state();
        assert_eq!(state.uploads, [1001], "{reason}");
        assert!(state.boot_checks.is_empty(), "{reason}");
        assert!(!crate::testing::unpack_onstart(&state.onstart[&1001]).contains("setsid bash -c "));
        assert_eq!(kit_files(&fake), Vec::<String>::new(), "no kit published");
    }
}

#[test]
fn without_a_kit_server_a_repo_job_takes_the_ssh_path() {
    let fake = Fake::with_repo(&[offer(1, 11, 0.3, Host::Good)]);
    let ctx = fake.repo_ctx("{}", false);
    let (outcome, envelope) = fake.run(&ctx, &with(&[]), true);
    outcome.unwrap();
    let result = result(&envelope);
    assert_eq!(result.get("launch_path"), Some(&Value::str("ssh")));
    assert_eq!(fake.state().uploads, [1001]);
}

#[test]
fn a_boot_script_that_gives_up_is_a_failed_job_and_the_instance_is_destroyed() {
    let fake = Fake::with_repo(&[offer(1, 11, 0.3, Host::BootFails)]);
    let ctx = fake.repo_ctx("{}", true);
    let (outcome, envelope) = fake.run(&ctx, &with(&[]), false);
    let error = outcome.unwrap_err();
    // A job failure, as a failing setup command on the SSH path: never retried.
    let result = result(&envelope);
    assert_eq!(
        result.get("exit_code"),
        Some(&Value::Int(1)),
        "{}",
        error.text()
    );
    let state = fake.state();
    assert_eq!(state.created.len(), 1);
    assert!(state.live().is_empty(), "destroyed");
    assert!(state.started.is_empty());
}

#[test]
fn a_host_that_never_fetches_its_kit_is_retried_with_a_new_kit() {
    let fake = Fake::with_repo(&[
        offer(1, 11, 0.3, Host::BootStalls),
        offer(2, 12, 0.3, Host::Good),
    ]);
    let ctx = fake.repo_ctx("{}", true);
    let (outcome, envelope) = fake.run(&ctx, &with(&[]), true);
    outcome.unwrap();
    let state = fake.state();
    assert_eq!(
        state.created.keys().copied().collect::<Vec<_>>(),
        [1001, 1002]
    );
    assert_eq!(state.destroyed, [1001]);
    assert!(
        state.boot_checks[&1001] > 1,
        "checked until the kit expired"
    );
    assert_eq!(state.started, [1002]);
    assert!(state.uploads.is_empty());
    let token = |id| super::fake_vast::kit_token(&state.onstart[&id]).unwrap();
    assert_ne!(token(1001), token(1002), "each attempt has its own kit");
    // The stalled attempt's kit was removed when its attempt ended.
    assert_eq!(kit_files(&fake), Vec::<String>::new());
    let attempts = result(&envelope)
        .get("attempts")
        .and_then(Value::as_list)
        .unwrap();
    assert_eq!(attempts.len(), 2);
}

#[test]
fn a_dry_run_reports_the_launch_path_and_publishes_nothing() {
    let fake = Fake::with_repo(&[offer(1, 11, 0.3, Host::Good)]);
    let ctx = fake.repo_ctx("{}", true);
    let (outcome, envelope) = fake.run(&ctx, &with(&["--dry-run"]), true);
    outcome.unwrap();
    assert_eq!(
        result(&envelope).get("launch_path"),
        Some(&Value::str("boot"))
    );
    assert!(fake.state().created.is_empty());
    assert_eq!(kit_files(&fake), Vec::<String>::new());
}

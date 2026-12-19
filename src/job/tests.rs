use super::*;
use crate::testing::TestEnv;
use crate::vast::Mode;
use record::{CANCELLED, DESTROYING};

mod invariants;

fn record() -> Record {
    Record {
        job_id: "20260101T000000Z-123".into(),
        provider: "vast".into(),
        instance: "123".into(),
        owner: Some("alice".into()),
        gpu: Some("RTX 4090".into()),
        command: vec!["python".into(), "train.py".into(), "a b".into()],
        source: None,
        rate: 0.36,
        created_at: 1_000,
        expires_at: 8_200,
        linger: 0,
        outputs: "outputs".into(),
        local: PathBuf::from("/tmp/project/gpu-runs/x"),
        root: "/root/.local/state/gpu-run/x".into(),
        jobdir: "/workspace/gpu-run-x".into(),
        mode: Mode::Container,
        job: Job::Booting,
        instance_state: Instance::Up,
        collection: Outputs::Pending,
        timings: Default::default(),
    }
}

fn exited(code: i32, timed_out: bool) -> Job {
    Job::Exited(Exit { code, timed_out })
}

fn live(phase: &str, exit: Option<i32>, timed: bool) -> Seen {
    Seen::Live(
        Box::new(VastBackend::resumed("fake", Mode::Container)),
        Status {
            phase: phase.into(),
            exit,
            timed,
            size: 0,
            times: Default::default(),
        },
    )
}

#[test]
fn a_record_round_trips_through_its_file() {
    let env = TestEnv::new();
    let ctx = env.ctx().build();
    let mut r = record();
    r.job = exited(3, true);
    r.instance_state = Instance::Gone { at: 2_000 };
    save(&ctx, &mut r.clone()).unwrap();
    let path = record_path(&ctx.env, &r.job_id);
    assert_eq!(read(&path).unwrap(), r);
    assert_eq!(load(&ctx, &r.job_id).unwrap(), r);
    // A fresh process finds it by its instance ID too.
    assert_eq!(load(&ctx, "123").unwrap(), r);
    assert_eq!(records(&ctx).unwrap().0, vec![r]);
}

#[test]
fn ids_that_could_leave_the_state_directory_never_resolve() {
    let env = TestEnv::new();
    let ctx = env.ctx().build();
    for id in ["", "..", "../x", "a/b", "a.json", &"x".repeat(65)] {
        assert_eq!(load(&ctx, id).unwrap_err().exit_code(), 16, "{id:?}");
    }
}

#[test]
fn damaged_records_are_reported_not_trusted() {
    let env = TestEnv::new();
    let ctx = env.ctx().build();
    let dir = jobs_dir(&ctx.env);
    fs::create_dir_all(&dir).unwrap();
    for (name, text) in [
        ("empty.json", ""),
        ("array.json", "[]"),
        ("partial.json", r#"{"job_id":"x"}"#),
    ] {
        fs::write(dir.join(name), text).unwrap();
        assert!(read(&dir.join(name)).is_err(), "{name}");
    }
    let (found, damaged) = records(&ctx).unwrap();
    assert!(found.is_empty());
    assert_eq!(damaged.len(), 3);
}

#[test]
fn remote_status_maps_to_job_states() {
    let mut r = record();
    let now = 2_000;
    assert!(!apply(&mut r, &live("setup", None, false), now));
    assert_eq!(r.state(), BOOTING);
    assert!(apply(&mut r, &live("job", None, false), now));
    assert_eq!(r.state(), RUNNING);
    // A supervisor never steps back, and the record never does either.
    assert!(!apply(&mut r, &live("setup", None, false), now));
    assert_eq!(r.state(), RUNNING);
    assert!(apply(&mut r, &live("job", Some(0), false), now));
    assert_eq!((r.state(), r.job), (SUCCEEDED, exited(0, false)));
    assert!(!apply(&mut r, &live("job", None, false), now));
    assert_eq!(r.state(), SUCCEEDED);
    let mut r = record();
    apply(&mut r, &live("job", Some(2), false), now);
    assert_eq!((r.state(), r.job), (FAILED, exited(2, false)));
    let mut r = record();
    apply(&mut r, &live("job", Some(17), true), now);
    assert_eq!((r.state(), r.job), (FAILED, exited(17, true)));
}

#[test]
fn a_lost_supervisor_is_lost_unless_the_job_already_finished() {
    let mut r = record();
    apply(&mut r, &live("lost", None, false), 2_000);
    assert_eq!(r.state(), LOST);
    let mut r = record();
    apply(&mut r, &live("job", Some(0), false), 2_000);
    apply(&mut r, &live("lost", None, false), 2_100);
    assert_eq!(r.state(), SUCCEEDED);
}

#[test]
fn a_gone_instance_is_expired_at_its_deadline_and_lost_before_it() {
    let mut r = record();
    apply(&mut r, &live("job", Some(0), false), 2_000);
    assert!(apply(&mut r, &Seen::Gone, 8_200));
    assert_eq!(r.state(), EXPIRED);
    assert_eq!(
        r.job,
        exited(0, false),
        "the exit code outlives the instance"
    );
    assert!(r.done());
    assert_eq!(r.ended_at(), Some(8_200));
    assert_eq!(r.elapsed(99_999), 7_200, "billing stopped at expiry");

    let mut r = record();
    apply(&mut r, &Seen::Gone, 3_000);
    assert_eq!(r.state(), LOST);
    assert_eq!(r.ended_at(), Some(3_000));

    // Collected outputs are not turned into a loss when the instance goes.
    let mut r = record();
    apply(&mut r, &live("job", Some(0), false), 2_000);
    r.collection = Outputs::Collected;
    apply(&mut r, &Seen::Gone, 8_200);
    assert_eq!(r.state(), SUCCEEDED);
}

#[test]
fn a_cancelled_job_stays_cancelled_whatever_the_instance_says() {
    let mut r = record();
    r.job = Job::Cancelled(None);
    apply(&mut r, &live("job", Some(143), false), 2_000);
    assert_eq!(r.state(), CANCELLED);
    assert_eq!(
        r.job,
        Job::Cancelled(Some(Exit {
            code: 143,
            timed_out: false
        }))
    );
    apply(&mut r, &Seen::Gone, 3_000);
    assert_eq!(r.state(), CANCELLED);
}

#[test]
fn an_unreachable_instance_keeps_the_last_known_state() {
    let mut r = record();
    apply(&mut r, &live("job", None, false), 2_000);
    let seen = Seen::Unreachable(Error::msg("ssh timed out"));
    assert!(!apply(&mut r, &seen, 3_000));
    assert_eq!(r.state(), RUNNING);
    assert!(!r.done());
}

#[test]
fn elapsed_and_cost_run_until_the_instance_is_destroyed() {
    let mut r = record();
    assert_eq!(r.elapsed(4_600), 3_600);
    assert!((r.cost(4_600) - 0.36).abs() < 1e-9);
    r.instance_state = Instance::Gone { at: 2_800 };
    assert_eq!(r.elapsed(99_999), 1_800);
    assert!((r.cost(99_999) - 0.18).abs() < 1e-9);
    assert_eq!(duration_text(3_723), "1h02m03s");
    assert_eq!(duration_text(75), "1m15s");
}

#[test]
fn a_stale_copy_never_undoes_what_another_command_saved() {
    let env = TestEnv::new();
    let ctx = env.ctx().build();
    let mut stale = record();
    stale.job = Job::Running;
    save(&ctx, &mut stale.clone()).unwrap();
    // `gpu job outputs` collects and destroys while `status` holds `stale`.
    let mut collector = stale.clone();
    apply(&mut collector, &live("job", Some(0), false), 2_000);
    collector.collection = Outputs::Collected;
    collector.instance_state = Instance::Gone { at: 2_100 };
    save(&ctx, &mut collector.clone()).unwrap();
    // `status` then sees the instance gone and saves its older copy.
    assert!(apply(&mut stale, &Seen::Gone, 2_200));
    assert_eq!(stale.state(), LOST);
    save(&ctx, &mut stale).unwrap();
    assert_eq!(stale, collector, "the caller sees the merged record");
    assert_eq!(
        read(&record_path(&ctx.env, &stale.job_id)).unwrap(),
        collector
    );

    let mut cancelled = record();
    cancelled.job_id = "20260101T000000Z-456".into();
    cancelled.job = Job::Cancelled(None);
    save(&ctx, &mut cancelled.clone()).unwrap();
    let mut older = record();
    older.job_id = cancelled.job_id.clone();
    apply(&mut older, &live("job", None, false), 2_000);
    save(&ctx, &mut older).unwrap();
    assert_eq!(older.state(), CANCELLED);
}

#[test]
fn a_stopped_instance_is_lost_but_not_destroyed() {
    for provider in ["stopped", "exited"] {
        let mut r = record();
        assert!(apply(&mut r, &Seen::Down(provider.into()), 2_000));
        assert_eq!(r.state(), LOST);
        assert!(!r.done());
        assert_eq!(r.ended_at(), None, "it still bills");
    }
    let mut r = record();
    assert!(!apply(&mut r, &Seen::Down("loading".into()), 2_000));
    assert_eq!(r.state(), BOOTING);
}

#[test]
fn source_repo_and_commit_are_saved_and_reported_only_when_set() {
    let plain = record();
    assert!(plain.entry(0).get("source_commit").is_none());
    assert!(Record::from_value(&plain.to_value())
        .unwrap()
        .source
        .is_none());
    let mut sourced = record();
    sourced.source = Some(crate::source::SourceInfo {
        repo: "https://github.com/acme/widgets".into(),
        git_ref: "main".into(),
        commit: "a".repeat(40),
    });
    let back = Record::from_value(&sourced.to_value()).unwrap();
    assert_eq!(back, sourced);
    let entry = sourced.entry(0);
    assert_eq!(
        entry.get("source_commit"),
        Some(&Value::str("a".repeat(40)))
    );
    assert_eq!(entry.get("source_ref"), Some(&Value::str("main")));
    assert_eq!(
        entry.get("source_repo"),
        Some(&Value::str("https://github.com/acme/widgets"))
    );
}

/// A record in the version 1 shape: a state string and flags.
fn version_1(fields: &str) -> Option<Record> {
    let linger = if fields.contains("linger_seconds") {
        ""
    } else {
        r#""linger_seconds": 0, "#
    };
    let text = format!(
        r#"{{"job_id": "20260101T000000Z-123", "provider": "vast", "instance": "123",
        "owner": null, "gpu": null, "command": ["true"], "price_per_hour": 0.36,
        "created_at": 1000, "expires_at": 8200, {linger}"outputs": "outputs",
        "local_dir": "/tmp/x", "remote_root": "/r", "remote_jobdir": "/j", {fields}}}"#
    );
    Record::from_value(&pyjson::loads(&text).unwrap())
}

#[test]
fn version_1_records_keep_working_and_owed_destroys_are_kept() {
    let read = |fields: &str| {
        let r = version_1(fields).expect(fields);
        (r.job, r.instance_state, r.collection, r.state())
    };
    let flags = |state: &str, exit: &str, collected: bool, destroyed: bool, ended: &str| {
        format!(
            r#""version": 1, "state": "{state}", "exit_code": {exit}, "timed_out": false,
            "ended_at": {ended}, "outputs_collected": {collected}, "destroyed": {destroyed}"#
        )
    };
    let ok = exited(0, false);
    assert_eq!(
        read(&flags("running", "null", false, false, "null")),
        (Job::Running, Instance::Up, Outputs::Pending, RUNNING)
    );
    assert_eq!(
        read(&flags("succeeded", "0", true, true, "2100")),
        (
            ok,
            Instance::Gone { at: 2_100 },
            Outputs::Collected,
            SUCCEEDED
        )
    );
    // INV-C: version 1 saved `cancelled` when the destroy failed.
    assert_eq!(
        read(&flags("cancelled", "null", false, false, "null")),
        (
            Job::Cancelled(None),
            Instance::Destroying,
            Outputs::Pending,
            DESTROYING
        )
    );
    // INV-2: collected, linger 0 and not destroyed means the destroy failed.
    assert_eq!(
        read(&flags("succeeded", "0", true, false, "null")),
        (ok, Instance::Destroying, Outputs::Collected, DESTROYING)
    );
    // INV-1: a stale save left `running` on a destroyed record.
    assert_eq!(
        read(&flags("running", "null", false, true, "8200")).3,
        EXPIRED
    );
    // No version at all is version 1.
    let unversioned = flags("lost", "null", false, false, "null").replace(r#""version": 1, "#, "");
    assert_eq!(read(&unversioned).3, LOST);
    // A collected job that lingers keeps its instance on purpose.
    let lingering = flags("succeeded", "0", true, false, "null")
        .replace(r#""version": 1"#, r#""version": 1, "linger_seconds": 600"#);
    let r = version_1(&lingering).unwrap();
    assert_eq!((r.instance_state, r.state()), (Instance::Up, SUCCEEDED));
}

#[test]
fn a_record_from_a_newer_gpu_is_not_called_damaged() {
    let env = TestEnv::new();
    let ctx = env.ctx().build();
    let r = record();
    let Value::Dict(mut d) = r.to_value() else {
        unreachable!()
    };
    d.insert("version", Value::Int(4));
    let path = record_path(&ctx.env, &r.job_id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, pyjson::dumps(&Value::Dict(d), None)).unwrap();
    let error = read(&path).unwrap_err();
    assert!(error.text().contains("newer gpu"), "{}", error.text());
}

#[test]
fn the_instance_mode_is_saved_reported_and_read_back() {
    let mut vm = record();
    vm.mode = Mode::Vm;
    let value = vm.to_value();
    let saved = value.as_dict().unwrap();
    assert_eq!(saved.get("version"), Some(&Value::Int(3)));
    assert_eq!(saved.get("mode"), Some(&Value::str("vm")));
    assert_eq!(Record::from_value(&value).unwrap(), vm);
    assert_eq!(vm.entry(0).get("mode"), Some(&Value::str("vm")));
    assert_eq!(
        record().entry(0).get("mode"),
        Some(&Value::str("container"))
    );
}

/// The record as saved, without its `mode` key.
fn without_mode(r: &Record) -> Dict {
    let Value::Dict(d) = r.to_value() else {
        unreachable!()
    };
    d.iter()
        .filter(|(key, _)| *key != "mode")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

#[test]
fn records_from_before_the_mode_field_are_containers() {
    for version in [1, 2] {
        let mut d = without_mode(&record());
        d.insert("version", Value::Int(version));
        if version == 1 {
            d.insert("state", Value::str("booting"));
        }
        let r = Record::from_value(&Value::Dict(d)).expect("older record");
        assert_eq!(r.mode, Mode::Container);
    }
}

#[test]
fn a_version_3_record_without_a_known_mode_is_damaged() {
    for mode in [None, Some(Value::str("kvm")), Some(Value::Int(1))] {
        let mut d = without_mode(&record());
        if let Some(mode) = mode {
            d.insert("mode", mode);
        }
        assert!(Record::from_value(&Value::Dict(d)).is_none());
    }
}

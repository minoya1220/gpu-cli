//! Property tests of the job record as a state machine: random command
//! sequences from two processes sharing one record file, and every record
//! through its JSON file and back.
//! See docs/invariants-and-state-machines.md.

use super::*;
use proptest::prelude::*;

/// What a command does to its copy of the record, by number.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// Read the record file into this process's copy.
    Load,
    /// `refresh` finds something: one of `Observed`'s cases.
    Observe(u8),
    /// `gpu job cancel` marks the job cancelled unless its outputs are local.
    Cancel,
    /// `gpu job outputs` finished a download.
    Collect,
    /// A destroy request, confirmed or not.
    Destroy(bool),
    /// Save the copy, merged under the lock with the file.
    Save,
    /// Time passes.
    Wait(u16),
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        Just(Step::Load),
        (0u8..7).prop_map(Step::Observe),
        Just(Step::Cancel),
        Just(Step::Collect),
        any::<bool>().prop_map(Step::Destroy),
        Just(Step::Save),
        (0u16..4000).prop_map(Step::Wait),
    ]
}

/// The supervisor's last word stays its last word: an exit stays in its
/// status file and a lost supervisor does not come back, so observations
/// after one repeat it.
fn observation(n: u8, last: &mut Option<Job>) -> Observed {
    let fresh = match n {
        0 => Job::Booting,
        1 => Job::Running,
        2 => Job::Exited(Exit {
            code: 0,
            timed_out: false,
        }),
        3 => Job::Exited(Exit {
            code: 1,
            timed_out: true,
        }),
        4 => Job::SupervisorLost,
        5 => return Observed::Stopped,
        _ => return Observed::Gone,
    };
    match *last {
        Some(job) => Observed::Job(job),
        None if fresh.ended() => {
            *last = Some(fresh);
            Observed::Job(fresh)
        }
        None => Observed::Job(fresh),
    }
}

fn job_rank(job: Job) -> u8 {
    match job {
        Job::Booting => 0,
        Job::Running => 1,
        Job::SupervisorLost => 2,
        Job::Exited(_) => 3,
        Job::Cancelled(_) => 4,
    }
}

fn instance_rank(instance: Instance) -> u8 {
    match instance {
        Instance::Up => 0,
        Instance::Stopped => 1,
        Instance::Destroying => 2,
        Instance::Gone { .. } => 3,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Two processes run any interleaving of refreshes, cancels, downloads,
    /// destroys, saves and reloads on one job. After every step the file
    /// reads back undamaged, each of its fields is at or after where it
    /// was, an exit once saved is never lost, billing never runs past the
    /// deadline, and the label agrees with the fields.
    #[test]
    fn any_interleaving_of_two_commands_keeps_the_record_sound(
        steps in proptest::collection::vec((0usize..2, step()), 1..40),
    ) {
        let env = TestEnv::new();
        let ctx = env.ctx().build();
        let start = ctx.clock.now().as_second();
        let mut first = record();
        first.created_at = start;
        first.expires_at = start + 7200;
        save(&ctx, &mut first).unwrap();
        let path = record_path(&ctx.env, &first.job_id);
        let mut copies = [first.clone(), first.clone()];
        let mut on_disk = first;
        let mut last = None;
        let mut now = start;
        for (p, step) in steps {
            let copy = &mut copies[p];
            match step {
                Step::Load => *copy = read(&path).unwrap(),
                Step::Observe(n) => {
                    if !copy.done() {
                        fold(copy, observation(n, &mut last), now);
                    }
                }
                Step::Cancel => {
                    if !copy.done() && !copy.collected() {
                        copy.job = copy.job.later(Job::Cancelled(None));
                    }
                }
                Step::Collect => {
                    if !copy.done() && copy.job.ended() && !matches!(copy.job, Job::Cancelled(_)) {
                        copy.collection = Outputs::Collected;
                    }
                }
                Step::Destroy(confirmed) => {
                    let at = now.min(copy.expires_at);
                    copy.instance_state = copy.instance_state.later(if confirmed {
                        Instance::Gone { at }
                    } else {
                        Instance::Destroying
                    });
                }
                Step::Save => save(&ctx, copy).unwrap(),
                Step::Wait(seconds) => now += i64::from(seconds),
            }
            let disk = read(&path).unwrap();
            prop_assert!(job_rank(disk.job) >= job_rank(on_disk.job), "{:?} -> {:?}", on_disk.job, disk.job);
            prop_assert!(on_disk.job.exit().is_none() || disk.job.exit() == on_disk.job.exit());
            prop_assert!(instance_rank(disk.instance_state) >= instance_rank(on_disk.instance_state));
            prop_assert!(disk.collection >= on_disk.collection);
            if let Some(at) = disk.ended_at() {
                prop_assert!(at <= disk.expires_at);
                prop_assert_eq!(on_disk.ended_at().map_or(at, |was| was.min(at)), at);
            }
            prop_assert!(disk.elapsed(now) <= disk.expires_at - disk.created_at);
            let state = disk.state();
            prop_assert_eq!(state == DESTROYING, disk.instance_state == Instance::Destroying);
            if disk.done() {
                prop_assert!(state != BOOTING && state != RUNNING && state != DESTROYING);
            }
            if state == SUCCEEDED || state == FAILED {
                prop_assert!(disk.job.exit().is_some());
            }
            on_disk = disk;
        }
    }
}

fn text() -> impl Strategy<Value = String> {
    // Quotes, backslashes, control characters, non-ASCII and emoji.
    proptest::string::string_regex(r#"[a-z /"\\\t\n\u{0}\u{1f}\u{7f}é中😀]{0,12}"#).unwrap()
}

fn any_job() -> impl Strategy<Value = Job> {
    let exit = (any::<i32>(), any::<bool>()).prop_map(|(code, timed_out)| Exit { code, timed_out });
    prop_oneof![
        Just(Job::Booting),
        Just(Job::Running),
        Just(Job::SupervisorLost),
        exit.clone().prop_map(Job::Exited),
        proptest::option::of(exit).prop_map(Job::Cancelled),
    ]
}

fn any_instance() -> impl Strategy<Value = Instance> {
    prop_oneof![
        Just(Instance::Up),
        Just(Instance::Stopped),
        Just(Instance::Destroying),
        any::<i64>().prop_map(|at| Instance::Gone { at }),
    ]
}

prop_compose! {
    fn any_record()(
        job_id in "[A-Za-z0-9-]{1,64}",
        strings in proptest::collection::vec(text(), 7),
        owner in proptest::option::of(text()),
        gpu in proptest::option::of(text()),
        command in proptest::collection::vec(text(), 0..4),
        source in proptest::option::of((text(), text(), text())),
        rate in prop_oneof![Just(0.0), 0.0f64..1e6, Just(f64::MAX), Just(f64::MIN_POSITIVE)],
        times in (any::<i64>(), any::<i64>(), any::<i64>()),
        vm in any::<bool>(),
        job in any_job(),
        instance_state in any_instance(),
        collected in any::<bool>(),
    ) -> Record {
        Record {
            job_id,
            provider: strings[0].clone(),
            instance: strings[1].clone(),
            owner,
            gpu,
            command,
            source: source.map(|(repo, git_ref, commit)| crate::source::SourceInfo { repo, git_ref, commit }),
            rate,
            created_at: times.0,
            expires_at: times.1,
            linger: times.2,
            outputs: strings[2].clone(),
            local: PathBuf::from(&strings[3]),
            root: strings[4].clone(),
            jobdir: strings[5].clone(),
            mode: if vm { Mode::Vm } else { Mode::Container },
            job,
            instance_state,
            collection: if collected { Outputs::Collected } else { Outputs::Pending },
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// Every record this version can hold is written and read back exactly,
    /// through the JSON text of its file, so no save loses or changes a
    /// field, whatever its text, numbers or state.
    #[test]
    fn every_record_reads_back_exactly_from_its_file_text(record in any_record()) {
        let text = pyjson::dumps(&record.to_value(), Some(2));
        let value = pyjson::loads(&text).unwrap();
        prop_assert_eq!(Record::from_value(&value), Some(record));
    }
}

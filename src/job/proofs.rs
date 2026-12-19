//! Kani harnesses for the job record. Run with `cargo kani --harness NAME`;
//! normal builds and CI never compile this module.
use super::record::{BOOTING, RUNNING};
use super::*;

/// A job ID that passes `valid_id` is one plain file name: it cannot add a
/// directory, climb out with `..` or end the string early.
#[kani::proof]
#[kani::unwind(10)]
fn valid_ids_stay_one_file_name() {
    let bytes: [u8; 8] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= bytes.len());
    let Ok(id) = std::str::from_utf8(&bytes[..len]) else {
        return;
    };
    if valid_id(id) {
        assert!(!id.is_empty());
        assert!(!id.contains('/') && !id.contains('.') && !id.contains('\0'));
    }
}

fn any_exit() -> Exit {
    Exit {
        code: kani::any(),
        timed_out: kani::any(),
    }
}

fn any_job() -> Job {
    match kani::any::<u8>() % 5 {
        0 => Job::Booting,
        1 => Job::Running,
        2 => Job::SupervisorLost,
        3 => Job::Exited(any_exit()),
        _ => Job::Cancelled(if kani::any() { Some(any_exit()) } else { None }),
    }
}

fn any_instance() -> Instance {
    match kani::any::<u8>() % 4 {
        0 => Instance::Up,
        1 => Instance::Stopped,
        2 => Instance::Destroying,
        _ => Instance::Gone { at: kani::any() },
    }
}

/// A record with symbolic times and state; text fields stay empty.
fn any_record() -> Record {
    Record {
        job_id: String::new(),
        provider: String::new(),
        instance: String::new(),
        owner: None,
        gpu: None,
        command: Vec::new(),
        source: None,
        rate: 0.0,
        created_at: kani::any(),
        expires_at: kani::any(),
        linger: 0,
        outputs: String::new(),
        local: PathBuf::new(),
        root: String::new(),
        jobdir: String::new(),
        mode: if kani::any() {
            crate::vast::Mode::Vm
        } else {
            crate::vast::Mode::Container
        },
        job: any_job(),
        instance_state: any_instance(),
        collection: if kani::any() {
            Outputs::Collected
        } else {
            Outputs::Pending
        },
    }
}

/// An instance that is gone or going is never labelled as running a job.
fn settled(record: &Record) -> bool {
    matches!(record.instance_state, Instance::Up | Instance::Stopped)
        || (record.state() != BOOTING && record.state() != RUNNING)
}

/// Observing a vanished instance always marks the record destroyed and
/// moves it to a state other than booting or running.
#[kani::proof]
#[kani::unwind(12)]
fn a_gone_instance_always_settles_the_record() {
    let mut record = any_record();
    let now: i64 = kani::any();
    apply(&mut record, &Seen::Gone, now);
    assert!(record.done());
    assert!(settled(&record));
}

/// INV-1 for every record, whatever its history: the label is computed
/// from the instance, so a gone or going instance never reads running.
/// This held only as an assumption before the record was typed.
#[kani::proof]
#[kani::unwind(12)]
fn every_record_is_settled() {
    assert!(settled(&any_record()));
}

/// INV-1 and INV-J2: `merge` is monotonic. Each field of the merged
/// record is at or after the same field of both copies, so no save from
/// a stale copy undoes an exit, a cancel, a destroy or a collection, and
/// the merged record is settled.
#[kani::proof]
#[kani::unwind(12)]
fn merge_is_monotonic() {
    let stored = any_record();
    let mut mine = any_record();
    let before = mine.clone();
    mine.merge(&stored);
    for copy in [&before, &stored] {
        assert!(job_at_or_after(mine.job, copy.job));
        assert!(instance_at_or_after(
            mine.instance_state,
            copy.instance_state
        ));
        assert!(mine.collection >= copy.collection);
    }
    // Billing stopped at the earlier of two known times.
    if let (Some(a), Some(b)) = (before.ended_at(), stored.ended_at()) {
        assert!(mine.ended_at() == Some(a.min(b)));
    }
    assert!(settled(&mine));
}

fn job_at_or_after(merged: Job, copy: Job) -> bool {
    let rank = |job: Job| match job {
        Job::Booting => 0,
        Job::Running => 1,
        Job::SupervisorLost => 2,
        Job::Exited(_) => 3,
        Job::Cancelled(_) => 4,
    };
    rank(merged) >= rank(copy) && (copy.exit().is_none() || merged.exit().is_some())
}

fn instance_at_or_after(merged: Instance, copy: Instance) -> bool {
    let rank = |instance: Instance| match instance {
        Instance::Up => 0,
        Instance::Stopped => 1,
        Instance::Destroying => 2,
        Instance::Gone { .. } => 3,
    };
    rank(merged) >= rank(copy)
}

/// INV-9: `elapsed` and the expiry test in `state` saturate, so a record
/// file with extreme times cannot overflow.
#[kani::proof]
fn elapsed_never_overflows() {
    let record = any_record();
    let now: i64 = kani::any();
    let _ = record.elapsed(now);
    let _ = record.state();
}

fn any_observed() -> Observed {
    match kani::any::<u8>() % 4 {
        0 => Observed::Job(any_job()),
        1 => Observed::Stopped,
        2 => Observed::Gone,
        _ => Observed::Nothing,
    }
}

/// Every observation `status`, `logs`, `outputs` and `ls` fold into a
/// record moves each field forward or leaves it, whatever the record held,
/// and reports a change exactly when there was one. A gone instance is
/// never recorded as billing past the record's deadline.
#[kani::proof]
#[kani::unwind(12)]
fn an_observation_only_moves_fields_forward() {
    let mut record = any_record();
    let before = record.clone();
    let now: i64 = kani::any();
    let changed = fold(&mut record, any_observed(), now);
    assert!(changed == (record != before));
    assert!(job_at_or_after(record.job, before.job));
    assert!(instance_at_or_after(
        record.instance_state,
        before.instance_state
    ));
    assert!(record.collection == before.collection);
    if !before.done() {
        if let Some(at) = record.ended_at() {
            assert!(at <= record.expires_at);
        }
    }
}

/// The printed label always agrees with the fields it is computed from:
/// `destroying` exactly when a destroy is owed, `cancelled` only for a
/// cancelled job, `succeeded` and `failed` only with an exit, and `booting`
/// or `running` only while the instance is up and the job has not ended.
#[kani::proof]
#[kani::unwind(12)]
fn the_label_agrees_with_the_fields() {
    let record = any_record();
    let state = record.state();
    assert!((state == record::DESTROYING) == (record.instance_state == Instance::Destroying));
    if state == record::CANCELLED {
        assert!(matches!(record.job, Job::Cancelled(_)));
    }
    if state == record::SUCCEEDED || state == record::FAILED {
        assert!(record.job.exit().is_some());
        assert!(!record.done() || record.collected());
    }
    if state == BOOTING || state == RUNNING {
        assert!(record.instance_state == Instance::Up);
        assert!(!record.job.ended());
    }
}

/// INV-B: whatever a record holds, even one read from a damaged file, it
/// never reports more billed time than from its creation to its deadline,
/// where the instance's own expiry destroys it, and never less than zero.
#[kani::proof]
#[kani::unwind(12)]
fn billed_time_stops_at_the_deadline() {
    let record = any_record();
    let now: i64 = kani::any();
    let elapsed = record.elapsed(now);
    assert!(elapsed >= 0);
    assert!(elapsed <= record.expires_at.saturating_sub(record.created_at).max(0));
}

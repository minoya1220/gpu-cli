//! Kani harnesses for the job record. Run with `cargo kani --harness NAME`;
//! normal builds and CI never compile this module.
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

const STATES: [&str; 7] = [
    BOOTING, RUNNING, SUCCEEDED, FAILED, CANCELLED, EXPIRED, LOST,
];

fn any_state() -> String {
    let i: usize = kani::any();
    kani::assume(i < STATES.len());
    STATES[i].to_string()
}

/// A record with symbolic times, flags and state; text fields stay empty.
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
        state: any_state(),
        exit_code: kani::any(),
        timed_out: kani::any(),
        ended_at: kani::any(),
        collected: kani::any(),
        destroyed: kani::any(),
    }
}

/// No instance is left behind a state that says it still runs.
fn settled(record: &Record) -> bool {
    !record.destroyed || (record.state != BOOTING && record.state != RUNNING)
}

/// Observing a vanished instance always marks the record destroyed and, unless
/// the outputs were collected, moves it to a final state.
#[kani::proof]
#[kani::unwind(12)]
fn a_gone_instance_always_settles_the_record() {
    let mut record = any_record();
    kani::assume(!record.collected);
    let now: i64 = kani::any();
    kani::assume(now > i64::MIN + 60 && record.expires_at > i64::MIN + 60);
    apply(&mut record, &Seen::Gone, now);
    assert!(record.destroyed);
    assert!(settled(&record));
}

/// Finding INV-1 (docs/invariants-and-state-machines.md): `merge` keeps the
/// stored `destroyed` flag but not the stored state, so a save from a stale
/// copy that last saw the job running leaves `destroyed` with `running`.
/// `should_panic`: the harness passes because Kani reaches the failed assert.
#[kani::proof]
#[kani::should_panic]
#[kani::unwind(12)]
fn merging_a_stale_copy_keeps_destroyed_records_settled() {
    let stored = any_record();
    let mut mine = any_record();
    kani::assume(settled(&stored) && settled(&mine));
    mine.merge(&stored);
    assert!(settled(&mine));
}

/// Finding INV-9: `elapsed` subtracts two record times without a bound, so
/// a record file with extreme times overflows (a panic in debug builds).
/// `should_panic`: Kani reaches the overflow.
#[kani::proof]
#[kani::should_panic]
fn elapsed_never_overflows() {
    let record = any_record();
    let now: i64 = kani::any();
    let _ = record.elapsed(now);
}

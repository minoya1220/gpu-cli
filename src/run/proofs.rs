//! Kani harnesses for the launch typestate and the retry rule. Run with
//! `cargo kani --harness NAME`; normal builds and CI never compile this
//! module.
use super::retry::host_failed_before_start;
use super::Stage;
use crate::error::{Error, ExitCode};

const ORDER: [&str; 6] = [
    "searching",
    "requested",
    "created",
    "booting",
    "uploading",
    "started",
];

fn rank(stage: &Stage) -> usize {
    match stage {
        Stage::Searching => 0,
        Stage::Requested => 1,
        Stage::Created(_) => 2,
        Stage::Booting(_) => 3,
        Stage::Uploading(_) => 4,
        Stage::Started(_) => 5,
    }
}

/// Any stage, holding one of two instance IDs once it has one.
fn any_stage() -> Stage {
    let id = if kani::any() { "7" } else { "8" };
    match kani::any::<u8>() % 6 {
        0 => Stage::Searching,
        1 => Stage::Requested,
        2 => Stage::Created(id.into()),
        3 => Stage::Booting(id.into()),
        4 => Stage::Uploading(id.into()),
        _ => Stage::Started(id.into()),
    }
}

/// `Stage::illegal` without its formatted message, which is out of reach
/// for CBMC; only the error kind matters to these proofs.
fn illegal(_stage: &Stage, _to: &str) -> Error {
    Error::msg("")
}

/// One transition call, chosen symbolically; `created` names one of two IDs.
fn step(stage: &mut Stage) -> crate::error::Result<()> {
    match kani::any::<u8>() % 5 {
        0 => stage.request(),
        1 => stage.created(if kani::any() { "7" } else { "8" }),
        2 => stage.booting(),
        3 => stage.uploading(),
        _ => stage.start(),
    }
}

/// From any stage, any transition call either moves exactly one stage
/// forward or fails and changes nothing. A stage that has an ID keeps it,
/// the name matches the rank, and only `Started` reports that the command
/// may have run.
#[kani::proof]
#[kani::stub(Stage::illegal, illegal)]
#[kani::unwind(12)]
fn a_transition_moves_one_stage_forward_or_changes_nothing() {
    let mut stage = any_stage();
    let before = stage.clone();
    match step(&mut stage) {
        Ok(()) => assert!(rank(&stage) == rank(&before) + 1),
        Err(_) => assert!(stage == before),
    }
    if let Some(id) = before.id() {
        assert!(stage.id() == Some(id));
    }
    assert!(stage.name() == ORDER[rank(&stage)]);
    assert!(stage.started() == (rank(&stage) == 5));
    assert!(stage.id().is_some() == (rank(&stage) >= 2));
}

/// A whole launch from `Searching`: after any five calls the stage is
/// `Started` only if the calls were exactly the five transitions in order,
/// so no call sequence skips the create, the boot or the upload.
#[kani::proof]
#[kani::stub(Stage::illegal, illegal)]
#[kani::unwind(12)]
fn started_needs_every_stage_in_order() {
    let mut stage = Stage::Searching;
    let mut moved = 0;
    for _ in 0..5 {
        if step(&mut stage).is_ok() {
            moved += 1;
        }
    }
    assert!(rank(&stage) == moved);
    if stage.started() {
        assert!(moved == 5);
    }
}

fn any_message_error() -> Error {
    let error = match kani::any::<u8>() % 4 {
        0 => Error::msg(""),
        1 => Error::unavailable(""),
        2 => Error::timeout(""),
        _ => Error::usage(""),
    };
    flags(error)
}

/// Any combination of the rejected and host-failure flags.
fn flags(mut error: Error) -> Error {
    if kani::any() {
        error = error.rejected();
    }
    if kani::any() {
        error = error.host_failure();
    }
    error
}

fn any_exit_code() -> ExitCode {
    use ExitCode::*;
    match kani::any::<u8>() % 12 {
        0 => NoCapacity,
        1 => OverMaxPrice,
        2 => NotSetup,
        3 => AuthExpired,
        4 => WaitTimeout,
        5 => SpendLimit,
        6 => NotFound,
        7 => JobTimeout,
        8 => InstanceLost,
        9 => CleanupUnverified,
        10 => CommandTimeout,
        _ => LaunchFailed,
    }
}

fn any_error() -> Error {
    match kani::any::<u8>() % 5 {
        0 => any_message_error(),
        1 => flags(Error::status(any_exit_code(), "")),
        2 => Error::Remote(kani::any()),
        3 => Error::Interrupted(kani::any()),
        _ => Error::Cancelled(kani::any()),
    }
}

/// The retry rule for every stage and every kind of error: an attempt is
/// retried only when it owned an instance and had not sent the start
/// request, and never for a refusal, a provider rejection, provider API
/// trouble, a usage error or the user stopping it. So the user's command
/// never runs twice and a cap refusal is never retried.
#[kani::proof]
#[kani::unwind(4)]
fn only_host_failures_between_create_and_start_are_retried() {
    let stage = any_stage();
    let error = any_error();
    if host_failed_before_start(&stage, &error) {
        assert!(matches!(stage, Stage::Booting(_) | Stage::Uploading(_)));
        assert!(!stage.started());
        assert!(!error.is_rejection());
        assert!(!matches!(
            error,
            Error::ProviderUnavailable(_)
                | Error::Timeout(_)
                | Error::Interrupted(_)
                | Error::Cancelled(_)
                | Error::Usage(_)
        ));
        if let Error::Status(code, _) = &error {
            assert!(
                matches!(
                    code,
                    ExitCode::WaitTimeout | ExitCode::NotFound | ExitCode::InstanceLost
                ) || (*code == ExitCode::LaunchFailed && error.is_host_failure())
            );
        }
    }
}

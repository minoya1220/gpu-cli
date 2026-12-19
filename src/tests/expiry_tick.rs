//! The remote expiry worker's timer as a state machine: any sequence of
//! timer ticks, failed and accepted destroy requests, cancels and re-arms by
//! another `gpu expire`, run through the real `tick` and `control cancel`
//! of `remote/expiry_remote.sh` and compared step by step with a model.
//! Linux bash with flock, as on an instance; `destroy` is a local stub.
use std::process::Command;

use proptest::prelude::*;

use crate::vast::expiry::REMOTE_SOURCE;

const DEADLINE: i64 = 1_000_000;

#[derive(Debug, Clone, Copy)]
enum Op {
    /// The worker's loop asks `tick` at this offset from the deadline; the
    /// destroy request, if one goes out, is accepted or not.
    Tick { offset: i64, accepted: bool },
    /// `gpu expire ID cancel`.
    Cancel,
    /// Another `gpu expire ID WHEN` arms a new worker with its own token.
    Rearm { offset: i64 },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (-3i64..3, any::<bool>()).prop_map(|(offset, accepted)| Op::Tick { offset, accepted }),
        1 => Just(Op::Cancel),
        1 => (-2i64..3).prop_map(|offset| Op::Rearm { offset }),
    ]
}

/// The state file as the model sees it.
#[derive(Debug, Clone, PartialEq)]
struct State {
    deadline: i64,
    mine: bool,
    status: &'static str,
}

/// What the model expects each step to print: `tick`'s answer (or `-`),
/// the state's status, deadline and token (or `none`) and how many destroy
/// requests went out.
fn model(ops: &[Op]) -> Vec<String> {
    let mut state = Some(State {
        deadline: DEADLINE,
        mine: true,
        status: "armed",
    });
    let mut destroys = 0;
    let mut stopped = false;
    let mut lines = Vec::new();
    for op in ops {
        let mut answer = "-";
        match *op {
            Op::Tick { offset, accepted } => {
                answer = match &mut state {
                    _ if stopped => "-",
                    Some(s) if s.mine => {
                        if s.deadline > DEADLINE + offset {
                            "1"
                        } else {
                            destroys += 1;
                            if accepted {
                                s.status = "destroy-request-accepted";
                                "exit"
                            } else {
                                s.status = "retrying";
                                "30"
                            }
                        }
                    }
                    _ => "exit",
                };
                // The worker's loop ends on `exit`.
                stopped |= answer == "exit";
            }
            Op::Cancel => state = None,
            Op::Rearm { offset } => {
                state = Some(State {
                    deadline: DEADLINE + offset,
                    mine: false,
                    status: "armed",
                })
            }
        }
        let status = state.as_ref().map_or("none".into(), |s| {
            let token = if s.mine { "mine" } else { "other" };
            format!("{}/{}/{token}", s.status, s.deadline)
        });
        lines.push(format!("{answer} {status} {destroys}"));
    }
    lines
}

/// The same steps through the script.
fn script(ops: &[Op]) -> String {
    let mut s = String::from(
        r#"ROOT=$(mktemp -d)
trap 'rm -rf "$ROOT"' EXIT
: >"$ROOT/calls"
destroy() { echo "$*" >>"$ROOT/calls"; [ "$(cat "$ROOT/outcome")" = ok ]; }
status() { if [ -e "$ROOT/state" ]; then echo "$(sed -n 's/^status=//p' "$ROOT/state")/$(sed -n 's/^deadline=//p' "$ROOT/state")/$(sed -n 's/^token=//p' "$ROOT/state")"; else echo none; fi; }
calls() { wc -l <"$ROOT/calls" | tr -d ' '; }
stopped=
save_state 1000000 mine 1 armed
"#,
    );
    for op in ops {
        match *op {
            Op::Tick { offset, accepted } => {
                let outcome = if accepted { "ok" } else { "fail" };
                s.push_str(&format!(
                    "echo {outcome} >\"$ROOT/outcome\"\nif [ -n \"$stopped\" ]; then answer=-; else answer=$(tick mine 123 key {}); fi\n[ \"$answer\" = exit ] && stopped=1\necho \"$answer $(status) $(calls)\"\n",
                    DEADLINE + offset
                ));
            }
            Op::Cancel => {
                s.push_str("control cancel 123 >/dev/null\necho \"- $(status) $(calls)\"\n")
            }
            Op::Rearm { offset } => s.push_str(&format!(
                "(lock; save_state {} other 2 armed)\necho \"- $(status) $(calls)\"\n",
                DEADLINE + offset
            )),
        }
    }
    s
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Whatever happens in between, a worker sends a destroy request only
    /// while the state names its own token and its deadline has passed,
    /// stops for good once a request is accepted or its timer is cancelled
    /// or replaced, keeps retrying a refused request, and never changes the
    /// deadline or token of the state it reads.
    #[test]
    fn the_worker_destroys_only_its_own_timer_at_its_deadline(
        ops in proptest::collection::vec(op(), 1..16),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sh");
        std::fs::write(&path, format!("{REMOTE_SOURCE}\n{}", script(&ops))).unwrap();
        let out = Command::new("bash")
            .arg(&path)
            .env("GPU_EXPIRE_LIBRARY", "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let actual: Vec<String> = stdout.lines().map(String::from).collect();
        prop_assert_eq!(actual, model(&ops), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    }
}

//! The boot guard's worker loop (`remote/expiry_guard.sh`) as a state
//! machine. The real loop runs with `date`, `sleep` and the destroy request
//! stubbed: each sleep lets time pass or lets another command cancel or
//! replace the timer, and each destroy request is accepted or not. Its
//! trace is compared with a model. Linux bash with flock, as on an instance.
use std::process::Command;

use proptest::prelude::*;

use crate::vast::expiry::GUARD_SOURCE;

const DEADLINE: i64 = 1_000_000;

/// What happens while the worker sleeps.
#[derive(Debug, Clone, Copy)]
enum Event {
    /// Time moves on this many seconds.
    Wait(i64),
    /// `gpu expire ID cancel` removes the timer.
    Cancel,
    /// `gpu expire ID WHEN` replaces it with a timer of its own.
    Replace,
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        6 => (0i64..40).prop_map(Event::Wait),
        1 => Just(Event::Cancel),
        1 => Just(Event::Replace),
    ]
}

/// The trace the loop should leave: `sleep N` for each sleep, `destroy`
/// for each request, `saved STATUS` for each write of its own state, and
/// how it ended: `stopped` when the loop returned, `out` when the events
/// ran out first.
fn model(start: i64, events: &[Event], replies: &[bool]) -> Vec<String> {
    let mut trace = Vec::new();
    let mut now = start;
    let mut mine = true;
    let mut events = events.iter();
    let mut replies = replies.iter();
    loop {
        if !mine {
            trace.push("stopped".into());
            return trace;
        }
        let pause = if DEADLINE > now {
            1
        } else {
            trace.push("destroy".into());
            if *replies.next().unwrap_or(&false) {
                trace.push("saved destroy-request-accepted".into());
                trace.push("stopped".into());
                return trace;
            }
            trace.push("saved retrying".into());
            30
        };
        trace.push(format!("sleep {pause}"));
        match events.next() {
            None => {
                trace.push("out".into());
                return trace;
            }
            Some(Event::Wait(seconds)) => now += seconds,
            Some(Event::Cancel | Event::Replace) => mine = false,
        }
    }
}

fn script(start: i64, events: &[Event], replies: &[bool]) -> String {
    let lines = |items: Vec<String>| items.join("\n") + "\n";
    let events = lines(
        events
            .iter()
            .map(|e| match e {
                Event::Wait(s) => format!("wait {s}"),
                Event::Cancel => "cancel".into(),
                Event::Replace => "replace".into(),
            })
            .collect(),
    );
    let replies = lines(
        replies
            .iter()
            .map(|ok| if *ok { "ok" } else { "no" }.into())
            .collect(),
    );
    format!(
        r#"ROOT=$(mktemp -d)
trap 'rm -rf "$ROOT"' EXIT
echo {start} >"$ROOT/now"
printf '%s' '{events}' >"$ROOT/events"
printf '%s' '{replies}' >"$ROOT/replies"
pop() {{ local first; first=$(head -n 1 "$ROOT/$1"); sed -i 1d "$ROOT/$1"; printf '%s' "$first"; }}
date() {{ cat "$ROOT/now"; }}
destroy() {{ echo destroy; [ "$(pop replies)" = ok ]; }}
save() {{ echo "saved $4"; printf 'deadline=%s\ntoken=%s\npid=%s\nstatus=%s\n' "$@" >"$ROOT/state"; }}
sleep() {{
    echo "sleep $1"
    local event
    event=$(pop events)
    case $event in
        '') echo out; : >"$ROOT/out"; exit 0 ;;
        wait*) echo $(($(cat "$ROOT/now") + ${{event#wait }})) >"$ROOT/now" ;;
        cancel) rm -f "$ROOT/state" ;;
        replace) printf 'deadline=%s\ntoken=other\npid=2\nstatus=armed\n' {DEADLINE} >"$ROOT/state" ;;
    esac
}}
printf 'deadline=%s\ntoken=mine\npid=1\nstatus=armed\n' {DEADLINE} >"$ROOT/state"
(worker mine)
[ -e "$ROOT/out" ] || echo stopped
"#
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Whatever happens while it sleeps, the guard's worker sends a destroy
    /// request only while the timer is its own and past its deadline,
    /// retries a refused one every 30 seconds, and stops for good once a
    /// request is accepted or its timer was cancelled or replaced.
    #[test]
    fn the_guard_destroys_only_its_own_timer_at_its_deadline(
        start in DEADLINE - 60..DEADLINE + 5,
        events in proptest::collection::vec(event(), 0..12),
        replies in proptest::collection::vec(any::<bool>(), 0..6),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sh");
        std::fs::write(&path, format!("{GUARD_SOURCE}\n{}", script(start, &events, &replies))).unwrap();
        let out = Command::new("bash")
            .arg(&path)
            .env("GPU_EXPIRE_LIBRARY", "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let actual: Vec<String> = stdout.lines().map(String::from).collect();
        prop_assert_eq!(
            actual,
            model(start, &events, &replies),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

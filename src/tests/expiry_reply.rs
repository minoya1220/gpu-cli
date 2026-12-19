//! Whether a destroy reply counts as accepted, in both expiry scripts,
//! checked against what a JSON parser makes of it. A reply wrongly taken
//! as accepted stops the timer while the instance may still bill; one
//! wrongly refused only retries. The scripts run under Linux bash, as on
//! an instance.
use std::io::Write;
use std::process::{Command, Stdio};

use proptest::prelude::*;

use crate::vast::expiry::{GUARD_SOURCE, REMOTE_SOURCE};

/// A JSON value whose objects may repeat a key, as a reply's text can.
#[derive(Debug, Clone)]
enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    List(Vec<Json>),
    Object(Vec<(String, Json)>),
}

/// Keys and strings that look like parts of an accepted reply.
fn text() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("success".to_string()),
        Just("true".to_string()),
        Just(r#""success": true"#.to_string()),
        Just(r#","success":true,"#.to_string()),
        Just("msg".to_string()),
        "[a-z ,:{}\\[\\]\"\\\\]{0,10}",
    ]
}

fn json() -> impl Strategy<Value = Json> {
    let leaf = prop_oneof![
        Just(Json::Null),
        any::<bool>().prop_map(Json::Bool),
        (-3i64..3).prop_map(Json::Int),
        text().prop_map(Json::Str),
    ];
    leaf.prop_recursive(3, 16, 4, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..3).prop_map(Json::List),
            proptest::collection::vec((text(), inner), 0..4).prop_map(Json::Object),
        ]
    })
}

/// A top-level object, usually with a `success` member somewhere.
fn reply() -> impl Strategy<Value = Json> {
    let member = prop_oneof![
        3 => any::<bool>().prop_map(|b| ("success".to_string(), Json::Bool(b))),
        1 => json().prop_map(|v| ("success".to_string(), v)),
        3 => (text(), json()),
    ];
    prop_oneof![
        8 => proptest::collection::vec(member, 0..5).prop_map(Json::Object),
        1 => json(),
    ]
}

fn quoted(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The value's JSON text, with `gap` between tokens.
fn write(value: &Json, gap: &str, out: &mut String) {
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Json::Int(n) => out.push_str(&n.to_string()),
        Json::Str(s) => quoted(s, out),
        Json::List(items) => {
            out.push('[');
            for (n, item) in items.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                    out.push_str(gap);
                }
                write(item, gap, out);
            }
            out.push(']');
        }
        Json::Object(members) => {
            out.push('{');
            out.push_str(gap);
            for (n, (key, item)) in members.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                    out.push_str(gap);
                }
                quoted(key, out);
                out.push(':');
                out.push_str(gap);
                write(item, gap, out);
            }
            out.push_str(gap);
            out.push('}');
        }
    }
}

/// What a JSON parser takes the reply to say: the last `success` member of
/// a top-level object is `true`.
fn says_accepted(value: &Json) -> bool {
    match value {
        Json::Object(members) => matches!(
            members.iter().rev().find(|(key, _)| key == "success"),
            Some((_, Json::Bool(true)))
        ),
        _ => false,
    }
}

/// Each body's verdict from the `accepted` function of `source`.
fn verdicts(source: &str, bodies: &[String]) -> Vec<bool> {
    let script = format!(
        "{source}\nwhile IFS= read -r -d '' body; do if accepted \"$body\"; then echo 1; else echo 0; fi; done\n"
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lib.sh");
    std::fs::write(&path, script).unwrap();
    let mut child = Command::new("bash")
        .arg(&path)
        .env("GPU_EXPIRE_LIBRARY", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = Vec::new();
    for body in bodies {
        input.extend_from_slice(body.as_bytes());
        input.push(0);
    }
    child.stdin.take().unwrap().write_all(&input).unwrap();
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let verdicts: Vec<bool> = text.lines().map(|line| line == "1").collect();
    assert_eq!(verdicts.len(), bodies.len(), "{text}");
    verdicts
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    /// On any valid JSON reply, in compact or spaced form: the remote
    /// worker accepts exactly the replies a parser reads as success, and
    /// the boot guard, which is kept small, accepts only replies the worker
    /// accepts too. Neither ever stops its timer on a reply that does not
    /// say success.
    #[test]
    fn a_destroy_reply_is_accepted_only_when_it_says_success(
        replies in proptest::collection::vec((reply(), prop_oneof![Just(""), Just(" "), Just("\n  ")]), 150),
    ) {
        let bodies: Vec<String> = replies
            .iter()
            .map(|(value, gap)| {
                let mut out = String::new();
                write(value, gap, &mut out);
                out
            })
            .collect();
        let remote = verdicts(REMOTE_SOURCE, &bodies);
        let guard = verdicts(GUARD_SOURCE, &bodies);
        for (n, ((value, _), body)) in replies.iter().zip(&bodies).enumerate() {
            let parsed = says_accepted(value);
            prop_assert_eq!(remote[n], parsed, "worker on {}", body);
            prop_assert!(!guard[n] || parsed, "guard accepted {}", body);
            prop_assert!(!guard[n] || remote[n], "guard but not worker on {}", body);
        }
    }
}

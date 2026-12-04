//! Known-good machines outside `gpu run`: the `gpu offers` mark, the
//! `gpu up` pick and record, and `gpu launches --forget`. Every external
//! call is a fake; nothing can reach Vast.
use std::sync::Arc;

use crate::ctx::Clock;
use crate::launches::fixtures::{failed, lines, seed, started};
use crate::pyjson::{Dict, Value};
use crate::testing::*;
use crate::vast::Mode::{Container, Vm};

const DAY: i64 = 86400;

const OFFERS: &str = r#"[
  {"id": 1, "machine_id": 11, "gpu_name": "RTX 4090", "num_gpus": 1, "gpu_ram": 24564, "dph_total": 0.30, "reliability": 0.99, "geolocation": "Region 11, ZZ", "verification": "verified"},
  {"id": 2, "machine_id": 12, "gpu_name": "RTX 4090", "num_gpus": 1, "gpu_ram": 24564, "dph_total": 0.36, "reliability": 0.99, "geolocation": "Region 12, ZZ", "verification": "verified"}
]"#;

/// Vast with two offers that creates instance 123 from any of them and
/// answers SSH; it records which offer each create named.
fn fake_vast(created: Arc<std::sync::Mutex<Vec<String>>>) -> Arc<FakeRunner> {
    FakeRunner::new(move |cmd| match strs(&cmd.argv)[..] {
        ["vastai", "search", "offers", ..] => ok(OFFERS),
        ["vastai", "create", "instance", offer, ..] => {
            created.lock().unwrap().push(offer.to_string());
            ok(r#"{"success": true, "new_contract": 123}"#)
        }
        ["vastai", "show", "instances", "--raw"] => ok(
            r#"[{"id": 123, "actual_status": "running", "ssh_host": "ssh1.vast.ai", "ssh_port": 22}]"#,
        ),
        ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", ..]
            if cmd
                .argv
                .last()
                .is_some_and(|remote| remote.starts_with("bash -s -- ")) =>
        {
            ok(r#"{"status": "armed", "deadline": 4102444800}"#)
        }
        _ => super::instances::ssh_ready(cmd),
    })
}

struct Account {
    t: TestEnv,
    runner: Arc<FakeRunner>,
    clock: Arc<FakeClock>,
    created: Arc<std::sync::Mutex<Vec<String>>>,
}

fn account() -> Account {
    let created = Arc::new(std::sync::Mutex::new(Vec::new()));
    Account {
        t: TestEnv::new(),
        runner: fake_vast(created.clone()),
        clock: FakeClock::at("2026-11-07T12:00:00Z".parse().unwrap()),
        created,
    }
}

impl Account {
    fn ctx(&self) -> crate::ctx::Ctx {
        self.t.ctx().runner(&self.runner).clock(&self.clock).build()
    }

    fn now(&self) -> i64 {
        self.clock.now().as_second()
    }
}

fn result(ctx: &crate::ctx::Ctx) -> Dict {
    let envelope = dict(&out(ctx));
    envelope.get("result").unwrap().as_dict().unwrap().clone()
}

fn offers(result: &Dict) -> Vec<Dict> {
    result
        .get("offers")
        .unwrap()
        .as_list()
        .unwrap()
        .iter()
        .map(|o| o.as_dict().unwrap().clone())
        .collect()
}

#[test]
fn gpu_offers_marks_known_good_machines_for_its_mode() {
    let a = account();
    seed(&a.t.env(), &[started(a.now() - DAY, 12, Vm)]);
    let ctx = a.ctx();
    let code = main(
        &ctx,
        &["offers", "--provider", "vast", "--mode", "vm", "--json"],
    );
    assert_eq!(code, 0, "{}", err(&ctx));
    let marks: Vec<_> = offers(&result(&ctx))
        .iter()
        .map(|o| o.get("known_good").cloned())
        .collect();
    assert_eq!(marks, [Some(Value::Bool(false)), Some(Value::Bool(true))]);

    // A container search does not count the VM start.
    let ctx = a.ctx();
    assert_eq!(main(&ctx, &["offers", "--provider", "vast", "--json"]), 0);
    assert!(offers(&result(&ctx))
        .iter()
        .all(|o| o.get("known_good") == Some(&Value::Bool(false))));

    let ctx = a.ctx();
    assert_eq!(
        main(&ctx, &["offers", "--provider", "vast", "--mode", "vm"]),
        0
    );
    let text = out(&ctx);
    let row = |machine: &str| {
        text.lines()
            .find(|line| {
                line.split_whitespace()
                    .nth(1)
                    .is_some_and(|m| m.starts_with(machine))
            })
            .unwrap_or_else(|| panic!("no row for machine {machine}: {text}"))
            .to_string()
    };
    assert!(row("12").split_whitespace().nth(1) == Some("12*"), "{text}");
    assert!(row("11").split_whitespace().nth(1) == Some("11"), "{text}");
    assert!(text.contains("* known good"), "{text}");
}

#[test]
fn gpu_offers_without_known_good_machines_prints_no_footnote() {
    let a = account();
    let ctx = a.ctx();
    assert_eq!(main(&ctx, &["offers", "--provider", "vast"]), 0);
    assert!(!out(&ctx).contains("known good"));
}

#[test]
fn gpu_up_yes_prefers_a_known_good_machine_and_never_overrides_offer() {
    let a = account();
    seed(&a.t.env(), &[started(a.now() - DAY, 12, Vm)]);
    let up = |extra: &[&str]| {
        let mut argv = vec![
            "up",
            "--no-repo",
            "--mode",
            "vm",
            "--gpu",
            "RTX 4090",
            "--yes",
            "--expire",
            "2h",
            "--dry-run",
            "--json",
        ];
        argv.extend_from_slice(extra);
        let ctx = a.ctx();
        assert_eq!(main(&ctx, &argv), 0, "{}", err(&ctx));
        result(&ctx)
    };
    let picked = up(&[]);
    assert_eq!(picked.get("price_per_hour"), Some(&Value::Float(0.36)));
    assert_eq!(picked.get("known_good"), Some(&Value::Bool(true)));
    let request = picked.get("request").and_then(Value::as_list).unwrap();
    let at = request
        .iter()
        .position(|a| *a == Value::str("instance"))
        .unwrap();
    assert_eq!(request[at + 1], Value::str("2"), "{request:?}");
    let named = up(&["--offer", "1"]);
    assert_eq!(named.get("price_per_hour"), Some(&Value::Float(0.3)));
    assert!(
        a.created.lock().unwrap().is_empty(),
        "a dry run rents nothing"
    );
}

#[test]
fn gpu_up_records_an_instance_that_answered_ssh_as_a_start_in_its_mode() {
    let a = account();
    let ctx = a.ctx();
    let code = main(
        &ctx,
        &[
            "up",
            "--no-repo",
            "--mode",
            "vm",
            "--gpu",
            "RTX 4090",
            "--offer",
            "2",
            "--yes",
            "--expire",
            "2h",
        ],
    );
    assert_eq!(code, 0, "{}", err(&ctx));
    let log = lines(&a.t.env());
    assert_eq!(log.len(), 1, "{log:?}");
    let line = &log[0];
    assert_eq!(line.get("machine_id"), Some(&Value::Int(12)));
    assert_eq!(line.get("offer_id"), Some(&Value::Int(2)));
    assert_eq!(line.get("id"), Some(&Value::str("123")));
    assert_eq!(line.get("mode"), Some(&Value::str("vm")));
    assert_eq!(line.get("phase"), Some(&Value::str("started")));
    assert_eq!(line.get("outcome"), Some(&Value::str("ok")));
    assert_eq!(line.get("host_failed"), Some(&Value::Bool(false)));
    assert_eq!(line.get("provider"), Some(&Value::str("vast")));

    // The next VM launch that picks its own offer prefers machine 12.
    let ctx = a.ctx();
    let code = main(
        &ctx,
        &[
            "up",
            "--no-repo",
            "--mode",
            "vm",
            "--gpu",
            "RTX 4090",
            "--yes",
            "--expire",
            "2h",
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{}", err(&ctx));
    assert_eq!(
        result(&ctx).get("price_per_hour"),
        Some(&Value::Float(0.36))
    );
}

#[test]
fn forget_appends_a_typed_line_and_keeps_the_history() {
    let a = account();
    let now = a.now();
    seed(
        &a.t.env(),
        &[
            failed(now - 3600, 11, Vm),
            started(now - DAY, 12, Container),
        ],
    );
    let ctx = a.ctx();
    assert_eq!(
        main(&ctx, &["launches", "--forget", "11", "--json"]),
        0,
        "{}",
        err(&ctx)
    );
    let forgot = result(&ctx);
    assert_eq!(forgot.get("machine_id"), Some(&Value::Int(11)));
    assert_eq!(forgot.get("forgotten"), Some(&Value::Bool(true)));
    assert_eq!(forgot.get("was_bad"), Some(&Value::Bool(true)));
    assert_eq!(forgot.get("was_known_good"), Some(&Value::Bool(false)));
    let log = lines(&a.t.env());
    assert_eq!(log.len(), 3, "the failure stays: {log:?}");
    assert_eq!(log[0].get("host_failed"), Some(&Value::Bool(true)));
    let line = &log[2];
    assert_eq!(line.get("event"), Some(&Value::str("forget")));
    assert_eq!(line.get("machine_id"), Some(&Value::Int(11)));
    assert!(matches!(line.get("time"), Some(Value::Str(_))));

    // Forgetting it again has nothing to forget and writes nothing.
    let ctx = a.ctx();
    assert_eq!(main(&ctx, &["launches", "--forget", "11", "--json"]), 0);
    assert_eq!(result(&ctx).get("forgotten"), Some(&Value::Bool(false)));
    assert_eq!(lines(&a.t.env()).len(), 3);

    // A known-good machine can be forgotten too.
    let ctx = a.ctx();
    assert_eq!(main(&ctx, &["launches", "--forget", "12"]), 0);
    let text = out(&ctx);
    assert!(text.contains("Forgot machine 12"), "{text}");
    assert_eq!(lines(&a.t.env()).len(), 4);

    // The listing shows the forget lines.
    let ctx = a.ctx();
    assert_eq!(main(&ctx, &["launches"]), 0);
    let text = out(&ctx);
    assert_eq!(text.matches("forget").count(), 2, "{text}");
}

#[test]
fn forget_fails_when_the_log_cannot_be_written() {
    let a = account();
    // A folder where the file should be: every read and write fails.
    std::fs::create_dir_all(crate::launches::path(&a.t.env())).unwrap();
    let ctx = a.ctx();
    assert_ne!(main(&ctx, &["launches", "--forget", "11"]), 0);
}

#[test]
fn forget_needs_a_machine_id_and_takes_no_limit() {
    let a = account();
    let ctx = a.ctx();
    assert_ne!(main(&ctx, &["launches", "--forget", "abc"]), 0);
    let ctx = a.ctx();
    assert_ne!(
        main(&ctx, &["launches", "--forget", "11", "--limit", "5"]),
        0
    );
}

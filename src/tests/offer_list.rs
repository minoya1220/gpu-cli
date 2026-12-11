//! `gpu offers --provider vast`: the filtered offer list. The fake `vastai`
//! applies the query terms gpu sends as Vast does (GB in `gpu_ram>=`, MB in the
//! offers), so an ID from the list can be checked against a launch's `--offer`
//! search with the same flags. Nothing can rent: any other command panics.
use crate::pyjson::{Dict, Value};
use crate::testing::*;
use std::sync::Arc;

/// Deliberately not in price order; gpu sorts them as a launch does.
const OFFERS: &[&str] = &[
    r#"{"id": 24, "machine_id": 1, "gpu_name": "RTX 4090", "num_gpus": 1, "gpu_ram": 24564, "dph_total": 0.30, "min_bid": 0.20, "reliability": 0.999, "geolocation": "Norway, NO", "verification": "verified"}"#,
    r#"{"id": 16, "machine_id": 2, "gpu_name": "RTX 5060 Ti", "num_gpus": 1, "gpu_ram": 16311, "dph_total": 0.09, "min_bid": 0.05, "reliability": 0.995, "geolocation": "Quebec, CA", "verification": "verified"}"#,
    r#"{"id": 8, "machine_id": 3, "gpu_name": "RTX 5060 Ti", "num_gpus": 1, "gpu_ram": 8151, "dph_total": 0.05, "min_bid": 0.03, "reliability": 0.999, "geolocation": "Texas, US", "verification": "verified"}"#,
    r#"{"id": 7, "machine_id": 4, "gpu_name": "RTX 5060 Ti", "num_gpus": 1, "gpu_ram": 16311, "dph_total": 0.07, "min_bid": 0.04, "reliability": 0.97, "verification": "unverified"}"#,
    r#"{"id": 2, "machine_id": 1, "gpu_name": "RTX 4090", "num_gpus": 2, "gpu_ram": 24564, "dph_total": 0.60, "min_bid": 0.40, "reliability": 0.99, "geolocation": "Utah, US", "verification": "verified"}"#,
];

fn number(offer: &Dict, key: &str) -> f64 {
    crate::pyfmt::py_float(offer.get(key).unwrap()).unwrap()
}

/// Whether `offer` satisfies one query term, as Vast reads it.
fn satisfies(offer: &Dict, term: &str) -> bool {
    if let Some(name) = term.strip_prefix("gpu_name=") {
        return offer.get("gpu_name") == Some(&Value::str(name.replace('_', " ")));
    }
    if let Some(m) = term.strip_prefix("machine_id=") {
        return number(offer, "machine_id") == m.parse::<f64>().unwrap();
    }
    if let Some(n) = term.strip_prefix("num_gpus=") {
        return number(offer, "num_gpus") == n.parse::<f64>().unwrap();
    }
    if let Some(gb) = term.strip_prefix("gpu_ram>=") {
        return number(offer, "gpu_ram") >= gb.parse::<f64>().unwrap() * 1000.0;
    }
    if let Some(price) = term.strip_prefix("dph<=") {
        return number(offer, "dph_total") <= price.parse::<f64>().unwrap();
    }
    if let Some(price) = term.strip_prefix("min_bid<=") {
        return number(offer, "min_bid") <= price.parse::<f64>().unwrap();
    }
    if let Some(r) = term.strip_prefix("reliability>=") {
        return number(offer, "reliability") >= r.parse::<f64>().unwrap();
    }
    if term == "verified=true" {
        return offer.get("verification") == Some(&Value::str("verified"));
    }
    true
}

fn fake_vast() -> Arc<FakeRunner> {
    FakeRunner::new(|cmd| match strs(&cmd.argv)[..] {
        ["vastai", "search", "offers", query, ..] => {
            let offers: Vec<&str> = OFFERS
                .iter()
                .copied()
                .filter(|offer| {
                    let offer = dict(offer);
                    query.split_whitespace().all(|term| satisfies(&offer, term))
                })
                .collect();
            ok(&format!("[{}]", offers.join(", ")))
        }
        _ => panic!("unexpected command: {:?}", cmd.argv),
    })
}

fn search(ctx: &crate::ctx::Ctx, extra: &[&str]) -> i32 {
    let mut args = vec!["offers", "--provider", "vast"];
    args.extend_from_slice(extra);
    main(ctx, &args)
}

fn queries(runner: &FakeRunner) -> Vec<String> {
    runner
        .argvs()
        .into_iter()
        .filter(|argv| argv[1] == "search")
        .map(|argv| argv[3].clone())
        .collect()
}

fn listed(ctx: &crate::ctx::Ctx) -> (Dict, Vec<Dict>) {
    let object = dict(&out(ctx));
    assert_eq!(object.get("command"), Some(&Value::str("offers")));
    assert_eq!(object.get("ok"), Some(&Value::Bool(true)));
    let result = object.get("result").unwrap().as_dict().unwrap().clone();
    let offers = result
        .get("offers")
        .unwrap()
        .as_list()
        .unwrap()
        .iter()
        .map(|o| o.as_dict().unwrap().clone())
        .collect();
    (result, offers)
}

fn ids(offers: &[Dict]) -> Vec<i64> {
    offers
        .iter()
        .map(|o| match o.get("id") {
            Some(Value::Int(id)) => *id,
            other => panic!("id {other:?}"),
        })
        .collect()
}

#[test]
fn every_launch_filter_reaches_the_vast_query() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    let code = search(
        &ctx,
        &[
            "--gpu",
            "RTX 4090",
            "--num-gpus",
            "2",
            "--min-gpu-ram",
            "20",
            "--max-price",
            "0.7",
            "--disk",
            "55",
            "--reliability",
            "0.98",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{}", err(&ctx));
    assert_eq!(
        queries(&runner),
        // --max-price is checked by gpu on the price it reports, not sent to Vast.
        ["external=false rentable=true verified=true num_gpus=2 reliability>=0.98 disk_space>=55 gpu_name=RTX_4090 gpu_ram>=20.0"]
    );
    let (result, offers) = listed(&ctx);
    assert_eq!(ids(&offers), [2]);
    assert_eq!(result.get("query"), Some(&Value::str(&queries(&runner)[0])));

    // --unverified drops verified=true; --mode vm and --interruptible change
    // the disk default, vms_enabled and the price field exactly as gpu up does.
    let code = search(
        &ctx,
        &[
            "--unverified",
            "--mode",
            "vm",
            "--interruptible",
            "--max-price",
            "0.1",
            "--json",
        ],
    );
    assert_eq!(code, 0, "{}", err(&ctx));
    let query = queries(&runner).pop().unwrap();
    assert!(!query.contains("verified=true"), "{query}");
    assert!(query.contains(" vms_enabled=true"), "{query}");
    assert!(query.ends_with(" min_bid<=0.1"), "{query}");
    let argv = runner.argvs().pop().unwrap();
    assert!(argv.contains(&"--interruptible".to_string()), "{argv:?}");
}

#[test]
fn without_gpu_every_model_is_listed_cheapest_first_with_the_json_shape() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(search(&ctx, &["--json"]), 0, "{}", err(&ctx));
    assert!(!queries(&runner)[0].contains("gpu_name"));
    let (result, offers) = listed(&ctx);
    assert_eq!(result.get("provider"), Some(&Value::str("vast")));
    assert_eq!(result.get("mode"), Some(&Value::str("container")));
    assert_eq!(result.get("matched"), Some(&Value::Int(3)));
    // As in a flag launch, the unverified offer 7 is left out, and the
    // two-GPU offer 2 needs --num-gpus 2.
    assert_eq!(ids(&offers), [8, 16, 24]);
    let first = &offers[0];
    let keys: Vec<&str> = first.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        keys,
        [
            "id",
            "machine_id",
            "gpu",
            "num_gpus",
            "gpu_ram_gb",
            "gpu_max_power_w",
            "price_per_hour",
            "reliability",
            "verification",
            "location",
            "known_good"
        ]
    );
    assert_eq!(first.get("known_good"), Some(&Value::Bool(false)));
    assert_eq!(first.get("gpu"), Some(&Value::str("RTX 5060 Ti")));
    assert_eq!(first.get("num_gpus"), Some(&Value::Int(1)));
    assert_eq!(first.get("gpu_ram_gb"), Some(&Value::Float(8.151)));
    assert_eq!(first.get("price_per_hour"), Some(&Value::Float(0.05)));
    assert_eq!(first.get("reliability"), Some(&Value::Float(0.999)));
    assert_eq!(first.get("verification"), Some(&Value::str("verified")));
    assert_eq!(first.get("location"), Some(&Value::str("Texas, US")));

    // --unverified includes offer 7, whose missing location is null.
    assert_eq!(search(&ctx, &["--unverified", "--json"]), 0);
    let (_, offers) = listed(&ctx);
    assert_eq!(ids(&offers), [8, 7, 16, 24]);
    assert_eq!(offers[1].get("location"), Some(&Value::Null));
}

#[test]
fn limit_caps_rows_and_sort_reorders_them() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(search(&ctx, &["--limit", "2", "--json"]), 0);
    let (result, offers) = listed(&ctx);
    assert_eq!(ids(&offers), [8, 16]);
    assert_eq!(result.get("matched"), Some(&Value::Int(3)));

    // Highest first; ties keep the cheapest first.
    assert_eq!(search(&ctx, &["--sort", "gpu-ram", "--json"]), 0);
    assert_eq!(ids(&listed(&ctx).1), [24, 16, 8]);
    assert_eq!(search(&ctx, &["--sort", "reliability", "--json"]), 0);
    assert_eq!(ids(&listed(&ctx).1), [8, 24, 16]);
    assert_eq!(search(&ctx, &["--sort", "price", "--json"]), 0);
    assert_eq!(ids(&listed(&ctx).1), [8, 16, 24]);

    // --interruptible reports and sorts by the minimum bid, as a launch prices it.
    assert_eq!(search(&ctx, &["--interruptible", "--json"]), 0);
    let offers = listed(&ctx).1;
    assert_eq!(offers[0].get("price_per_hour"), Some(&Value::Float(0.03)));

    for bad in ["0", "-3"] {
        assert_eq!(search(&ctx, &["--limit", bad]), 2, "{bad}");
        assert!(err(&ctx).contains("--limit must be at least 1"));
    }
    assert_eq!(search(&ctx, &["--num-gpus", "0"]), 2);
    assert!(err(&ctx).contains("--num-gpus must be at least 1"));
    assert_eq!(search(&ctx, &["--min-gpu-ram", "0"]), 2);
    assert!(err(&ctx).contains("--min-gpu-ram must be greater than 0"));
}

#[test]
fn the_table_fits_a_terminal_and_names_the_launch() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(
        search(&ctx, &["--gpu", "RTX 5060 Ti", "--min-gpu-ram", "15"]),
        0,
        "{}",
        err(&ctx)
    );
    let output = out(&ctx);
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(
        lines[..3],
        [
            "ID  Machine  GPU           N  GPU RAM  Pwr    $/hr   Rel.  Host      Location",
            "16  2        RTX 5060 Ti  x1  16.3 GB    ?  $0.090  99.5%  verified  Quebec, CA",
            "1 of 1 matching offer.",
        ]
    );
    assert!(lines
        .iter()
        .all(|line| line.chars().count() <= 80 || line.starts_with("Next:")));
    assert_eq!(
        lines[3],
        "Next: gpu run --gpu 'RTX 5060 Ti' --offer 16 --min-gpu-ram 15.0 --expire 30m --yes -- COMMAND (gpu job start takes the same flags; gpu up adds --mode container)"
    );
}

#[test]
fn a_vm_offer_names_the_vm_job_launch() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(
        search(
            &ctx,
            &[
                "--gpu",
                "RTX 5060 Ti",
                "--min-gpu-ram",
                "15",
                "--mode",
                "vm"
            ]
        ),
        0,
        "{}",
        err(&ctx)
    );
    let output = out(&ctx);
    let next = output.lines().find(|l| l.starts_with("Next:")).unwrap();
    assert_eq!(
        next,
        "Next: gpu run --gpu 'RTX 5060 Ti' --offer 16 --min-gpu-ram 15.0 --mode vm --expire 30m --yes -- COMMAND (gpu job start takes the same flags; gpu up adds --no-repo)"
    );
}

#[test]
fn a_listed_offer_passes_the_launch_offer_check_with_the_same_flags() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    let filters = ["--min-gpu-ram", "15", "--max-price", "0.5"];
    let mut args = filters.to_vec();
    args.extend(["--gpu", "RTX 5060 Ti", "--json"]);
    assert_eq!(search(&ctx, &args), 0, "{}", err(&ctx));
    let (_, offers) = listed(&ctx);
    assert_eq!(ids(&offers), [16]);
    let listed_query = queries(&runner).pop().unwrap();

    // gpu run and gpu job start are checked across processes in tests/job_flows.rs.
    let mut args = vec!["up", "--no-repo", "--mode", "container", "--expire", "2h"];
    args.extend(filters);
    args.extend([
        "--gpu",
        "RTX 5060 Ti",
        "--offer",
        "16",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(main(&ctx, &args), 0, "{}", err(&ctx));
    let object = dict(&out(&ctx));
    let result = object.get("result").unwrap().as_dict().unwrap();
    let request = result.get("request").unwrap().as_list().unwrap();
    assert_eq!(request[3], Value::str("16"));
    assert_eq!(result.get("price_per_hour"), Some(&Value::Float(0.09)));
    assert_eq!(result.get("gpu_ram_gb"), Some(&Value::Float(16.311)));
    // The launch searched exactly the listed query.
    assert_eq!(queries(&runner).pop().unwrap(), listed_query);
    // An offer the same flags exclude is not listed and not accepted.
    let code = main(
        &ctx,
        &[
            "up",
            "--no-repo",
            "--mode",
            "container",
            "--expire",
            "2h",
            "--gpu",
            "RTX 5060 Ti",
            "--min-gpu-ram",
            "15",
            "--max-price",
            "0.5",
            "--offer",
            "7",
            "--dry-run",
        ],
    );
    assert_eq!(code, 1);
    let error = err(&ctx);
    assert!(
        error.contains(
            "Offer 7 does not match the current search, and no recent gpu offers listing names it"
        ),
        "{error}"
    );
    assert!(
        error.contains("re-run gpu offers --provider vast with the same flags"),
        "{error}"
    );
    assert!(runner.argvs().iter().all(|argv| argv[1] == "search"));
}

#[test]
fn no_match_exits_like_the_launch_would() {
    let t = TestEnv::new();
    let runner = fake_vast();
    let ctx = t.ctx().runner(&runner).build();
    assert_eq!(search(&ctx, &["--gpu", "H100 SXM", "--json"]), 10);
    let object = dict(&out(&ctx));
    assert_eq!(object.get("ok"), Some(&Value::Bool(false)));
    // Offers exist, but all above --max-price.
    assert_eq!(
        search(&ctx, &["--gpu", "RTX 4090", "--max-price", "0.01"]),
        11
    );
    assert!(err(&ctx).contains("Offers exceed --max-price"));
}

#[test]
fn amd_catalogs_refuse_vast_flags() {
    let t = TestEnv::new();
    let ctx = t.ctx().runner(&FakeRunner::forbid()).build();
    let code = main(
        &ctx,
        &[
            "offers",
            "--provider",
            "runpod",
            "--gpu",
            "MI300X",
            "--limit",
            "3",
        ],
    );
    assert_eq!(code, 2);
    assert!(
        err(&ctx).contains("--gpu, --limit are Vast-only; AMD catalogs take only --provider."),
        "{}",
        err(&ctx)
    );
}

/// Another ask on offer 16's machine, with the same hardware.
const SIBLING: &str = r#"{"id": 17, "machine_id": 2, "gpu_name": "RTX 5060 Ti", "num_gpus": 1, "gpu_ram": 16311, "dph_total": 0.095, "min_bid": 0.05, "reliability": 0.995, "geolocation": "Quebec, CA", "verification": "verified"}"#;

/// Vast as firstmate measured it live: a broad search shows one offer per
/// machine, but which ask stands for a machine changes between searches;
/// `id=` filters return nothing; `machine_id=` returns all of a machine's
/// asks. The first broad search shows 16 for machine 2, later ones 17.
fn unstable_vast() -> Arc<FakeRunner> {
    let broad = std::sync::atomic::AtomicUsize::new(0);
    FakeRunner::new(move |cmd| match strs(&cmd.argv)[..] {
        ["vastai", "search", "offers", query, ..] => {
            let terms: Vec<&str> = query.split_whitespace().collect();
            if terms.iter().any(|t| t.starts_with("id=")) {
                return ok("[]");
            }
            let on_machine = terms.iter().any(|t| t.starts_with("machine_id="));
            let first = !on_machine && broad.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            let offers: Vec<&str> = OFFERS
                .iter()
                .copied()
                .chain([SIBLING])
                .filter(|offer| {
                    let id = crate::pyfmt::py_str(dict(offer).get("id").unwrap());
                    on_machine || id != if first { "17" } else { "16" }
                })
                .filter(|offer| {
                    let offer = dict(offer);
                    terms.iter().all(|term| satisfies(&offer, term))
                })
                .collect();
            ok(&format!("[{}]", offers.join(", ")))
        }
        _ => panic!("unexpected command: {:?}", cmd.argv),
    })
}

/// Pretend an earlier listing showed `offer` on `machine`.
fn remember(ctx: &crate::ctx::Ctx, offer: &str, machine: i64) {
    let path = crate::cache::dir(&ctx.env).join("vast_offer_machines.json");
    let mut record = dict(&std::fs::read_to_string(&path).unwrap());
    let at = Value::Int(ctx.clock.now().as_second());
    record.insert(offer, Value::List(vec![Value::Int(machine), at]));
    std::fs::write(path, crate::pyjson::dumps(&Value::Dict(record), None)).unwrap();
}

#[test]
fn a_listed_offer_is_found_on_its_machine_when_a_fresh_search_shows_another_id() {
    let t = TestEnv::new();
    let runner = unstable_vast();
    let ctx = t.ctx().runner(&runner).build();
    let up = [
        "up",
        "--no-repo",
        "--mode",
        "container",
        "--expire",
        "2h",
        "--gpu",
        "RTX 5060 Ti",
        "--min-gpu-ram",
        "15",
        "--dry-run",
        "--json",
    ];
    let launch = |extra: &[&str]| {
        let mut args = up.to_vec();
        args.extend_from_slice(extra);
        main(&ctx, &args)
    };
    assert_eq!(search(&ctx, &["--gpu", "RTX 5060 Ti", "--json"]), 0);
    let (_, offers) = listed(&ctx);
    assert_eq!(ids(&offers), [8, 16]);
    assert_eq!(offers[1].get("machine_id"), Some(&Value::Int(2)));

    // A fresh search now shows 17 for machine 2; 16 is found on the machine.
    assert_eq!(launch(&["--offer", "16"]), 0, "{}", out(&ctx));
    let object = dict(&out(&ctx));
    let result = object.get("result").unwrap().as_dict().unwrap();
    assert_eq!(
        result.get("request").unwrap().as_list().unwrap()[3],
        Value::str("16")
    );
    let searched = queries(&runner);
    assert!(searched[searched.len() - 2].ends_with(" gpu_name=RTX_5060_Ti gpu_ram>=15.0"));
    assert!(
        searched[searched.len() - 1].ends_with(" gpu_name=RTX_5060_Ti gpu_ram>=15.0 machine_id=2")
    );

    // On the machine, the same filters still apply and the failed ones are named.
    assert_eq!(launch(&["--offer", "16", "--max-price", "0.08"]), 11);
    let error = out(&ctx);
    assert!(
        error.contains("Offer 16 costs $0.090/hr, above --max-price 0.08"),
        "{error}"
    );
    assert!(
        error.contains("re-run gpu offers --provider vast"),
        "{error}"
    );
    assert_eq!(
        launch(&["--offer", "16", "--num-gpus", "2", "--reliability", "0.999"]),
        1
    );
    let error = out(&ctx);
    assert!(
        error.contains("Offer 16 does not match these flags: it has 1 GPUs, not --num-gpus 2; its reliability 0.995 is below 0.999"),
        "{error}"
    );
    // The listed 8 GB card gets the GPU RAM refusal.
    assert_eq!(launch(&["--offer", "8"]), 1);
    assert!(out(&ctx).contains("Offer 8 has 8.2 GB of GPU RAM, below --min-gpu-ram 15.0"));

    // The named ask is not shown, but its machine still has an offer that
    // meets every filter: that offer is launched and reported.
    remember(&ctx, "99", 2);
    assert_eq!(launch(&["--offer", "99"]), 0, "{}", out(&ctx));
    let object = dict(&out(&ctx));
    let result = object.get("result").unwrap().as_dict().unwrap();
    assert_eq!(result.get("offer_requested"), Some(&Value::Int(99)));
    assert_eq!(result.get("offer_id"), Some(&Value::Int(16)));
    // The dry run's create request names the cheaper matching ask, 16.
    assert_eq!(
        result.get("request").unwrap().as_list().unwrap()[3],
        Value::str("16")
    );
    let human: Vec<&str> = up.iter().copied().filter(|a| *a != "--json").collect();
    let mut args = human.clone();
    args.extend(["--offer", "99"]);
    assert_eq!(main(&ctx, &args), 0, "{}", err(&ctx));
    let output = out(&ctx);
    assert!(
        output.contains("Offer 99 is not shown on machine 2 now; using its offer 16 there, which matches the same flags."),
        "{output}"
    );
    assert_eq!(super::cli::dry_run_request(&output)[3], "16");
    // A named offer that is found keeps its ID in both fields.
    assert_eq!(launch(&["--offer", "17"]), 0, "{}", out(&ctx));
    let object = dict(&out(&ctx));
    let result = object.get("result").unwrap().as_dict().unwrap();
    assert_eq!(result.get("offer_requested"), Some(&Value::Int(17)));
    assert_eq!(result.get("offer_id"), Some(&Value::Int(17)));
    // A machine with no matching ask left.
    remember(&ctx, "98", 777);
    assert_eq!(launch(&["--offer", "98"]), 10);
    assert!(out(&ctx).contains(
        "Offer 98 is no longer offered on Vast: its machine 777 has no offer matching these flags"
    ));
    // An ID no recent search showed.
    assert_eq!(launch(&["--offer", "55"]), 1);
    assert!(out(&ctx).contains(
        "Offer 55 does not match the current search, and no recent gpu offers listing names it"
    ));
    assert!(runner.argvs().iter().all(|argv| argv[1] == "search"));
}

/// Vast prices an offer at the storage the search names (`--storage`, 5 GB
/// when omitted): `dph_total = dph_base + storage_cost * GB / 720`. Live
/// numbers from a VM offer: 0.1356/h at 5 GB, 0.1935/h at 130 GB.
fn storage_priced_vast() -> Arc<FakeRunner> {
    FakeRunner::new(|cmd| {
        let argv = &cmd.argv;
        if cmd.program() == "git" {
            return status(128);
        }
        assert_eq!(&argv[..3], ["vastai", "search", "offers"], "{argv:?}");
        let storage: f64 = argv
            .iter()
            .position(|a| a == "--storage")
            .map_or(5.0, |i| argv[i + 1].parse().unwrap());
        let total = 0.13333333333333333 + 0.3333333333333333 * storage / 720.0;
        ok(&format!(
            r#"[{{"id": 27722801, "machine_id": 47025, "gpu_name": "RTX 4070 Ti", "num_gpus": 1, "gpu_ram": 12282,
            "dph_total": {total}, "dph_base": 0.13333333333333333, "storage_cost": 0.3333333333333333,
            "reliability": 0.986, "disk_space": 286.8, "vms_enabled": true, "verification": "verified",
            "geolocation": "New York, US"}}]"#
        ))
    })
}

#[test]
fn offers_are_priced_at_the_disk_the_launch_rents() {
    for (extra, gb) in [
        (&["--mode", "vm"][..], 130.0),
        (&[][..], 20.0),
        (&["--mode", "vm", "--disk", "200"][..], 200.0),
    ] {
        let t = TestEnv::new();
        let runner = storage_priced_vast();
        let ctx = t.ctx().runner(&runner).build();
        let mut args = vec!["--gpu", "RTX 4070 Ti", "--json"];
        args.extend_from_slice(extra);
        assert_eq!(search(&ctx, &args), 0, "{}", err(&ctx));
        let (_, offers) = listed(&ctx);
        let price = number(&offers[0], "price_per_hour");
        let expected = 0.13333333333333333 + 0.3333333333333333 * gb / 720.0;
        assert!(
            (price - expected).abs() < 1e-9,
            "{extra:?}: {price} != {expected}"
        );
        let argv = runner.argvs().pop().unwrap();
        let at = argv
            .iter()
            .position(|a| a == "--storage")
            .expect("--storage");
        assert_eq!(argv[at + 1].parse::<f64>().unwrap(), gb, "{argv:?}");
    }
}

#[test]
fn a_vm_run_estimates_and_caps_at_the_real_hourly_price() {
    let t = TestEnv::new();
    let runner = storage_priced_vast();
    let ctx = t.ctx().runner(&runner).build();
    let project = t.root.join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("t.py"), "print(1)").unwrap();
    let flags = crate::testing::run_flags(
        &["--gpu", "RTX 4070 Ti", "--mode", "vm", "--dry-run"],
        &["python", "t.py"],
    );
    crate::run::run(&ctx, &flags, &crate::config::defaults(), &project).unwrap();
    let price = ctx.result_snapshot();
    let price = match price.get("price_per_hour") {
        Some(Value::Float(p)) => *p,
        other => panic!("{other:?}"),
    };
    assert!((price - 0.19351851851851853).abs() < 1e-9, "{price}");
    // A cap between the 5 GB and the 130 GB price refuses the VM: it would
    // really bill above the cap.
    let flags = crate::testing::run_flags(
        &[
            "--gpu",
            "RTX 4070 Ti",
            "--mode",
            "vm",
            "--dry-run",
            "--max-price",
            "0.15",
        ],
        &["python", "t.py"],
    );
    let error = crate::run::run(&ctx, &flags, &crate::config::defaults(), &project).unwrap_err();
    assert_eq!(error.exit_code(), 11, "{}", error.text());
}

/// `storage_priced_vast` with Vast's server-side price filter: an offer whose
/// price at the requested storage is above the query's `dph<=` is not listed.
fn price_filtering_vast() -> Arc<FakeRunner> {
    use crate::process::Runner as _;
    let inner = storage_priced_vast();
    FakeRunner::new(move |cmd| {
        let reply = inner.run(cmd)?;
        let Some(query) = cmd.argv.get(3) else {
            return Ok(reply);
        };
        let Some(cap) = query
            .split(' ')
            .find_map(|term| term.strip_prefix("dph<="))
            .map(|cap| cap.parse::<f64>().unwrap())
        else {
            return Ok(reply);
        };
        let offers = crate::pyjson::loads(&reply.stdout).unwrap();
        let kept: Vec<Value> = offers
            .as_list()
            .unwrap()
            .iter()
            .filter(|o| number(o.as_dict().unwrap(), "dph_total") <= cap)
            .cloned()
            .collect();
        ok(&crate::pyjson::dumps(&Value::List(kept), None))
    })
}

#[test]
fn job_start_accepts_the_price_gpu_offers_lists_as_its_cap() {
    let t = TestEnv::new();
    let runner = price_filtering_vast();
    let ctx = t.ctx().runner(&runner).build();
    let filters = ["--gpu", "RTX 4070 Ti", "--mode", "vm", "--max-price", "0.2"];
    let mut args = filters.to_vec();
    args.push("--json");
    assert_eq!(search(&ctx, &args), 0, "{}", err(&ctx));
    let (listed_result, offers) = listed(&ctx);
    let price = number(&offers[0], "price_per_hour");
    let cap = crate::pyfmt::float_repr(price);
    let project = t.root.join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("t.py"), "print(1)").unwrap();
    let flags = crate::testing::run_flags(
        &[
            "--yes",
            "--gpu",
            "RTX 4070 Ti",
            "--mode",
            "vm",
            "--dry-run",
            "--max-price",
            &cap,
        ],
        &["nvidia-smi"],
    );
    let run_ctx = t.ctx().runner(&runner).build();
    crate::run::start_job(&run_ctx, &flags, &crate::config::defaults(), &project)
        .unwrap_or_else(|e| panic!("cap {cap}: {}", e.text()));
    let result = run_ctx.result_snapshot();
    assert_eq!(result.get("price_per_hour"), Some(&Value::Float(price)));
    // The launch reports its query, and it is the listing's: no price term,
    // since gpu itself checks the cap on the price it reports.
    let listed_query = listed_result.get("query").and_then(Value::as_str).unwrap();
    assert!(!listed_query.contains("dph"), "{listed_query}");
    assert_eq!(
        result.get("query").and_then(Value::as_str),
        Some(listed_query)
    );
    // Both send the same search, whatever the cap: query, order and storage.
    let searches: Vec<Vec<String>> = runner
        .argvs()
        .into_iter()
        .filter(|a| a.get(1).map(String::as_str) == Some("search"))
        .collect();
    assert_eq!(searches.len(), 2, "{searches:?}");
    assert_eq!(searches[0], searches[1]);
}

#[test]
fn an_offer_reported_above_the_cap_is_never_rented() {
    let t = TestEnv::new();
    let runner = price_filtering_vast();
    let ctx = t.ctx().runner(&runner).build();
    let project = t.root.join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("t.py"), "print(1)").unwrap();
    // The VM's real price is 0.1935.../h; a cap just under it is refused.
    let flags = crate::testing::run_flags(
        &[
            "--yes",
            "--gpu",
            "RTX 4070 Ti",
            "--mode",
            "vm",
            "--max-price",
            "0.1935",
        ],
        &["nvidia-smi"],
    );
    let error =
        crate::run::start_job(&ctx, &flags, &crate::config::defaults(), &project).unwrap_err();
    assert_eq!(error.exit_code(), 11, "{}", error.text());
    // Nothing but searches: no create request.
    assert!(runner
        .argvs()
        .iter()
        .all(|a| a[0] == "git" || a[1] == "search"));
}

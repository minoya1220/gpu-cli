//! A scripted Vast account for launch tests: offers on separate machines,
//! each host failing (or not) in its own way. Every external call goes
//! through `FakeRunner`; nothing reaches Vast or SSH.
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::cli::RunFlags;
use crate::ctx::Clock;
use crate::ctx::Ctx;
use crate::error::Result;
use crate::process::{Cmd, Input};
use crate::pyjson::{self, Value};
use crate::testing::{self, FakeClock, FakeRunner, TestEnv};

/// How one host behaves once rented.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Host {
    /// Boots, runs the job and exits 0.
    Good,
    /// Stays `loading` and never answers SSH.
    NeverBoots,
    /// Boots, then closes SSH during the upload (exit 255).
    DropsUpload,
    /// Boots, but the upload takes this many seconds.
    SlowUpload(u32),
    /// Runs the job, which exits 7.
    JobFails,
    /// Boots and starts the job; every later SSH call fails, and the
    /// provider then lists the instance as exited.
    LostMidRun,
    /// Boots, but SSH drops during the upload and the destroy never sticks.
    DropsUploadAndDestroyFails,
    /// A VM host that loads the image and never starts the VM.
    StuckAfterLoad,
    /// Cannot pull the image: Vast reports the manifest is not found.
    BadImage,
    /// A VM host whose image download never finishes.
    StuckPull,
    /// Listed as loading twice, then gone from the account.
    Vanishes,
    /// Boot path: answers SSH, but its boot script never fetches the kit.
    BootStalls,
    /// Boot path: its boot script gives up before the command (as a failed
    /// download or a wrong commit would), so the job is a failed setup.
    BootFails,
}

#[derive(Default)]
pub(crate) struct State {
    /// Instance ID to the offer it was created from.
    pub(crate) created: BTreeMap<i64, i64>,
    pub(crate) destroyed: Vec<i64>,
    /// Instances that received the start request.
    pub(crate) started: Vec<i64>,
    pub(crate) searches: usize,
    /// The most instances ever live at once.
    pub(crate) max_live: usize,
    /// Seconds on the fake clock when each instance was created and destroyed.
    pub(crate) created_at: BTreeMap<i64, f64>,
    pub(crate) destroyed_at: BTreeMap<i64, f64>,
    /// Epoch seconds when each instance received the start request.
    pub(crate) started_epoch: BTreeMap<i64, i64>,
    /// How often each instance was listed.
    pub(crate) listed: BTreeMap<i64, usize>,
    /// Instances that received the code upload over SSH.
    pub(crate) uploads: Vec<i64>,
    /// Each instance's onstart script, as the create request sent it.
    pub(crate) onstart: BTreeMap<i64, String>,
    /// Boot path: how often each instance's job was checked, and the kit
    /// each instance fetched, as the kit server served it.
    pub(crate) boot_checks: BTreeMap<i64, usize>,
    pub(crate) kits: BTreeMap<i64, Vec<u8>>,
}

impl State {
    /// Instances created and not destroyed.
    pub(crate) fn live(&self) -> Vec<i64> {
        self.created
            .keys()
            .copied()
            .filter(|id| !self.destroyed.contains(id))
            .collect()
    }
}

/// An offer: its ID, machine, hourly price and how its host behaves.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Offer {
    pub(crate) id: i64,
    pub(crate) machine: i64,
    pub(crate) price: f64,
    pub(crate) host: Host,
    /// The GPU's power limit in watts (`gpu_max_power`); `None` omits it.
    pub(crate) power: Option<f64>,
}

impl Offer {
    pub(crate) fn power(self, watts: Option<f64>) -> Offer {
        Offer {
            power: watts,
            ..self
        }
    }
}

pub(crate) fn offer(id: i64, machine: i64, price: f64, host: Host) -> Offer {
    Offer {
        id,
        machine,
        price,
        host,
        power: Some(450.0),
    }
}

pub(crate) struct Fake {
    pub(crate) env: TestEnv,
    pub(crate) cwd: std::path::PathBuf,
    pub(crate) state: Arc<Mutex<State>>,
    pub(crate) runner: Arc<FakeRunner>,
    pub(crate) clock: Arc<FakeClock>,
    /// The kit server's directory, for the boot path.
    pub(crate) kits: std::path::PathBuf,
    /// `acme/widgets` at `main`, when the fake serves a repository.
    pub(crate) commit: String,
}

/// The kit an onstart script's starter fetches: its SHA-256, which names it.
pub(crate) fn kit_token(onstart: &str) -> Option<String> {
    let plain = testing::unpack_onstart(onstart);
    let at = plain.find("\ns=")? + 3;
    plain.get(at..at + 64).map(str::to_owned)
}

fn offer_json(o: &Offer) -> String {
    let power = o
        .power
        .map(|w| format!(r#","gpu_max_power":{}"#, crate::pyfmt::float_repr(w)))
        .unwrap_or_default();
    format!(
        r#"{{"id":{},"machine_id":{},"gpu_name":"RTX 4090","dph_total":{},"num_gpus":1,"gpu_ram":24564{power},"reliability":0.99,"geolocation":"Region {}, ZZ","verification":"verified","disk_space":100}}"#,
        o.id,
        o.machine,
        crate::pyfmt::float_repr(o.price),
        o.machine
    )
}

fn instance_of(cmd: &Cmd) -> Option<i64> {
    cmd.argv
        .iter()
        .find_map(|a| a.strip_prefix("vast-").and_then(|id| id.parse().ok()))
}

impl Fake {
    pub(crate) fn new(offers: &[Offer]) -> Fake {
        Fake::build(offers, false)
    }

    /// A fake that also serves `acme/widgets` from a local repository (for
    /// `--source-repo`) and has a kit server directory, for the boot path.
    pub(crate) fn with_repo(offers: &[Offer]) -> Fake {
        Fake::build(offers, true)
    }

    fn build(offers: &[Offer], repo: bool) -> Fake {
        use crate::process::Runner;
        let env = TestEnv::new();
        let (git, commit) = if repo {
            let (bare, _, main) = crate::source::tests::bare(&env.root);
            (Some(crate::source::tests::runner(&bare)), main)
        } else {
            (None, String::new())
        };
        let kits = env.root.join("kits");
        let kit_dir = kits.clone();
        let cwd = env.root.join("project");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(cwd.join("train.py"), "print('hi')").unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        let clock = FakeClock::at("2026-11-07T12:00:00Z".parse().unwrap());
        let offers = offers.to_vec();
        let shared = state.clone();
        let time = clock.clone();
        let runner = FakeRunner::new(move |cmd| {
            let mut state = shared.lock().unwrap();
            let host = |state: &State, id: i64| {
                let offer = state.created[&id];
                offers.iter().find(|o| o.id == offer).unwrap().host
            };
            match cmd.program() {
                "git" | "env" if cmd.argv.iter().any(|a| a == "git") => match &git {
                    Some(git) => git.run(cmd),
                    None => testing::status(128),
                },
                "vastai" => match (cmd.argv[1].as_str(), cmd.argv[2].as_str()) {
                    ("search", "offers") => {
                        state.searches += 1;
                        let rows: Vec<String> = offers.iter().map(offer_json).collect();
                        testing::ok(&format!("[{}]", rows.join(",")))
                    }
                    ("create", "instance") => {
                        let offer: i64 = cmd.argv[3].parse().unwrap();
                        let id = 1000 + state.created.len() as i64 + 1;
                        state.created.insert(id, offer);
                        if let Some(at) = cmd.argv.iter().position(|a| a == "--onstart-cmd") {
                            state.onstart.insert(id, cmd.argv[at + 1].clone());
                        }
                        state.created_at.insert(id, time.elapsed());
                        state.max_live = state.max_live.max(state.live().len());
                        testing::ok(&format!(r#"{{"success":true,"new_contract":{id}}}"#))
                    }
                    ("show", "instances") => {
                        let live = state.live();
                        for id in &live {
                            *state.listed.entry(*id).or_default() += 1;
                        }
                        let rows: Vec<String> = live
                            .into_iter()
                            .filter(|id| host(&state, *id) != Host::Vanishes || state.listed[id] <= 2)
                            .map(|id| match host(&state, id) {
                                Host::NeverBoots => {
                                    format!(r#"{{"id":{id},"actual_status":"loading"}}"#)
                                }
                                Host::StuckAfterLoad => format!(
                                    r#"{{"id":{id},"actual_status":"created","status_msg":"Successfully loaded docker.io/vastai/kvm:cuda-12.8.1-auto","image_uuid":"docker.io/vastai/kvm:cuda-12.8.1-auto"}}"#
                                ),
                                Host::StuckPull => format!(
                                    r#"{{"id":{id},"actual_status":"loading","status_msg":"491bb8f50d39: Verifying Checksum","image_uuid":"docker.io/vastai/kvm:cuda-12.8.1-auto"}}"#
                                ),
                                Host::Vanishes => {
                                    format!(r#"{{"id":{id},"actual_status":"loading"}}"#)
                                }
                                Host::BadImage => format!(
                                    r#"{{"id":{id},"actual_status":"loading","status_msg":"Error response from daemon: manifest for acme/missing:1 not found: manifest unknown"}}"#
                                ),
                                Host::LostMidRun if state.started.contains(&id) => format!(
                                    r#"{{"id":{id},"actual_status":"exited","intended_status":"stopped"}}"#
                                ),
                                _ => format!(
                                    r#"{{"id":{id},"actual_status":"running","ssh_host":"h{id}","ssh_port":22}}"#
                                ),
                            })
                            .collect();
                        testing::ok(&format!("[{}]", rows.join(",")))
                    }
                    ("destroy", "instance") => {
                        let id: i64 = cmd.argv[3].parse().unwrap();
                        if host(&state, id) == Host::DropsUploadAndDestroyFails {
                            return testing::status(1);
                        }
                        if !state.destroyed.contains(&id) {
                            state.destroyed.push(id);
                            state.destroyed_at.insert(id, time.elapsed());
                        }
                        testing::ok("")
                    }
                    _ => panic!("unexpected {:?}", cmd.argv),
                },
                "ssh" => {
                    let id = instance_of(cmd).expect("ssh names an instance alias");
                    assert!(!state.destroyed.contains(&id), "ssh to destroyed {id}");
                    let host = host(&state, id);
                    let remote = cmd.argv.last().unwrap();
                    if host == Host::LostMidRun && state.started.contains(&id) {
                        return testing::status(255);
                    }
                    if remote == "true" {
                        return testing::ok("");
                    }
                    if remote == "nvidia-smi -L" {
                        return testing::ok("GPU 0: NVIDIA GeForce RTX 4090 (UUID: GPU-0)\n");
                    }
                    if matches!(&cmd.stdin, Input::Text(t) if t.starts_with("GPU_EXPIRE_SOURCE=")) {
                        return testing::ok(r#"{"status":"armed","deadline":2000000000}"#);
                    }
                    if let Input::File(_) = &cmd.stdin {
                        state.uploads.push(id);
                        return match host {
                            Host::DropsUpload | Host::DropsUploadAndDestroyFails => {
                                testing::status(255)
                            }
                            Host::SlowUpload(seconds) => {
                                time.sleep(seconds.into());
                                testing::ok("")
                            }
                            _ => testing::ok(""),
                        };
                    }
                    // The boot path's check: the instance's boot script fetched
                    // its kit once (as the kit server serves it) and started
                    // the job, or gave up on it.
                    if remote.starts_with("bash -s -- boot ") {
                        assert!(
                            matches!(&cmd.stdin, Input::Text(t) if t.contains("GPU_RUN_SOURCE="))
                        );
                        *state.boot_checks.entry(id).or_default() += 1;
                        if host == Host::BootStalls {
                            return testing::ok("waiting\n");
                        }
                        if !state.kits.contains_key(&id) {
                            let token = kit_token(&state.onstart[&id]).expect("a boot starter");
                            let kit = kit_dir.join(format!("{token}.tgz"));
                            let Ok(bytes) = std::fs::read(&kit) else {
                                return testing::ok("failed\n");
                            };
                            std::fs::remove_file(&kit).unwrap();
                            state.kits.insert(id, bytes);
                        }
                        if host == Host::BootFails {
                            return testing::ok("failed\n");
                        }
                        if !state.started.contains(&id) {
                            state.started.push(id);
                            let now = crate::run::timings::epoch(time.now()).round() as i64;
                            state.started_epoch.insert(id, now);
                        }
                        return testing::ok("started\n");
                    }
                    // A VM's start payload opens with its PATH line.
                    if matches!(&cmd.stdin, Input::Text(t) if t.contains("GPU_RUN_SOURCE=")) {
                        assert!(!state.started.contains(&id), "started twice on {id}");
                        state.started.push(id);
                        let now = crate::run::timings::epoch(time.now()).round() as i64;
                        state.started_epoch.insert(id, now);
                        return testing::ok("started\n");
                    }
                    if remote.contains(" status ") {
                        if host == Host::BootFails {
                            return testing::ok("setup\t1\t0\t12\n");
                        }
                        let code = if host == Host::JobFails { 7 } else { 0 };
                        return testing::ok(&format!("job\t{code}\t0\t12\n"));
                    }
                    if remote.contains(" stop ") {
                        return testing::ok("");
                    }
                    if remote.contains(" times ") {
                        // Setup finished and the command started when the start
                        // request arrived; it ended by the time anyone asks.
                        let start = state.started_epoch.get(&id).copied().unwrap_or_default();
                        let end = crate::run::timings::epoch(time.now()).round() as i64;
                        return testing::ok(&format!(
                            "setup_ready {start}\ncommand_started {start}\ncommand_finished {end}\n"
                        ));
                    }
                    if remote.starts_with("dd ") {
                        std::fs::write(cmd.stdout_file.as_ref().unwrap(), b"hello world\n")
                            .unwrap();
                        return testing::ok("");
                    }
                    if remote.starts_with("tar -C ") {
                        write_outputs(cmd.stdout_file.as_ref().unwrap());
                        return testing::ok("");
                    }
                    panic!("unexpected SSH {:?}", cmd.argv);
                }
                _ => panic!("unexpected tool {:?}", cmd.argv),
            }
        });
        Fake {
            env,
            cwd,
            state,
            runner,
            clock,
            kits,
            commit,
        }
    }

    /// A JSON-mode context on this fake's runner and clock, with `config` written.
    pub(crate) fn ctx(&self, config: &str) -> Ctx {
        let dir = self.env.config.join("gpu");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), config).unwrap();
        self.env
            .ctx()
            .runner(&self.runner)
            .clock(&self.clock)
            .build()
            .for_command(true)
    }

    /// As `ctx`, with clones made under the test's own directory and, with
    /// `kit_server`, the kit server the MCP server configures for the boot path.
    pub(crate) fn repo_ctx(&self, config: &str, kit_server: bool) -> Ctx {
        let dir = self.env.config.join("gpu");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), config).unwrap();
        let tmp = self.env.root.join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let mut vars = self.env.env().with("TMPDIR", tmp.to_string_lossy());
        if kit_server {
            vars = vars
                .with(crate::run::boot::KIT_DIR_ENV, self.kits.to_string_lossy())
                .with(
                    crate::run::boot::KIT_URL_ENV,
                    "https://kits.example.com/job-kit",
                );
        }
        self.env
            .ctx()
            .env(vars)
            .runner(&self.runner)
            .clock(&self.clock)
            .build()
            .for_command(true)
    }

    /// `gpu run` (or `gpu job start` when `detached`) with these flags.
    pub(crate) fn run(&self, ctx: &Ctx, flags: &RunFlags, detached: bool) -> (Result<()>, Value) {
        let cfg = crate::config::load_config(&ctx.env).unwrap();
        let outcome = if detached {
            crate::run::start_job(ctx, flags, &cfg, &self.cwd)
        } else {
            crate::run::run(ctx, flags, &cfg, &self.cwd)
        };
        let envelope = crate::output::envelope(ctx, "run", &outcome);
        (outcome, envelope)
    }

    pub(crate) fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

/// `gpu run` flags for an RTX 4090 with `--yes`, plus `extra`.
pub(crate) fn flags(extra: &[&str]) -> RunFlags {
    let mut options = vec!["--gpu", "RTX 4090", "--yes", "--timeout", "60"];
    options.extend_from_slice(extra);
    testing::run_flags(&options, &["python", "train.py"])
}

fn write_outputs(path: &Path) {
    let mut tar = tar::Builder::new(std::fs::File::create(path).unwrap());
    let mut header = tar::Header::new_gnu();
    header.set_size(6);
    header.set_mode(0o600);
    header.set_cksum();
    tar.append_data(&mut header, "outputs/result.txt", &b"result"[..])
        .unwrap();
    tar.finish().unwrap();
}

/// The `result` object of an envelope.
pub(crate) fn result(envelope: &Value) -> &pyjson::Dict {
    envelope.get("result").and_then(Value::as_dict).unwrap()
}

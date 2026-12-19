use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use jiff::Timestamp;

use crate::ctx::{Clock, Console, Ctx, Env, Ui};
use crate::process::{Cmd, Output, RunError, Runner};
use crate::pyjson::{self, Dict, Value};

/// Neutral fixture identity, separate from production defaults.
pub fn fixture_config() -> Dict {
    let mut cfg = crate::config::defaults();
    cfg.insert("owner", Value::str("sampleuser"));
    cfg.insert("git_name", Value::str("sampleuser"));
    cfg.insert("git_email", Value::str("sampleuser@example.invalid"));
    cfg
}

/// Setup-complete GCP configuration shared with binary test fixtures.
pub fn gcp_config(zone: Option<&str>, runtime: Option<&str>) -> Dict {
    let mut config = dict(include_str!("../tests/common/gcp_setup.json"));
    let mut gcp = config.get("gcp").unwrap().as_dict().unwrap().clone();
    for (key, value) in [("zone", zone), ("runtime", runtime)] {
        if let Some(value) = value {
            gcp.insert(key, Value::str(value));
        }
    }
    config.insert("gcp", Value::Dict(gcp));
    config
}

/// Shared run-flag defaults; callers supply only the options/argv they vary.
pub fn run_flags(options: &[&str], command: &[&str]) -> crate::cli::RunFlags {
    use clap::Parser;
    let mut argv = vec!["gpu", "run", "--gpu", "T4", "--expire", "30m"];
    argv.extend_from_slice(options);
    argv.push("--");
    argv.extend_from_slice(command);
    match crate::cli::Cli::parse_from(argv).command.unwrap() {
        crate::cli::Command::Run(flags) => flags,
        _ => unreachable!(),
    }
}

/// The key gpu uses when `ssh_key` is unset.
pub fn default_ssh_key() -> crate::ssh_key::SshKey {
    crate::ssh_key::SshKey::from_config(&Dict::new(), &Env::default()).unwrap()
}

/// Write the complete configuration fixture with isolated directory setup.
pub fn write_config(env: &TestEnv, config: &Dict) {
    let path = crate::config::config_path(&env.env());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, pyjson::dumps(&Value::Dict(config.clone()), None)).unwrap();
}

/// Seed a setup-complete test's offline facts, not the production catalog.
pub fn tpu_facts(ctx: &Ctx) {
    let data = dict(include_str!("../tests/common/tpu_facts.json"));
    for name in ["tpu-catalog-test-project.json", "tpu-sku-facts.json"] {
        if crate::cache::read_json(ctx, name, i64::MAX).is_none() {
            crate::cache::write_json(ctx, name, data.clone());
        }
    }
}

/// Fixed wizard data for tests which do not need asynchronous call tracking.
#[derive(Default)]
pub struct OfferFixture {
    rows: Vec<Dict>,
}
impl OfferFixture {
    pub fn one(id: i64) -> Self {
        let mut row = Dict::new();
        row.insert("id", Value::Int(id));
        row.insert("gpu_name", Value::str(""));
        Self { rows: vec![row] }
    }
}
impl crate::wizard::Search for OfferFixture {
    fn offers(&self, _: &str, gpu: Option<&str>) -> crate::error::Result<Vec<Dict>> {
        let mut rows = self.rows.clone();
        for row in &mut rows {
            row.insert("gpu_name", Value::str(gpu.unwrap_or_default()));
        }
        Ok(rows)
    }
    fn stats(&self, _: &str) -> crate::error::Result<crate::vast::offers::Stats> {
        Ok(Default::default())
    }
}

type Handler = Box<dyn Fn(&Cmd) -> Result<Output, RunError> + Send + Sync>;

/// Answers commands with a handler and records them. A handler panics on a
/// command it does not expect, which fails the test.
pub struct FakeRunner {
    handler: Handler,
    calls: Mutex<Vec<Cmd>>,
}

impl FakeRunner {
    pub fn new(
        handler: impl Fn(&Cmd) -> Result<Output, RunError> + Send + Sync + 'static,
    ) -> Arc<FakeRunner> {
        Arc::new(FakeRunner {
            handler: Box::new(handler),
            calls: Mutex::new(Vec::new()),
        })
    }

    /// Fails the test on any command.
    pub fn forbid() -> Arc<FakeRunner> {
        FakeRunner::new(|cmd| panic!("unexpected command: {:?}", cmd.argv))
    }

    pub fn calls(&self) -> Vec<Cmd> {
        self.calls.lock().unwrap().clone()
    }

    pub fn argvs(&self) -> Vec<Vec<String>> {
        self.calls().into_iter().map(|c| c.argv).collect()
    }
}

impl Runner for FakeRunner {
    fn run(&self, cmd: &Cmd) -> Result<Output, RunError> {
        self.calls.lock().unwrap().push(cmd.clone());
        (self.handler)(cmd)
    }

    /// Recorded and shown to the handler, never started: no test launches a
    /// real background process.
    fn spawn_detached(&self, cmd: &Cmd, _log: &std::path::Path) -> Result<u32, RunError> {
        self.calls.lock().unwrap().push(cmd.clone());
        (self.handler)(cmd).map(|_| 4242)
    }

    fn exec(&self, argv: &[String]) -> String {
        self.calls.lock().unwrap().push(Cmd::new(argv));
        "exec is not available in tests".into()
    }
}

/// Monotonic time that only moves when something sleeps.
pub struct FakeClock {
    elapsed: Mutex<f64>,
    start: Timestamp,
}

impl FakeClock {
    pub fn at(start: Timestamp) -> Arc<FakeClock> {
        Arc::new(FakeClock {
            elapsed: Mutex::new(0.0),
            start,
        })
    }

    pub fn now_real() -> Arc<FakeClock> {
        FakeClock::at(Timestamp::now())
    }

    pub fn elapsed(&self) -> f64 {
        *self.elapsed.lock().unwrap()
    }
}

impl Clock for FakeClock {
    fn monotonic(&self) -> f64 {
        self.elapsed()
    }

    fn sleep(&self, seconds: f64) {
        *self.elapsed.lock().unwrap() += seconds;
    }

    fn now(&self) -> Timestamp {
        let nanos = (self.elapsed() * 1e9) as i64;
        self.start
            .checked_add(jiff::Span::new().nanoseconds(nanos))
            .unwrap()
    }
}

/// Fresh HOME, XDG directories and an empty PATH directory per test.
pub struct TestEnv {
    _dir: tempfile::TempDir,
    pub root: PathBuf,
    pub home: PathBuf,
    pub cache: PathBuf,
    pub config: PathBuf,
    pub state: PathBuf,
    pub bin: PathBuf,
}

impl TestEnv {
    pub fn new() -> TestEnv {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let [home, cache, config, state, bin] =
            ["home", "cache", "config", "state", "bin"].map(|d| {
                let path = root.join(d);
                std::fs::create_dir(&path).unwrap();
                path
            });
        TestEnv {
            _dir: dir,
            root,
            home,
            cache,
            config,
            state,
            bin,
        }
    }

    pub fn env(&self) -> Env {
        Env::default()
            .with("HOME", self.home.to_string_lossy())
            .with("XDG_CACHE_HOME", self.cache.to_string_lossy())
            .with("XDG_CONFIG_HOME", self.config.to_string_lossy())
            .with("XDG_STATE_HOME", self.state.to_string_lossy())
            .with("PATH", self.bin.to_string_lossy())
            .with("TZ", "UTC")
    }

    /// An executable stub on this test's PATH.
    pub fn executable(&self, name: &str, body: &str) -> PathBuf {
        let path = self.bin.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    pub fn history_path(&self) -> PathBuf {
        self.state.join("gpu").join("history.json")
    }

    pub fn ctx(&self) -> CtxBuilder {
        CtxBuilder {
            env: self.env(),
            runner: FakeRunner::forbid(),
            clock: FakeClock::now_real(),
            input: None,
            interactive: false,
            ui: Vec::new(),
        }
    }
}

pub struct CtxBuilder {
    pub env: Env,
    runner: Arc<FakeRunner>,
    clock: Arc<FakeClock>,
    input: Option<Vec<String>>,
    interactive: bool,
    ui: Vec<Vec<u8>>,
}

impl CtxBuilder {
    pub fn runner(mut self, runner: &Arc<FakeRunner>) -> Self {
        self.runner = runner.clone();
        self
    }

    pub fn clock(mut self, clock: &Arc<FakeClock>) -> Self {
        self.clock = clock.clone();
        self
    }

    /// Lines answering prompts; without this, any prompt fails the test.
    pub fn input(mut self, lines: &[&str]) -> Self {
        self.input = Some(lines.iter().map(|s| s.to_string()).collect());
        self
    }

    pub fn interactive(mut self, on: bool) -> Self {
        self.interactive = on;
        self
    }

    /// Key bytes for each picker the command opens, in order.
    pub fn pickers(mut self, keys: &[&str]) -> Self {
        self.ui = keys.iter().map(|k| k.as_bytes().to_vec()).collect();
        self
    }

    pub fn env(mut self, env: Env) -> Self {
        self.env = env;
        self
    }

    pub fn build(self) -> Ctx {
        let input = self
            .input
            .as_ref()
            .map(|lines| lines.iter().map(String::as_str).collect());
        Ctx::new(
            Arc::new(self.env),
            self.runner,
            self.clock,
            Arc::new(Console::buffer(input, self.interactive)),
            Arc::new(Ui::scripted(&self.ui)),
        )
    }
}

pub fn out(ctx: &Ctx) -> String {
    ctx.console.take_out()
}

pub fn err(ctx: &Ctx) -> String {
    ctx.console.take_err()
}

pub fn argv(parts: &[&str]) -> Vec<String> {
    std::iter::once("gpu")
        .chain(parts.iter().copied())
        .map(String::from)
        .collect()
}

/// Run the CLI; the exit status.
pub fn main(ctx: &Ctx, parts: &[&str]) -> i32 {
    crate::main_with(&argv(parts), ctx)
}

pub fn json(text: &str) -> Value {
    pyjson::loads(text).unwrap_or_else(|e| panic!("invalid JSON in test: {e}: {text}"))
}

pub fn dict(text: &str) -> Dict {
    match json(text) {
        Value::Dict(d) => d,
        other => panic!("not an object: {other:?}"),
    }
}

pub fn dicts(text: &str) -> Vec<Dict> {
    match json(text) {
        Value::List(items) => items
            .into_iter()
            .map(|i| i.as_dict().cloned().unwrap())
            .collect(),
        other => panic!("not a list: {other:?}"),
    }
}

pub fn ok(stdout: &str) -> Result<Output, RunError> {
    Ok(Output::ok(stdout))
}

pub fn status(code: i32) -> Result<Output, RunError> {
    Ok(Output::status(code))
}

pub fn strs(argv: &[String]) -> Vec<&str> {
    argv.iter().map(String::as_str).collect()
}

pub fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// An onstart script as the instance runs it: unwrapped when it was sent
/// gzip+base64 for Vast's length limit.
pub fn unpack_onstart(script: &str) -> String {
    if let Some(rest) = script
        .lines()
        .nth(1)
        .and_then(|l| l.strip_prefix("bash -c \"$(echo "))
    {
        let packed = rest.split(" | ").next().unwrap();
        decode_packed(packed)
    } else {
        script.into()
    }
}

/// Decode gzip+base64 with the same tools the instance uses.
pub fn decode_packed(packed: &str) -> String {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("sh")
        .args(["-c", "base64 -d | gunzip"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{packed}\n").as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

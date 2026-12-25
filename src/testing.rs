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
            .with("VAST_API_KEY", VAST_KEY)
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

/// The sentinel Vast key every test context carries; no real key is ever read.
pub const VAST_KEY: &str = "sentinel-vast-key-0123456789";

/// A Vast API request as the transport handed it to curl.
#[derive(Debug, Clone, PartialEq)]
pub struct VastCall {
    pub method: String,
    /// The path and query after `https://console.vast.ai`.
    pub path: String,
    pub body: Option<Value>,
    /// The bearer key, when one was sent.
    pub key: Option<String>,
}

impl VastCall {
    /// `METHOD /path/`, without the query, to match on.
    pub fn route(&self) -> String {
        let path = self.path.split('?').next().unwrap_or_default();
        format!("{} {path}", self.method)
    }

    /// The body field `key`, which the request must have.
    pub fn field(&self, key: &str) -> &Value {
        self.body
            .as_ref()
            .and_then(|body| body.get(key))
            .unwrap_or_else(|| panic!("{} has no body field {key}", self.route()))
    }
}

/// The Vast call `cmd` is, read from the curl config on its stdin; `None`
/// for any other command.
pub fn vast_call(cmd: &Cmd) -> Option<VastCall> {
    let crate::process::Input::Text(config) = &cmd.stdin else {
        return None;
    };
    if cmd.program() != "curl" {
        return None;
    }
    let mut call = VastCall {
        method: String::new(),
        path: String::new(),
        body: None,
        key: None,
    };
    for line in config.lines() {
        let (name, value) = line.split_once(" = ").unwrap();
        let quoted = value.strip_prefix('"').and_then(|v| v.strip_suffix('"'));
        let mut value = String::new();
        let mut chars = quoted.unwrap().chars();
        while let Some(c) = chars.next() {
            value.push(if c == '\\' { chars.next().unwrap() } else { c });
        }
        match name {
            "url" => call.path = value.strip_prefix("https://console.vast.ai")?.to_string(),
            "request" => call.method = value,
            "data-binary" => call.body = Some(json(&value)),
            "header" => {
                if let Some(key) = value.strip_prefix("Authorization: Bearer ") {
                    call.key = Some(key.to_string());
                }
            }
            _ => {}
        }
    }
    (!call.path.is_empty()).then_some(call)
}

/// Every Vast call `runner` saw, in order.
pub fn vast_calls(runner: &FakeRunner) -> Vec<VastCall> {
    runner.calls().iter().filter_map(vast_call).collect()
}

/// The Vast calls `runner` saw whose route starts with `prefix`, such as
/// `"PUT /api/v0/asks/"` for creates.
pub fn routed(runner: &FakeRunner, prefix: &str) -> Vec<VastCall> {
    vast_calls(runner)
        .into_iter()
        .filter(|call| call.route().starts_with(prefix))
        .collect()
}

/// The bodies of the offer searches `runner` saw, in order.
pub fn searches(runner: &FakeRunner) -> Vec<Value> {
    routed(runner, "POST /api/v0/bundles/")
        .into_iter()
        .map(|call| call.body.unwrap())
        .collect()
}

/// The filters of an offer search body: everything but its order, price
/// type, limit and disk.
pub fn filters(body: &Value) -> Dict {
    let skip = ["order", "type", "limit", "allocated_storage"];
    body.as_dict()
        .unwrap()
        .iter()
        .filter(|(key, _)| !skip.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// The filters gpu's offer query `query` sends.
pub fn query_filters(query: &str) -> Dict {
    filters(&Value::Dict(
        crate::vast::search_body(query, false, "1").unwrap(),
    ))
}

/// The offer a `--json` dry run's `request` would rent.
pub fn request_offer(result: &Dict) -> String {
    let request = result.get("request").expect("a request");
    crate::vast::CreateRequest::from_value(request)
        .expect("a create request")
        .offer
}

/// What a fake matches a command on: `[METHOD, /path/]` for a Vast call,
/// without the query; otherwise its argv.
pub fn words(cmd: &Cmd) -> Vec<String> {
    match vast_call(cmd) {
        Some(call) => {
            let route = call.route();
            let (method, path) = route.split_once(' ').unwrap();
            vec![method.to_string(), path.to_string()]
        }
        None => cmd.argv.clone(),
    }
}

/// curl's output for an HTTP reply: the body, then the status that
/// `--write-out` appends.
pub fn http(status: u16, body: &str) -> Result<Output, RunError> {
    Ok(Output::ok(format!("{body}\n{status}")))
}

/// Vast's reply to any call made with a wrong or revoked key: a 404, not a 401.
pub fn wrong_key() -> Result<Output, RunError> {
    http(
        404,
        r#"{"success":false,"error":"auth_error","msg":"Invalid user key"}"#,
    )
}

/// `GET /api/v0/ssh/` answered with one row per `(public_key, deleted_at)`,
/// both written as JSON.
pub fn ssh_keys_reply(keys: &[(&str, &str)]) -> Result<Output, RunError> {
    let rows: Vec<String> = keys
        .iter()
        .enumerate()
        .map(|(n, (key, deleted))| {
            format!(
                r#"{{"id":{n},"user_id":1,"default":null,"public_key":{key},"private_key":null,"created_at":1700000000.5,"deleted_at":{deleted}}}"#
            )
        })
        .collect();
    http(200, &format!("[{}]", rows.join(",")))
}

/// One page of `GET /api/v1/instances/` holding `rows`, a JSON list.
pub fn instances_page(rows: &str) -> Result<Output, RunError> {
    http(
        200,
        &format!(r#"{{"instances": {rows}, "next_token": null}}"#),
    )
}

/// `POST /api/v0/bundles/` answered with `offers`, a JSON list.
pub fn offers_reply(offers: &str) -> Result<Output, RunError> {
    http(200, &format!(r#"{{"offers": {offers}}}"#))
}

pub fn strs(argv: &[String]) -> Vec<&str> {
    argv.iter().map(String::as_str).collect()
}

pub fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

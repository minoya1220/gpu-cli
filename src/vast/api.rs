//! Vast's REST API, reached with curl. The account key reaches curl on stdin
//! and never appears in argv, output, errors, caches or logs. Every reply
//! becomes one `Reply` before anything reads it, and `outcome` is the one
//! place that turns an HTTP status or Vast error body into an `Error`.
use std::path::PathBuf;

use crate::ctx::{Ctx, Env};
use crate::error::{Error, ExitCode, Result};
use crate::process::{Cmd, Input, RunError};
use crate::pyfmt::py_str;
use crate::pyjson::{self, Dict, Value};

const BASE: &str = "https://console.vast.ai";
/// The longest one HTTPS exchange may take. Create gets longer, as the
/// vastai CLI gave it, because a create cut short leaves an instance
/// unverified; every other call can be retried within its caller's deadline.
const REQUEST_SECONDS: f64 = 30.0;
const CREATE_SECONDS: f64 = 120.0;
/// The vastai CLI's retry policy: three attempts, 0.15 s apart, growing 1.5x.
const ATTEMPTS: usize = 3;
const FIRST_PAUSE: f64 = 0.15;
/// The pause before retrying a 429 that names no usable `retry_after`: what
/// Vast asked for in a live reply. The limit is shared by everything that
/// uses the account, so a faster retry also hurts other running jobs.
const RATE_LIMIT_PAUSE: f64 = 3.0;
/// A longer `retry_after` than this is not believed.
const MAX_RETRY_AFTER: f64 = 3600.0;
/// Vast returns at most 25 instances a page; 40 pages is 1000 instances.
const PAGE_SIZE: usize = 25;
const MAX_PAGES: usize = 40;

/// Where the vastai CLI keeps the key `vastai set api-key` saves.
pub(crate) fn key_file(env: &Env) -> PathBuf {
    env.xdg("XDG_CONFIG_HOME", ".config")
        .join("vastai/vast_api_key")
}

/// The account key, looked up as the vastai CLI does: `VAST_API_KEY`, else
/// the saved key file. `None` when neither holds one.
pub(crate) fn api_key(env: &Env) -> Result<Option<String>> {
    let key = match env.get("VAST_API_KEY").filter(|key| !key.is_empty()) {
        Some(key) => key.to_string(),
        None => match std::fs::read_to_string(key_file(env)) {
            Ok(text) => text.trim().to_string(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(not_set_up("The Vast API key file is not readable")),
        },
    };
    if key.is_empty() {
        return Ok(None);
    }
    // The key goes into a quoted curl config line, so anything that could
    // end the quote or the line is refused instead of escaped.
    if !key
        .bytes()
        .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
    {
        return Err(not_set_up("The Vast API key is malformed"));
    }
    Ok(Some(key))
}

/// How to give gpu a working key, in the order `api_key` looks.
pub(crate) const KEY_REMEDY: &str =
    "Set VAST_API_KEY, which wins when set, or save the key in ~/.config/vastai/vast_api_key";

fn not_set_up(summary: &str) -> Error {
    Error::status(ExitCode::NotSetup, format!("{summary}. {KEY_REMEDY}"))
        .next("gpu setup --provider vast")
}

/// One request gpu makes of Vast. Instance and offer IDs are digits, so a
/// path can never leave the API.
pub(crate) enum Call<'a> {
    /// `POST /api/v0/bundles/`: an offer search. Public, like the CLI's.
    Search(&'a Dict),
    /// `GET /api/v1/instances/`: one page of the account's instances.
    Instances { after: Option<&'a str> },
    /// `PUT /api/v0/asks/{offer}/`: rent an offer.
    Create { offer: &'a str, body: &'a Dict },
    /// `DELETE /api/v0/instances/{id}/`.
    Destroy(&'a str),
    /// `PUT /api/v0/instances/{id}/` with `{"state": "stopped"}`.
    Stop(&'a str),
    /// `GET /api/v0/ssh/`: the account's SSH public keys.
    SshKeys,
}

impl Call<'_> {
    fn method(&self) -> &'static str {
        match self {
            Call::Search(_) => "POST",
            Call::Instances { .. } | Call::SshKeys => "GET",
            Call::Create { .. } | Call::Stop(_) => "PUT",
            Call::Destroy(_) => "DELETE",
        }
    }

    fn path(&self) -> String {
        match self {
            Call::Search(_) => "/api/v0/bundles/".into(),
            Call::Instances { after } => {
                let mut path = format!(
                    "/api/v1/instances/?select_filters={}&order_by={}&limit={PAGE_SIZE}",
                    encode("{}"),
                    encode(r#"[{"col": "id", "dir": "asc"}]"#),
                );
                if let Some(token) = after {
                    path.push_str(&format!("&after_token={}", encode(token)));
                }
                path
            }
            Call::Create { offer, .. } => format!("/api/v0/asks/{offer}/"),
            Call::Destroy(id) | Call::Stop(id) => format!("/api/v0/instances/{id}/"),
            Call::SshKeys => "/api/v0/ssh/".into(),
        }
    }

    fn body(&self) -> Option<Value> {
        match self {
            Call::Search(query) => Some(Value::Dict((*query).clone())),
            Call::Create { body, .. } => Some(Value::Dict((*body).clone())),
            Call::Destroy(_) => Some(Value::Dict(Dict::new())),
            Call::Stop(_) => Some(Value::Dict(Dict::from_iter([(
                "state".into(),
                Value::str("stopped"),
            )]))),
            Call::Instances { .. } | Call::SshKeys => None,
        }
    }

    fn ids(&self) -> impl Iterator<Item = &str> {
        match self {
            Call::Create { offer: id, .. } | Call::Destroy(id) | Call::Stop(id) => Some(*id),
            _ => None,
        }
        .into_iter()
    }

    /// A create that a gateway error or a lost connection interrupted may
    /// still have rented the offer, so only a rate limit, which Vast answers
    /// before acting, is retried. Every other call is a read or idempotent.
    fn retried(&self, reply: &Reply) -> bool {
        match reply {
            Reply::Refused { status: 429, .. } => true,
            _ if matches!(self, Call::Create { .. }) => false,
            Reply::Refused { status, .. } => [502, 503, 504].contains(status),
            Reply::TimedOut | Reply::Unreachable => true,
            Reply::Ok(_) | Reply::Unreadable => false,
        }
    }

    /// The least time a retry after a rate limit must have left. A create cut
    /// short leaves an instance unverified, so waiting may not use up its time.
    fn least_seconds(&self) -> f64 {
        match self {
            Call::Create { .. } => CREATE_SECONDS / 2.0,
            _ => 1.0,
        }
    }

    fn seconds(&self) -> f64 {
        match self {
            Call::Create { .. } => CREATE_SECONDS,
            _ => REQUEST_SECONDS,
        }
    }
}

fn encode(text: &str) -> String {
    crate::url::encode(text, b"-._~")
}

/// What one HTTPS exchange came to.
#[derive(Debug, PartialEq)]
pub(crate) enum Reply {
    /// A 2xx reply with a JSON body.
    Ok(Value),
    /// Any other status, with Vast's error slug and message when the body
    /// had them (`{"error": ..., "msg": ...}`, or `{"detail": ...}` on 429).
    Refused {
        status: u16,
        error: String,
        msg: String,
        /// The body's `retry_after`: seconds to wait, as Vast sends on 429.
        retry_after: Option<f64>,
    },
    /// A 2xx reply whose body is not JSON.
    Unreadable,
    /// No complete reply within the request's time limit.
    TimedOut,
    /// curl could not connect, or did not report a status.
    Unreachable,
}

/// Send `call` once. `seconds` bounds this exchange.
fn send(ctx: &Ctx, call: &Call, key: Option<&str>, seconds: f64) -> Result<Reply> {
    let mut config = format!(
        "url = \"{BASE}{}\"\nrequest = \"{}\"\n",
        call.path(),
        call.method()
    );
    if let Some(key) = key {
        config.push_str(&format!("header = \"Authorization: Bearer {key}\"\n"));
    }
    if let Some(body) = call.body() {
        config.push_str("header = \"Content-Type: application/json\"\n");
        // A curl config string takes backslash escapes; pyjson output is
        // ASCII with no raw newlines, so only `\` and `"` need them.
        let body = pyjson::dumps(&body, None)
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        config.push_str(&format!("data-binary = \"{body}\"\n"));
    }
    let max_time = format!("{seconds:.1}");
    let cmd = Cmd::new(&[
        "curl",
        "--disable",
        "--silent",
        "--show-error",
        "--proto",
        "=https",
        "--max-time",
        &max_time,
        "--config",
        "-",
        "--write-out",
        "\n%{http_code}",
    ])
    .stdin(Input::Text(config))
    .timeout(Some(seconds + 5.0));
    let output = match ctx.run(&cmd) {
        Ok(output) => output,
        Err(RunError::TimedOut) => return Ok(Reply::TimedOut),
        Err(RunError::NotFound) => {
            return Err(Error::status(
                ExitCode::NotSetup,
                "Install curl to reach Vast",
            ))
        }
        Err(error) => return Err(Error::msg(error.describe("curl"))),
    };
    // curl exits 28 when --max-time runs out; any other failure before a
    // status arrived leaves no reply to read.
    if output.code == 28 {
        return Ok(Reply::TimedOut);
    }
    let (body, status) = output.stdout.rsplit_once('\n').unwrap_or(("", ""));
    let status: u16 = match status.trim().parse() {
        Ok(status) if output.code == 0 && status != 0 => status,
        _ => return Ok(Reply::Unreachable),
    };
    let json = pyjson::loads(body).ok();
    if (200..300).contains(&status) {
        return Ok(json.map_or(Reply::Unreadable, Reply::Ok));
    }
    let field = |key| {
        json.as_ref()
            .and_then(|value| value.get(key))
            .filter(|value| !matches!(value, Value::Null))
            .map(py_str)
            .unwrap_or_default()
    };
    let msg = match field("msg") {
        msg if msg.is_empty() => field("detail"),
        msg => msg,
    };
    // A reply can quote the request; the key never leaves this function.
    let hide = |text: String| match key {
        Some(key) => text.replace(key, crate::redact::REDACTED),
        None => text,
    };
    Ok(Reply::Refused {
        status,
        error: hide(field("error")),
        msg: hide(msg),
        retry_after: json
            .as_ref()
            .and_then(|value| value.get("retry_after"))
            .and_then(|value| crate::pyfmt::py_float(value).ok()),
    })
}

/// How long to wait before retrying a 429.
fn rate_limit_pause(retry_after: Option<f64>) -> f64 {
    retry_after
        .filter(|seconds| *seconds > 0.0 && *seconds <= MAX_RETRY_AFTER)
        .unwrap_or(RATE_LIMIT_PAUSE)
}

/// Send `call`, retrying as the vastai CLI did but waiting out a rate limit
/// for as long as Vast asks, within `deadline` seconds.
pub(crate) fn request(ctx: &Ctx, call: &Call, deadline: f64) -> Result<Value> {
    for id in call.ids() {
        if !crate::pyfmt::is_digits(id) {
            return Err(Error::msg(format!("Invalid Vast ID: {id}")));
        }
    }
    let key = api_key(&ctx.env)?;
    if key.is_none() && !matches!(call, Call::Search(_)) {
        return Err(not_set_up("Vast API key not found"));
    }
    if let Some(key) = &key {
        ctx.protect_secret(key);
    }
    let end = ctx.clock.monotonic() + deadline;
    let mut pause = FIRST_PAUSE;
    let mut attempt = 1;
    loop {
        let remaining = end - ctx.clock.monotonic();
        let reply = if remaining > 0.0 {
            send(ctx, call, key.as_deref(), call.seconds().min(remaining))?
        } else {
            Reply::TimedOut
        };
        if attempt == ATTEMPTS || !call.retried(&reply) {
            return outcome(call, reply);
        }
        let left = end - ctx.clock.monotonic();
        if let Reply::Refused {
            status: 429,
            retry_after,
            ..
        } = &reply
        {
            let wait = rate_limit_pause(*retry_after);
            if left < wait + call.least_seconds() {
                return outcome(call, reply);
            }
            ctx.clock.sleep(wait);
            // Ctrl-C during the wait: rent nothing more. Other calls go on,
            // because cleanup must still destroy after an interrupt.
            if matches!(call, Call::Create { .. }) && ctx.check_cancelled().is_err() {
                return outcome(call, reply);
            }
        } else {
            if left <= pause {
                return outcome(call, reply);
            }
            ctx.clock.sleep(pause);
            pause *= 1.5;
        }
        attempt += 1;
    }
}

/// Turn a reply into a result. Refusals map in `provider_errors::vast`.
fn outcome(call: &Call, reply: Reply) -> Result<Value> {
    let create = matches!(call, Call::Create { .. });
    match reply {
        Reply::Ok(value) => Ok(value),
        Reply::Refused {
            status, error, msg, ..
        } => {
            let detail = crate::redact::redact_text(if msg.is_empty() { &error } else { &msg });
            let refused = crate::provider_errors::vast(status, &error, &detail, create);
            // Vast answers a 4xx before acting, so nothing was rented.
            Err(if create && status < 500 {
                refused.rejected()
            } else {
                refused
            })
        }
        Reply::Unreadable if create => Ok(Value::Null),
        Reply::Unreadable => Err(Error::unavailable(
            "Vast returned no readable data; the provider may be temporarily unavailable. Retry: gpu ls",
        )),
        Reply::TimedOut if create => Err(Error::timeout(
            "Vast create timed out; completion unverified. An instance may be billing. Check: gpu ls before retrying.",
        )),
        Reply::TimedOut => Err(Error::timeout("Vast did not answer in time")),
        Reply::Unreachable if create => Err(Error::unavailable(
            "Could not reach Vast to create; completion unverified. Check: gpu ls before retrying.",
        )),
        Reply::Unreachable => Err(Error::unavailable(
            "Could not reach Vast; the provider may be temporarily unavailable. Retry: gpu ls",
        )),
    }
}

/// Offers matching a search body built by `vast::search_body`.
pub(crate) fn search(ctx: &Ctx, query: &Dict) -> Result<Value> {
    let reply = request(ctx, &Call::Search(query), REQUEST_SECONDS * 2.0)?;
    match reply.get("offers") {
        Some(offers @ Value::List(_)) => Ok(offers.clone()),
        _ => Err(Error::unavailable(
            "Vast returned an unreadable offer list. Retry: gpu offers",
        )),
    }
}

/// Every instance in the account, page by page, shaped as `vastai show
/// instances --raw` printed them: strings stripped, `extra_env` as a dict
/// and `duration` as seconds since `start_date`.
pub(crate) fn instances(ctx: &Ctx, deadline: f64) -> Result<Vec<Value>> {
    let unreadable =
        || Error::unavailable("Vast returned an unreadable instance list. Retry: gpu ls");
    let end = ctx.clock.monotonic() + deadline;
    let mut rows = Vec::new();
    let mut after: Option<String> = None;
    let mut seen = std::collections::HashSet::new();
    for _ in 0..MAX_PAGES {
        let remaining = end - ctx.clock.monotonic();
        if remaining <= 0.0 {
            return Err(Error::timeout("Vast did not answer in time"));
        }
        let page = request(
            ctx,
            &Call::Instances {
                after: after.as_deref(),
            },
            remaining,
        )?;
        let Some(Value::List(items)) = page.get("instances") else {
            return Err(unreadable());
        };
        let now = ctx.clock.now().as_nanosecond() as f64 / 1e9;
        rows.extend(items.iter().map(|item| listed(item, now)));
        after = match page.get("next_token") {
            None | Some(Value::Null) => return Ok(rows),
            Some(Value::Str(token)) if token.is_empty() => return Ok(rows),
            Some(Value::Str(token)) if seen.insert(token.clone()) => Some(token.clone()),
            _ => return Err(unreadable()),
        };
    }
    Err(unreadable())
}

fn listed(item: &Value, now: f64) -> Value {
    let Value::Dict(row) = strip(item) else {
        return item.clone();
    };
    let mut row = row;
    let start = match row.get("start_date") {
        Some(Value::Int(start)) => Some(*start as f64),
        Some(Value::Float(start)) => Some(*start),
        _ => None,
    };
    if let Some(start) = start {
        row.insert("duration", Value::Float(now - start));
    }
    if let Some(Value::List(pairs)) = row.get("extra_env") {
        let env: Option<Dict> = pairs
            .iter()
            .map(|pair| match pair.as_list().map(Vec::as_slice) {
                Some([Value::Str(name), value]) => Some((name.clone(), value.clone())),
                _ => None,
            })
            .collect();
        if let Some(env) = env {
            row.insert("extra_env", Value::Dict(env));
        }
    }
    Value::Dict(row)
}

fn strip(value: &Value) -> Value {
    match value {
        Value::Str(text) => Value::str(text.trim()),
        Value::List(items) => Value::List(items.iter().map(strip).collect()),
        Value::Dict(dict) => Value::Dict(
            dict.iter()
                .map(|(key, item)| (key.clone(), strip(item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Rent `offer`. `None` when Vast accepted but its reply was unreadable.
pub(crate) fn create(ctx: &Ctx, offer: &str, body: &Dict) -> Result<Option<Dict>> {
    let reply = request(ctx, &Call::Create { offer, body }, CREATE_SECONDS)?;
    Ok(reply.as_dict().cloned())
}

/// Ask Vast to destroy or stop an instance; completion is not verified here.
pub(crate) fn destroy(ctx: &Ctx, id: &str, deadline: f64) -> Result<()> {
    request(ctx, &Call::Destroy(id), deadline).map(|_| ())
}

pub(crate) fn stop(ctx: &Ctx, id: &str, deadline: f64) -> Result<()> {
    request(ctx, &Call::Stop(id), deadline).map(|_| ())
}

/// The SSH public keys registered with the account, without deleted ones.
/// Rows that hold no readable `public_key` are an unreadable reply, never an
/// account without keys.
pub(crate) fn ssh_keys(ctx: &Ctx) -> Result<Vec<String>> {
    let reply = request(ctx, &Call::SshKeys, REQUEST_SECONDS * 2.0)?;
    let unreadable = || {
        Error::unavailable(
            "Vast returned an unreadable SSH key list. Retry: gpu setup --provider vast",
        )
    };
    let Value::List(items) = reply else {
        return Err(unreadable());
    };
    let mut keys = Vec::new();
    let mut skipped = false;
    for item in &items {
        match item.get("public_key").and_then(Value::as_str) {
            Some(key) if !key.trim().is_empty() => {
                if matches!(item.get("deleted_at"), None | Some(Value::Null)) {
                    keys.push(key.to_string());
                }
            }
            _ => skipped = true,
        }
    }
    if keys.is_empty() && skipped {
        return Err(unreadable());
    }
    Ok(keys)
}

#[cfg(test)]
mod tests;

//! Vast through its REST API (`api`): offer search, instance listing, and
//! the exact create request.
pub(crate) mod api;
pub(crate) mod billing;
pub mod expiry;
pub(crate) mod instance;
pub(crate) mod offer_list;
pub mod offers;
pub(crate) mod run;
pub(crate) mod ssh_config;
pub mod startup;

use jiff::Timestamp;

use crate::config::{self, container_env};
use crate::ctx::Ctx;
use crate::error::{Error, Result};
use crate::pyfmt::{py_float, py_str, truthy};
use crate::pyjson::{Dict, Value};
use crate::redact::redact_text;
use crate::repos::{resolve_repo, Repo};
use crate::vast::offers::{offer_number, price_field};
use crate::vast::startup::startup_script;

/// Deadline for an instance read that names none.
const LIST_TIMEOUT: f64 = 60.0;

/// What a Vast instance runs as. A VM boots slower than a container but
/// exposes the whole GPU, including the performance counters profilers
/// such as Nsight Compute read, which rented containers usually block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Container,
    Vm,
}

impl Mode {
    /// The `--mode` word, also the prefix of its `{mode}_image` config key.
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Container => "container",
            Mode::Vm => "vm",
        }
    }

    /// A `--mode` parser that yields the typed mode.
    pub(crate) fn parser() -> impl clap::builder::TypedValueParser<Value = Mode> {
        use clap::builder::TypedValueParser;
        clap::builder::PossibleValuesParser::new(["container", "vm"])
            .map(|word| Mode::try_from(word.as_str()).expect("clap accepted a mode"))
    }

    /// The config key naming the image this mode boots.
    pub fn image_key(self) -> &'static str {
        match self {
            Mode::Container => "container_image",
            Mode::Vm => "vm_image",
        }
    }
}

impl TryFrom<&str> for Mode {
    type Error = Error;
    fn try_from(mode: &str) -> Result<Self> {
        match mode {
            "container" => Ok(Self::Container),
            "vm" => Ok(Self::Vm),
            _ => Err(Error::msg(format!("Unsupported mode: {mode}"))),
        }
    }
}

/// The choices a create request depends on.
pub struct RequestArgs<'a> {
    pub repo: &'a Repo,
    pub mode: &'a str,
    pub interruptible: bool,
    pub disk: Option<i64>,
    /// `--expire`: the onstart script starts the boot-time expiry guard.
    pub deadline: Option<Timestamp>,
}

#[derive(Clone)]
pub struct Vast {
    pub ctx: Ctx,
}

impl Vast {
    pub fn new(ctx: &Ctx) -> Vast {
        Vast { ctx: ctx.clone() }
    }

    /// Offers matching `query`, priced with `storage` GB of disk. Vast
    /// prices an offer's `dph_total` at the storage the search names (5 GB
    /// when none is given) and filters and orders by that price, so the
    /// search must name the disk the launch will rent: a 130 GB VM costs
    /// a third more per hour than its 5 GB price on a typical host.
    pub fn offers(&self, query: &str, bid: bool, storage: &str) -> Result<Value> {
        api::search(&self.ctx, &search_body(query, bid, storage)?)
    }

    pub fn request(&self, offer: &Dict, args: &RequestArgs, cfg: &Dict) -> Result<CreateRequest> {
        request(offer, args, cfg)
    }

    /// Send a create request; the reply, or `None` when it is unreadable.
    pub fn create(&self, request: &CreateRequest) -> Result<Option<Dict>> {
        api::create(&self.ctx, &request.offer, &request.body)
    }
}

/// The body of `POST /api/v0/bundles/` for one of gpu's offer queries,
/// built as the vastai CLI built it from `search offers QUERY --no-default
/// --limit 1000 --order dph|min_bid --storage N [--interruptible]`. A query
/// is `field=value`, `field>=value` or `field<=value` terms; a value stays
/// text, except `true`/`false` and the fields Vast counts in other units.
pub fn search_body(query: &str, bid: bool, storage: &str) -> Result<Dict> {
    const OPS: [(&str, &str); 3] = [(">=", "gte"), ("<=", "lte"), ("=", "eq")];
    let mut body = Dict::new();
    for term in query.split_whitespace() {
        let (field, op, value) = OPS
            .iter()
            .find_map(|(symbol, op)| {
                let (field, value) = term.split_once(symbol)?;
                Some((field, *op, value))
            })
            .filter(|(field, _, value)| {
                !field.is_empty()
                    && field
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    && !value.is_empty()
            })
            .ok_or_else(|| Error::msg(format!("Invalid Vast query term: {term}")))?;
        let value = value.replace('_', " ");
        let value = match (field, value.as_str()) {
            ("cpu_ram" | "gpu_ram" | "gpu_total_ram", _) => Value::Float(number(&value)? * 1000.0),
            ("duration", _) => Value::Float(number(&value)? * 86400.0),
            (_, "true" | "True") => Value::Bool(true),
            (_, "false" | "False") => Value::Bool(false),
            _ => Value::Str(value.trim_matches('"').to_string()),
        };
        let mut ops = body
            .get(field)
            .and_then(Value::as_dict)
            .cloned()
            .unwrap_or_default();
        ops.insert(op, value);
        body.insert(field, Value::Dict(ops));
    }
    let order = if bid { "min_bid" } else { "dph_total" };
    body.insert(
        "order",
        Value::List(vec![Value::List(vec![
            Value::str(order),
            Value::str("asc"),
        ])]),
    );
    body.insert("type", Value::str(if bid { "bid" } else { "on-demand" }));
    body.insert("limit", Value::Int(1000));
    body.insert("allocated_storage", Value::Float(number(storage)?));
    Ok(body)
}

fn number(text: &str) -> Result<f64> {
    py_float(&Value::str(text)).map_err(Error::msg)
}

/// A create request: the offer to rent and the body `PUT
/// /api/v0/asks/{offer}/` takes.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateRequest {
    pub offer: String,
    pub body: Dict,
}

impl CreateRequest {
    /// The request as a dry run reports it.
    pub fn to_value(&self) -> Value {
        Value::Dict(Dict::from_iter([
            ("method".into(), Value::str("PUT")),
            (
                "path".into(),
                Value::Str(format!("/api/v0/asks/{}/", self.offer)),
            ),
            ("body".into(), Value::Dict(self.body.clone())),
        ]))
    }

    /// The request `to_value` reported, read back.
    pub fn from_value(value: &Value) -> Option<CreateRequest> {
        let path = value.get("path")?.as_str()?;
        let offer = path.strip_prefix("/api/v0/asks/")?.strip_suffix('/')?;
        Some(CreateRequest {
            offer: offer.to_string(),
            body: value.get("body")?.as_dict()?.clone(),
        })
    }
}

pub fn request(offer: &Dict, args: &RequestArgs, cfg: &Dict) -> Result<CreateRequest> {
    let mode = args.mode;
    let script = startup_script(args.repo, mode, cfg, args.deadline)?;
    let label = resolve_repo(args.repo.as_arg(), &py_str(config::get(cfg, "owner")?))?.1;
    let label = crate::owner::tag(&label, cfg);
    request_script(offer, args, cfg, script, label)
}

/// Job startup shares the exact create request of a `gpu up` in the same
/// mode, but never clones a repository.
pub fn run_request(
    offer: &Dict,
    mode: Mode,
    disk: Option<i64>,
    cfg: &Dict,
    deadline: Timestamp,
    label: String,
) -> Result<CreateRequest> {
    let args = RequestArgs {
        repo: &Repo::NoRepo,
        mode: mode.as_str(),
        interruptible: false,
        disk,
        deadline: Some(deadline),
    };
    request_script(
        offer,
        &args,
        cfg,
        crate::vast::startup::run_script(deadline, mode)?,
        label,
    )
}

fn request_script(
    offer: &Dict,
    args: &RequestArgs,
    cfg: &Dict,
    script: String,
    label: String,
) -> Result<CreateRequest> {
    let mode = args.mode;
    let none = Value::Null;
    let (key, price) = if args.interruptible {
        ("min_bid", offer.get("min_bid").unwrap_or(&none))
    } else {
        price_field(offer).unwrap_or(("dph_total", &Value::Int(0)))
    };
    let hourly = offer_number(key, price)?;
    let disk = match args.disk {
        Some(disk) if disk != 0 => Value::Int(disk),
        _ => config::get(cfg, if mode == "vm" { "vm_disk" } else { "disk" })?.clone(),
    };
    let disk = py_float(&disk).map_err(|_| {
        Error::msg(format!(
            "Disk must be a number, got {}. Check disk config.",
            py_str(&disk)
        ))
    })?;
    let image = match config::get(cfg, &format!("{mode}_image"))? {
        Value::Str(image) => image.clone(),
        other => {
            return Err(Error::msg(format!(
                "Image must be text, got {}. Check image config.",
                other.kind()
            )))
        }
    };
    let env = if mode == "container" {
        container_env()
    } else {
        Dict::new()
    };
    let price = if args.interruptible {
        Value::Float(hourly)
    } else {
        Value::Null
    };
    // The fields and values the vastai CLI sent for `create instance ID
    // --image I --disk D --onstart-cmd S --ssh --direct --cancel-unavail
    // --label L [--env E] [--bid_price P]`.
    let body = Dict::from_iter([
        ("client_id".into(), Value::str("me")),
        ("image".into(), Value::Str(image)),
        ("env".into(), Value::Dict(env)),
        ("price".into(), price),
        ("disk".into(), Value::Float(disk)),
        ("label".into(), Value::Str(label)),
        ("extra".into(), Value::Null),
        ("onstart".into(), Value::Str(script)),
        ("image_login".into(), Value::Null),
        ("python_utf8".into(), Value::Bool(false)),
        ("lang_utf8".into(), Value::Bool(false)),
        ("use_jupyter_lab".into(), Value::Bool(false)),
        ("jupyter_dir".into(), Value::Null),
        ("force".into(), Value::Bool(false)),
        // Fail when the host cannot start it now, instead of creating a
        // stopped instance that can still bill storage.
        ("cancel_unavail".into(), Value::Bool(true)),
        ("template_hash_id".into(), Value::Null),
        ("user".into(), Value::Null),
        ("runtype".into(), Value::str("ssh_direc ssh_proxy")),
    ]);
    let offer = py_str(offer.get("id").ok_or_else(|| Error::key("id"))?);
    if !crate::pyfmt::is_digits(&offer) {
        return Err(Error::msg(format!("Invalid Vast ID: {offer}")));
    }
    Ok(CreateRequest { offer, body })
}

pub(crate) fn created_id(response: &Dict) -> Option<String> {
    response
        .get("new_contract")
        .map(py_str)
        .filter(|id| crate::pyfmt::is_digits(id) && id.bytes().any(|b| b != b'0'))
}

/// Summarize a create reply (`None`: unreadable) without echoing its
/// secrets (`instance_api_key`).
pub fn created_summary(reply: Option<&Dict>) -> Result<String> {
    let Some(response) = reply else {
        return Ok("Vast accepted the create request but its response was unreadable; run `gpu ls` to find the instance."
            .into());
    };
    if !response.get("success").is_some_and(truthy) {
        let text = |key| response.get(key).filter(|v| truthy(v)).map(py_str);
        let error = text("error").unwrap_or_default();
        let detail = redact_text(&text("msg").unwrap_or_else(|| error.clone()));
        return Err(crate::provider_errors::vast(200, &error, &detail, true).rejected());
    }
    match created_id(response) {
        None => Ok("Created instance. Next: `gpu ls` to find it.".into()),
        Some(instance) => Ok(format!(
            "Created instance {instance}.\nConnect: gpu ssh {instance} --exec"
        )),
    }
}

/// The account's instances as dicts, each with a numeric `id`.
pub fn list_instances(ctx: &Ctx, timeout: Option<f64>) -> Result<Vec<Dict>> {
    let unreadable =
        || Error::unavailable("Vast returned an unreadable instance list. Retry: gpu ls");
    let rows = api::instances(ctx, timeout.unwrap_or(LIST_TIMEOUT))?;
    let instances =
        crate::vast::offers::offer_dicts(Value::List(rows)).map_err(|_| unreadable())?;
    if instances.iter().any(|item| {
        item.get("id")
            .is_none_or(|id| !crate::pyfmt::is_digits(&py_str(id)))
    }) {
        return Err(unreadable());
    }
    Ok(instances)
}

/// The listed instance whose `str(id)` equals `instance_id`.
pub fn find_instance<'a>(instances: &'a [Dict], instance_id: &str) -> Option<&'a Dict> {
    instances
        .iter()
        .find(|item| py_str(item.get("id").unwrap_or(&Value::Null)) == instance_id)
}

#[cfg(test)]
mod tests;

//! Vast offer search, the known GPU model catalog, and their display labels.

use crate::table::{aligned_rows, plural, Column, HardwareColumns};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::config;
use crate::ctx::Env;
use crate::error::{Error, Result};
use crate::history::stable_sort_by_key;
use crate::launch::UpArgs;
use crate::pyfmt::{fixed, float_repr, percent, py_float, py_str};
use crate::pyjson::{Dict, Value};
use crate::vast::Vast;

pub const NO_OFFERS: &str =
    "No matching offers found; try a different model, GPU count, GPU RAM, reliability, or disk size";
pub const CATEGORY_ORDER: [&str; 7] = [
    "Datacenter Blackwell/Hopper",
    "Datacenter Ampere/Ada/older",
    "Workstation/Pro",
    "Consumer RTX 50 series",
    "Consumer RTX 40 series",
    "Consumer RTX 30 and older",
    "Other",
];
const BUNDLED_MODELS: &str = include_str!("../../assets/gpu_models.txt");

/// Cheapest hourly price and offer count per GPU model.
pub type Stats = HashMap<String, (f64, usize)>;

// Offer searches can run on several picker threads at once.

/// Vast offer queries for one `gpu up` run; the mode is chosen later.
#[derive(Clone)]
pub struct OfferSearch {
    vast: Vast,
    bid: bool,
    max_price: Option<f64>,
    /// `--min-gpu-ram` in GB, as Vast's `gpu_ram` query takes it.
    min_gpu_ram: Option<f64>,
    /// `--offer`: looked up by ID with the same filters, since Vast's offer
    /// IDs are not stable between two searches.
    offer: Option<i64>,
    hide_deverified: bool,
    /// The structured filters in `base`, to name the one an `--offer` fails.
    num_gpus: i64,
    reliability: String,
    verified_only: bool,
    base: String,
    container_disk: String,
    vm_disk: String,
}

/// Offers exist, but none at or below `--max-price`.
fn over_max_price() -> Error {
    Error::status(
        crate::error::ExitCode::OverMaxPrice,
        "Offers exceed --max-price",
    )
    .next("raise --max-price or choose a cheaper --gpu model.")
}

impl OfferSearch {
    pub fn new(vast: Vast, args: &UpArgs, cfg: &Dict) -> Result<OfferSearch> {
        let choosing_offer = !args.yes && args.offer.is_none();
        let verified = if args.unverified || choosing_offer {
            ""
        } else {
            " verified=true"
        };
        let reliability = match args.reliability {
            Some(value) => float_repr(value),
            None => py_str(config::get(cfg, "reliability")?),
        };
        let disk = |key: &str| -> Result<String> {
            Ok(match args.disk {
                Some(disk) if disk != 0 => disk.to_string(),
                _ => py_str(config::get(cfg, key)?),
            })
        };
        Ok(OfferSearch {
            vast,
            bid: args.interruptible,
            max_price: args.max_price,
            min_gpu_ram: args.min_gpu_ram,
            offer: args.offer,
            // An interactive offer choice shows unverified hosts but never deverified ones.
            hide_deverified: choosing_offer && !args.unverified,
            num_gpus: args.num_gpus,
            reliability: reliability.clone(),
            verified_only: !verified.is_empty(),
            base: format!(
                "external=false rentable=true{verified} num_gpus={} reliability>={reliability}",
                args.num_gpus
            ),
            container_disk: disk("disk")?,
            vm_disk: disk("vm_disk")?,
        })
    }

    pub fn query(&self, mode: &str, gpu: Option<&str>) -> String {
        let disk = if mode == "vm" {
            &self.vm_disk
        } else {
            &self.container_disk
        };
        let mut query = format!("{} disk_space>={disk}", self.base);
        if mode == "vm" {
            query.push_str(" vms_enabled=true");
        }
        if let Some(gpu) = gpu.filter(|g| !g.is_empty()) {
            query.push_str(&format!(" gpu_name={}", gpu.replace(' ', "_")));
        }
        if let Some(gb) = self.min_gpu_ram {
            query.push_str(&format!(" gpu_ram>={}", float_repr(gb)));
        }
        if let Some(max_price) = self.max_price {
            let field = if self.bid { "min_bid" } else { "dph" };
            query.push_str(&format!(" {field}<={}", float_repr(max_price)));
        }
        query
    }

    /// Matching offers, cheapest first; with `--offer`, just that offer.
    /// Blocks on the Vast CLI.
    pub fn offers(&self, mode: &str, gpu: Option<&str>) -> Result<Vec<Dict>> {
        if let Some(wanted) = self.offer {
            return self.named_offer(mode, gpu, wanted).map(|offer| vec![offer]);
        }
        let mut items = offer_dicts(self.vast.offers(&self.query(mode, gpu), self.bid)?)?;
        // An empty price-filtered response does not distinguish capacity from
        // price. One read-only unpriced query supplies that distinction.
        if items.is_empty() && self.max_price.is_some() && !self.vast.ctx.interactive() {
            let mut unpriced = self.clone();
            unpriced.max_price = None;
            unpriced.offer = None;
            if !unpriced.offers(mode, gpu)?.is_empty() {
                return Err(over_max_price());
            }
        }
        update_gpu_cache(&self.vast.ctx.env, &items, None);
        if let Some(max_price) = self.max_price {
            let had_offers = !items.is_empty();
            let mut kept = Vec::new();
            for offer in items {
                if offer_price(&offer)? <= max_price {
                    kept.push(offer);
                }
            }
            if kept.is_empty() && had_offers && !self.vast.ctx.interactive() {
                return Err(over_max_price());
            }
            items = kept;
        }
        if self.hide_deverified {
            items.retain(|o| o.get("verification") != Some(&Value::str("deverified")));
        }
        let mut keyed = Vec::new();
        for offer in items {
            keyed.push((offer_price(&offer)?, offer));
        }
        stable_sort_by_key(&mut keyed, |pair| pair.0);
        Ok(keyed.into_iter().map(|(_, offer)| offer).collect())
    }

    /// The `--offer` offer, searched by ID together with the same filters:
    /// a fresh search can omit an offer that is still rentable, so listing
    /// it is not required. Blocks on the Vast CLI.
    fn named_offer(&self, mode: &str, gpu: Option<&str>, wanted: i64) -> Result<Dict> {
        let query = format!("{} id={wanted}", self.query(mode, gpu));
        let items = offer_dicts(self.vast.offers(&query, self.bid)?)?;
        update_gpu_cache(&self.vast.ctx.env, &items, None);
        let found = items.into_iter().find(|o| is_offer(o, wanted)).filter(|o| {
            self.max_price
                .is_none_or(|max| offer_price(o).is_ok_and(|price| price <= max))
        });
        match found {
            Some(offer) => Ok(offer),
            None => Err(self.refuse_offer(mode, gpu, wanted)?),
        }
    }

    /// Why `--offer` is refused: gone from Vast, or the filters it fails,
    /// read from the offer looked up by ID alone. Blocks on the Vast CLI.
    fn refuse_offer(&self, mode: &str, gpu: Option<&str>, wanted: i64) -> Result<Error> {
        let again =
            "re-run gpu offers --provider vast with the same flags and pass a listed --offer ID.";
        let all = offer_dicts(self.vast.offers(&format!("id={wanted}"), self.bid)?)?;
        let Some(offer) = all.iter().find(|o| is_offer(o, wanted)) else {
            return Ok(Error::status(
                crate::error::ExitCode::NoCapacity,
                format!("Offer {wanted} is no longer offered on Vast (rented or withdrawn)"),
            )
            .next(again));
        };
        let failed = self.failed_filters(offer, mode, gpu)?;
        if let [Failed::GpuRam(gb)] = failed[..] {
            return Ok(Error::msg(format!(
                "Offer {wanted} has {} of GPU RAM, below --min-gpu-ram {}",
                gb.map_or_else(|| "an unknown amount".into(), gb_text),
                float_repr(self.min_gpu_ram.unwrap_or_default())
            ))
            .next("choose an offer from the matching list, or lower --min-gpu-ram."));
        }
        if let [Failed::Price(text)] = &failed[..] {
            return Ok(Error::status(
                crate::error::ExitCode::OverMaxPrice,
                format!("Offer {wanted} {text}"),
            )
            .next(again));
        }
        let reasons: Vec<String> = failed.iter().map(|f| f.text(self)).collect();
        Ok(Error::msg(if reasons.is_empty() {
            format!("Offer {wanted} does not match the current search")
        } else {
            format!(
                "Offer {wanted} does not match these flags: {}",
                reasons.join("; ")
            )
        })
        .next(again))
    }

    /// The filters `offer` fails, in query order.
    fn failed_filters(&self, offer: &Dict, mode: &str, gpu: Option<&str>) -> Result<Vec<Failed>> {
        let mut failed = Vec::new();
        let flag = |key: &str| offer.get(key).map(crate::pyfmt::truthy);
        let number = |key: &str| offer.get(key).and_then(|v| py_float(v).ok());
        if flag("rentable") == Some(false) {
            failed.push(Failed::Text("it is not rentable".into()));
        }
        if flag("external") == Some(true) {
            failed.push(Failed::Text("it is an external offer".into()));
        }
        let verified = match offer.get("verification") {
            Some(value) => py_str(value) == "verified",
            None => flag("verified").unwrap_or(true),
        };
        if self.verified_only && !verified {
            let state = offer
                .get("verification")
                .map_or("unverified".into(), py_str);
            failed.push(Failed::Text(format!(
                "its host is {state} (pass --unverified to allow it)"
            )));
        }
        if let Some(count) = number("num_gpus").filter(|n| *n != self.num_gpus as f64) {
            failed.push(Failed::Text(format!(
                "it has {} GPUs, not --num-gpus {}",
                py_str(offer.get("num_gpus").unwrap_or(&Value::Float(count))),
                self.num_gpus
            )));
        }
        let minimum = crate::pyfmt::parse_float(&self.reliability);
        let actual = number("reliability").or_else(|| number("reliability2"));
        if let (Some(minimum), Some(actual)) = (minimum, actual) {
            if actual < minimum {
                failed.push(Failed::Text(format!(
                    "its reliability {} is below {}",
                    fixed(actual, 3),
                    self.reliability
                )));
            }
        }
        let disk = if mode == "vm" {
            &self.vm_disk
        } else {
            &self.container_disk
        };
        if let (Some(needed), Some(space)) = (crate::pyfmt::parse_float(disk), number("disk_space"))
        {
            if space < needed {
                failed.push(Failed::Text(format!(
                    "it has {} GB of disk, below the {disk} GB requested",
                    fixed(space, 1)
                )));
            }
        }
        if mode == "vm" && flag("vms_enabled") == Some(false) {
            failed.push(Failed::Text("it does not support --mode vm".into()));
        }
        if let Some(gpu) = gpu.filter(|g| !g.is_empty()) {
            let name = offer.get("gpu_name").map(py_str).unwrap_or_default();
            if name.replace(' ', "_") != gpu.replace(' ', "_") {
                failed.push(Failed::Text(format!("it is a {name}, not --gpu {gpu}")));
            }
        }
        if let Some(minimum) = self.min_gpu_ram {
            let gb = gpu_ram_gb(offer);
            if gb.is_none_or(|gb| gb < minimum) {
                failed.push(Failed::GpuRam(gb));
            }
        }
        if let Some(max_price) = self.max_price {
            let price = if self.bid {
                number("min_bid").unwrap_or(f64::INFINITY)
            } else {
                offer_price(offer)?
            };
            if price > max_price {
                failed.push(Failed::Price(format!(
                    "costs {}, above --max-price {}",
                    crate::table::hourly(price),
                    float_repr(max_price)
                )));
            }
        }
        Ok(failed)
    }

    /// Cheapest hourly price and offer count per GPU model. Blocks on the Vast CLI.
    pub fn stats(&self, mode: &str) -> Result<Stats> {
        gpu_stats(&self.offers(mode, None)?)
    }
}

/// A filter an `--offer` offer fails.
enum Failed {
    GpuRam(Option<f64>),
    Price(String),
    Text(String),
}

impl Failed {
    fn text(&self, search: &OfferSearch) -> String {
        match self {
            Failed::GpuRam(gb) => format!(
                "it has {} of GPU RAM, below --min-gpu-ram {}",
                gb.map_or_else(|| "an unknown amount".into(), gb_text),
                float_repr(search.min_gpu_ram.unwrap_or_default())
            ),
            Failed::Price(text) => format!("it {text}"),
            Failed::Text(text) => text.clone(),
        }
    }
}

fn is_offer(offer: &Dict, wanted: i64) -> bool {
    offer
        .get("id")
        .is_some_and(|id| id.py_eq(&Value::Int(wanted)))
}

/// The search result as offer dicts, rejecting unsupported response shapes.
pub fn offer_dicts(value: Value) -> Result<Vec<Dict>> {
    match value {
        Value::List(items) => items
            .into_iter()
            .map(|item| match item {
                Value::Dict(dict) => Ok(dict),
                other => Err(Error::msg(format!(
                    "Vast returned an entry that is {}; expected an instance or offer object. Retry the command.",
                    other.kind()
                ))),
            })
            .collect(),
        Value::Dict(dict) if dict.is_empty() => Ok(Vec::new()),
        Value::Dict(_) | Value::Str(_) => Err(Error::msg(
            "Vast returned an object or text; expected a list of instances or offers. Retry the command.",
        )),
        other => Err(Error::msg(format!(
            "Vast returned {}; expected a list of instances or offers. Retry the command.",
            other.kind()
        ))),
    }
}

pub fn field<'a>(offer: &'a Dict, key: &str) -> Result<&'a Value> {
    offer.get(key).ok_or_else(|| Error::key(key))
}

pub fn offer_price(offer: &Dict) -> Result<f64> {
    match price_field(offer) {
        Some((key, value)) => offer_number(key, value),
        None => Ok(f64::INFINITY),
    }
}

/// The offer's hourly price field: `dph_total`, else `dph`.
pub fn price_field(offer: &Dict) -> Option<(&'static str, &Value)> {
    offer
        .get("dph_total")
        .map(|value| ("dph_total", value))
        .or_else(|| offer.get("dph").map(|value| ("dph", value)))
}

/// `float(offer[key])`, failing with the field and what it holds.
pub fn offer_number(key: &str, value: &Value) -> Result<f64> {
    py_float(value).map_err(|_| {
        Error::msg(format!(
            "Vast offer '{key}' must be a number, got {}. Retry the command.",
            value.kind()
        ))
    })
}

pub fn gpu_stats(offers: &[Dict]) -> Result<Stats> {
    let mut stats = Stats::new();
    for offer in offers {
        let name = py_str(field(offer, "gpu_name")?);
        let price = offer_price(offer)?;
        let (cheapest, count) = stats.get(&name).copied().unwrap_or((f64::INFINITY, 0));
        let cheapest = if price < cheapest { price } else { cheapest };
        stats.insert(name, (cheapest, count + 1));
    }
    Ok(stats)
}

/// Memory per GPU in GB; Vast reports `gpu_ram` in MB and queries it in GB.
pub fn gpu_ram_gb(offer: &Dict) -> Option<f64> {
    offer
        .get("gpu_ram")
        .and_then(|value| py_float(value).ok())
        .filter(|mb| mb.is_finite() && *mb >= 0.0)
        .map(|mb| mb / 1000.0)
}

/// `gpu_ram_gb` for `--json`: a number, or null when the offer has none.
pub fn gpu_ram_value(offer: &Dict) -> Value {
    gpu_ram_gb(offer).map_or(Value::Null, Value::Float)
}

fn gb_text(gb: f64) -> String {
    format!("{} GB", fixed(gb, 1))
}

fn gpu_ram_text(offer: &Dict) -> String {
    gpu_ram_gb(offer).map_or_else(|| "? GB".into(), gb_text)
}

fn reliability(offer: &Dict) -> Result<f64> {
    offer_number(
        "reliability",
        offer.get("reliability").unwrap_or(&Value::Int(0)),
    )
}

fn text_or(offer: &Dict, key: &str, default: &str) -> String {
    offer
        .get(key)
        .map(py_str)
        .unwrap_or_else(|| default.to_string())
}

pub fn offer_label(offer: &Dict) -> Result<String> {
    Ok(format!(
        "id={} {} x{} gpu_ram={} ${}/hr reliability={} location={} verification={}",
        py_str(field(offer, "id")?),
        py_str(field(offer, "gpu_name")?),
        py_str(field(offer, "num_gpus")?),
        gpu_ram_gb(offer).map_or_else(|| "?".into(), |gb| format!("{}GB", fixed(gb, 1))),
        fixed(offer_price(offer)?, 3),
        fixed(reliability(offer)?, 3),
        text_or(offer, "geolocation", "?"),
        text_or(offer, "verification", "unknown"),
    ))
}

/// Aligned one-line offer rows for a single GPU model (the picker title names it).
pub fn offer_rows(offers: &[Dict]) -> Result<Vec<String>> {
    let rows = offers
        .iter()
        .map(|offer| {
            Ok([
                crate::table::hourly(offer_price(offer)?),
                gpu_ram_text(offer),
                format!("{:>6} reliable", percent(reliability(offer)?, 1)),
                text_or(offer, "verification", "unknown"),
                format!("id={}", py_str(field(offer, "id")?)),
                text_or(offer, "geolocation", "?"),
            ])
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(aligned_rows(
        &rows,
        [
            Column::Right,
            Column::Right,
            Column::Plain,
            Column::Left,
            Column::Left,
            Column::Plain,
        ],
    ))
}

/// A model's cheapest hourly price, when its offers carry a usable one.
fn listed_price(model: &str, stats: &Stats) -> Option<f64> {
    stats
        .get(model)
        .map(|(price, _)| *price)
        .filter(|price| price.is_finite() && *price >= 0.0)
}

/// The cheapest usable price across `models`.
fn cheapest<'a>(models: impl IntoIterator<Item = &'a String>, stats: &Stats) -> Option<f64> {
    models
        .into_iter()
        .filter_map(|model| listed_price(model, stats))
        .min_by(f64::total_cmp)
}

pub(crate) fn model_columns(model: &str, stats: &Stats, pending: &str) -> HardwareColumns {
    [
        model.into(),
        listed_price(model, stats)
            .map(crate::table::hourly)
            .unwrap_or_else(|| pending.into()),
        "Spot -".into(),
        stats
            .get(model)
            .map(|(_, count)| plural(*count, "offer"))
            .unwrap_or_else(|| "-".into()),
    ]
}

pub(crate) fn category_columns(
    category: &str,
    models: &[String],
    stats: &Stats,
    pending: &str,
) -> HardwareColumns {
    let values = models
        .iter()
        .filter_map(|model| stats.get(model))
        .collect::<Vec<_>>();
    [
        category.into(),
        cheapest(models, stats)
            .map(|price| format!("from {}", crate::table::hourly(price)))
            .unwrap_or_else(|| pending.into()),
        "Spot -".into(),
        if values.is_empty() {
            "-".into()
        } else {
            plural(values.iter().map(|(_, count)| count).sum(), "offer")
        },
    ]
}

fn price_text(price: Option<f64>) -> String {
    price.map_or_else(|| "-".into(), crate::table::hourly)
}

pub fn model_label(model: &str, stats: &Stats) -> String {
    match stats.get(model) {
        None => model.to_string(),
        Some((_, count)) => format!(
            "{model}  {} ({})",
            price_text(listed_price(model, stats)),
            plural(*count, "offer")
        ),
    }
}

pub fn category_label(category: &str, models: &[String], stats: &Stats) -> String {
    let priced: Vec<&String> = models.iter().filter(|m| stats.contains_key(*m)).collect();
    if priced.is_empty() {
        return format!("{category} ({})", plural(models.len(), "model"));
    }
    format!(
        "{category} ({}, from {})",
        plural(priced.len(), "model"),
        price_text(cheapest(priced, stats))
    )
}

static RTX_ADA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^rtx\d+ada").unwrap());

pub fn gpu_category(model: &str) -> &'static str {
    let mut name: String = model
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect();
    if name.starts_with("qrtx") {
        name = format!("quadro{}", &name[1..]);
    }
    let has = |tokens: &[&str]| tokens.iter().any(|t| name.contains(t));
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| name.starts_with(p));
    if has(&["b200", "b300", "h100", "h200", "h800", "h20"]) {
        return "Datacenter Blackwell/Hopper";
    }
    if starts(&["quadro", "rtxpro", "rtxa", "rtx6000d"]) || RTX_ADA.is_match(&name) {
        return "Workstation/Pro";
    }
    if has(&[
        "a100", "a800", "a40", "a10", "a30", "l4", "l40", "t4", "p100", "p4", "v100", "tesla",
    ]) {
        return "Datacenter Ampere/Ada/older";
    }
    if name.starts_with("rtx5") {
        return "Consumer RTX 50 series";
    }
    if name.starts_with("rtx4") {
        return "Consumer RTX 40 series";
    }
    if starts(&["rtx3", "rtx2", "gtx", "titan"]) {
        return "Consumer RTX 30 and older";
    }
    "Other"
}

/// Models per category, in display order, omitting empty categories.
pub fn group_by_category(models: &[String]) -> Vec<(String, Vec<String>)> {
    let mut groups: Vec<(String, Vec<String>)> = CATEGORY_ORDER
        .iter()
        .map(|c| (c.to_string(), Vec::new()))
        .collect();
    for model in models {
        let category = gpu_category(model);
        if let Some(group) = groups.iter_mut().find(|(name, _)| name == category) {
            group.1.push(model.clone());
        }
    }
    groups.retain(|(_, members)| !members.is_empty());
    groups
}

/// Bundled model names merged with names seen in earlier offer searches.
pub fn known_gpu_models(env: &Env) -> Vec<String> {
    let mut names: BTreeSet<String> = BUNDLED_MODELS
        .lines()
        .filter(|n| valid_gpu_name(n))
        .map(String::from)
        .collect();
    names.extend(read_gpu_cache(env, None));
    names.into_iter().collect()
}

pub fn gpu_cache_path(env: &Env) -> PathBuf {
    crate::cache::dir(env).join("gpu_models.txt")
}

pub fn valid_gpu_name(value: &str) -> bool {
    let length = value.chars().count();
    (2..=100).contains(&length)
        && value == value.trim()
        && value
            .chars()
            .all(|c| c.is_alphanumeric() || " .,+()/_-".contains(c))
}

pub fn read_gpu_cache(env: &Env, path: Option<&Path>) -> Vec<String> {
    let cache = path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| gpu_cache_path(env));
    match std::fs::read_to_string(cache) {
        Ok(text) => {
            let names: BTreeSet<String> = text
                .lines()
                .filter(|n| valid_gpu_name(n))
                .map(String::from)
                .collect();
            names.into_iter().collect()
        }
        Err(_) => Vec::new(),
    }
}

pub fn update_gpu_cache(env: &Env, items: &[Dict], path: Option<&Path>) {
    let mut names: BTreeSet<String> = items
        .iter()
        .filter_map(|item| item.get("gpu_name").and_then(Value::as_str))
        .filter(|name| valid_gpu_name(name))
        .map(String::from)
        .collect();
    if names.is_empty() {
        return;
    }
    let cache = path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| gpu_cache_path(env));
    let _ = crate::atomic_file::update(&cache, |original| {
        if let Ok(text) = std::str::from_utf8(original) {
            names.extend(
                text.lines()
                    .filter(|name| valid_gpu_name(name))
                    .map(String::from),
            );
        }
        Ok((names.into_iter().collect::<Vec<_>>().join("\n") + "\n").into_bytes())
    });
}

//! `gpu offers --provider vast`: the filtered offer list. It searches through
//! the same `OfferSearch` that `gpu up`, `gpu run` and `gpu job start` use with
//! `--yes`, so every listed ID passes their `--offer` check with the same
//! flags. Read-only: it rents nothing.

use crate::cli::OffersFlags;
use crate::ctx::Ctx;
use crate::error::{Error, ExitCode, Result};
use crate::history::stable_sort_by_key;
use crate::launch::{validate_launch_args, UpArgs};
use crate::pyfmt::{fixed, float_repr, percent, py_str, shell_quote};
use crate::pyjson::{Dict, Value};
use crate::table::{aligned_rows, Column};
use crate::vast::offers::{
    field, gpu_power_w, gpu_ram_gb, offer_number, offer_price, watts_text, OfferSearch, NO_OFFERS,
};
use crate::vast::Vast;

pub const DEFAULT_LIMIT: i64 = 20;

/// One listed offer, in the units the launch commands report.
struct Row {
    id: Value,
    /// Stable across searches, unlike the offer ID.
    machine_id: Value,
    gpu: String,
    num_gpus: Value,
    gpu_ram_gb: Option<f64>,
    /// Each GPU's power limit in watts (Vast's `gpu_max_power`), when listed.
    gpu_max_power_w: Option<f64>,
    /// What a launch reports as `price_per_hour`: `min_bid` with
    /// `--interruptible`, otherwise the total hourly price.
    price_per_hour: Option<f64>,
    reliability: f64,
    verification: String,
    location: Option<String>,
    /// A job or instance started on the machine in this mode in the last
    /// 7 days, with no host failure since (see `gpu launches`).
    known_good: bool,
}

/// The launch arguments these flags search with: a non-interactive `--yes`
/// launch, which applies `verified=true` unless `--unverified`, exactly as
/// `--offer ID` does.
fn launch_args(flags: &OffersFlags) -> UpArgs {
    UpArgs {
        mode: Some(mode(flags).into()),
        gpu: flags.gpu.clone(),
        num_gpus: flags.num_gpus.unwrap_or(1),
        min_gpu_ram: flags.min_gpu_ram,
        gpu_power: crate::launch::PowerBounds {
            min: flags.min_gpu_power,
            max: flags.max_gpu_power,
        },
        max_price: flags.max_price,
        interruptible: flags.interruptible,
        disk: flags.disk,
        yes: true,
        reliability: flags.reliability,
        unverified: flags.unverified,
        ..UpArgs::default()
    }
}

fn mode(flags: &OffersFlags) -> &str {
    flags.mode.as_deref().unwrap_or("container")
}

fn row(offer: &Dict, interruptible: bool, known_good: bool) -> Result<Row> {
    let price = if interruptible {
        match offer.get("min_bid") {
            Some(value) => offer_number("min_bid", value)?,
            None => f64::INFINITY,
        }
    } else {
        offer_price(offer)?
    };
    Ok(Row {
        id: field(offer, "id")?.clone(),
        machine_id: offer.get("machine_id").cloned().unwrap_or(Value::Null),
        gpu: py_str(field(offer, "gpu_name")?),
        num_gpus: offer.get("num_gpus").cloned().unwrap_or(Value::Null),
        gpu_ram_gb: gpu_ram_gb(offer),
        gpu_max_power_w: gpu_power_w(offer),
        price_per_hour: price.is_finite().then_some(price),
        reliability: offer_number(
            "reliability",
            offer.get("reliability").unwrap_or(&Value::Int(0)),
        )?,
        verification: offer
            .get("verification")
            .map(py_str)
            .unwrap_or_else(|| "unknown".into()),
        location: offer.get("geolocation").map(py_str),
        known_good,
    })
}

impl Row {
    fn json(&self) -> Value {
        let mut dict = Dict::new();
        dict.insert("id", self.id.clone());
        dict.insert("machine_id", self.machine_id.clone());
        dict.insert("gpu", Value::str(&self.gpu));
        dict.insert("num_gpus", self.num_gpus.clone());
        dict.insert(
            "gpu_ram_gb",
            self.gpu_ram_gb.map_or(Value::Null, Value::Float),
        );
        dict.insert(
            "gpu_max_power_w",
            self.gpu_max_power_w.map_or(Value::Null, Value::Float),
        );
        dict.insert(
            "price_per_hour",
            self.price_per_hour.map_or(Value::Null, Value::Float),
        );
        dict.insert("reliability", Value::Float(self.reliability));
        dict.insert("verification", Value::str(&self.verification));
        dict.insert(
            "location",
            self.location.as_deref().map_or(Value::Null, Value::str),
        );
        dict.insert("known_good", Value::Bool(self.known_good));
        Value::Dict(dict)
    }

    fn cells(&self) -> [String; 10] {
        [
            py_str(&self.id),
            match &self.machine_id {
                Value::Null => "?".into(),
                machine if self.known_good => format!("{}*", py_str(machine)),
                machine => py_str(machine),
            },
            self.gpu.clone(),
            format!("x{}", py_str(&self.num_gpus)),
            self.gpu_ram_gb
                .map_or_else(|| "? GB".into(), |gb| format!("{} GB", fixed(gb, 1))),
            self.gpu_max_power_w
                .map_or_else(|| "?".into(), |w| format!("{}W", watts_text(w))),
            self.price_per_hour
                .map_or_else(|| "?".into(), |price| format!("${}", fixed(price, 3))),
            percent(self.reliability, 1),
            self.verification.clone(),
            self.location.clone().unwrap_or_else(|| "?".into()),
        ]
    }
}

/// Reorder by `--sort`; without it, keep the order `--yes` measures its
/// known-good margin from, cheapest first.
fn sort(rows: &mut [Row], by: Option<&str>) {
    match by {
        Some("price") => stable_sort_by_key(rows, |r| r.price_per_hour.unwrap_or(f64::INFINITY)),
        Some("gpu-ram") => stable_sort_by_key(rows, |r| -r.gpu_ram_gb.unwrap_or(-1.0)),
        Some("reliability") => stable_sort_by_key(rows, |r| -r.reliability),
        _ => {}
    }
}

/// The launch that takes `row` with the same filters, for the `Next:` hint.
fn next_launch(flags: &OffersFlags, row: &Row) -> String {
    let mut args = vec![
        "--gpu".to_string(),
        shell_quote(&row.gpu),
        "--offer".into(),
        py_str(&row.id),
    ];
    if let Some(n) = flags.num_gpus {
        args.extend(["--num-gpus".into(), n.to_string()]);
    }
    let numbers = [
        ("--min-gpu-ram", flags.min_gpu_ram),
        ("--max-price", flags.max_price),
        ("--reliability", flags.reliability),
    ];
    for (flag, value) in numbers {
        if let Some(value) = value {
            args.extend([flag.into(), float_repr(value)]);
        }
    }
    let power = [
        ("--min-gpu-power", flags.min_gpu_power),
        ("--max-gpu-power", flags.max_gpu_power),
    ];
    for (flag, watts) in power {
        if let Some(watts) = watts {
            args.extend([flag.into(), watts.to_string()]);
        }
    }
    if let Some(disk) = flags.disk {
        args.extend(["--disk".into(), disk.to_string()]);
    }
    if flags.unverified {
        args.push("--unverified".into());
    }
    let filters = args.join(" ");
    if flags.interruptible {
        format!(
            "gpu up {filters} --interruptible --mode {} --no-repo --expire 2h --yes",
            mode(flags)
        )
    } else if mode(flags) == "vm" {
        format!(
            "gpu run {filters} --mode vm --expire 30m --yes -- COMMAND (gpu job start takes the same flags; gpu up adds --no-repo)"
        )
    } else {
        format!(
            "gpu run {filters} --expire 30m --yes -- COMMAND (gpu job start takes the same flags; gpu up adds --mode container)"
        )
    }
}

pub fn list(ctx: &Ctx, flags: &OffersFlags, cfg: &Dict) -> Result<()> {
    let args = launch_args(flags);
    validate_launch_args(&args)?;
    let limit = flags.limit.unwrap_or(DEFAULT_LIMIT);
    if limit < 1 {
        return Err(Error::usage("--limit must be at least 1"));
    }
    let mode = mode(flags);
    let gpu = flags.gpu.as_deref().filter(|g| !g.is_empty());
    let search = OfferSearch::new(Vast::new(ctx), &args, cfg)?;
    ctx.result("provider", Value::str("vast"));
    ctx.result("mode", Value::str(mode));
    ctx.result("query", Value::str(search.query(mode, gpu)));
    let offers = search.offers(mode, gpu)?;
    if offers.is_empty() {
        return Err(Error::status(ExitCode::NoCapacity, NO_OFFERS));
    }
    let typed_mode = crate::vast::Mode::try_from(mode)?;
    let prefer = crate::launches::Preference::load(ctx, cfg, typed_mode)?;
    let mut rows = offers
        .iter()
        .map(|offer| row(offer, flags.interruptible, prefer.is_known_good(offer)))
        .collect::<Result<Vec<_>>>()?;
    sort(&mut rows, flags.sort.as_deref());
    let matched = rows.len();
    rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    ctx.result("matched", Value::Int(matched as i64));
    ctx.result("offers", Value::List(rows.iter().map(Row::json).collect()));

    let header = [
        "ID",
        "Machine",
        "GPU",
        "N",
        "GPU RAM",
        "Pwr",
        if flags.interruptible {
            "Bid/hr"
        } else {
            "$/hr"
        },
        "Rel.",
        "Host",
        "Location",
    ]
    .map(String::from);
    let table = std::iter::once(header)
        .chain(rows.iter().map(Row::cells))
        .collect::<Vec<_>>();
    let lines = aligned_rows(
        &table,
        [
            Column::Left,
            Column::Left,
            Column::Left,
            Column::Right,
            Column::Right,
            Column::Right,
            Column::Right,
            Column::Right,
            Column::Left,
            Column::Plain,
        ],
    );
    for line in lines {
        ctx.println(line.trim_end())?;
    }
    ctx.println(&format!(
        "{} of {} matching {}.",
        rows.len(),
        matched,
        crate::table::noun(matched, "offer")
    ))?;
    if rows.iter().any(|row| row.known_good) {
        ctx.println(&format!(
            "* known good: a job or instance started on the machine in {mode} mode in the last 7 days. gpu up, run and job start with --yes and no --offer take the cheapest known-good offer priced within {} of the cheapest.",
            crate::launches::margin_text(crate::launches::margin(cfg)?)
        ))?;
    }
    ctx.println(&format!("Next: {}", next_launch(flags, &rows[0])))
}

mod accuracy;
mod chart;
mod comparison;
mod config;
mod control;
mod debug;
mod entities;
mod homeassistant;
mod i18n;
mod logbuf;
mod market;
mod nordpool;
mod openamber;
mod openmeteo;
mod planning;
mod pv_switch;
mod run;
mod station;
mod store;
mod training;
mod web;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::{Parser, Subcommand};
use dess_victron::probe::ProbeReport;
use dess_victron::{Venus, VenusOptions};
use jiff::Timestamp;
use tracing_subscriber::EnvFilter;

use crate::config::Config;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print a read-only report on a GX device's configuration.
    Probe {
        /// Host name or IP address of the GX device.
        #[arg(long)]
        host: String,
        #[arg(long, default_value_t = 1883)]
        port: u16,
        /// VRM portal id; discovered when not given.
        #[arg(long)]
        portal_id: Option<String>,
        /// How long to watch for changing values after the full publish.
        #[arg(long, default_value_t = 15)]
        seconds: u64,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Print the plan the optimiser would follow right now. Read-only.
    Plan {
        /// `options.json` (Home Assistant app) or a TOML file.
        #[arg(long, default_value = "dess.toml")]
        config: PathBuf,
        /// Where the database lives (prices and recorded history).
        #[arg(long, default_value = "data")]
        data_dir: PathBuf,
        /// How many slots to print.
        #[arg(long, default_value_t = 32)]
        rows: usize,
    },
    /// Train the price model on recent history and report how it does on
    /// held-out days, against the recent-median estimate. Reads a NED key
    /// from `NED_API_KEY`, if set.
    PriceBacktest {
        /// Days of history to train on.
        #[arg(long, default_value_t = 180)]
        days: i64,
        /// Also train on all but the last this many days and report how each
        /// variant forecasts those, hour by hour.
        #[arg(long, default_value_t = 0)]
        test_days: i64,
    },
    /// Run the service: record, learn, plan and serve the page. It writes to
    /// the GX device only with `dryrun: false` and the page's switch on.
    Run {
        /// `options.json` (Home Assistant app) or a TOML file.
        #[arg(long, default_value = "dess.toml")]
        config: PathBuf,
        /// Where the database lives.
        #[arg(long, default_value = "data")]
        data_dir: PathBuf,
        /// Address for the web page (Home Assistant ingress uses port 8099).
        #[arg(long, default_value = "127.0.0.1:8099")]
        listen: std::net::SocketAddr,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,rumqttc=warn")),
        )
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(logbuf::Tee)
        .init();

    // ring as the TLS crypto provider (see the rustls dependency).
    let _ = rustls::crypto::ring::default_provider().install_default();

    match Cli::parse().command {
        Command::Probe {
            host,
            port,
            portal_id,
            seconds,
            json,
        } => {
            probe(
                VenusOptions {
                    host,
                    port,
                    portal_id,
                },
                Duration::from_secs(seconds),
                json,
            )
            .await
        }
        Command::Plan {
            config,
            data_dir,
            rows,
        } => plan(Config::load(&config)?, &data_dir, rows).await,
        Command::PriceBacktest { days, test_days } => price_backtest(days, test_days).await,
        Command::Run {
            config,
            data_dir,
            listen,
        } => run::run(Config::load(&config)?, &data_dir, listen).await,
    }
}

async fn probe(options: VenusOptions, watch: Duration, json: bool) -> anyhow::Result<()> {
    let started = Instant::now();
    let venus = Venus::connect(options, Duration::from_secs(15)).await?;
    if let Err(error) = venus.full_publish(Duration::from_secs(30)).await {
        // Slow links (a VPN) can take longer; report what did arrive.
        tracing::warn!(%error, "continuing with the values received so far");
    }
    tokio::time::sleep(watch).await;
    let report = venus.with_snapshot(|snapshot| {
        ProbeReport::from_snapshot(
            venus.portal_id(),
            snapshot,
            started.elapsed().as_secs_f64(),
            Timestamp::now(),
        )
    });
    venus.close().await;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{report}");
    }
    Ok(())
}

/// The HTTP client for prices and weather.
pub fn http_client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!(
            "dess-oxide/",
            env!("CARGO_PKG_VERSION"),
            " (+https://github.com/georgeboot/dess-oxide)"
        ))
        .timeout(Duration::from_secs(30))
        .build()?)
}

async fn plan(config: Config, data_dir: &std::path::Path, rows: usize) -> anyhow::Result<()> {
    let tariff = config
        .tariff
        .as_ref()
        .context("planning needs a [tariff] section")?
        .to_tariff()?;
    std::fs::create_dir_all(data_dir)?;
    let store = std::sync::Mutex::new(store::Store::open(&data_dir.join("dess.db"))?);
    let client = http_client()?;
    let now = Timestamp::now();

    let nordpool = nordpool::NordPool::new(client.clone(), &config.prices.area);
    planning::update_prices(&store, &nordpool, now, &tariff.time_zone).await?;
    // The models the service trained, when they're in use.
    let models = training::StoredModels::load(&planning::lock(&store));
    let (weather, pv) = match planning::resolve_location(&client, &config).await {
        Ok(location) => {
            let weather = openmeteo::forecast(&client, location).await?;
            let pv = planning::pv_from_weather(&weather, &config, location, models.pv.as_ref());
            (weather, pv)
        }
        Err(error) => {
            tracing::warn!("no weather: {error:#}");
            Default::default()
        }
    };

    let venus = Venus::connect(
        VenusOptions {
            host: config.victron.host.clone(),
            port: config.victron.port,
            portal_id: config.victron.portal_id.clone(),
        },
        Duration::from_secs(15),
    )
    .await?;
    venus.full_publish(Duration::from_secs(30)).await?;
    let started = Instant::now();
    let view = venus.with_snapshot(|snapshot| {
        let store = planning::lock(&store);
        planning::make_plan(
            now,
            snapshot,
            &store,
            &config,
            &tariff,
            planning::ForecastInputs {
                pv: &pv,
                weather: &weather,
                models: models.as_models(),
                outage: planning::outage_window(&store, now),
                soc: None,
                next_legionella: None,
                pv_switch_on: None,
                price_forecast: &std::collections::BTreeMap::new(),
            },
        )
    })?;
    let elapsed = started.elapsed();
    venus.close().await;

    println!(
        "SoC {:.0} %, capacity {:.1} kWh, charge ≤ {:.1} kW, discharge ≤ {:.1} kW; planned in {elapsed:?}\n",
        view.soc,
        view.battery.capacity.0 / 1000.0,
        view.battery.max_charge_ac.0 / 1000.0,
        view.battery.max_discharge_ac.0 / 1000.0,
    );
    print!(
        "{}",
        planning::render(&view.plan, &view.forecasts, &tariff.time_zone, rows)
    );
    Ok(())
}

async fn price_backtest(days: i64, test_days: i64) -> anyhow::Result<()> {
    use dess_models::price::{self, PriceHour};
    let client = http_client()?;
    let tz = jiff::tz::TimeZone::get("Europe/Amsterdam")?;
    let today = Timestamp::now().to_zoned(jiff::tz::TimeZone::UTC).date();
    // Today's prices are published; with a test, include them.
    let until = if test_days > 0 {
        today.tomorrow()?
    } else {
        today
    };
    let from = today.checked_sub(jiff::ToSpan::days(days))?;
    let prices = market::prices(&client, from, until).await?;
    let gas = market::gas(&client, from.checked_sub(jiff::ToSpan::days(2))?, until).await?;
    // In half years: a longer archive in one go times out.
    let mut weather = std::collections::BTreeMap::new();
    let mut start = from;
    while start <= until {
        let end = start.checked_add(jiff::ToSpan::days(180))?.min(until);
        weather.extend(market::weather(&client, Some((start, end))).await?);
        start = end.tomorrow()?;
    }
    let ned = match std::env::var("NED_API_KEY") {
        Ok(key) if !key.is_empty() => Some(market::ned(&client, &key, from, until).await?),
        _ => None,
    };
    eprintln!(
        "{} hours of prices, {} of weather, {} of NED",
        prices.len(),
        weather.len(),
        ned.as_ref().map_or(0, std::collections::BTreeMap::len)
    );
    let hours = |with_ned: bool, with_gas: bool| -> Vec<PriceHour> {
        prices
            .iter()
            .filter_map(|(&hour, &p)| {
                let mut inputs = weather.get(&hour)?.clone();
                if with_ned {
                    inputs.extend(ned.as_ref()?.get(&hour)?);
                }
                if with_gas {
                    // The gas price a day earlier: known when the forecast is made.
                    inputs.push(*gas.range(..=hour - 86_400).next_back()?.1);
                }
                Some(PriceHour {
                    hour,
                    inputs,
                    level: price::level(&prices, hour)?,
                    price: p,
                })
            })
            .collect()
    };
    let report = |name: &str, hours: &[PriceHour]| match price::fit(hours, &tz) {
        Some(fit) => println!(
            "{name}: {} hours, held-out error {:.2} ct/kWh, recent median {:.2} ct/kWh",
            fit.hours,
            fit.validation_mae / 10.0,
            fit.baseline_mae / 10.0
        ),
        None => println!("{name}: not enough hours"),
    };
    report("weather", &hours(false, false));
    report("weather + gas", &hours(false, true));
    if test_days > 0 {
        let variants = [
            ("weather", hours(false, false)),
            ("weather + gas", hours(false, true)),
        ];
        forecast_last_days(&variants, test_days, &tz)?;
    }
    if ned.is_some() {
        report("weather + NED", &hours(true, false));
        report("weather + NED + gas", &hours(true, true));
    }
    Ok(())
}

/// Trains each variant on all but the last `test_days` days and prints how
/// it forecasts those, hour by hour.
fn forecast_last_days(
    variants: &[(&str, Vec<dess_models::price::PriceHour>)],
    test_days: i64,
    tz: &jiff::tz::TimeZone,
) -> anyhow::Result<()> {
    use dess_models::price::{self, PriceHour};
    let cut = Timestamp::now().as_second() - test_days * 86_400;
    let cut = cut - cut.rem_euclid(86_400);
    let mut predictions = Vec::new();
    for (name, all) in variants {
        let (train, test): (Vec<PriceHour>, Vec<PriceHour>) =
            all.iter().cloned().partition(|h| h.hour < cut);
        let Some(fit) = price::fit(&train, tz) else {
            continue;
        };
        let p: Vec<(i64, f64, f64)> = test
            .iter()
            .filter_map(|h| {
                Some((
                    h.hour,
                    h.price,
                    fit.model.predict(h.hour, &h.inputs, h.level, tz)?,
                ))
            })
            .collect();
        let mae = p.iter().map(|(_, a, f)| (a - f).abs()).sum::<f64>() / p.len().max(1) as f64;
        println!(
            "{name}, trained before the last {test_days} days: error on them {:.2} ct/kWh",
            mae / 10.0
        );
        predictions.push(p);
    }
    println!("hour (UTC)            actual  weather  +gas   ct/kWh spot");
    if let [a, b] = predictions.as_slice() {
        for ((hour, actual, f1), (_, _, f2)) in a.iter().zip(b) {
            let at = Timestamp::from_second(*hour)?;
            println!(
                "{at}  {:6.1}  {:6.1}  {:6.1}",
                actual / 10.0,
                f1 / 10.0,
                f2 / 10.0
            );
        }
    }
    Ok(())
}

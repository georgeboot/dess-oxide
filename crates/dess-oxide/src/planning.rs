//! Builds a plan from live data: the GX snapshot, stored prices and history,
//! and the baseline forecasts. Used by the `plan` command and, next, by the
//! shadow planner in `run`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Mutex;

use anyhow::Context;
use dess_core::battery::BatteryModel;
use dess_core::capacity::CapacityFit;
use dess_core::efficiency::LearnedLosses;
use dess_core::planner::{self, Plan, PlanRequest, PlannerSettings, SlotForecast};
use dess_core::solar::Orientation;
use dess_core::tariff::Tariff;
use dess_core::weather::{PvArray, Weather};
use dess_core::{EurPerKwh, Slot, WattHours, Watts, forecast, prices};
use dess_victron::Snapshot;
use dess_victron::reading::{self, BatteryInfo};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ToSpan};
use tracing::{debug, warn};

use crate::config::{CheapestStartConfig, Config, HistoryConfig, LocationConfig, RelayAction};
use crate::nordpool::NordPool;
use crate::store::{SlotFlows, Store};
use dess_models::features::HourWeather;
use dess_models::heatpump::HpModel;
use dess_models::hot_water::HotWaterModel;
use dess_models::load::LoadModel;

/// Days of price history used to estimate prices beyond the published ones.
pub const PRICE_LOOKBACK_DAYS: i32 = 14;
/// The horizon always reaches at least this far, with estimated prices.
const MIN_HORIZON_HOURS: i64 = 48;
/// Load used before any history has been recorded.
const FALLBACK_LOAD: Watts = Watts(600.0);

/// Nothing to plan with yet: normal right after a first start.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("no day-ahead prices yet")]
pub struct NoPrices;

/// The expected outage window from the page's settings, if one is set and
/// hasn't ended yet.
pub fn outage_window(store: &Store, now: Timestamp) -> Option<(Timestamp, Timestamp)> {
    if store.setting(OUTAGE_EXPECTED).ok().flatten().as_deref() != Some("on") {
        return None;
    }
    let start: Timestamp = store.setting(OUTAGE_START).ok().flatten()?.parse().ok()?;
    let hours: f64 = store.setting(OUTAGE_HOURS).ok().flatten()?.parse().ok()?;
    let end = start + SignedDuration::from_secs_f64(hours.clamp(0.25, 72.0) * 3600.0);
    (end > now).then_some((start, end))
}

/// When to start the flexible run (the dishwasher), from the plan.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CheapestStart {
    pub start: Timestamp,
    pub end: Timestamp,
    /// The close of the night window it was chosen in.
    pub window_end: Timestamp,
    /// The run's expected cost at this start, €.
    pub cost: f64,
    /// The window's first possible start, and the run's cost there.
    pub first_start: Timestamp,
    pub first_cost: f64,
    /// Whether it relies on estimated prices (tomorrow's aren't out yet).
    pub estimated_price: bool,
}

/// The cheapest start for the configured run in the next night window that
/// it still fits in, at the marginal cost of its extra load under the plan's
/// policy: battery, PV and export included, not just the spot price.
pub fn cheapest_start(
    view: &PlanView,
    run: &CheapestStartConfig,
    tz: &TimeZone,
    now: Timestamp,
) -> Option<CheapestStart> {
    let duration = SignedDuration::from_secs_f64(run.hours * 3600.0);
    let today = now.to_zoned(tz.clone()).date();
    let at = |day: jiff::civil::Date, time| day.to_datetime(time).to_zoned(tz.clone()).ok();
    let (open, close) = (-1..=1).find_map(|offset: i64| {
        let day = today.checked_add(offset.days()).ok()?;
        let close_day = if run.finish_by <= run.earliest {
            day.tomorrow().ok()?
        } else {
            day
        };
        let open = at(day, run.earliest)?.timestamp().max(now);
        let close = at(close_day, run.finish_by)?.timestamp();
        (open + duration <= close).then_some((open, close))
    })?;

    let slots: Vec<Slot> = view.plan.slots.iter().map(|s| s.slot).collect();
    let costs = dess_core::control::marginal_costs(
        &view.plan,
        &view.forecasts,
        &view.battery,
        &view.settings,
        view.min_soc,
        Watts(run.kwh / run.hours * 1000.0),
    );
    let needed = (run.hours * 4.0).ceil() as usize;
    let (i, mean) = dess_core::control::cheapest_run(&slots, &costs, open, close, needed)?;
    let first = slots.iter().position(|s| s.start() >= open)?;
    let first_mean = costs.get(first..first + needed)?.iter().sum::<f64>() / needed as f64;
    let start = slots[i].start();
    Some(CheapestStart {
        start,
        end: start + duration,
        window_end: close,
        cost: mean * run.kwh,
        first_start: slots[first].start(),
        first_cost: first_mean * run.kwh,
        estimated_price: view.plan.slots[i..i + needed]
            .iter()
            .any(|s| s.estimated_price),
    })
}

pub const OUTAGE_EXPECTED: &str = "outage_expected";
pub const OUTAGE_START: &str = "outage_start";
pub const OUTAGE_HOURS: &str = "outage_hours";

/// What a price update found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PriceUpdate {
    /// Whether any new prices were stored.
    pub changed: bool,
    /// Whether tomorrow's final prices are complete.
    pub tomorrow_complete: bool,
}

/// Fetches missing day-ahead prices: the lookback window, today and tomorrow.
pub async fn update_prices(
    store: &Mutex<Store>,
    nordpool: &NordPool,
    now: Timestamp,
    tz: &TimeZone,
) -> anyhow::Result<PriceUpdate> {
    let today = now.to_zoned(tz.clone()).date();
    let mut update = PriceUpdate::default();
    for offset in -PRICE_LOOKBACK_DAYS..=1 {
        let date = today.checked_add(offset.days())?;
        let from = Slot::containing(date.to_zoned(tz.clone())?.timestamp());
        let until = Slot::containing(date.tomorrow()?.to_zoned(tz.clone())?.timestamp());
        let expected = usize::try_from((until.start_unix() - from.start_unix()) / 900)?;
        if lock(store).final_price_count(from, until)? >= expected {
            update.tomorrow_complete |= offset == 1;
            continue;
        }
        match nordpool.day(date).await {
            Ok(Some(day)) => {
                lock(store).save_prices(&day.slots, day.is_final, "nordpool", now.as_second())?;
                update.changed = true;
                update.tomorrow_complete |=
                    offset == 1 && day.is_final && day.slots.len() >= expected;
            }
            Ok(None) => debug!(%date, "prices not published yet"),
            Err(error) => warn!(%date, "{error:#}"),
        }
    }
    Ok(update)
}

pub fn lock(store: &Mutex<Store>) -> std::sync::MutexGuard<'_, Store> {
    store.lock().expect("store lock poisoned")
}

/// A plan and everything it was made from.
#[derive(Debug, Clone)]
pub struct PlanView {
    pub planned_at: Timestamp,
    pub soc: f64,
    pub battery: BatteryModel,
    pub forecasts: Vec<SlotForecast>,
    /// The heat pump's part of each forecast's load, when modelled.
    pub heat_pump: Vec<Option<Watts>>,
    pub settings: PlannerSettings,
    pub min_soc: f64,
    /// What limits the battery's power, for the page.
    pub limits: PowerLimits,
    pub plan: Plan,
}

/// Learned models in use (each only once it beat its baseline).
#[derive(Debug, Default, Clone, Copy)]
pub struct Models<'a> {
    pub heat_pump: Option<&'a HpModel>,
    pub load: Option<&'a LoadModel>,
    /// Hot water, forecast apart from heating (OpenAmber).
    pub hot_water: Option<&'a HotWaterModel>,
}

/// What the plan is made from, besides the GX snapshot and the store.
#[derive(Debug, Clone, Copy)]
pub struct ForecastInputs<'a> {
    pub pv: &'a BTreeMap<Slot, Watts>,
    /// The latest weather forecast.
    pub weather: &'a BTreeMap<Slot, Weather>,
    pub models: Models<'a>,
    /// An expected outage, `[start, end)`.
    pub outage: Option<(Timestamp, Timestamp)>,
    /// A finer SoC than the BMS reports, if the recorder has one (%).
    pub soc: Option<f64>,
    /// When OpenAmber's next legionella run is due.
    pub next_legionella: Option<Timestamp>,
    /// Whether the PV switch in Home Assistant is on, when there is one and
    /// its state is known.
    pub pv_switch_on: Option<bool>,
    /// The price model's prices for slots not yet published.
    pub price_forecast: &'a BTreeMap<Slot, EurPerKwh>,
}

/// During an expected outage, plan for more load and less PV than forecast,
/// so the battery holds out even when the forecast is off.
const OUTAGE_LOAD_MARGIN: f64 = 1.3;
const OUTAGE_PV_MARGIN: f64 = 0.7;

/// Plans from the current snapshot, stored prices and history.
pub fn make_plan(
    now: Timestamp,
    snapshot: &Snapshot,
    store: &Store,
    config: &Config,
    tariff: &Tariff,
    inputs: ForecastInputs<'_>,
) -> anyhow::Result<PlanView> {
    let soc = match inputs.soc {
        Some(soc) => soc,
        None => reading::sample(snapshot, now)?.soc_pct,
    };
    let info = usual_bms_limits(store, reading::battery_info(snapshot), now)?;
    let fit = learned_capacity(store, now)?;
    let losses = learned_losses(store, now, info.inverter_units)?;
    let (mut battery, mut limits) = battery_model(&info, &losses, fit.usable_wh())?;
    // The cells' own round trip: from the BMS's counters, else from the
    // charge and discharge stretches.
    let counters = cell_round_trip(store, &config.history, now)?.map(|c| c.round_trip);
    if let Some(round_trip) = counters.or(fit.round_trip()) {
        battery.cell_efficiency = round_trip.sqrt().clamp(0.9, 1.0);
    }
    if let Some(draw) = learned_bypass_draw(store) {
        battery.bypass_draw = Some(Watts(draw));
    }
    let full = battery.dc_for_ac(battery.max_charge_ac).0 / battery.cell_efficiency.clamp(0.5, 1.0);
    (battery.charge_taper, limits.taper_measured) = charge_taper(&charge_taper_stats(store), full);
    let lookback =
        Slot::containing(now - SignedDuration::from_hours(24 * i64::from(PRICE_LOOKBACK_DAYS + 1)));
    let prices = store.prices(
        lookback,
        Slot::containing(now + SignedDuration::from_hours(72)),
    )?;
    let history = load_history(
        store,
        &config.history,
        config.ev.on_input,
        Some(&battery),
        lookback,
    )?;
    let mut heat_pump = Vec::new();
    let loads = |slots: &[Slot]| {
        let loads = house_load(
            slots,
            store,
            config,
            &tariff.time_zone,
            now,
            inputs,
            &history,
        )?;
        heat_pump = loads.iter().map(|l| l.heat_pump).collect();
        Ok(loads.into_iter().map(|l| l.total).collect())
    };
    let min_soc = min_soc(&info);
    let forecasts = slot_forecasts(
        now,
        &prices,
        tariff,
        loads,
        (inputs.pv, inputs.price_forecast),
        (min_soc, OUTAGE_MIN_SOC.min(min_soc)),
        inputs.outage,
    )?;
    let mut forecasts = forecasts;
    if config.ev.on_input {
        // The EV isn't forecast, but a car charging now likely charges on
        // for the rest of this slot.
        let ev = reading::sample(snapshot, now)?.load_in.0;
        if let Some(first) = forecasts.first_mut().filter(|_| ev > 500.0) {
            first.load = Watts(first.load.0 + ev);
        }
    }
    let settings = planner_settings(config, &forecasts);
    let plan = planner::plan(&PlanRequest {
        now,
        soc_pct: soc,
        pv_on: pv_on(snapshot, config, inputs.pv_switch_on),
        battery: &battery,
        slots: &forecasts,
        settings: &settings,
    });
    Ok(PlanView {
        planned_at: now,
        soc,
        battery,
        forecasts,
        heat_pump,
        settings,
        min_soc,
        limits,
        plan,
    })
}

/// Mean house load per slot since `from`, without the EV: recorded slots,
/// plus hours from Home Assistant's statistics where nothing was recorded
/// (each hour's mean spread over its four slots).
///
/// The battery's part comes from its DC counters (the BMS's) through
/// `battery`'s loss curves and standby draw; without a model, DC counts as
/// AC. Without both counters, only the recordings count: the derived load
/// would be wrong whenever the battery moved.
pub fn load_history(
    store: &Store,
    history: &HistoryConfig,
    ev_on_input: bool,
    battery: Option<&BatteryModel>,
    from: Slot,
) -> anyhow::Result<Vec<(Slot, Watts)>> {
    let mut by_slot: BTreeMap<Slot, Watts> = store
        .load_history(from, !ev_on_input)?
        .into_iter()
        .collect();
    let roles = [
        "grid_import",
        "grid_export",
        "pv",
        "battery_dc_in",
        "battery_dc_out",
        "ev",
    ]
    .map(|role| history.of(role));
    let [import, export, _, battery_dc_in, battery_dc_out, _] = &roles;
    // Without the battery's flows the derived load would be wrong whenever
    // the battery moved: then only dess-oxide's own recordings count.
    if import.is_empty()
        || export.is_empty()
        || battery_dc_in.is_empty()
        || battery_dc_out.is_empty()
    {
        return Ok(by_slot.into_iter().collect());
    }
    let entities: Vec<&str> = roles.iter().flatten().copied().collect();
    for (hour, values) in store.ha_hourly(&entities, from.start())? {
        // A role's sum, if every one of its sensors has a value: otherwise
        // the load would be wrong, and the hour is skipped.
        let sum = |sensors: &[&str]| -> Option<f64> {
            sensors.iter().map(|e| values.get(*e).copied()).sum()
        };
        if entities
            .iter()
            .any(|e| values.get(*e).is_some_and(|&kwh| implausible(kwh)))
        {
            continue;
        }
        let Some([imported, exported, pv, battery_in, battery_out, ev]) = roles
            .iter()
            .map(|sensors| sum(sensors))
            .collect::<Option<Vec<f64>>>()
            .and_then(|v| <[f64; 6]>::try_from(v).ok())
        else {
            continue;
        };
        let (battery_in, battery_out) = match battery {
            Some(model) => ac_from_dc(model, battery_in, battery_out),
            None => (battery_in, battery_out),
        };
        let load_kwh = imported - exported + pv - battery_in + battery_out - ev;
        // Clearly below zero, the sensors disagree about the hour.
        if load_kwh < -0.2 {
            continue;
        }
        let load_kwh = load_kwh.max(0.0);
        let Some(first) = Slot::from_start_unix(hour) else {
            continue;
        };
        let mut slot = first;
        for _ in 0..4 {
            by_slot.entry(slot).or_insert(Watts(load_kwh * 1000.0));
            slot = slot.next();
        }
    }
    Ok(by_slot.into_iter().collect())
}

/// Most energy a meter can plausibly move in an hour, kWh. More, or less
/// than nothing, is a counter reset or a glitch in Home Assistant's
/// statistics, not energy that moved.
const PLAUSIBLE_HOUR_KWH: f64 = 100.0;

/// Whether an hour's reading from a Home Assistant energy sensor is a glitch.
pub fn implausible(kwh: f64) -> bool {
    !(-0.01..=PLAUSIBLE_HOUR_KWH).contains(&kwh)
}

/// The AC energy (kWh) into and out of the inverters in an hour that moved
/// `dc_in` and `dc_out` kWh at the battery, each at a steady power over the
/// hour. The standby draw is AC in.
fn ac_from_dc(battery: &BatteryModel, dc_in: f64, dc_out: f64) -> (f64, f64) {
    let into = battery
        .charge_loss
        .ac_for_charging(dc_in * 1000.0)
        .map_or(dc_in, |w| w / 1000.0);
    let out = battery.discharge_loss.ac_from_discharging(dc_out * 1000.0) / 1000.0;
    (into + battery.standby.0 / 1000.0, out)
}

/// What recorded slots cost at the tariff's prices, and what they would have
/// cost without the battery: the same load and PV, netted per slot.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Money {
    /// Bought less sold.
    pub actual: f64,
    pub bought: f64,
    pub sold: f64,
    pub without_battery: f64,
    /// Hours recorded (with prices).
    pub hours: f64,
}

pub fn money(flows: &[SlotFlows], spot: &BTreeMap<Slot, EurPerKwh>, tariff: &Tariff) -> Money {
    let kwh = |wh: WattHours| wh.0 / 1000.0;
    let mut money = Money::default();
    for f in flows {
        let Some(prices) = spot
            .get(&f.slot)
            .and_then(|&s| tariff.prices(f.slot, s).ok())
        else {
            continue;
        };
        let (buy, sell) = (prices.buy.0, prices.sell.0);
        money.bought += kwh(f.import) * buy;
        money.sold += kwh(f.export) * sell;
        money.actual += kwh(f.import) * buy - kwh(f.export) * sell;
        let net = kwh(f.load) - kwh(f.pv);
        money.without_battery += net.max(0.0) * buy - (-net).max(0.0) * sell;
        money.hours += f.covered_seconds / 3600.0;
    }
    money
}

/// What the plan's first `slots` would cost the grid without the battery:
/// the same load and PV, with the PV off where exporting it would cost money
/// (if it can be switched).
#[cfg(test)]
pub fn cost_without_battery(view: &PlanView, pv_switchable: bool, slots: usize) -> f64 {
    view.plan
        .slots
        .iter()
        .zip(&view.forecasts)
        .take(slots)
        .map(|(s, f)| {
            let cost = |net_w: f64| {
                let kw = net_w / 1000.0;
                (kw.max(0.0) * s.prices.buy.0 - (-kw).max(0.0) * s.prices.sell.0) * s.hours
            };
            let with_pv = cost(f.load.0 - f.pv.0);
            if pv_switchable {
                with_pv.min(cost(f.load.0))
            } else {
                with_pv
            }
        })
        .sum()
}

/// Losses learned from the last half year of steady-state samples.
/// `units` inverter/chargers: their standby draw anchors the curves until
/// it's measured.
pub fn learned_losses(store: &Store, now: Timestamp, units: u32) -> anyhow::Result<LearnedLosses> {
    let today = now.as_second().div_euclid(86_400);
    Ok(dess_core::efficiency::fit_losses(
        &store.efficiency_bins(today - 180, today)?,
        dess_core::battery::STANDBY_PER_UNIT * f64::from(units),
    ))
}

/// Seconds of charging at the battery's limit, per SoC percent: `soc:sum
/// of W:samples;…`.
pub const CHARGE_TAPER: &str = "charge_taper";
/// Seconds at a SoC percent before its measured limit counts.
const MIN_TAPER_SAMPLES: f64 = 60.0;
/// Below this SoC the battery takes whatever the chargers give.
pub const TAPER_FROM_SOC: f64 = 80.0;

/// The stored taper measurements: SoC percent → (sum of W, samples).
pub fn charge_taper_stats(store: &Store) -> BTreeMap<u8, (f64, f64)> {
    store
        .setting(CHARGE_TAPER)
        .ok()
        .flatten()
        .map(|s| {
            s.split(';')
                .filter_map(|bin| {
                    let mut parts = bin.split(':');
                    Some((
                        parts.next()?.parse().ok()?,
                        (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Adds new measurements, older ones fading as new ones come in.
pub fn add_charge_taper_stats(store: &Store, new: &BTreeMap<u8, (f64, f64)>) -> anyhow::Result<()> {
    if new.is_empty() {
        return Ok(());
    }
    let mut stats = charge_taper_stats(store);
    for (soc, (sum, n)) in new {
        let entry = stats.entry(*soc).or_default();
        // A few hours of new samples outweigh the old ones.
        let decay = 0.98_f64.powf(n / 60.0);
        *entry = (entry.0 * decay + sum, entry.1 * decay + n);
    }
    let text: Vec<String> = stats
        .iter()
        .map(|(soc, (sum, n))| format!("{soc}:{sum}:{n}"))
        .collect();
    store.set_setting(CHARGE_TAPER, &text.join(";"))
}

/// How much the battery takes near full, `(SoC %, W at the terminals)`:
/// measured where there's enough, else a typical LFP shape (full power to
/// 95 %, falling to 30 % of it at 100 %), never rising with SoC and never
/// above `full`. Also how many SoC percents are measured.
pub fn charge_taper(stats: &BTreeMap<u8, (f64, f64)>, full: f64) -> (Vec<(f64, f64)>, usize) {
    let typical = |soc: f64| {
        if soc <= 95.0 {
            full
        } else {
            full * (1.0 - 0.7 * (soc - 95.0) / 5.0)
        }
    };
    let mut measured = 0;
    let mut lowest = full;
    let points = (TAPER_FROM_SOC as u8..=100)
        .map(|soc| {
            let w = match stats.get(&soc) {
                Some(&(sum, n)) if n >= MIN_TAPER_SAMPLES => {
                    measured += 1;
                    sum / n
                }
                _ => typical(f64::from(soc)),
            };
            lowest = lowest.min(w);
            (f64::from(soc), lowest)
        })
        .collect();
    (points, measured)
}

/// The battery model and current state, from the GX device, with learned
/// losses where there's enough data.
/// The inverters' measured draw in bypass, as `sum,samples` (fading).
pub const BYPASS_DRAW: &str = "bypass_draw";
/// Samples (seconds) needed before the measured bypass draw is used.
const MIN_BYPASS_SAMPLES: f64 = 600.0;

/// The stored bypass draw statistics: `(sum of watts, samples)`.
pub fn bypass_draw_stats(store: &Store) -> (f64, f64) {
    store
        .setting(BYPASS_DRAW)
        .ok()
        .flatten()
        .and_then(|s| {
            let (sum, n) = s.split_once(',')?;
            Some((sum.parse().ok()?, n.parse().ok()?))
        })
        .unwrap_or((0.0, 0.0))
}

/// The inverters' draw in bypass, once measured long enough.
pub fn learned_bypass_draw(store: &Store) -> Option<f64> {
    let (sum, n) = bypass_draw_stats(store);
    (n >= MIN_BYPASS_SAMPLES).then(|| sum / n)
}

/// Usable capacity learned from the last half year's long SoC stretches.
pub fn learned_capacity(store: &Store, now: Timestamp) -> anyhow::Result<CapacityFit> {
    let from = Slot::containing(now - SignedDuration::from_hours(24 * 180));
    Ok(dess_core::capacity::fit_capacity(&store.slot_energy(from)?))
}

/// The cells' own round trip, measured from the BMS's energy counters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CellRoundTrip {
    pub round_trip: f64,
    /// Energy charged over the record, kWh.
    pub charged_kwh: f64,
    /// Where the record starts: the first hour every counter covers.
    pub since: Timestamp,
}

/// The cells' round trip from the BMS's energy in and out counters, over
/// all of their history (see [`dess_core::capacity::round_trip_from_counters`]).
pub fn cell_round_trip(
    store: &Store,
    history: &HistoryConfig,
    now: Timestamp,
) -> anyhow::Result<Option<CellRoundTrip>> {
    let (into, out) = (history.of("battery_dc_in"), history.of("battery_dc_out"));
    if into.is_empty() || out.is_empty() {
        return Ok(None);
    }
    let sensors: Vec<&str> = into.iter().chain(&out).copied().collect();
    let rows = store.ha_hourly(&sensors, now - SignedDuration::from_hours(24 * 365 * 3))?;
    // Only the span every counter covers: outside it, energy went unmetered.
    let covered = |forward: bool| -> Option<i64> {
        let hours: Vec<i64> = sensors
            .iter()
            .map(|e| {
                let has =
                    |(_, v): &(&i64, &std::collections::HashMap<String, f64>)| v.contains_key(*e);
                if forward {
                    rows.iter().find(has).map(|(h, _)| *h)
                } else {
                    rows.iter().rev().find(has).map(|(h, _)| *h)
                }
            })
            .collect::<Option<_>>()?;
        if forward {
            hours.into_iter().max()
        } else {
            hours.into_iter().min()
        }
    };
    let (Some(first), Some(last)) = (covered(true), covered(false)) else {
        return Ok(None);
    };
    let mut hours = Vec::new();
    for values in rows.range(first..=last).map(|(_, v)| v) {
        // A missing hour's energy shows up in the counter's next one.
        let sum = |sensors: &[&str]| -> f64 { sensors.iter().filter_map(|e| values.get(*e)).sum() };
        if sensors
            .iter()
            .any(|e| values.get(*e).is_some_and(|&kwh| implausible(kwh)))
        {
            continue;
        }
        hours.push((sum(&into).max(0.0), sum(&out).max(0.0)));
    }
    Ok(
        dess_core::capacity::round_trip_from_counters(&hours).map(|round_trip| CellRoundTrip {
            round_trip,
            charged_kwh: hours.iter().map(|h| h.0).sum(),
            since: Timestamp::from_second(first).unwrap_or(now),
        }),
    )
}

/// Usable capacity: learned from long stretches, else from the GX device
/// (its Dynamic ESS capacity setting, or the BMS's installed Ah).
pub fn capacity_wh(info: &BatteryInfo, learned: Option<f64>) -> Option<f64> {
    learned.or(info.capacity_wh)
}

/// What caps the battery's power.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Limit {
    /// The BMS's current limit.
    Bms,
    /// DVCC's "limit charge current" on the GX device.
    Dvcc,
    /// The chargers' rated current.
    #[default]
    Chargers,
    /// The inverters' continuous power.
    Inverters,
    /// ESS's "limit charge power" or "limit inverter power".
    Ess,
}

/// What limits charging and discharging, and the BMS's limits used.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PowerLimits {
    pub charge: Limit,
    pub discharge: Limit,
    /// A: the highest the BMS reported today or yesterday.
    pub bms_charge: Option<f64>,
    pub bms_discharge: Option<f64>,
    /// Inverter/charger units.
    pub units: u32,
    /// Per unit: the charger's current, A, and the inverter's power, W.
    pub charger_a: f64,
    pub inverter_w: f64,
    /// SoC percents near full where the battery's acceptance is measured.
    pub taper_measured: usize,
}

/// The battery model, and what limits its power. Current limits apply at
/// the battery's terminals and become AC through the (learned) conversion
/// losses; the inverters' rating and ESS's power limits apply on the AC side.
pub fn battery_model(
    info: &BatteryInfo,
    learned: &LearnedLosses,
    learned_capacity: Option<f64>,
) -> anyhow::Result<(BatteryModel, PowerLimits)> {
    let capacity_wh = capacity_wh(info, learned_capacity).context(
        "battery capacity unknown: the GX device reports none (set it under Settings → ESS → Dynamic ESS)",
    )?;
    let units = info.inverter_units;
    let n = f64::from(units);
    let voltage = info.voltage.unwrap_or(51.2);
    // Without a model name, a MultiPlus-II 48/5000's: 70 A and 4 kW.
    let (charger_a, inverter_w) = info.unit_ratings.unwrap_or((70.0, 4000.0));
    let mut model =
        BatteryModel::multiplus_ii_prior(WattHours(capacity_wh), units, Watts::ZERO, Watts::ZERO);
    if let Some(standby) = learned.standby {
        model.standby = Watts(standby);
    }
    model.charge_loss = learned.charge.unwrap_or(model.charge_loss);
    model.discharge_loss = learned.discharge.unwrap_or(model.discharge_loss);

    let lowest = |limits: &[(Limit, Option<f64>)]| {
        limits
            .iter()
            .filter_map(|&(limit, w)| Some((limit, w?)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap_or((Limit::Chargers, 0.0))
    };
    let charge_ac = |dc: f64| {
        let c = model.charge_loss;
        c.ac_for_charging(dc).unwrap_or_else(|| {
            // Beyond what the curve can deliver: its peak.
            if c.quadratic > 0.0 {
                (1.0 - c.linear) / (2.0 * c.quadratic)
            } else {
                dc / (1.0 - c.linear)
            }
        })
    };
    let (charge_by, charge_dc) = lowest(&[
        (Limit::Bms, info.max_charge_current.map(|a| a * voltage)),
        (
            Limit::Dvcc,
            info.dvcc_max_charge_current.map(|a| a * voltage),
        ),
        (Limit::Chargers, Some(charger_a * n * voltage)),
    ]);
    let (charge_by, charge) = lowest(&[
        (charge_by, Some(charge_ac(charge_dc))),
        (Limit::Ess, info.ess_max_charge_power),
    ]);
    let (discharge_by, discharge) = lowest(&[
        (
            Limit::Bms,
            info.max_discharge_current
                .map(|a| model.discharge_loss.ac_from_discharging(a * voltage)),
        ),
        (Limit::Inverters, Some(inverter_w * n)),
        (Limit::Ess, info.ess_max_discharge_power),
    ]);
    model.max_charge_ac = Watts(charge);
    model.max_discharge_ac = Watts(discharge);
    Ok((
        model,
        PowerLimits {
            charge: charge_by,
            discharge: discharge_by,
            bms_charge: info.max_charge_current,
            bms_discharge: info.max_discharge_current,
            units,
            charger_a,
            inverter_w,
            taper_measured: 0,
        },
    ))
}

/// The BMS's usual current limits, as `day,charge,discharge,charge
/// yesterday,discharge yesterday`.
const BMS_LIMITS: &str = "bms_limits";

/// `info` with the BMS's current limits raised to the highest it reported
/// today or yesterday. A BMS lowers them for a while (a full battery, a cold
/// cell); ESS keeps to that second by second, but the plan shouldn't assume
/// it for the next two days.
pub fn usual_bms_limits(
    store: &Store,
    mut info: BatteryInfo,
    now: Timestamp,
) -> anyhow::Result<BatteryInfo> {
    let day = now.as_second().div_euclid(86_400);
    let stored: Vec<f64> = store
        .setting(BMS_LIMITS)?
        .map(|s| s.split(',').filter_map(|v| v.parse().ok()).collect())
        .unwrap_or_default();
    let [was, charge, discharge, charge_before, discharge_before] =
        <[f64; 5]>::try_from(stored).unwrap_or([f64::NAN; 5]);
    let (today, yesterday) = match was as i64 {
        d if d == day => ([charge, discharge], [charge_before, discharge_before]),
        d if d == day - 1 => ([f64::NAN; 2], [charge, discharge]),
        _ => ([f64::NAN; 2], [f64::NAN; 2]),
    };
    // `f64::max` skips NaN, which stands for "nothing reported".
    let live = [info.max_charge_current, info.max_discharge_current].map(|a| a.unwrap_or(f64::NAN));
    let today = [today[0].max(live[0]), today[1].max(live[1])];
    store.set_setting(
        BMS_LIMITS,
        &format!(
            "{day},{},{},{},{}",
            today[0], today[1], yesterday[0], yesterday[1]
        ),
    )?;
    let usual = |i: usize| Some(today[i].max(yesterday[i])).filter(|a| a.is_finite());
    info.max_charge_current = usual(0);
    info.max_discharge_current = usual(1);
    Ok(info)
}

/// Whether PV is on right now, from the configured relay or Home Assistant
/// switch (`switch_on`: whether that's on, if known).
pub fn pv_on(snapshot: &Snapshot, config: &Config, switch_on: Option<bool>) -> bool {
    if config.pv_switch.is_configured() {
        return switch_on.is_none_or(|on| on == config.pv_switch.on_for(true));
    }
    let Some(relay) = config.victron.pv_relay else {
        return true;
    };
    let closed = snapshot.number(&format!("system/0/Relay/{}/State", relay - 1)) == Some(1.0);
    match config.victron.pv_relay_energized {
        RelayAction::PvOff => !closed,
        RelayAction::PvOn => closed,
    }
}

/// Per-slot forecasts and prices from now to the end of the horizon.
pub fn slot_forecasts(
    now: Timestamp,
    prices: &BTreeMap<Slot, EurPerKwh>,
    tariff: &Tariff,
    loads: impl FnOnce(&[Slot]) -> anyhow::Result<Vec<Watts>>,
    (pv, price_forecast): (&BTreeMap<Slot, Watts>, &BTreeMap<Slot, EurPerKwh>),
    (min_soc, outage_min_soc): (f64, f64),
    outage: Option<(Timestamp, Timestamp)>,
) -> anyhow::Result<Vec<SlotForecast>> {
    let first = Slot::containing(now);
    let min_end = Slot::containing(now + SignedDuration::from_hours(MIN_HORIZON_HOURS));
    let until = prices
        .keys()
        .next_back()
        .map_or(min_end, |last| last.next().max(min_end));
    let spot = prices::horizon(
        prices,
        price_forecast,
        first,
        until,
        PRICE_LOOKBACK_DAYS.unsigned_abs(),
    )
    .ok_or(NoPrices)?;
    let slots: Vec<Slot> = spot.iter().map(|p| p.slot).collect();
    let loads = loads(&slots)?;
    spot.iter()
        .zip(loads)
        .map(|(price, load)| {
            let pv = pv.get(&price.slot).copied().unwrap_or(Watts::ZERO);
            let islanded = outage
                .is_some_and(|(start, end)| price.slot.end() > start && price.slot.start() < end);
            Ok(SlotForecast {
                slot: price.slot,
                load: if islanded {
                    Watts(load.0 * OUTAGE_LOAD_MARGIN)
                } else {
                    load
                },
                pv: if islanded {
                    Watts(pv.0 * OUTAGE_PV_MARGIN)
                } else {
                    pv
                },
                prices: tariff.prices(price.slot, price.spot)?,
                min_soc_end: if islanded { outage_min_soc } else { min_soc },
                estimated_price: price.estimated,
                islanded,
            })
        })
        .collect()
}

/// House load per slot: the learned base-load and heat pump models where
/// they're in use and there's weather for the hour, else the history baseline.
/// The load forecast for one slot, and the heat pump's part of it when a
/// heat pump model made it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct LoadForecast {
    total: Watts,
    heat_pump: Option<Watts>,
}

/// The load history minus the heat pump's metered hours.
fn without_heat_pump(
    store: &Store,
    entity: &str,
    history: &[(Slot, Watts)],
    now: Timestamp,
) -> anyhow::Result<Vec<(Slot, Watts)>> {
    let from = history.first().map_or(Slot::containing(now), |(s, _)| *s);
    let hourly = store.ha_hourly(&[entity], from.start())?;
    Ok(history
        .iter()
        .filter_map(|&(slot, total)| {
            let hour = slot.start_unix().div_euclid(3600) * 3600;
            let kwh = hourly
                .get(&hour)?
                .get(entity)
                .filter(|k| !implausible(**k))?;
            Some((slot, Watts((total.0 - kwh * 1000.0).max(0.0))))
        })
        .collect())
}

/// House load per slot. With a metered heat pump whose model is in use, the
/// load is base load (the base-load model, or else history without the heat
/// pump) plus the heat pump model. Otherwise it's the base-load model if in
/// use, else history.
fn house_load(
    slots: &[Slot],
    store: &Store,
    config: &Config,
    tz: &TimeZone,
    now: Timestamp,
    inputs: ForecastInputs<'_>,
    history: &[(Slot, Watts)],
) -> anyhow::Result<Vec<LoadForecast>> {
    let heat_pump_entity = config
        .history
        .heat_pump
        .as_deref()
        .filter(|e| !e.is_empty());
    let heat_pump_model = inputs
        .models
        .heat_pump
        .filter(|_| heat_pump_entity.is_some());
    // The base-load model is trained without the heat pump, so it needs the
    // heat pump model next to it when the heat pump is metered.
    let load_model = inputs
        .models
        .load
        .filter(|_| heat_pump_entity.is_none() || heat_pump_model.is_some());
    let plain = |loads: Vec<Watts>| {
        loads
            .into_iter()
            .map(|total| LoadForecast {
                total,
                heat_pump: None,
            })
            .collect()
    };
    if heat_pump_model.is_none() && load_model.is_none() {
        return Ok(plain(forecast::baseline_load(
            history,
            slots,
            tz,
            FALLBACK_LOAD,
        )));
    }

    // History without the heat pump, for base load where the model isn't in use.
    let baseline = match (heat_pump_entity, heat_pump_model) {
        (Some(entity), Some(_)) => {
            let base = without_heat_pump(store, entity, history, now)?;
            forecast::baseline_load(&base, slots, tz, FALLBACK_LOAD)
        }
        _ => forecast::baseline_load(history, slots, tz, FALLBACK_LOAD),
    };

    // Stored recent weather first, so the moving averages carry on into the forecast.
    let mut weather = store.weather(
        Slot::containing(now - SignedDuration::from_hours(24 * 10)),
        Slot::containing(now),
    )?;
    weather.extend(inputs.weather.iter().map(|(slot, w)| (*slot, *w)));
    let hours: std::collections::HashMap<i64, HourWeather> =
        dess_models::features::hourly(&weather)
            .into_iter()
            .map(|h| (h.hour, h))
            .collect();
    let hot_water = match inputs
        .models
        .hot_water
        .filter(|_| heat_pump_model.is_some())
    {
        Some(model) => Some(hot_water_forecast(
            model,
            slots,
            &hours,
            store,
            tz,
            now,
            inputs.next_legionella,
        )?),
        None => None,
    };
    Ok(slots
        .iter()
        .zip(baseline)
        .enumerate()
        .map(|(i, (slot, base_history))| {
            let features = hours
                .get(&(slot.start_unix().div_euclid(3600) * 3600))
                .and_then(|w| Some((w, crate::training::house_features(w, tz)?)));
            let Some((w, (hour, weekday, holiday))) = features else {
                return LoadForecast {
                    total: base_history,
                    heat_pump: None,
                };
            };
            let base = load_model.map_or(base_history.0, |m| {
                m.hour_kwh(w, hour, weekday, holiday) * 1000.0
            });
            let heat_pump = heat_pump_model.map(|m| match &hot_water {
                Some(hot_water) => Watts(m.heating_kwh(w) * 1000.0 + hot_water[i]),
                None => Watts(m.hour_kwh(w, hour) * 1000.0),
            });
            LoadForecast {
                total: Watts(base + heat_pump.map_or(0.0, |h| h.0)),
                heat_pump,
            }
        })
        .collect())
}

/// Hot water per slot, W: each local day's expected energy (from its mean
/// temperature) spread over the learned hours of the day. For today, only
/// what's left after what already ran. Plus the next legionella run, at
/// its announced time, at about 2 kW.
fn hot_water_forecast(
    model: &HotWaterModel,
    slots: &[Slot],
    hours: &std::collections::HashMap<i64, HourWeather>,
    store: &Store,
    tz: &TimeZone,
    now: Timestamp,
    next_legionella: Option<Timestamp>,
) -> anyhow::Result<Vec<f64>> {
    let local = |slot: &Slot| slot.start().to_zoned(tz.clone());
    let mut temperatures: BTreeMap<jiff::civil::Date, (f64, u32)> = BTreeMap::new();
    for w in hours.values() {
        let date = Timestamp::from_second(w.hour)?.to_zoned(tz.clone()).date();
        let entry = temperatures.entry(date).or_default();
        entry.0 += w.temperature;
        entry.1 += 1;
    }
    let daily = |date: jiff::civil::Date| {
        let mean = temperatures
            .get(&date)
            .map_or(10.0, |(sum, n)| sum / f64::from(*n));
        model.daily_kwh(mean)
    };
    let weight = |slot: &Slot| model.profile[usize::from(local(slot).hour().unsigned_abs())] / 4.0;

    let today = now.to_zoned(tz.clone()).date();
    let done_today: f64 = store
        .heat_pump_modes(Slot::containing(today.to_zoned(tz.clone())?.timestamp()))?
        .iter()
        .map(|s| (s.hot_water_wh - s.legionella_wh) / 1000.0)
        .sum();
    let left_today = (daily(today) - done_today).max(0.0);
    let today_weight: f64 = slots
        .iter()
        .filter(|s| local(s).date() == today)
        .map(weight)
        .sum();

    let mut watts: Vec<f64> = slots
        .iter()
        .map(|slot| {
            let date = local(slot).date();
            let kwh = if date == today {
                if today_weight > 1e-9 {
                    left_today * weight(slot) / today_weight
                } else {
                    0.0
                }
            } else {
                daily(date) * weight(slot)
            };
            kwh * 4000.0
        })
        .collect();

    if let Some(start) = next_legionella.filter(|_| model.legionella_kwh > 0.0) {
        const SLOT_KWH: f64 = 0.5; // about 2 kW
        let mut left = model.legionella_kwh;
        for (slot, w) in slots.iter().zip(&mut watts) {
            if slot.end() <= start || left <= 0.0 {
                continue;
            }
            let kwh = left.min(SLOT_KWH);
            *w += kwh * 4000.0;
            left -= kwh;
        }
    }
    Ok(watts)
}

/// Planner settings from the config. Energy left at the end of the horizon is
/// valued at 80 % of the median buy price, so the plan neither dumps the
/// battery nor hoards.
pub fn planner_settings(config: &Config, forecasts: &[SlotForecast]) -> PlannerSettings {
    let mut buy: Vec<f64> = forecasts.iter().map(|f| f.prices.buy.0).collect();
    buy.sort_by(f64::total_cmp);
    let median_buy = buy.get(buy.len() / 2).copied().unwrap_or(0.0);
    PlannerSettings {
        max_import: Watts(config.grid.max_import_kw * 1000.0),
        max_export: Watts(config.grid.max_export_kw * 1000.0),
        wear_cost: EurPerKwh(config.battery.wear_cost_eur_per_kwh),
        pv_switchable: config.pv_switchable(),
        terminal_value: EurPerKwh(0.8 * median_buy.max(0.0)),
        max_soc: config.battery.max_soc(),
        ..PlannerSettings::default()
    }
}

/// A plain-text table of the first `rows` slots.
pub fn render(plan: &Plan, forecasts: &[SlotForecast], tz: &TimeZone, rows: usize) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<11} {:>6} {:>6} {:>6} {:>6} {:>7} {:>7} {:>5}  PV",
        "slot", "buy", "sell", "load", "pv", "battery", "grid", "SoC"
    );
    let _ = writeln!(
        out,
        "{:<11} {:>6} {:>6} {:>6} {:>6} {:>7} {:>7} {:>5}",
        "", "€/kWh", "€/kWh", "kW", "kW", "kW", "kW", "%"
    );
    for (slot, forecast) in plan.slots.iter().zip(forecasts).take(rows) {
        let time = slot.slot.start().to_zoned(tz.clone());
        let _ = writeln!(
            out,
            "{} {:>6.3}{} {:>6.3} {:>6.2} {:>6.2} {:>+7.2} {:>+7.2} {:>5.0}  {}",
            time.strftime("%a %H:%M"),
            slot.prices.buy.0,
            if slot.estimated_price { "~" } else { " " },
            slot.prices.sell.0,
            forecast.load.0 / 1000.0,
            forecast.pv.0 / 1000.0,
            slot.battery_ac.0 / 1000.0,
            slot.grid.0 / 1000.0,
            slot.soc_end,
            if slot.pv_on { "on" } else { "OFF" },
        );
    }
    let horizon_end = plan.slots.last().map(|s| s.slot.end().to_zoned(tz.clone()));
    let _ = writeln!(
        out,
        "\n{} slots until {}; expected cost €{:.2} (~ = estimated price)",
        plan.slots.len(),
        horizon_end.map_or_else(String::new, |t| t.strftime("%a %H:%M").to_string()),
        plan.expected_cost
    );
    out
}

/// The SoC floor for planning, the reserve: ESS's own "minimum SoC (unless grid fails)" (or the BatteryLife
/// active limit). Kept while the grid is up; in a power cut the inverters
/// use it, as ESS's minimum doesn't apply then.
pub fn min_soc(info: &BatteryInfo) -> f64 {
    info.active_min_soc.unwrap_or(10.0)
}

/// During an expected outage the reserve is there to be used, down to about
/// where the battery's own low limits would stop the inverters.
const OUTAGE_MIN_SOC: f64 = 5.0;

/// Where the system is: from the config, or Home Assistant's location.
pub async fn resolve_location(
    client: &reqwest::Client,
    config: &Config,
) -> anyhow::Result<LocationConfig> {
    match (
        config.location,
        crate::homeassistant::Endpoint::resolve(config),
    ) {
        (Some(location), _) => Ok(location),
        (None, Some(endpoint)) => crate::homeassistant::location(client, &endpoint).await,
        (None, None) => anyhow::bail!("no location: set [location] or [homeassistant]"),
    }
}

/// Expected PV power per slot from the weather: the learned model when
/// there is one, else the configured arrays.
pub fn pv_from_weather(
    weather: &BTreeMap<Slot, Weather>,
    config: &Config,
    location: LocationConfig,
    learned: Option<&dess_models::pv::PvModel>,
) -> BTreeMap<Slot, Watts> {
    let arrays: Vec<PvArray> = config
        .pv
        .iter()
        .map(|a| PvArray {
            kwp: a.kwp,
            orientation: Orientation {
                tilt: a.tilt,
                azimuth: a.azimuth,
            },
        })
        .collect();
    let (latitude, longitude) = (location.latitude, location.longitude);
    weather
        .iter()
        .map(|(slot, w)| {
            let power = match learned {
                Some(model) => Watts(
                    model.power_kw(&dess_models::pv::Quarter::new(
                        *slot, w, latitude, longitude,
                    )) * 1000.0,
                ),
                None => dess_core::weather::baseline_pv(*slot, w, &arrays, latitude, longitude),
            };
            (*slot, power)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Three MultiPlus-II 48/5000s and a 32 kWh battery whose BMS allows 247 A.
    fn three_multis() -> BatteryInfo {
        BatteryInfo {
            capacity_wh: Some(32_000.0),
            inverter_units: 3,
            max_charge_current: Some(247.0),
            max_discharge_current: Some(247.0),
            dvcc_max_charge_current: None,
            ess_max_charge_power: None,
            ess_max_discharge_power: None,
            unit_ratings: Some((70.0, 4000.0)),
            voltage: Some(52.0),
            active_min_soc: Some(5.0),
        }
    }

    #[test]
    fn pv_state_from_a_home_assistant_switch() {
        let snapshot = Snapshot::default();
        let config = |on_means: &str| -> Config {
            serde_json::from_value(serde_json::json!({
                "victron": {"host": "x"},
                "pv_switch": {"entity": "switch.pv", "on_means": on_means},
            }))
            .unwrap()
        };
        assert!(pv_on(&snapshot, &config("pv_on"), Some(true)));
        assert!(!pv_on(&snapshot, &config("pv_on"), Some(false)));
        assert!(pv_on(&snapshot, &config("pv_off"), Some(false)));
        // Not read yet: assume the PV is on.
        assert!(pv_on(&snapshot, &config("pv_on"), None));
    }

    #[test]
    fn the_taper_is_typical_until_measured() {
        let store = Store::in_memory().unwrap();
        let (typical, measured) = charge_taper(&charge_taper_stats(&store), 10_000.0);
        assert_eq!(measured, 0);
        let at = |points: &[(f64, f64)], soc: f64| {
            points.iter().find(|p| p.0 == soc).map(|p| p.1).unwrap()
        };
        assert_eq!(at(&typical, 95.0), 10_000.0);
        assert!((at(&typical, 100.0) - 3_000.0).abs() < 1e-6);

        // Two minutes at 96 % taking 4 kW, and a minute at 90 % taking 9 kW.
        let mut new = BTreeMap::new();
        new.insert(96, (4_000.0 * 120.0, 120.0));
        new.insert(90, (9_000.0 * 60.0, 60.0));
        add_charge_taper_stats(&store, &new).unwrap();
        let (learned, measured) = charge_taper(&charge_taper_stats(&store), 10_000.0);
        assert_eq!(measured, 2);
        assert!((at(&learned, 90.0) - 9_000.0).abs() < 1e-6);
        assert!((at(&learned, 96.0) - 4_000.0).abs() < 1e-6);
        // Never rising with SoC: 97 % can't take more than 96 % did.
        assert!(at(&learned, 97.0) <= 4_000.0);
    }

    #[test]
    fn power_limits_go_through_the_losses() {
        let prior = LearnedLosses {
            standby: None,
            charge: None,
            discharge: None,
        };
        let (model, limits) = battery_model(&three_multis(), &prior, None).unwrap();
        // The chargers' 3 × 70 A at 52 V reach the terminals; more comes in on AC.
        assert_eq!(limits.charge, Limit::Chargers);
        let terminals = model.dc_for_ac(model.max_charge_ac).0 / model.cell_efficiency;
        assert!((terminals - 3.0 * 70.0 * 52.0).abs() < 1.0, "{terminals}");
        assert!(model.max_charge_ac.0 > 3.0 * 70.0 * 52.0);
        // The BMS's 247 A at 52 V is 12.8 kW at the terminals, but less after
        // the inverters' losses: below their 12 kW.
        assert_eq!(limits.discharge, Limit::Bms);
        let ac = model.max_discharge_ac.0;
        assert!(ac > 11_400.0 && ac < 12_000.0, "{ac}");
        // A BMS that allows more: then the inverters' 12 kW.
        let big = BatteryInfo {
            max_discharge_current: Some(350.0),
            ..three_multis()
        };
        let (model, limits) = battery_model(&big, &prior, None).unwrap();
        assert_eq!(limits.discharge, Limit::Inverters);
        assert_eq!(model.max_discharge_ac, Watts(12_000.0));

        // A 100 A BMS limit applies at the terminals: less comes out on AC.
        let small = BatteryInfo {
            max_discharge_current: Some(100.0),
            ..three_multis()
        };
        let (model, limits) = battery_model(&small, &prior, None).unwrap();
        assert_eq!(limits.discharge, Limit::Bms);
        assert!(model.max_discharge_ac.0 < 5200.0 && model.max_discharge_ac.0 > 4700.0);

        // Limits set on the GX device win when they're lower.
        let capped = BatteryInfo {
            dvcc_max_charge_current: Some(150.0),
            ess_max_discharge_power: Some(9000.0),
            ..three_multis()
        };
        let (model, limits) = battery_model(&capped, &prior, None).unwrap();
        assert_eq!(limits.charge, Limit::Dvcc);
        assert_eq!(
            (limits.discharge, model.max_discharge_ac),
            (Limit::Ess, Watts(9000.0))
        );
        let capped = BatteryInfo {
            ess_max_charge_power: Some(5000.0),
            ..capped
        };
        let (model, limits) = battery_model(&capped, &prior, None).unwrap();
        assert_eq!(
            (limits.charge, model.max_charge_ac),
            (Limit::Ess, Watts(5000.0))
        );
    }

    #[test]
    fn a_bms_that_lowers_its_limits_for_a_while() {
        let store = Store::in_memory().unwrap();
        let at = |a: f64| BatteryInfo {
            max_charge_current: Some(a),
            ..three_multis()
        };
        let day: Timestamp = "2026-09-27T12:00:00Z".parse().unwrap();
        let usual = |info, now| {
            usual_bms_limits(&store, info, now)
                .unwrap()
                .max_charge_current
        };
        assert_eq!(usual(at(247.0), day), Some(247.0));
        // Full: the BMS stops charging for a while, the plan doesn't.
        let hours = |h| SignedDuration::from_hours(h);
        assert_eq!(usual(at(0.0), day + hours(2)), Some(247.0));
        // Still the next day.
        assert_eq!(usual(at(0.0), day + hours(24)), Some(247.0));
        // Two days at most 100 A: that's the limit now.
        assert_eq!(usual(at(100.0), day + hours(48)), Some(100.0));
        // The discharge limit is kept apart.
        assert_eq!(
            usual_bms_limits(&store, three_multis(), day + hours(48))
                .unwrap()
                .max_discharge_current,
            Some(247.0)
        );
    }

    #[test]
    fn hot_water_is_what_is_left_today_plus_legionella() {
        use dess_core::heat_pump_modes::ModeSlot;
        let mut store = Store::in_memory().unwrap();
        let tz = TimeZone::UTC;
        let now: Timestamp = "2026-09-27T12:00:00Z".parse().unwrap();
        // 2 kWh a day, all of it 11:00–13:00 (half each hour).
        let mut profile = [0.0; 24];
        profile[11] = 0.5;
        profile[12] = 0.5;
        let model = HotWaterModel {
            base_kwh: 2.0,
            per_degree_kwh: 0.0,
            profile,
            legionella_kwh: 1.0,
            days: 10,
            daily_mae: 0.0,
        };
        // 1.5 kWh already ran this morning.
        let morning = Slot::containing("2026-09-27T11:00:00Z".parse().unwrap());
        store
            .save_heat_pump_modes(&[ModeSlot {
                slot: morning,
                covered_seconds: 900.0,
                labelled_seconds: 900.0,
                total_wh: 1500.0,
                hot_water_wh: 1500.0,
                legionella_wh: 0.0,
            }])
            .unwrap();
        let slots: Vec<Slot> =
            std::iter::successors(Some(Slot::containing(now)), |s| Some(s.next()))
                .take(4 * 36)
                .collect();
        let legionella: Timestamp = "2026-09-28T15:00:00Z".parse().unwrap();
        let watts = hot_water_forecast(
            &model,
            &slots,
            &std::collections::HashMap::new(),
            &store,
            &tz,
            now,
            Some(legionella),
        )
        .unwrap();
        let kwh = |from: usize, to: usize| watts[from..to].iter().sum::<f64>() / 4000.0;
        // Today: the 0.5 kWh left, in 12:00–13:00.
        assert!((kwh(0, 4) - 0.5).abs() < 1e-9, "{:?}", &watts[..8]);
        assert!(kwh(4, 48).abs() < 1e-9);
        // Tomorrow: 2 kWh at 11–13 plus the 1 kWh legionella run from 15:00.
        let tomorrow = 48; // slots from 00:00 on the 28th
        assert!((kwh(tomorrow + 44, tomorrow + 52) - 2.0).abs() < 1e-9);
        assert!((kwh(tomorrow + 60, tomorrow + 62) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn a_meters_tariff_registers_are_summed() {
        let mut store = Store::in_memory().unwrap();
        let hour: Timestamp = "2026-09-26T10:00:00Z".parse().unwrap();
        let rows: Vec<(String, Timestamp, f64)> = [
            ("sensor.import_t1", 0.6),
            ("sensor.import_t2", 0.4),
            ("sensor.export_t1", 0.1),
            ("sensor.export_t2", 0.1),
            ("sensor.bat_in", 0.0),
            ("sensor.bat_out", 0.0),
        ]
        .into_iter()
        .map(|(e, kwh)| (e.to_owned(), hour, kwh))
        .collect();
        store.save_ha_hourly(&rows).unwrap();
        let history = HistoryConfig {
            grid_import: Some("sensor.import_t1, sensor.import_t2".into()),
            grid_export: Some("sensor.export_t1,sensor.export_t2".into()),
            battery_dc_in: Some("sensor.bat_in".into()),
            battery_dc_out: Some("sensor.bat_out".into()),
            ..HistoryConfig::default()
        };
        let from = Slot::containing("2026-09-26T00:00:00Z".parse().unwrap());
        let loads = load_history(&store, &history, false, None, from).unwrap();
        // (0.6 + 0.4) − (0.1 + 0.1) = 0.8 kWh in the hour.
        assert_eq!(loads.len(), 4);
        assert!(loads.iter().all(|(_, w)| (w.0 - 800.0).abs() < 1e-9));
    }

    #[test]
    fn the_cells_round_trip_from_the_bms_counters() {
        let mut store = Store::in_memory().unwrap();
        let now: Timestamp = "2026-09-27T12:00:00Z".parse().unwrap();
        let rows: Vec<(String, Timestamp, f64)> = (1..=200)
            .flat_map(|d| {
                let at = now - SignedDuration::from_hours(24 * d);
                [
                    ("sensor.in".to_owned(), at, 10.0),
                    ("sensor.out".to_owned(), at, 9.6),
                ]
            })
            .collect();
        store.save_ha_hourly(&rows).unwrap();
        let history = HistoryConfig {
            battery_dc_in: Some("sensor.in".into()),
            battery_dc_out: Some("sensor.out".into()),
            ..HistoryConfig::default()
        };
        let rt = cell_round_trip(&store, &history, now).unwrap().unwrap();
        assert!((rt.round_trip - 0.96).abs() < 1e-9);
        assert!((rt.charged_kwh - 2000.0).abs() < 1e-9);
        // Too little through it yet: nothing.
        let few = HistoryConfig {
            battery_dc_in: Some("sensor.none".into()),
            ..history.clone()
        };
        assert_eq!(cell_round_trip(&store, &few, now).unwrap(), None);
    }

    #[test]
    fn dc_counters_become_ac_with_the_losses() {
        let battery = BatteryModel::multiplus_ii_prior(
            WattHours(30_000.0),
            3,
            Watts(10_000.0),
            Watts(12_000.0),
        );
        // 3 kWh into the cells took more than 3 kWh of AC; 2 kWh out gave less.
        let (into, out) = ac_from_dc(&battery, 3.0, 0.0);
        assert!(into > 3.0 + battery.standby.0 / 1000.0, "{into}");
        assert_eq!(out, 0.0);
        let (into, out) = ac_from_dc(&battery, 0.0, 2.0);
        assert!((into - battery.standby.0 / 1000.0).abs() < 1e-9);
        assert!(out < 2.0 && out > 1.8, "{out}");
    }

    #[test]
    fn money_compares_with_no_battery() {
        let config: Config = toml::from_str(include_str!("../../../dess.example.toml")).unwrap();
        let tariff = config.tariff.unwrap().to_tariff().unwrap();
        let slot = Slot::containing("2026-09-27T20:00:00Z".parse().unwrap());
        let spot = BTreeMap::from([(slot, EurPerKwh(0.10))]);
        let buy = tariff.prices(slot, EurPerKwh(0.10)).unwrap().buy.0;
        // 2 kWh load, 0.5 kWh PV; the battery covered 0.5 kWh of it.
        let flows = [SlotFlows {
            slot,
            covered_seconds: 900.0,
            import: WattHours(1000.0),
            export: WattHours(0.0),
            load: WattHours(2000.0),
            pv: WattHours(500.0),
            soc_start: 50.0,
            soc_end: 50.0,
            load_input: WattHours(0.0),
            relay_closed_seconds: [0.0, 0.0],
        }];
        let m = money(&flows, &spot, &tariff);
        assert!((m.actual - buy).abs() < 1e-9);
        assert!((m.without_battery - 1.5 * buy).abs() < 1e-9);
        assert!((m.hours - 0.25).abs() < 1e-9);
        // No price, no money.
        assert_eq!(money(&flows, &BTreeMap::new(), &tariff), Money::default());
    }

    #[test]
    fn hourly_history_fills_gaps_but_recorded_slots_win() {
        let mut store = Store::in_memory().unwrap();
        let hour: Timestamp = "2026-09-26T10:00:00Z".parse().unwrap();
        let rows: Vec<(String, Timestamp, f64)> = [
            ("sensor.import", 1.0),
            ("sensor.export", 0.2),
            ("sensor.pv", 1.5),
            ("sensor.bat_in", 0.8),
            ("sensor.bat_out", 0.1),
        ]
        .into_iter()
        .map(|(e, kwh)| (e.to_owned(), hour, kwh))
        .collect();
        store.save_ha_hourly(&rows).unwrap();
        let history = HistoryConfig {
            grid_import: Some("sensor.import".into()),
            grid_export: Some("sensor.export".into()),
            pv: Some("sensor.pv".into()),
            battery_dc_in: Some("sensor.bat_in".into()),
            battery_dc_out: Some("sensor.bat_out".into()),
            heat_pump: None,
            ev: None,
        };
        let from = Slot::containing("2026-09-26T00:00:00Z".parse().unwrap());
        let loads = load_history(&store, &history, false, None, from).unwrap();
        assert_eq!(loads.len(), 4);
        // 1.0 − 0.2 + 1.5 − 0.8 + 0.1 = 1.6 kWh in an hour (no battery
        // model, so DC counts as AC).
        assert!(loads.iter().all(|(_, w)| (w.0 - 1600.0).abs() < 1e-9));

        // A counter reset in the statistics makes the hour unusable too.
        store
            .save_ha_hourly(&[("sensor.pv".into(), hour, 5230.0)])
            .unwrap();
        assert!(
            load_history(&store, &history, false, None, from)
                .unwrap()
                .is_empty()
        );
        store
            .save_ha_hourly(&[("sensor.pv".into(), hour, 1.5)])
            .unwrap();

        // A sensor without a value for the hour makes the hour unusable.
        store
            .save_ha_hourly(&[(
                "sensor.import".into(),
                hour + SignedDuration::from_hours(1),
                1.0,
            )])
            .unwrap();
        assert_eq!(
            load_history(&store, &history, false, None, from)
                .unwrap()
                .len(),
            4
        );
    }
}

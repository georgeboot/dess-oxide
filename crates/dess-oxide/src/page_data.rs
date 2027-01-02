//! What the page shows, as JSON: the state now, the timeline around it, the
//! history per day and per quarter hour, and how the parts of the system do.
//! Times are unix seconds, powers kW, energies kWh, money €.

use std::collections::BTreeMap;
use std::sync::Arc;

use dess_core::tariff::Tariff;
use dess_core::{EurPerKwh, Slot};
use dess_victron::probe::Severity;
use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use serde_json::{Value, json};

use crate::control::{ControlStatus, Override};
use crate::i18n::Lang;
use crate::planning::{PlanView, lock};
use crate::run::Shared;
use crate::store::{RecordedSlot, Store};

/// How much of the past the timeline shows before the plan.
const BEFORE_NOW: SignedDuration = SignedDuration::from_hours(6);
/// A reading older than this isn't live.
const LIVE: SignedDuration = SignedDuration::from_secs(10);

fn round(value: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    // Adding zero turns -0 into 0.
    (value * scale).round() / scale + 0.0
}

fn kw(watts: f64) -> f64 {
    round(watts / 1000.0, 2)
}

/// The state now: what everything does, who's in control, and what's wrong.
pub fn state(shared: &Shared, now: Timestamp) -> Value {
    let l = shared.lang();
    let view = shared.plan.borrow().clone();
    let status = shared.status.lock().expect("status lock poisoned").clone();
    let live = shared
        .live
        .lock()
        .expect("live lock poisoned")
        .clone()
        .filter(|s| now.duration_since(s.at) <= LIVE);
    let (active_override, outage) = {
        let store = lock(&shared.store);
        (
            crate::control::active_override(&store, now),
            crate::planning::outage_window(&store, now),
        )
    };
    let slot = Slot::containing(now);
    let planned = view
        .as_ref()
        .and_then(|v| v.plan.slots.iter().find(|s| s.slot == slot));
    let soc = shared
        .soc(now)
        .or_else(|| live.as_ref().map(|s| s.soc_pct))
        .or_else(|| view.as_ref().map(|v| v.soc));
    let (control, why) = match shared.control_status() {
        ControlStatus::Shadow => ("dry_run", None),
        ControlStatus::Idle(why) => ("idle", Some(reason(l, &why))),
        ControlStatus::Active(_) => ("active", None),
    };
    let writes_allowed = shared.config.writes_allowed();
    json!({
        "now": now.as_second(),
        "tz": shared.tz.iana_name(),
        "planned_at": view.as_ref().map(|v| v.planned_at.as_second()),
        "problem": status.problem,
        "live": live.map(|s| json!({
            "battery": kw(s.battery.0),
            "house": kw(s.load_out.0 + s.load_in.0),
            "pv": kw(s.pv_ac.0 + s.pv_dc.0),
            "grid": kw(s.grid.0),
            "grid_connected": s.grid_connected,
            // Without a setpoint ESS isn't regulating: the inverters idle.
            "bypass": s.grid_connected && s.setpoint.is_none(),
        })),
        "soc": soc.map(|v| round(v, 1)),
        "usable": soc.zip(view.as_ref()).map(|(soc, v)| round(usable_kwh(v, soc), 1)),
        "buy": planned.map(|s| s.prices.buy.0),
        "sell": planned.map(|s| s.prices.sell.0),
        "control": control,
        "why": why,
        "switched_on": crate::control::switched_on(shared),
        "override": active_override.map(Override::key),
        // Plain ESS aims for its own setpoint whenever dess-oxide stops.
        "stale_setpoint": status
            .ess_setpoint_setting
            .filter(|w| writes_allowed && w.abs() > crate::control::SANE_SETPOINT_SETTING_W),
        "outage": outage.map(|(start, end)| json!({
            "start": start.as_second(),
            "end": end.as_second(),
            "soc": view
                .as_ref()
                .and_then(|v| v.plan.slots.iter().find(|s| s.slot.end() > start))
                .map(|s| round(s.soc_start, 0)),
        })),
    })
}

/// Energy in the battery above the reserve, kWh.
fn usable_kwh(view: &PlanView, soc: f64) -> f64 {
    ((soc - view.min_soc) / 100.0 * view.battery.capacity.0 / 1000.0).max(0.0)
}

/// The last hours as recorded, then the plan.
pub fn timeline(shared: &Shared, now: Timestamp) -> anyhow::Result<Value> {
    let view = shared.plan.borrow().clone();
    let start = view
        .as_ref()
        .and_then(|v| v.plan.slots.first())
        .map_or_else(|| Slot::containing(now), |s| s.slot);
    let store = shared.reader()?;
    let past = measured(
        shared,
        &store,
        Slot::containing(start.start() - BEFORE_NOW),
        start,
    )?;
    let plan: Vec<Value> = view
        .iter()
        .flat_map(|v| v.plan.slots.iter().zip(&v.forecasts))
        .map(|(s, f)| {
            json!({
                "t": s.slot.start_unix(),
                "buy": round(s.prices.buy.0, 4),
                "sell": round(s.prices.sell.0, 4),
                "estimated": s.estimated_price,
                "battery": kw(s.battery_ac.0),
                "house": kw(f.load.0),
                "pv": if s.pv_on { kw(f.pv.0) } else { 0.0 },
                "grid": kw(s.grid.0),
                "bypass": s.bypass,
                "soc": round(s.soc_end, 1),
            })
        })
        .collect();
    let month = now.to_zoned(shared.tz.clone()).date().first_of_month();
    // The rounded days, as the history adds them up.
    let (month_cost, month_saved) = days(shared, now)?
        .iter()
        .filter(|d| d.date >= month)
        .fold((0.0, 0.0), |(cost, saved), d| {
            (cost + d.totals.cost, saved + d.totals.saved)
        });
    let cheapest = *shared.cheapest_start.borrow();
    Ok(json!({
        "past": past.slots,
        "plan": plan,
        "month_cost": round(month_cost, 2),
        "month_saved": round(month_saved, 2),
        "cheapest_start": cheapest.map(|c| c.start.as_second()),
        "cheapest_hours": shared.config.cheapest_start.hours,
    }))
}

/// The quarter hours of a day, or of the last 24 hours, with their totals.
pub fn history(shared: &Shared, day: Option<Date>, now: Timestamp) -> anyhow::Result<Value> {
    let (from, until) = match day {
        Some(day) => (
            Slot::containing(day.to_zoned(shared.tz.clone())?.timestamp()),
            Slot::containing(day.tomorrow()?.to_zoned(shared.tz.clone())?.timestamp()),
        ),
        None => (
            Slot::containing(now - SignedDuration::from_hours(24)),
            Slot::containing(now).next(),
        ),
    };
    Ok(serde_json::to_value(measured(
        shared,
        &shared.reader()?,
        from,
        until,
    )?)?)
}

#[derive(Debug, Serialize)]
struct Measured {
    slots: Vec<MeasuredSlot>,
    totals: Totals,
}

/// A recorded quarter hour: mean powers, and what was expected for it when
/// it started.
#[derive(Debug, Serialize)]
struct MeasuredSlot {
    t: i64,
    buy: Option<f64>,
    sell: Option<f64>,
    battery: f64,
    house: f64,
    pv: f64,
    /// Import minus export; a slot can have both.
    grid: f64,
    import: f64,
    export: f64,
    soc: f64,
    house_forecast: Option<f64>,
    pv_forecast: Option<f64>,
    /// The inverters passed the grid through, not regulating.
    bypass: bool,
    power_cut: bool,
}

#[derive(Debug, Default, Clone, Copy, Serialize)]
struct Totals {
    /// Bought less sold; set by `rounded`.
    cost: f64,
    bought: f64,
    sold: f64,
    saved: f64,
    house: f64,
    pv: f64,
    import: f64,
    export: f64,
}

impl Totals {
    fn add(&mut self, slot: &RecordedSlot, result: Outcome) {
        self.bought += result.bought;
        self.sold += result.sold;
        self.saved += result.saved;
        self.house += slot.flows.load.0 / 1000.0;
        self.pv += slot.flows.pv.0 / 1000.0;
        self.import += slot.flows.import.0 / 1000.0;
        self.export += slot.flows.export.0 / 1000.0;
    }

    fn rounded(self) -> Self {
        Self {
            // From the rounded amounts, so what's shown adds up.
            cost: round(round(self.bought, 2) - round(self.sold, 2), 2),
            bought: round(self.bought, 2),
            sold: round(self.sold, 2),
            saved: round(self.saved, 2),
            house: round(self.house, 2),
            pv: round(self.pv, 2),
            import: round(self.import, 2),
            export: round(self.export, 2),
        }
    }
}

fn measured(shared: &Shared, store: &Store, from: Slot, until: Slot) -> anyhow::Result<Measured> {
    // One slot more, for what the battery held when the period began.
    let before = Slot::containing(from.start() - SignedDuration::from_mins(15));
    let recorded = store.recorded(before, until)?;
    let spot = store.prices(before, until)?;
    let outcomes = outcomes(&recorded, &spot, shared.tariff.as_ref(), stock(shared));
    let mut totals = Totals::default();
    let mut slots = Vec::new();
    for (slot, outcome) in recorded.iter().zip(outcomes) {
        let f = &slot.flows;
        if f.slot < from {
            continue;
        }
        totals.add(slot, outcome);
        let prices = shared
            .tariff
            .as_ref()
            .and_then(|tariff| tariff.prices(f.slot, *spot.get(&f.slot)?).ok());
        let mean = |wh| kw(f.mean(wh).0);
        slots.push(MeasuredSlot {
            t: f.slot.start_unix(),
            buy: prices.map(|p| round(p.buy.0, 4)),
            sell: prices.map(|p| round(p.sell.0, 4)),
            battery: mean(slot.battery),
            house: mean(f.load),
            pv: mean(f.pv),
            grid: round(mean(f.import) - mean(f.export), 2),
            import: mean(f.import),
            export: mean(f.export),
            soc: round(f.soc_end, 1),
            house_forecast: slot.forecast_load.map(|w| kw(w.0)),
            pv_forecast: slot.forecast_pv.map(|w| kw(w.0)),
            bypass: slot.setpoint_seconds < 0.5 * f.covered_seconds,
            power_cut: slot.grid_lost_seconds >= 0.5 * f.covered_seconds,
        });
    }
    Ok(Measured {
        slots,
        totals: totals.rounded(),
    })
}

/// The battery's capacity in kWh and the reserve in %, to value what it holds.
fn stock(shared: &Shared) -> Option<(f64, f64)> {
    let view = shared.plan.borrow();
    view.as_ref()
        .map(|v| (v.battery.capacity.0 / 1000.0, v.min_soc))
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Outcome {
    bought: f64,
    sold: f64,
    saved: f64,
}

/// What was bought and sold in each slot, and what the battery saved against
/// having none: the difference in what the grid cost, plus the change in what
/// the stored energy is worth. Without the latter a day of charging for
/// tomorrow looks like a loss. It's worth what the plan in effect put on it.
fn outcomes(
    slots: &[RecordedSlot],
    spot: &BTreeMap<Slot, EurPerKwh>,
    tariff: Option<&Tariff>,
    stock: Option<(f64, f64)>,
) -> Vec<Outcome> {
    let worth = |soc: f64, value: f64| {
        stock.map_or(0.0, |(capacity, reserve)| {
            (soc - reserve).max(0.0) / 100.0 * capacity * value
        })
    };
    let mut value = slots.iter().find_map(|s| s.stored_value).unwrap_or(0.0);
    // Where the last slot ended, and what the battery held then.
    let mut last: Option<(Slot, f64)> = None;
    slots
        .iter()
        .map(|slot| {
            // What went in or out while nothing was recorded isn't in the
            // costs either: start anew after a gap.
            let held = last
                .filter(|(end, _)| *end == slot.flows.slot)
                .map_or_else(|| worth(slot.flows.soc_start, value), |(_, held)| held);
            value = slot.stored_value.unwrap_or(value);
            let now_held = worth(slot.flows.soc_end, value);
            let change = now_held - held;
            last = Some((slot.flows.slot.next(), now_held));
            let money = tariff
                .map(|tariff| crate::planning::money(&[slot.flows], spot, tariff))
                .unwrap_or_default();
            Outcome {
                bought: money.bought,
                sold: money.sold,
                saved: money.without_battery - money.actual + change,
            }
        })
        .collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct Day {
    pub date: Date,
    #[serde(flatten)]
    totals: Totals,
}

/// Every recorded day. Going through all recordings takes a moment, so the
/// result is kept until the next quarter hour.
pub fn days(shared: &Shared, now: Timestamp) -> anyhow::Result<Arc<Vec<Day>>> {
    let slot = Slot::containing(now);
    let stock = stock(shared);
    let mut kept = shared.days.lock().expect("days lock poisoned");
    if let Some((made, days)) = &*kept
        && *made == (slot, stock.is_some())
    {
        return Ok(Arc::clone(days));
    }
    let store = shared.reader()?;
    let mut by_date: BTreeMap<Date, Totals> = BTreeMap::new();
    if let Some(first) = store.first_recorded()? {
        let recorded = store.recorded(first, slot.next())?;
        let spot = store.prices(first, slot.next())?;
        let outcomes = outcomes(&recorded, &spot, shared.tariff.as_ref(), stock);
        for (slot, outcome) in recorded.iter().zip(outcomes) {
            let date = slot.flows.slot.start().to_zoned(shared.tz.clone()).date();
            by_date.entry(date).or_default().add(slot, outcome);
        }
    }
    let days = Arc::new(
        by_date
            .into_iter()
            .map(|(date, totals)| Day {
                date,
                totals: totals.rounded(),
            })
            .collect::<Vec<_>>(),
    );
    *kept = Some(((slot, stock.is_some()), Arc::clone(&days)));
    Ok(days)
}

/// How the parts of the system do.
pub fn system(shared: &Shared, now: Timestamp) -> anyhow::Result<Value> {
    let status = shared.status.lock().expect("status lock poisoned").clone();
    let view = shared.plan.borrow().clone();
    let store = shared.reader()?;
    let published = view.as_ref().and_then(|v| {
        v.plan
            .slots
            .iter()
            .take_while(|s| !s.estimated_price)
            .last()
            .map(|s| s.slot.end().as_second())
    });
    let station = *shared.station.lock().expect("lock poisoned");
    let comparison = *shared.comparison.lock().expect("comparison lock poisoned");
    let coverage = store.ha_coverage()?;
    let sensors: Vec<Value> = shared
        .config
        .history
        .entities()
        .iter()
        .map(|(role, entity)| {
            let found = coverage.iter().find(|c| c.0 == *entity);
            json!({
                "role": role,
                "entity": entity,
                "since": found.map(|c| c.1.as_second()),
            })
        })
        .collect();
    let live = shared
        .live
        .lock()
        .expect("live lock poisoned")
        .as_ref()
        .is_some_and(|s| now.duration_since(s.at) <= LIVE);
    Ok(json!({
        "live": live,
        // What's merely good to know is in the log and the debug file.
        "warnings": status
            .findings
            .iter()
            .filter(|(severity, _)| *severity != Severity::Info)
            .map(|(_, message)| message)
            .collect::<Vec<_>>(),
        "prices": {
            "until": published,
            "checked": status.prices_updated.map(Timestamp::as_second),
        },
        "weather": {
            "updated": status.pv_updated.map(Timestamp::as_second),
            "station": station.map(|s| json!({
                "at": s.at.as_second(),
                "temperature": s.now.temperature,
            })),
        },
        "models": models(shared, &store)?,
        "sensors": sensors,
        "battery": view.as_ref().map(|v| json!({
            "capacity": round(v.battery.capacity.0 / 1000.0, 1),
            "reserve": v.min_soc,
            "charge": kw(v.battery.max_charge_ac.0),
            "discharge": kw(v.battery.max_discharge_ac.0),
        })),
        "week": comparison.filter(|c| c.hours > 0.0).map(|c| json!({
            "saved": round(c.without_battery - c.actual, 2),
            "possible": round(c.without_battery - c.perfect, 2),
        })),
    }))
}

/// The learned models: whether each is in use, and how much smaller its
/// error is than its baseline's on days it hadn't seen.
fn models(shared: &Shared, store: &Store) -> anyhow::Result<Vec<Value>> {
    // The error left, as a share of the baseline's.
    let left = |name: &str, error: &str, baseline: &str| -> anyhow::Result<Option<(f64, bool)>> {
        Ok(store.model_summary(name)?.and_then(|(_, m, promoted)| {
            let share = m[error].as_f64()? / m[baseline].as_f64()?;
            share.is_finite().then_some((share, promoted))
        }))
    };
    let kwh = "validation_mae_kwh";
    let mut models = vec![(
        "price",
        left("price", "validation_mae_eur_mwh", "baseline_mae_eur_mwh")?,
    )];
    // The correction comes on top of the physics, each measured on its own
    // held-out days: their shares multiply.
    let physics = left("pv", kwh, "configured_validation_mae_kwh")?.filter(|p| p.1);
    let correction = left(crate::training::PV_CORRECTED, kwh, "physics_mae_kwh")?.filter(|c| c.1);
    let pv = match (physics, correction) {
        (Some((p, _)), Some((c, _))) => Some((p * c, true)),
        (one, other) => one.or(other),
    };
    models.push(("pv", pv));
    if shared
        .config
        .history
        .heat_pump
        .as_deref()
        .is_some_and(|e| !e.is_empty())
    {
        models.push(("heat_pump", left("heat_pump", kwh, "baseline_mae_kwh")?));
    }
    models.push(("load", left("load", kwh, "baseline_mae_kwh")?));
    Ok(models
        .into_iter()
        .map(|(name, model)| {
            json!({
                "name": name,
                "better": model
                    .filter(|(_, promoted)| *promoted)
                    .map(|(left, _)| round((1.0 - left) * 100.0, 0)),
            })
        })
        .collect())
}

/// Why control isn't acting, in the page's language.
fn reason(l: Lang, reason: &str) -> String {
    if l == Lang::En {
        return reason.to_owned();
    }
    let nl = match reason {
        "switched off on this page" => "uitgezet op deze pagina",
        "Victron Dynamic ESS is enabled; switch it off first" => {
            "Victrons Dynamic ESS staat aan; zet die eerst uit"
        }
        "ESS isn't set to regulate the total of all phases (Hub4Mode 1)" => {
            "ESS regelt niet het totaal van alle fasen (Hub4Mode 1)"
        }
        "something else is writing the ESS setpoint (DAO's automations?); waiting for it to stop" => {
            "iets anders schrijft het ESS-setpoint (de automatiseringen van DAO?); wacht tot dat stopt"
        }
        "no recent data from the GX device" => "geen recente gegevens van het GX-apparaat",
        "the grid is down: plain ESS runs the island" => {
            "het net is weg: gewone ESS draait het eiland"
        }
        "the latest plan is too old" => "de laatste planning is te oud",
        "no plan yet" => "nog geen planning",
        "the plan doesn't cover now" => "de planning dekt dit moment niet",
        other if other.starts_with("ESS is in external control") => {
            "ESS staat op externe sturing (Hub4Mode 3), bijvoorbeeld de bypass van DAO; zet hem terug op \"Optimized, total of all phases\""
        }
        other => other,
    };
    nl.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SlotFlows;
    use dess_core::{WattHours, Watts};

    fn slot(start: i64, (soc_start, soc_end): (f64, f64), value: Option<f64>) -> RecordedSlot {
        RecordedSlot {
            flows: SlotFlows {
                slot: Slot::from_start_unix(start).unwrap(),
                covered_seconds: 900.0,
                import: WattHours(0.0),
                export: WattHours(0.0),
                load: WattHours(0.0),
                pv: WattHours(0.0),
                soc_start,
                soc_end,
                load_input: WattHours(0.0),
                relay_closed_seconds: [0.0; 2],
            },
            battery: WattHours(0.0),
            grid_lost_seconds: 0.0,
            setpoint_seconds: 900.0,
            forecast_load: None,
            forecast_pv: Some(Watts(0.0)),
            stored_value: value,
        }
    }

    #[test]
    fn stored_energy_counts_at_the_plans_value_above_the_reserve() {
        let start = 1_790_000_100;
        let slots = [
            slot(start, (5.0, 55.0), Some(0.20)),
            // No plan: the last value holds.
            slot(start + 900, (55.0, 105.0), None),
            // Down to under the reserve: that part has no value to lose.
            slot(start + 1800, (105.0, 0.0), Some(0.20)),
        ];
        let saved: Vec<f64> = outcomes(&slots, &BTreeMap::new(), None, Some((30.0, 5.0)))
            .iter()
            .map(|o| o.saved)
            .collect();
        // 50 % of 30 kWh at €0.20.
        assert!((saved[0] - 3.0).abs() < 1e-9, "{saved:?}");
        assert!((saved[1] - 3.0).abs() < 1e-9, "{saved:?}");
        assert!(saved.iter().sum::<f64>().abs() < 1e-9, "{saved:?}");
    }

    #[test]
    fn the_cost_is_what_was_bought_less_what_was_sold() {
        use dess_core::tariff::Schedule;
        let from = jiff::civil::date(2020, 1, 1);
        let euros = |value| Schedule::new("test", [(from, EurPerKwh(value))]).unwrap();
        let tariff = Tariff {
            vat: Schedule::new("vat", [(from, 0.0)]).unwrap(),
            energy_tax: euros(0.10),
            markup_buy: euros(0.0),
            markup_sell: euros(0.0),
            net_metering_until: None,
            vat_on_export: false,
            time_zone: jiff::tz::TimeZone::UTC,
        };
        let mut slot = slot(1_790_000_100, (50.0, 50.0), None);
        slot.flows.import = WattHours(2000.0);
        slot.flows.export = WattHours(500.0);
        slot.flows.load = WattHours(3000.0);
        let spot = BTreeMap::from([(slot.flows.slot, EurPerKwh(0.20))]);
        let outcome = outcomes(&[slot], &spot, Some(&tariff), None)[0];
        // 2 kWh at €0.30, less 0.5 kWh at €0.20.
        assert!((outcome.bought - 0.60).abs() < 1e-9, "{outcome:?}");
        assert!((outcome.sold - 0.10).abs() < 1e-9, "{outcome:?}");
        // Without the battery: 3 kWh at €0.30.
        assert!((outcome.saved - 0.40).abs() < 1e-9, "{outcome:?}");
    }

    #[test]
    fn a_change_while_nothing_was_recorded_is_no_result() {
        let start = 1_790_000_100;
        let slots = [
            slot(start, (90.0, 90.0), Some(0.20)),
            slot(start + 9000, (10.0, 10.0), Some(0.20)),
        ];
        let saved: Vec<f64> = outcomes(&slots, &BTreeMap::new(), None, Some((30.0, 5.0)))
            .iter()
            .map(|o| o.saved)
            .collect();
        assert!(saved.iter().all(|s| s.abs() < 1e-9), "{saved:?}");
    }

    #[test]
    fn rounding_has_no_minus_zero() {
        assert!(round(-0.001, 2).is_sign_positive());
        assert_eq!(kw(-1234.0), -1.23);
    }
}

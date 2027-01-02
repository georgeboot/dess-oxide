//! The dess-oxide page, served through Home Assistant ingress.
//!
//! Three static files (`page/`), no build step. The script draws the page
//! from the JSON in [`crate::page_data`] and keeps it up to date.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::Router;
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use jiff::Timestamp;
use tokio::sync::watch;
use tracing::{error, info};

use crate::i18n::Lang;
use crate::page_data;
use crate::planning::{PlanView, lock};
use crate::run::Shared;

/// Home Assistant's ingress proxy; the only client allowed inside HA.
const INGRESS_PROXY: IpAddr = IpAddr::V4(Ipv4Addr::new(172, 30, 32, 2));

pub async fn serve(listen: SocketAddr, shared: Arc<Shared>, mut stop: watch::Receiver<bool>) {
    let listener = match tokio::net::TcpListener::bind(listen).await {
        Ok(listener) => listener,
        Err(error) => {
            error!(%listen, %error, "can't serve the web page");
            return;
        }
    };
    info!(%listen, "serving the web page");
    let app = Router::new()
        .route("/", get(page))
        .route("/style.css", get(style))
        .route("/app.js", get(script))
        .route("/api/state", get(state_json))
        .route("/api/timeline", get(timeline_json))
        .route("/api/history", get(history_json))
        .route("/api/days", get(days_json))
        .route("/api/system", get(system_json))
        .route("/api/plan", get(plan_json))
        .route("/api/debug", get(debug_download))
        .route("/api/control", axum::routing::post(set_control))
        .route("/api/outage", axum::routing::post(set_outage))
        .route("/api/override", axum::routing::post(set_override))
        .layer(middleware::from_fn(ingress_only))
        .with_state(shared);
    let result = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = stop.wait_for(|stopping| *stopping).await;
    })
    .await;
    if let Err(error) = result {
        error!(%error, "web server failed");
    }
}

/// Inside Home Assistant, only the ingress proxy may connect.
async fn ingress_only(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    if std::env::var_os("SUPERVISOR_TOKEN").is_some() && peer.ip() != INGRESS_PROXY {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(request).await
}

#[derive(serde::Deserialize)]
struct ControlForm {
    enabled: String,
}

/// The page switch. It only matters with `dryrun: false` in the options.
async fn set_control(
    State(shared): State<Arc<Shared>>,
    axum::Form(form): axum::Form<ControlForm>,
) -> Response {
    let on = form.enabled == "on";
    let saved = tokio::task::block_in_place(|| {
        lock(&shared.store).set_setting(crate::control::SWITCH, if on { "on" } else { "off" })
    });
    if let Err(error) = saved {
        error!(%error, "saving the control switch");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    info!(on, "control switched on the page");
    StatusCode::NO_CONTENT.into_response()
}

#[derive(serde::Deserialize)]
struct OverrideForm {
    /// An [`Override`](crate::control::Override) key, or "auto".
    mode: String,
}

/// Sets a manual override until midnight, or clears it.
async fn set_override(
    State(shared): State<Arc<Shared>>,
    axum::Form(form): axum::Form<OverrideForm>,
) -> Response {
    use crate::control::{OVERRIDE_MODE, OVERRIDE_UNTIL, Override};
    let result = tokio::task::block_in_place(|| {
        let store = lock(&shared.store);
        match Override::from_key(&form.mode) {
            None => store.set_setting(OVERRIDE_UNTIL, ""),
            Some(mode) => {
                let midnight = Timestamp::now()
                    .to_zoned(shared.tz.clone())
                    .date()
                    .tomorrow()?
                    .to_zoned(shared.tz.clone())?
                    .timestamp();
                store.set_setting(OVERRIDE_MODE, mode.key())?;
                store.set_setting(OVERRIDE_UNTIL, &midnight.to_string())
            }
        }
    });
    if let Err(error) = result {
        error!(%error, "saving the override");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    info!(mode = form.mode, "manual override set on the page");
    StatusCode::NO_CONTENT.into_response()
}

#[derive(serde::Deserialize)]
struct OutageForm {
    /// "on" to expect an outage, anything else to cancel.
    expected: String,
    /// Local time, as `<input type="datetime-local">` sends it.
    #[serde(default)]
    start: String,
    #[serde(default)]
    hours: String,
}

async fn set_outage(
    State(shared): State<Arc<Shared>>,
    axum::Form(form): axum::Form<OutageForm>,
) -> Response {
    use crate::planning::{OUTAGE_EXPECTED, OUTAGE_HOURS, OUTAGE_START};
    let result = tokio::task::block_in_place(|| {
        let store = lock(&shared.store);
        if form.expected != "on" {
            return store.set_setting(OUTAGE_EXPECTED, "off");
        }
        let start = form
            .start
            .parse::<jiff::civil::DateTime>()
            .map_err(anyhow::Error::from)
            .and_then(|local| Ok(local.to_zoned(shared.tz.clone())?.timestamp()))?;
        let hours: f64 = form.hours.parse()?;
        store.set_setting(OUTAGE_START, &start.to_string())?;
        store.set_setting(OUTAGE_HOURS, &hours.clamp(0.25, 72.0).to_string())?;
        store.set_setting(OUTAGE_EXPECTED, "on")
    });
    if let Err(error) = result {
        return (
            StatusCode::BAD_REQUEST,
            format!("couldn't read that: {error:#}"),
        )
            .into_response();
    }
    info!(
        expected = form.expected,
        start = form.start,
        hours = form.hours,
        "outage settings changed"
    );
    // Plan again with the new window.
    shared.replan_now.send_modify(|n| *n += 1);
    StatusCode::NO_CONTENT.into_response()
}

/// Everything dess-oxide knows, in one file (see [`crate::debug`]).
async fn debug_download(State(shared): State<Arc<Shared>>) -> Response {
    let now = Timestamp::now();
    match tokio::task::spawn_blocking(move || crate::debug::export(&shared, now)).await {
        Ok(Ok((name, bytes))) => (
            [
                (
                    axum::http::header::CONTENT_TYPE,
                    "application/gzip".to_owned(),
                ),
                (
                    axum::http::header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{name}\""),
                ),
            ],
            bytes,
        )
            .into_response(),
        Ok(Err(error)) => {
            error!("making the debug file: {error:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")).into_response()
        }
        Err(error) => {
            error!(%error, "making the debug file");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn plan_json(State(shared): State<Arc<Shared>>) -> Response {
    let Some(view) = shared.plan.borrow().clone() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no plan yet").into_response();
    };
    axum::Json(plan_value(&view)).into_response()
}

/// The plan per slot, with the forecasts it was made from.
pub fn plan_value(view: &PlanView) -> serde_json::Value {
    let slots: Vec<_> = view
        .plan
        .slots
        .iter()
        .zip(&view.forecasts)
        .zip(view.heat_pump.iter().map(|w| w.map(|w| w.0)))
        .map(|((s, f), heat_pump)| {
            serde_json::json!({
                "start": s.slot.start(),
                "buy": s.prices.buy.0,
                "sell": s.prices.sell.0,
                "estimated_price": s.estimated_price,
                "load_w": f.load.0,
                "heat_pump_w": heat_pump,
                "pv_w": f.pv.0,
                "battery_w": s.battery_ac.0,
                "grid_w": s.grid.0,
                "pv_on": s.pv_on,
                "soc_end": s.soc_end,
                "stored_energy_value": s.stored_energy_value.0,
            })
        })
        .collect();
    serde_json::json!({
        "planned_at": view.planned_at,
        "soc": view.soc,
        "expected_cost": view.plan.expected_cost,
        "slots": slots,
    })
}

const PAGE: &str = include_str!("page/index.html");
const STYLE: &str = include_str!("page/style.css");
const SCRIPT: &str = include_str!("page/app.js");
/// Every text on the page, per language.
const TEXT: &str = include_str!("page/text.json");

async fn page(State(shared): State<Arc<Shared>>) -> Response {
    let lang = match shared.lang() {
        Lang::En => "en",
        Lang::Nl => "nl",
    };
    let page = PAGE
        .replace("{{lang}}", lang)
        .replace("{{version}}", env!("CARGO_PKG_VERSION"));
    // The page names its version in the other files' addresses; it mustn't
    // be cached itself, or an update would keep the old ones.
    ([(CACHE_CONTROL, "no-cache")], Html(page)).into_response()
}

async fn style() -> Response {
    ([(CONTENT_TYPE, "text/css; charset=utf-8")], STYLE).into_response()
}

async fn script() -> Response {
    (
        [(CONTENT_TYPE, "text/javascript; charset=utf-8")],
        format!("const TEXT = {TEXT};\n{SCRIPT}"),
    )
        .into_response()
}

/// Runs `read` off the async threads: it goes through the database.
async fn json(
    shared: Arc<Shared>,
    read: impl FnOnce(&Shared, Timestamp) -> anyhow::Result<serde_json::Value> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(move || read(&shared, Timestamp::now())).await {
        Ok(Ok(value)) => axum::Json(value).into_response(),
        Ok(Err(error)) => {
            error!("reading data for the page: {error:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")).into_response()
        }
        Err(error) => {
            error!(%error, "reading data for the page");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn state_json(State(shared): State<Arc<Shared>>) -> Response {
    json(shared, |shared, now| Ok(page_data::state(shared, now))).await
}

async fn timeline_json(State(shared): State<Arc<Shared>>) -> Response {
    json(shared, page_data::timeline).await
}

async fn days_json(State(shared): State<Arc<Shared>>) -> Response {
    json(shared, |shared, now| {
        Ok(serde_json::to_value(&*page_data::days(shared, now)?)?)
    })
    .await
}

async fn system_json(State(shared): State<Arc<Shared>>) -> Response {
    json(shared, page_data::system).await
}

#[derive(serde::Deserialize)]
struct HistoryQuery {
    /// A local date; without one, the last 24 hours.
    day: Option<jiff::civil::Date>,
}

async fn history_json(
    State(shared): State<Arc<Shared>>,
    Query(query): Query<HistoryQuery>,
) -> Response {
    json(shared, move |shared, now| {
        page_data::history(shared, query.day, now)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// The names in braces in a text.
    fn placeholders(text: &str) -> BTreeSet<&str> {
        text.split('{')
            .skip(1)
            .filter_map(|rest| rest.split_once('}').map(|(name, _)| name))
            .collect()
    }

    #[test]
    fn every_text_is_there_in_both_languages() {
        let texts: std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>> =
            serde_json::from_str(TEXT).unwrap();
        for (key, text) in &texts {
            let (en, nl) = (&text["en"], &text["nl"]);
            assert!(!en.is_empty() && !nl.is_empty(), "{key}");
            assert_eq!(placeholders(en), placeholders(nl), "{key}");
        }
        let named = |source: &'static str, before: &str| -> Vec<&'static str> {
            source
                .split(before)
                .skip(1)
                .filter_map(|rest| rest.split(['"', '\'']).next())
                .collect()
        };
        for key in named(PAGE, "data-t=\"")
            .into_iter()
            .chain(named(PAGE, "data-label=\""))
            // Keys put together from a prefix end in an underscore.
            .chain(
                [" t('", "{t('", "(t('"]
                    .into_iter()
                    .flat_map(|call| named(SCRIPT, call))
                    .filter(|k| !k.ends_with('_')),
            )
        {
            assert!(texts.contains_key(key), "{key} isn't in text.json");
        }
    }
}

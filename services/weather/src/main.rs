//! weather-svc binary: configuration, the radar and forecast fetchers, then serve (see the library
//! docs).

use std::sync::Arc;

use aret_common::config::ServiceConfig;
use aret_common::{server, telemetry};
use aret_weather::alerts::{self, AlertSource};
use aret_weather::budget::{self, CallBudget, Calls};
use aret_weather::cache::{ForecastCache, Source};
use aret_weather::demo;
use aret_weather::forecast::{self, ForecastSource};
use aret_weather::radar::{self, RadarSource};
use aret_weather::region::{self, Region};
use aret_weather::store::{self, Store};

/// Port used when `ARET_HTTP_ADDR` is not set.
const DEFAULT_PORT: u16 = 8084;

/// `name` parsed from the environment, or `default` when unset or empty (Compose passes unset
/// variables through as empty).
fn from_env<T: std::str::FromStr>(name: &str, default: T) -> Result<T, String> {
    match std::env::var(name) {
        Ok(text) if text.trim().is_empty() => Ok(default),
        Ok(text) => text
            .trim()
            .parse()
            .map_err(|_| format!("{name}: can't read {text}")),
        Err(_) => Ok(default),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    telemetry::init();
    let config = ServiceConfig::try_from_env("weather", env!("CARGO_PKG_VERSION"), DEFAULT_PORT)?;
    // `<binary> health`: Docker's health check (compose.yaml), then exit
    server::exit_if_health_check(&config).await;
    let region: Region = from_env(region::REGION_ENV, Region::default())?;
    // Kratos's public keys check the session JWT on every call (ARET_JWKS_PATH, ARET_JWT_ISSUER)
    let verifier = Arc::new(aret_auth::JwtVerifier::try_from_env()?);
    let demo_on = std::env::var(demo::DEMO_ENV)
        .is_ok_and(|value| matches!(value.trim(), "1" | "true" | "yes"));
    if demo_on {
        // Made-up weather: nothing fetched, nothing saved, every credit says DEMO
        let state = aret_weather::AppState::demo(region);
        tokio::spawn(demo::run(region, Arc::clone(&state.radar)));
        let app = server::base_router(&config).merge(aret_weather::router(state, verifier));
        server::serve(app, &config).await?;
        return Ok(());
    }
    let radar_url =
        std::env::var(radar::RADAR_ENV).unwrap_or_else(|_| radar::DEFAULT_RADAR.to_owned());
    let forecast_url = std::env::var(forecast::FORECAST_ENV)
        .unwrap_or_else(|_| forecast::DEFAULT_FORECAST.to_owned());
    let daily_calls: u32 = from_env(budget::DAILY_CALLS_ENV, budget::DEFAULT_DAILY_CALLS)?;
    let user_cells: u32 = from_env(
        budget::USER_DAILY_CELLS_ENV,
        budget::DEFAULT_USER_DAILY_CELLS,
    )?;
    if daily_calls > budget::MAX_DAILY_CALLS {
        tracing::warn!(
            daily_calls,
            used = budget::MAX_DAILY_CALLS,
            "{} above Open-Meteo's free limit: lowered",
            budget::DAILY_CALLS_ENV
        );
    }
    let store = match std::env::var(store::DATA_DIR_ENV) {
        Ok(dir) => Some(Store::try_new(std::path::Path::new(&dir))?),
        Err(_) => None,
    };
    let spent = match &store {
        Some(store) => store.load_calls().await,
        None => budget::Ledger::default(),
    };
    tracing::info!(
        ?region,
        radar = %radar_url,
        forecast = %forecast_url,
        daily_calls = daily_calls.min(budget::MAX_DAILY_CALLS),
        user_cells,
        on_disk = store.is_some(),
        "weather sources"
    );

    // Serve at once; the radar list is empty until the first fetch, forecasts are fetched on demand
    let forecasts = Arc::new(ForecastCache::new(
        Source::OpenMeteo(ForecastSource::try_new(&forecast_url)?),
        Calls::new(
            CallBudget::new(daily_calls, &spent).with_user_limit(user_cells),
            store.clone(),
        ),
        store.clone(),
    ));
    forecasts.load().await;
    let state = aret_weather::AppState::new(region, Arc::clone(&forecasts));
    tokio::spawn(radar::run_updates(
        RadarSource::try_new(&radar_url)?,
        region,
        Arc::clone(&state.radar),
        store,
    ));
    tokio::spawn(alerts::run_updates(
        AlertSource::try_new(alerts::GITHUB_API, alerts::GITHUB_RAW)?,
        Arc::clone(&state.alerts),
    ));
    tokio::spawn(forecasts.run_refresh());

    let app = server::base_router(&config).merge(aret_weather::router(state, verifier));
    server::serve(app, &config).await?;
    Ok(())
}

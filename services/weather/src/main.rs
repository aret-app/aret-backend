//! weather-svc binary: configuration, the radar and forecast fetchers, then serve (see the library
//! docs).

use aret_common::config::ServiceConfig;
use aret_common::{server, telemetry};
use aret_weather::forecast::{self, ForecastSource};
use aret_weather::radar::{self, RadarSource};
use aret_weather::region::{self, Region};

/// Port used when `ARET_HTTP_ADDR` is not set.
const DEFAULT_PORT: u16 = 8084;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    telemetry::init();
    let config = ServiceConfig::try_from_env("weather", env!("CARGO_PKG_VERSION"), DEFAULT_PORT)?;
    let region: Region = match std::env::var(region::REGION_ENV) {
        Ok(text) => text.parse()?,
        Err(_) => Region::default(),
    };
    let radar_url =
        std::env::var(radar::RADAR_ENV).unwrap_or_else(|_| radar::DEFAULT_RADAR.to_owned());
    let forecast_url = std::env::var(forecast::FORECAST_ENV)
        .unwrap_or_else(|_| forecast::DEFAULT_FORECAST.to_owned());
    tracing::info!(?region, radar = %radar_url, forecast = %forecast_url, "weather sources");

    // Serve at once; the radar list is empty and forecasts answer 503 until the first fetch
    let state = aret_weather::AppState::new(region);
    tokio::spawn(radar::run_updates(
        RadarSource::try_new(&radar_url)?,
        region,
        std::sync::Arc::clone(&state.radar),
    ));
    tokio::spawn(forecast::run_updates(
        ForecastSource::try_new(&forecast_url)?,
        region,
        std::sync::Arc::clone(&state.forecast),
    ));

    let app = server::base_router(&config).merge(aret_weather::router(state));
    server::serve(app, &config).await?;
    Ok(())
}

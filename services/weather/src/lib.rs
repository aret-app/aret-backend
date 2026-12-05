//! weather-svc: rain radar and rain along a route for the region (ADR-0018, aret-backend#26,
//! aret-backend#27).
//!
//! Data is fetched on a schedule for the whole region and served from memory: no hiker's request
//! ever reaches a third party (ADR-0017).
//! - [`radar`]: Radar-DPC tiles every 5 minutes, the last 2 hours kept.
//! - [`forecast`]: an Open-Meteo grid every 3 hours.
//! - [`route`]: arrival times along a route and the forecast at each.
//!
//! The number of calls to the sources never depends on the number of hikers. With
//! `WEATHER_DATA_DIR` set, the data and the forecast call record are also kept on disk
//! ([`store`]), so a restart reuses them instead of fetching again.

pub mod api;
pub mod budget;
pub mod demo;
pub mod forecast;
pub mod palette;
pub mod radar;
pub mod region;
pub mod route;
pub mod schema;
pub mod store;

use std::sync::Arc;
use std::time::Duration;

use aret_auth::{AuthenticatedUser, JwtVerifier};
use aret_common::openapi::BearerAuth;
use axum::Router;
use axum::middleware;
use axum::routing::{get, post};

/// Shared state of the weather API.
#[derive(Debug, Clone)]
pub struct AppState {
    /// The area covered.
    pub region: region::Region,
    /// Radar frames.
    pub radar: Arc<radar::RadarCache>,
    /// The forecast grid.
    pub forecast: Arc<forecast::ForecastCache>,
    /// Made-up weather ([`demo`]): every answer's credit says so.
    pub demo: bool,
    /// Signs the radar's tile links (the map loads tiles without the login header).
    pub links: radar::TileLinks,
}

impl AppState {
    /// Empty caches over `region`, for a forecast fetched every `refresh`.
    pub fn new(region: region::Region, refresh: Duration, links: radar::TileLinks) -> Self {
        Self {
            region,
            radar: Arc::default(),
            forecast: Arc::new(forecast::ForecastCache::new(refresh)),
            demo: false,
            links,
        }
    }

    /// The same, serving made-up weather ([`demo`]).
    pub fn demo(region: region::Region, links: radar::TileLinks) -> Self {
        Self {
            demo: true,
            ..Self::new(region, forecast::DEFAULT_REFRESH, links)
        }
    }
}

/// The HTTP client for the sources: short timeouts, and a user agent that says who we are.
pub fn http_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .user_agent("aret weather-svc (+https://github.com/aret-app/aret-backend)")
        .build()
}

/// The weather API as OpenAPI 3.1 (spec §6.3). Public: no login.
#[derive(utoipa::OpenApi)]
#[openapi(
    info(
        title = "aret-weather",
        description = "Rain radar and rain forecast along a route for the region, fetched on a \
        schedule and served from Aret's own copy (ADR-0018). Every call needs a login, except the \
        radar tiles, which take the signed links of the radar list. Numbers only: never present \
        an answer as a promise of dry weather."
    ),
    paths(api::radar, api::radar_tile, api::forecast, api::route_rain),
    components(schemas(aret_common::error::ProblemDetails)),
    modifiers(&BearerAuth),
    security(("bearer" = []))
)]
pub struct ApiDoc;

/// The weather API routes, ready to merge into the service's base router. Every route needs a
/// logged-in user (401 otherwise), checked with `verifier`, except the radar tiles: they take the
/// signed links the radar list hands out.
pub fn router(state: AppState, verifier: Arc<JwtVerifier>) -> Router {
    Router::new()
        .route("/v1/radar", get(api::radar))
        .route("/v1/forecast", get(api::forecast))
        .route("/v1/route", post(api::route_rain))
        // Every route above needs a logged-in user: a valid session JWT, checked with Kratos's keys
        .route_layer(middleware::from_extractor_with_state::<AuthenticatedUser, _>(verifier))
        // Loaded by the map, which can't send the login header: a signed link from /v1/radar instead
        .route("/v1/radar/{frame}/{z}/{x}/{y}", get(api::radar_tile))
        .with_state(state)
}

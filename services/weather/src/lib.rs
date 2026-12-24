//! weather-svc: rain radar, and the forecast along a route for today and the next four days
//! (aret-backend#26, #27, #108).
//!
//! - [`radar`]: Radar-DPC pictures every 5 minutes while someone looks, the last 2 hours kept.
//! - [`forecast`] and [`cache`]: Open-Meteo forecasts for 7 km cells, fetched for the cells
//!   hikers' routes cross (only the cell's centre reaches Open-Meteo, never a hiker's position),
//!   kept 3 hours and refreshed while hot, under hard caps on the calls ([`budget`]).
//! - [`route`]: arrival times along a route and the forecast at each.
//!
//! With `WEATHER_DATA_DIR` set, the data and the forecast call record are also kept on disk
//! ([`store`]), so a restart reuses them instead of fetching again.

pub mod alerts;
pub mod api;
pub mod budget;
pub mod cache;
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
use axum::extract::{FromRequestParts, Request, State};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};

/// Shared state of the weather API.
#[derive(Debug, Clone)]
pub struct AppState {
    /// The area covered.
    pub region: region::Region,
    /// Radar frames.
    pub radar: Arc<radar::RadarCache>,
    /// The forecast cells.
    pub forecast: Arc<cache::ForecastCache>,
    /// Made-up weather ([`demo`]): every answer's credit says so.
    pub demo: bool,
    /// Protezione Civile's alert bulletins of the coming days.
    pub alerts: Arc<alerts::AlertCache>,
}

impl AppState {
    /// Empty radar and alerts over `region`, with the `forecast` cells.
    pub fn new(region: region::Region, forecast: Arc<cache::ForecastCache>) -> Self {
        Self {
            region,
            radar: Arc::default(),
            forecast,
            demo: false,
            alerts: Arc::default(),
        }
    }

    /// Made-up weather over `region` ([`demo`]).
    pub fn demo(region: region::Region) -> Self {
        Self {
            demo: true,
            ..Self::new(region, Arc::new(cache::ForecastCache::demo(region)))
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

/// The weather API as OpenAPI 3.1. Public: no login.
#[derive(utoipa::OpenApi)]
#[openapi(
    info(
        title = "aret-weather",
        description = "Rain radar, and the forecast along a route for today and the next four \
        days, served from Aret's own copy: forecast cells about 7 km across (every place at most \
        5 km from its cell's centre), fetched from Open-Meteo when a route needs them and kept for \
        3 hours. Every call needs a login. Numbers only: never present an answer as a promise of \
        dry or safe weather; `status` `unavailable` or `stale` is never \"no rain\"."
    ),
    paths(
        api::radar,
        api::radar_tile,
        api::forecast,
        api::forecast_usage,
        api::route_rain,
        api::route_days
    ),
    components(schemas(aret_common::error::ProblemDetails)),
    modifiers(&BearerAuth),
    security(("bearer" = []))
)]
pub struct ApiDoc;

/// The weather API routes, ready to merge into the service's base router. Every route needs a
/// logged-in user (401 otherwise), checked with `verifier`.
pub fn router(state: AppState, verifier: Arc<JwtVerifier>) -> Router {
    Router::new()
        .route("/v1/radar", get(api::radar))
        .route("/v1/radar/{frame}/{z}/{x}/{y}", get(api::radar_tile))
        .route("/v1/forecast", get(api::forecast))
        .route("/v1/forecast/usage", get(api::forecast_usage))
        .route("/v1/route", post(api::route_rain))
        .route("/v1/route/days", post(api::route_days))
        // Every route above needs a logged-in user: a valid session JWT, checked with Kratos's keys
        .route_layer(middleware::from_fn_with_state(verifier, login))
        .with_state(state)
}

/// Refuses requests without a valid session JWT (401); hands the user to the handlers, which
/// count the forecast cells each user makes us fetch ([`budget`]).
async fn login(State(verifier): State<Arc<JwtVerifier>>, request: Request, next: Next) -> Response {
    let (mut parts, body) = request.into_parts();
    match AuthenticatedUser::from_request_parts(&mut parts, &verifier).await {
        Ok(user) => {
            parts.extensions.insert(user);
            next.run(Request::from_parts(parts, body)).await
        }
        Err(refused) => refused.into_response(),
    }
}

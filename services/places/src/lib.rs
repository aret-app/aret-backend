//! places-svc — place and route search from our own copy of OpenStreetMap (ADR-0017,
//! aret-backend#24).
//!
//! aret-maps builds a catalogue of places and pre-built routes every week, and the servers download it
//! into the maps folder with the map tiles; [`catalogue`] loads each new build into PostGIS, [`api`]
//! answers searches from it and [`maps`] serves the tiles. No call ever reaches a third-party service.
//!
//! [`db`]: pool and migrations (schema `places`).

pub mod api;
pub mod catalogue;
pub mod db;
pub mod detail;
pub mod maps;
pub mod network;
pub mod plan;
pub mod saved;
pub mod schema;
pub mod terrain;
pub mod tours;

use std::sync::Arc;

use aret_auth::{AuthenticatedUser, JwtVerifier};
use aret_common::openapi::BearerAuth;
use axum::Router;
use axum::extract::FromRef;
use axum::middleware;
use axum::routing::{get, post};
use sqlx::PgPool;

/// Shared state of the search API.
#[derive(Clone)]
pub struct AppState {
    /// PostgreSQL pool (role `places`).
    pub pool: PgPool,
    /// The trail network for tours, built once per catalogue.
    pub tours: Arc<api::TourCache>,
    /// The routing engine for planned routes (Valhalla), if configured.
    pub routing: Option<Arc<plan::Routing>>,
    /// Elevation for planned routes.
    pub terrain: Arc<terrain::Terrain>,
    /// The map tiles downloaded so far ([`maps`]).
    pub maps: Arc<maps::Maps>,
}

impl FromRef<AppState> for Arc<maps::Maps> {
    fn from_ref(state: &AppState) -> Self {
        Arc::clone(&state.maps)
    }
}

impl FromRef<AppState> for Option<Arc<plan::Routing>> {
    fn from_ref(state: &AppState) -> Self {
        state.routing.clone()
    }
}

impl FromRef<AppState> for Arc<terrain::Terrain> {
    fn from_ref(state: &AppState) -> Self {
        Arc::clone(&state.terrain)
    }
}

impl FromRef<AppState> for PgPool {
    fn from_ref(state: &AppState) -> Self {
        state.pool.clone()
    }
}

impl FromRef<AppState> for Arc<api::TourCache> {
    fn from_ref(state: &AppState) -> Self {
        Arc::clone(&state.tours)
    }
}

impl AppState {
    /// State with an empty tour cache, no routing engine and no map tiles.
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            tours: Arc::new(api::TourCache::default()),
            routing: None,
            terrain: Arc::new(terrain::Terrain::default()),
            maps: Arc::new(maps::Maps::default()),
        }
    }

    /// With the map tiles; planned routes take their elevation from the terrain tiles among them.
    pub fn with_maps(mut self, maps: maps::Maps) -> Self {
        self.terrain = Arc::new(terrain::Terrain::new(
            maps.get(maps::Tileset::Terrain).cloned(),
        ));
        self.maps = Arc::new(maps);
        self
    }

    /// With the folder the trail network is saved in ([`saved`]): restarts load it instead of
    /// building it again.
    pub fn with_saved_network(mut self, folder: Option<std::path::PathBuf>) -> Self {
        self.tours = Arc::new(api::TourCache::new(folder));
        self
    }

    /// With a routing engine for planned routes.
    pub fn with_routing(mut self, routing: Option<plan::Routing>) -> Self {
        self.routing = routing.map(Arc::new);
        self
    }
}

/// The places API as OpenAPI 3.1, generated from the handlers and [`schema`] (spec §6.3). Every
/// call needs a login. Every answer carries the OpenStreetMap credit and licence (`data`).
#[derive(utoipa::OpenApi)]
#[openapi(
    info(
        title = "aret-places",
        description = "Place search, pre-built routes, tours, route planning and the map \
        tiles from Aret's own OpenStreetMap data (ADR-0017, ADR-0006). Every call needs a login."
    ),
    paths(
        api::search_places,
        api::routes_near,
        api::route_detail,
        api::route_gpx,
        api::tours_to,
        api::tour_detail,
        api::tour_gpx,
        plan::plan_route,
        plan::plan_gpx,
        plan::plan_trace_route,
        plan::plan_trace_gpx,
        maps::tile,
    ),
    components(schemas(aret_common::error::ProblemDetails, maps::Tileset)),
    modifiers(&BearerAuth),
    security(("bearer" = []))
)]
pub struct ApiDoc;

/// The search API routes, ready to merge into the service's base router. Every route needs a
/// logged-in user (401 otherwise), checked with `verifier`.
pub fn router(state: AppState, verifier: Arc<JwtVerifier>) -> Router {
    Router::new()
        .route("/v1/places", get(api::search_places))
        .route("/v1/routes", get(api::routes_near))
        .route("/v1/routes/{osm_id}", get(api::route_detail))
        .route("/v1/routes/{osm_id}/gpx", get(api::route_gpx))
        .route("/v1/tours", get(api::tours_to))
        .route("/v1/plan", post(plan::plan_route))
        .route("/v1/plan/gpx", post(plan::plan_gpx))
        .route("/v1/plan/trace", post(plan::plan_trace_route))
        .route("/v1/plan/trace/gpx", post(plan::plan_trace_gpx))
        .route("/v1/tours/detail", get(api::tour_detail))
        .route("/v1/tours/gpx", get(api::tour_gpx))
        .route("/v1/maps/{tileset}/{z}/{x}/{y}", get(maps::tile))
        // Every route needs a logged-in user: a valid session JWT, checked here with Kratos's keys
        .route_layer(middleware::from_extractor_with_state::<AuthenticatedUser, _>(verifier))
        .with_state(state)
}

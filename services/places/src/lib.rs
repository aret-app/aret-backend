//! places-svc — place and route search from our own copy of OpenStreetMap (ADR-0017,
//! aret-backend#24).
//!
//! aret-maps builds a catalogue of places and pre-built routes every week and publishes it
//! (`https://aret-tiles.pages.dev/catalogue/`); [`catalogue`] loads each new build into PostGIS and
//! [`api`] answers searches from it. No search ever calls a third-party service.
//!
//! [`db`]: pool and migrations (schema `places`).

pub mod api;
pub mod catalogue;
pub mod db;
pub mod detail;
pub mod maps;
pub mod network;
pub mod plan;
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
    /// The basemap of all of Italy, once downloaded ([`maps`]).
    pub basemap: Option<Arc<maps::Basemap>>,
}

impl FromRef<AppState> for Option<Arc<maps::Basemap>> {
    fn from_ref(state: &AppState) -> Self {
        state.basemap.clone()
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
    /// State with an empty tour cache, no routing engine and the published terrain tiles.
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            tours: Arc::new(api::TourCache::default()),
            routing: None,
            terrain: Arc::new(
                terrain::Terrain::new(terrain::DEFAULT_TERRAIN).expect("a fixed, valid URL"),
            ),
            basemap: None,
        }
    }

    /// With the basemap, if downloaded.
    pub fn with_basemap(mut self, basemap: Option<maps::Basemap>) -> Self {
        self.basemap = basemap.map(Arc::new);
        self
    }

    /// With a routing engine for planned routes and the given terrain tiles.
    pub fn with_planning(
        mut self,
        routing: Option<plan::Routing>,
        terrain: terrain::Terrain,
    ) -> Self {
        self.routing = routing.map(Arc::new);
        self.terrain = Arc::new(terrain);
        self
    }
}

/// The places API as OpenAPI 3.1, generated from the handlers and [`schema`] (spec §6.3). Every
/// call needs a login. Every answer carries the OpenStreetMap credit and licence (`data`).
#[derive(utoipa::OpenApi)]
#[openapi(
    info(
        title = "aret-places",
        description = "Place search, pre-built routes, tours, route planning and the basemap \
        from Aret's own OpenStreetMap data (ADR-0017, ADR-0006). Every call needs a login."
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
        maps::tile,
    ),
    components(schemas(aret_common::error::ProblemDetails)),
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
        .route("/v1/tours/detail", get(api::tour_detail))
        .route("/v1/tours/gpx", get(api::tour_gpx))
        .route("/v1/maps/{z}/{x}/{y}", get(maps::tile))
        // Every route needs a logged-in user: a valid session JWT, checked here with Kratos's keys
        .route_layer(middleware::from_extractor_with_state::<AuthenticatedUser, _>(verifier))
        .with_state(state)
}

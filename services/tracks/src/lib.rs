//! tracks-svc — recorded tracks (aret-backend#4).
//!
//! JSON API, every route requires a Kratos session JWT (`aret-auth`):
//! - `POST /v1/tracks`: save a track; idempotent on its client-generated id
//! - `POST /v1/tracks/{id}/points`: append a batch of a live recording (points and breaks);
//!   creates the track on its first batch; idempotent
//! - `PATCH /v1/tracks/{id}`: mark a track completed, or resumable again
//! - `GET /v1/tracks`: the user's tracks, newest first, with cursor pagination; `completed=false`
//!   lists the resumable ones
//! - `GET /v1/tracks/{id}`: one track with all its points and breaks
//! - `POST /v1/tracks/gpx?id=`: import a GPX file (same rules as `POST /v1/tracks`)
//! - `GET /v1/tracks/{id}/gpx`: export a track as GPX 1.1
//! - `DELETE /v1/tracks/{id}`: delete a track with its points and breaks; idempotent. A tombstone
//!   (id, owner, time; kept [`store::TOMBSTONE_RETENTION_DAYS`] days) makes every later write to the
//!   id answer 410 Gone, so a late batch or retry can't recreate it (aret-app#63)
//!
//! Account deletion (aret-backend#13): on `user.deleted` the service deletes all the user's tracks,
//! keeps a tombstone so their still-valid tokens can't save new ones, and answers
//! `purge.completed` ([`store::purge_user`]).
//!
//! Modules: [`model`] (API types and validation), [`gpx_format`] (GPX import/export), [`stats`] (elevation gain), [`store`] (SQL),
//! [`routes`] (handlers), [`db`] (pool and migrations).

pub mod db;
pub mod gpx_format;
pub mod model;
pub mod routes;
pub mod stats;
pub mod store;

use std::sync::Arc;

use aret_auth::JwtVerifier;
use aret_common::openapi::BearerAuth;
use axum::Router;
use axum::extract::{DefaultBodyLimit, FromRef};
use axum::routing::{get, post};
use sqlx::PgPool;

/// Largest accepted request body: room for a long hike recorded every second.
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Shared state of the tracks API: one database pool and one token verifier for all requests.
#[derive(Clone)]
pub struct AppState {
    /// PostgreSQL connection pool (role `tracks`).
    pub pool: PgPool,
    /// Verifies Kratos session JWTs.
    pub verifier: Arc<JwtVerifier>,
}

impl FromRef<AppState> for PgPool {
    fn from_ref(state: &AppState) -> Self {
        state.pool.clone()
    }
}

impl FromRef<AppState> for Arc<JwtVerifier> {
    fn from_ref(state: &AppState) -> Self {
        Arc::clone(&state.verifier)
    }
}

/// The tracks API as OpenAPI 3.1, generated from the handlers (spec §6.3).
#[derive(utoipa::OpenApi)]
#[openapi(
    info(title = "aret-tracks", description = "Recorded tracks. Every call needs a Kratos session JWT."),
    paths(routes::create_track, routes::import_gpx, routes::list_tracks, routes::get_track, routes::export_gpx,
        routes::append_points, routes::update_track, routes::delete_track),
    components(schemas(aret_common::error::ProblemDetails)),
    modifiers(&BearerAuth),
)]
pub struct ApiDoc;

/// The tracks API routes, ready to merge into the service's base router.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/v1/tracks",
            get(routes::list_tracks).post(routes::create_track),
        )
        .route("/v1/tracks/gpx", post(routes::import_gpx))
        .route(
            "/v1/tracks/{id}",
            get(routes::get_track)
                .patch(routes::update_track)
                .delete(routes::delete_track),
        )
        .route("/v1/tracks/{id}/points", post(routes::append_points))
        .route("/v1/tracks/{id}/gpx", get(routes::export_gpx))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

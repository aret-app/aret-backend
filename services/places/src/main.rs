//! places-svc binary: configuration, database, migrations, catalogue updates, then serve (see the
//! library docs).

use std::time::Duration;

use aret_common::config::ServiceConfig;
use aret_common::{server, telemetry};
use aret_places::{catalogue, db, maps, plan, saved};

/// Port used when `ARET_HTTP_ADDR` is not set.
const DEFAULT_PORT: u16 = 8083;
/// How often to look for a new catalogue in the maps folder: it changes weekly.
const UPDATE_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    telemetry::init();
    let config = ServiceConfig::try_from_env("places", env!("CARGO_PKG_VERSION"), DEFAULT_PORT)?;
    // `<binary> health`: Docker's health check (compose.yaml), then exit
    server::exit_if_health_check(&config).await;
    let database_url: String = std::env::var(db::DATABASE_URL_ENV)
        .map_err(|_| "DATABASE_URL is not set (see README: Local stack)")?;
    // The folder aret-infra's server/fetch-maps.sh fills: tiles and catalogue
    let maps_dir = std::path::PathBuf::from(
        std::env::var(maps::MAPS_DIR_ENV)
            .map_err(|_| "ARET_MAPS_DIR is not set (see README: Maps)")?,
    );
    let catalogue_dir = maps_dir.join(catalogue::FOLDER);

    let pool = db::connect(&database_url).await?;
    db::migrate(&pool).await?;
    tracing::info!("database migrations applied");

    // Route planning (Valhalla, ADR-0006) is optional: without ROUTING_URL, /v1/plan answers 503
    let routing = match std::env::var(plan::ROUTING_ENV) {
        Ok(url) => Some(plan::Routing::new(&url)?),
        Err(_) => None,
    };
    // Tiles not downloaded yet answer 503; without the terrain, planned routes have no elevation
    let maps = maps::Maps::open(&maps_dir).await?;
    tracing::info!(routing = routing.is_some(), ?maps, folder = %maps_dir.display(), "maps");
    // The trail network saved there loads at restarts instead of being built again (optional)
    let saved_network = std::env::var(saved::DATA_DIR_ENV)
        .ok()
        .map(std::path::PathBuf::from);
    let state = aret_places::AppState::new(pool.clone())
        .with_routing(routing)
        .with_maps(maps)
        .with_saved_network(saved_network);
    // Serve at once; searches answer 503 until the first catalogue is loaded. One task: load a new
    // catalogue, then build the tours' trail network for it, never both at once (together they were
    // the memory peak at startup)
    let tours = std::sync::Arc::clone(&state.tours);
    tokio::spawn(async move {
        loop {
            catalogue::check_for_update(&pool, &catalogue_dir).await;
            tours.warm(&pool).await;
            tokio::time::sleep(UPDATE_INTERVAL).await;
        }
    });

    // Kratos's public keys check the session JWT on every call (ARET_JWKS_PATH, ARET_JWT_ISSUER)
    let verifier = std::sync::Arc::new(aret_auth::JwtVerifier::try_from_env()?);
    let app = server::base_router(&config).merge(aret_places::router(state, verifier));
    server::serve(app, &config).await?;
    Ok(())
}

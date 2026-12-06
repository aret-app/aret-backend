//! places-svc binary: configuration, database, migrations, catalogue updates, then serve (see the
//! library docs).

use std::time::Duration;

use aret_common::config::ServiceConfig;
use aret_common::{server, telemetry};
use aret_places::catalogue::{self, Source};
use aret_places::{db, maps, plan, terrain};

/// Port used when `ARET_HTTP_ADDR` is not set.
const DEFAULT_PORT: u16 = 8083;
/// How often to look for a new catalogue: aret-maps publishes weekly, so a few hours is plenty.
const UPDATE_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    telemetry::init();
    let config = ServiceConfig::try_from_env("places", env!("CARGO_PKG_VERSION"), DEFAULT_PORT)?;
    let database_url: String = std::env::var(db::DATABASE_URL_ENV)
        .map_err(|_| "DATABASE_URL is not set (see README: Local stack)")?;
    let location = std::env::var(catalogue::CATALOGUE_ENV)
        .unwrap_or_else(|_| catalogue::DEFAULT_CATALOGUE.to_owned());
    let source = Source::parse(&location)?;

    let pool = db::connect(&database_url).await?;
    db::migrate(&pool).await?;
    tracing::info!(catalogue = %location, "database migrations applied");

    // Route planning (Valhalla, ADR-0006) is optional: without ROUTING_URL, /v1/plan answers 503
    let routing = match std::env::var(plan::ROUTING_ENV) {
        Ok(url) => Some(plan::Routing::new(&url)?),
        Err(_) => None,
    };
    let terrain_location =
        std::env::var(terrain::TERRAIN_ENV).unwrap_or_else(|_| terrain::DEFAULT_TERRAIN.to_owned());
    let terrain = terrain::Terrain::new(&terrain_location)?;
    tracing::info!(routing = routing.is_some(), terrain = %terrain_location, "route planning");
    // The basemap of all of Italy, if downloaded (aret-infra server/fetch-maps.sh); map tiles answer
    // 503 without it
    let basemap = match std::env::var(maps::MAPS_DIR_ENV) {
        Ok(dir) => maps::Basemap::open(std::path::Path::new(&dir)).await?,
        Err(_) => None,
    };
    tracing::info!(basemap = basemap.is_some(), "maps");
    let state = aret_places::AppState::new(pool.clone())
        .with_planning(routing, terrain)
        .with_basemap(basemap);
    // Serve at once; searches answer 503 until the first catalogue is loaded. One task: load a new
    // catalogue, then build the tours' trail network for it, never both at once (together they were
    // the memory peak at startup)
    let tours = std::sync::Arc::clone(&state.tours);
    tokio::spawn(async move {
        loop {
            catalogue::check_for_update(&pool, &source).await;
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

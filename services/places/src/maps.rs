//! Map tiles from aret-maps' releases, downloaded into the maps folder by aret-infra's
//! `server/fetch-maps.sh`: the basemap of all of Italy, the pre-built routes and the relief, each one
//! PMTiles file served as `{z}/{x}/{y}` tiles behind the login like every places route. Read from the
//! file on demand: each request reads its tile and the directory entries that locate it, so memory
//! doesn't grow with the map.

use std::path::Path;
use std::sync::Arc;

use aret_common::error::ApiError;
use axum::body::Body;
use axum::extract::{Path as UrlPath, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use pmtiles::{AsyncPmTilesReader, Compression, FileBackend, TileCoord, TileType};
use serde::Deserialize;

/// Environment variable: the maps folder. Tiles of a file not downloaded yet answer 503.
pub const MAPS_DIR_ENV: &str = "ARET_MAPS_DIR";
/// Tiles change with the weekly and monthly releases: the device keeps them a day.
const CACHE_CONTROL: &str = "private, max-age=86400";

/// One PMTiles file, open for reading.
pub type Reader = AsyncPmTilesReader<FileBackend>;

/// The tile sets served.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Tileset {
    /// The basemap of all of Italy (vector, OpenMapTiles schema), monthly.
    Basemap,
    /// The pre-built routes (vector, layer `routes`), weekly.
    Routes,
    /// The relief: Terrain-RGB PNG, 512 px, weekly.
    Terrain,
}

impl Tileset {
    /// Its file in the maps folder.
    pub fn file(self) -> &'static str {
        match self {
            Self::Basemap => "italy.pmtiles",
            Self::Routes => "routes.pmtiles",
            Self::Terrain => "terrain.pmtiles",
        }
    }
}

/// The tile sets found in the maps folder.
#[derive(Default)]
pub struct Maps {
    basemap: Option<Arc<Reader>>,
    routes: Option<Arc<Reader>>,
    terrain: Option<Arc<Reader>>,
}

impl std::fmt::Debug for Maps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Maps")
            .field("basemap", &self.basemap.is_some())
            .field("routes", &self.routes.is_some())
            .field("terrain", &self.terrain.is_some())
            .finish()
    }
}

impl Maps {
    /// Opens every tile set in `maps_dir`; the ones not downloaded yet stay `None`.
    pub async fn open(maps_dir: &Path) -> Result<Self, pmtiles::PmtError> {
        let open = |tileset: Tileset| async move {
            let path = maps_dir.join(tileset.file());
            if !path.exists() {
                return Ok(None);
            }
            AsyncPmTilesReader::new_with_path(&path)
                .await
                .map(|reader| Some(Arc::new(reader)))
        };
        Ok(Self {
            basemap: open(Tileset::Basemap).await?,
            routes: open(Tileset::Routes).await?,
            terrain: open(Tileset::Terrain).await?,
        })
    }

    /// One tile set, if downloaded.
    pub fn get(&self, tileset: Tileset) -> Option<&Arc<Reader>> {
        match tileset {
            Tileset::Basemap => self.basemap.as_ref(),
            Tileset::Routes => self.routes.as_ref(),
            Tileset::Terrain => self.terrain.as_ref(),
        }
    }
}

/// `GET /v1/maps/{tileset}/{z}/{x}/{y}`: one tile.
#[utoipa::path(get, path = "/v1/maps/{tileset}/{z}/{x}/{y}", tag = "places",
    description = "One map tile, as stored. `basemap`: all of Italy, Mapbox Vector Tile, OpenMapTiles \
        schema, from OpenStreetMap (ODbL). `routes`: the pre-built routes, Mapbox Vector Tile, layer \
        `routes` (ODbL). `terrain`: the relief, Terrain-RGB PNG, 512 px, from TINITALY/INGV (CC BY \
        4.0). Vector tiles come gzip-compressed with `Content-Encoding: gzip`. Kept a day by the \
        device.",
    params(
        ("tileset" = Tileset, Path, description = "Which tiles"),
        ("z" = u8, Path, description = "Zoom"),
        ("x" = u32, Path, description = "Column"),
        ("y" = u32, Path, description = "Row (from the north)"),
    ),
    responses(
        (status = 200, description = "The tile", content(
            (Vec<u8> = "application/vnd.mapbox-vector-tile"),
            (Vec<u8> = "image/png"),
        )),
        (status = 204, description = "No tile there: outside the map or its zooms"),
        (status = 400, description = "Not a tile", body = aret_common::error::ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "These tiles aren't downloaded on this server yet", body = aret_common::error::ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn tile(
    State(maps): State<Arc<Maps>>,
    UrlPath((tileset, zoom, x, y)): UrlPath<(Tileset, u8, u32, u32)>,
) -> Result<Response, ApiError> {
    let Some(reader) = maps.get(tileset) else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "these tiles aren't downloaded on this server yet",
        ));
    };
    let coord = TileCoord::new(zoom, x, y).map_err(|_| ApiError::bad_request("no such tile"))?;
    let bytes = match reader.get_tile(coord).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(StatusCode::NO_CONTENT.into_response()),
        Err(error) => {
            tracing::error!(%error, ?tileset, zoom, x, y, "reading map tiles failed");
            return Err(ApiError::internal());
        }
    };
    let header = reader.get_header();
    let content_type = match header.tile_type {
        TileType::Mvt => "application/vnd.mapbox-vector-tile",
        TileType::Png => "image/png",
        _ => "application/octet-stream",
    };
    let mut response = (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, CACHE_CONTROL),
        ],
        Body::from(bytes),
    )
        .into_response();
    // Stored compressed (Planetiler and tippecanoe write gzip): sent as is, the map decompresses it
    if header.tile_compression == Compression::Gzip {
        response.headers_mut().insert(
            header::CONTENT_ENCODING,
            header::HeaderValue::from_static("gzip"),
        );
    }
    Ok(response)
}

//! The basemap of all of Italy: one PMTiles file from aret-maps' monthly release (`italy-YYYY-MM-DD`,
//! downloaded by aret-infra's `server/fetch-maps.sh`), served as `{z}/{x}/{y}` vector tiles behind
//! the login like every places route. Read from the file on demand: each request reads its tile and
//! the directory entries that locate it, so memory doesn't grow with the map.

use std::path::Path;
use std::sync::Arc;

use aret_common::error::ApiError;
use axum::body::Body;
use axum::extract::{Path as UrlPath, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use pmtiles::{AsyncPmTilesReader, Compression, FileBackend, TileCoord};

/// Environment variable: the maps folder (`italy.pmtiles` in it). Without it, or without the file,
/// map tiles answer 503.
pub const MAPS_DIR_ENV: &str = "ARET_MAPS_DIR";
/// The basemap's file in the maps folder.
pub const BASEMAP_FILE: &str = "italy.pmtiles";
/// Tiles change with the monthly release: the device keeps them a day.
const CACHE_CONTROL: &str = "private, max-age=86400";

/// The basemap, open for reading.
pub struct Basemap {
    reader: AsyncPmTilesReader<FileBackend>,
}

impl std::fmt::Debug for Basemap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Basemap")
    }
}

impl Basemap {
    /// Opens `<maps folder>/italy.pmtiles`; `Ok(None)` when it isn't there (not downloaded yet).
    pub async fn open(maps_dir: &Path) -> Result<Option<Self>, pmtiles::PmtError> {
        let path = maps_dir.join(BASEMAP_FILE);
        if !path.exists() {
            return Ok(None);
        }
        let reader = AsyncPmTilesReader::new_with_path(&path).await?;
        Ok(Some(Self { reader }))
    }
}

/// `GET /v1/maps/{z}/{x}/{y}`: one vector tile of the basemap.
#[utoipa::path(get, path = "/v1/maps/{z}/{x}/{y}", tag = "places",
    description = "One vector tile (Mapbox Vector Tile) of the basemap of all of Italy, from \
        OpenStreetMap (ODbL), as stored: gzip-compressed with `Content-Encoding: gzip`. Kept a day \
        by the device; the map changes monthly.",
    params(
        ("z" = u8, Path, description = "Zoom"),
        ("x" = u32, Path, description = "Column"),
        ("y" = u32, Path, description = "Row (from the north)"),
    ),
    responses(
        (status = 200, description = "The tile", body = Vec<u8>, content_type = "application/vnd.mapbox-vector-tile"),
        (status = 204, description = "No tile there: outside the map or its zooms"),
        (status = 400, description = "Not a tile", body = aret_common::error::ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "The basemap isn't downloaded on this server yet", body = aret_common::error::ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn tile(
    State(basemap): State<Option<Arc<Basemap>>>,
    UrlPath((zoom, x, y)): UrlPath<(u8, u32, u32)>,
) -> Result<Response, ApiError> {
    let Some(basemap) = basemap else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "the basemap isn't downloaded on this server yet",
        ));
    };
    let coord = TileCoord::new(zoom, x, y).map_err(|_| ApiError::bad_request("no such tile"))?;
    let bytes = match basemap.reader.get_tile(coord).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(StatusCode::NO_CONTENT.into_response()),
        Err(error) => {
            tracing::error!(%error, zoom, x, y, "reading the basemap failed");
            return Err(ApiError::internal());
        }
    };
    let mut response = (
        [
            (header::CONTENT_TYPE, "application/vnd.mapbox-vector-tile"),
            (header::CACHE_CONTROL, CACHE_CONTROL),
        ],
        Body::from(bytes),
    )
        .into_response();
    // Stored compressed (Planetiler writes gzip): sent as is, the map decompresses it
    if basemap.reader.get_header().tile_compression == Compression::Gzip {
        response.headers_mut().insert(
            header::CONTENT_ENCODING,
            header::HeaderValue::from_static("gzip"),
        );
    }
    Ok(response)
}

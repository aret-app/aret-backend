//! Public search API (no login: OpenStreetMap reference data, ODbL). Every answer carries the
//! credit, the licence and the date of the data.
//!
//! - `GET /v1/places?q=&limit=`: places by name, typo- and accent-tolerant, peaks favoured;
//!   `&near=<lon>,<lat>`: among comparable names, the nearest first
//! - `GET /v1/routes?near=<place id>` or `?lat=&lon=` (`&radius_m=`): routes that reach the point
//!   (within 200 m) first, then routes nearby
//! - `GET /v1/routes/{osm_id}`: one route with geometry and elevation profile
//! - `GET /v1/routes/{osm_id}/gpx`: the route as GPX 1.1
//! - `GET /v1/tours?to=<place id>`: ready-to-walk round trips to a place ([`crate::tours`]);
//!   `&closest=true`: if none reaches it, those coming closest
//! - `GET /v1/tours/detail?to=&from=`: one tour's detail card, numbers and data only ([`crate::detail`])
//! - `GET /v1/tours/gpx?to=&from=`: one tour as GPX 1.1

use aret_common::error::{ApiError, ProblemDetails};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgPool;
use time::OffsetDateTime;
use utoipa::IntoParams;

use crate::schema::{
    DataInfo, GradedStretch, MultiLineString, NearPlace, NearbyRoute, PlaceArea, PlaceHit,
    PlacePassed, PlacesAnswer, PointOnTrack, Profile, Relation, RouteDetail, RouteDetailAnswer,
    RouteSummary, RoutesNearAnswer, Slope, StartKind, TargetPlace, TourDetail, TourDetailAnswer,
    TourShape, TourStart, TourSummary, ToursAnswer, TrackCard,
};

/// A route counts as reaching a place within this distance.
pub const REACH_M: f64 = 200.0;
/// Default and largest search radius for routes near a place.
const DEFAULT_RADIUS_M: f64 = 3_000.0;
const MAX_RADIUS_M: f64 = 10_000.0;

const ATTRIBUTION: &str = "© OpenStreetMap contributors";
const LICENSE: &str = "ODbL-1.0";

/// Credit, licence and data dates for a response; 503 before the first catalogue is loaded.
pub(crate) async fn data_info(pool: &PgPool) -> Result<DataInfo, ApiError> {
    let row: Option<(OffsetDateTime, Option<OffsetDateTime>)> =
        sqlx::query_as("SELECT built_at, osm_data_at FROM catalogue")
            .fetch_optional(pool)
            .await
            .map_err(database_error)?;
    let Some((built_at, osm_data_at)) = row else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "the route catalogue is still loading; try again in a minute",
        ));
    };
    let rfc3339 = |at: OffsetDateTime| {
        at.format(&time::format_description::well_known::Rfc3339)
            .ok()
    };
    Ok(DataInfo {
        attribution: ATTRIBUTION.to_owned(),
        license: LICENSE.to_owned(),
        catalogue_built_at: rfc3339(built_at),
        osm_data_at: osm_data_at.and_then(rfc3339),
        elevation: None,
    })
}

fn database_error(error: sqlx::Error) -> ApiError {
    tracing::error!(%error, "database error");
    ApiError::internal()
}

/// A place found by name: id, kind, type, name, elevation, longitude, latitude, score, and its
/// area's columns.
type PlaceRow = (
    String,
    String,
    String,
    Option<String>,
    Option<f64>,
    f64,
    f64,
    f64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// A place's `comune, province, province_code, region` columns as its area.
fn area(
    comune: Option<String>,
    province: Option<String>,
    province_code: Option<String>,
    region: Option<String>,
) -> Option<PlaceArea> {
    PlaceArea {
        comune,
        province,
        province_code,
        region,
    }
    .known()
}

/// Query of `GET /v1/places`.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PlaceQuery {
    /// What the user typed.
    pub q: String,
    /// Results, 1–50 (default 10).
    pub limit: Option<i64>,
    /// `longitude,latitude` in Italy, e.g. the map's centre: among comparable names, places nearer
    /// to it first.
    pub near: Option<String>,
}

/// `near=<lon>,<lat>` as `[lon, lat]`, or `None` unless both are numbers inside Italy's box.
fn near_position(near: &str) -> Option<[f64; 2]> {
    let (lon, lat) = near.split_once(',')?;
    let lon: f64 = lon.trim().parse().ok()?;
    let lat: f64 = lat.trim().parse().ok()?;
    // NaN and infinities are outside the ranges too
    (crate::plan::SERVED_LON.contains(&lon) && crate::plan::SERVED_LAT.contains(&lat))
        .then_some([lon, lat])
}

/// `GET /v1/places?q=`.
#[utoipa::path(get, path = "/v1/places", tag = "places", params(PlaceQuery),
    description = "Places by name: typo-, case- and accent-tolerant; exact and prefix matches first; \
        peaks, passes and huts before villages; a comune, province, province code or region among \
        the words (\"Monte Croce LU\") ranks the places there higher. With `near=<lon>,<lat>`, \
        among comparable names the nearer places first: the score gains 0.15 / (1 + d / 10 km), \
        d the distance from `near`: at most 0.15, less than an exact name's 1.0 or a typed \
        area's 0.2, so an exact name far away still beats a poorer one nearby. No water points.",
    responses(
        (status = 200, description = "Best matches first", body = PlacesAnswer),
        (status = 400, description = "q must be 2 to 100 characters; near must be longitude,latitude in Italy", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "The catalogue is still loading", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn search_places(
    State(pool): State<PgPool>,
    Query(query): Query<PlaceQuery>,
) -> Result<Json<PlacesAnswer>, ApiError> {
    let text = query.q.trim();
    if !(2..=100).contains(&text.chars().count()) {
        return Err(ApiError::bad_request("q must be 2 to 100 characters"));
    }
    let near: Option<[f64; 2]> = query
        .near
        .as_deref()
        .map(|near| {
            near_position(near).ok_or_else(|| {
                ApiError::bad_request("near must be longitude,latitude in Italy, e.g. 10.3,44.0")
            })
        })
        .transpose()?;
    let limit = query.limit.unwrap_or(10).clamp(1, 50);
    let data = data_info(&pool).await?;

    // Similarity of the whole name, or of the words typed within the name; exact and prefix
    // matches first; among similar matches, peaks, passes and huts before villages, and places
    // whose comune, province, province code or region is a word of the query ("Monte Croce LU",
    // "monte croce toscana") before the others; with `near`, a bonus of 0.15 / (1 + d / 10 km)
    // (0.15 at the point, 0.075 at 10 km, 0.014 at 100 km) puts the nearest of equal names first;
    // it stays below an exact name's +1.0 and a typed area's +0.2, so those still win. Distances
    // are computed only for the rows the trigram index matched, as the rest of the score
    let rows: Vec<PlaceRow> = sqlx::query_as(
        "WITH q AS (SELECT search_text($1) AS t) \
         SELECT id, kind, type, name, ele, ST_X(geom), ST_Y(geom), \
            GREATEST(similarity(search_text(name), q.t), word_similarity(q.t, search_text(name)), \
                     COALESCE(similarity(search_text(alt_name), q.t), 0), \
                     COALESCE(word_similarity(q.t, search_text(alt_name)), 0)) \
            + CASE WHEN search_text(name) = q.t THEN 1.0 \
                   WHEN search_text(name) LIKE q.t || '%' THEN 0.3 ELSE 0 END \
            + CASE kind WHEN 'peak' THEN 0.10 WHEN 'pass' THEN 0.08 WHEN 'hut' THEN 0.08 \
                        WHEN 'settlement' THEN 0.05 ELSE 0 END \
            + CASE WHEN ' ' || q.t || ' ' LIKE ANY (ARRAY[ \
                   '% ' || search_text(comune) || ' %', '% ' || search_text(province) || ' %', \
                   '% ' || lower(province_code) || ' %', '% ' || search_text(region) || ' %']) \
                   THEN 0.2 ELSE 0 END \
            + COALESCE(0.15 / (1 + ST_DistanceSphere(geom, \
                   ST_SetSRID(ST_MakePoint($3::float8, $4::float8), 4326)) / 10000), 0) AS score, \
            comune, province, province_code, region \
         FROM places, q \
         WHERE searchable AND (search_text(name) % q.t OR q.t <% search_text(name) \
                               OR search_text(alt_name) % q.t OR q.t <% search_text(alt_name)) \
         ORDER BY score DESC, name \
         LIMIT $2",
    )
    .bind(text)
    .bind(limit)
    .bind(near.map(|[lon, _]| lon))
    .bind(near.map(|[_, lat]| lat))
    .fetch_all(&pool)
    .await
    .map_err(database_error)?;

    let places: Vec<PlaceHit> = rows
        .into_iter()
        .map(
            |(id, kind, place_type, name, ele, lon, lat, score, comune, province, code, region)| {
                PlaceHit {
                    id,
                    kind,
                    place_type,
                    name,
                    ele,
                    position: [lon, lat],
                    area: area(comune, province, code, region),
                    score: (score * 1000.0).round() / 1000.0,
                }
            },
        )
        .collect();
    Ok(Json(PlacesAnswer { places, data }))
}

/// Query of `GET /v1/routes`.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct NearQuery {
    /// A place id from `/v1/places`, e.g. `node/3140315349`.
    pub near: Option<String>,
    /// Or a position.
    pub lat: Option<f64>,
    /// Or a position.
    pub lon: Option<f64>,
    /// How far to look, in metres (default 3,000, at most 10,000).
    pub radius_m: Option<f64>,
}

/// Columns of a route summary, in the order [`summary`] reads them.
const SUMMARY_COLUMNS: &str = "osm_id, name, ref, network, cai, difficulty, length_m, complete, \
     ascent_m, descent_m, ele_max, ele_start, duration_min, duration_reverse_min, \
     ST_X(ST_StartPoint(ST_GeometryN(geom, 1))) AS start_lon, \
     ST_Y(ST_StartPoint(ST_GeometryN(geom, 1))) AS start_lat";

/// A route's summary from a row selected with [`SUMMARY_COLUMNS`].
fn summary(row: &sqlx::postgres::PgRow) -> Result<RouteSummary, sqlx::Error> {
    use sqlx::Row;

    Ok(RouteSummary {
        osm_id: row.try_get("osm_id")?,
        name: row.try_get("name")?,
        reference: row.try_get("ref")?,
        network: row.try_get("network")?,
        cai: row.try_get("cai")?,
        difficulty: row.try_get("difficulty")?,
        length_m: row.try_get("length_m")?,
        complete: row.try_get("complete")?,
        ascent_m: row.try_get("ascent_m")?,
        descent_m: row.try_get("descent_m")?,
        ele_max: row.try_get("ele_max")?,
        ele_start: row.try_get("ele_start")?,
        duration_min: row.try_get("duration_min")?,
        duration_reverse_min: row.try_get("duration_reverse_min")?,
        start: [row.try_get("start_lon")?, row.try_get("start_lat")?],
    })
}

/// `GET /v1/routes?near=` or `?lat=&lon=`.
#[utoipa::path(get, path = "/v1/routes", tag = "routes", params(NearQuery),
    description = "Pre-built routes around a place or position: those reaching it (within 200 m) \
        first, then those nearby.",
    responses(
        (status = 200, description = "Routes reaching the place first", body = RoutesNearAnswer),
        (status = 400, description = "Give near= or lat= and lon=", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 404, description = "No such place", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "The catalogue is still loading", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn routes_near(
    State(pool): State<PgPool>,
    Query(query): Query<NearQuery>,
) -> Result<Json<RoutesNearAnswer>, ApiError> {
    use sqlx::Row;

    let data = data_info(&pool).await?;
    let radius = query
        .radius_m
        .filter(|metres| metres.is_finite())
        .unwrap_or(DEFAULT_RADIUS_M)
        .clamp(REACH_M, MAX_RADIUS_M);
    let (point, place) = match (&query.near, query.lat, query.lon) {
        (Some(id), _, _) => {
            let row: Option<PlaceTarget> = sqlx::query_as(PLACE_TARGET)
                .bind(id)
                .fetch_optional(&pool)
                .await
                .map_err(database_error)?;
            let Some((lon, lat, name, kind, _, comune, province, code, region)) = row else {
                return Err(ApiError::not_found("no such place"));
            };
            (
                (lon, lat),
                NearPlace {
                    id: Some(id.clone()),
                    name,
                    kind: Some(kind),
                    position: [lon, lat],
                    area: area(comune, province, code, region),
                },
            )
        }
        (None, Some(lat), Some(lon))
            if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) =>
        {
            (
                (lon, lat),
                NearPlace {
                    id: None,
                    name: None,
                    kind: None,
                    position: [lon, lat],
                    area: None,
                },
            )
        }
        _ => {
            return Err(ApiError::bad_request(
                "give near=<place id> or lat= and lon= (WGS 84 degrees)",
            ));
        }
    };

    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        // Distances in metres on geom_m (migration 0003), each computed once
        "WITH p AS (SELECT ST_Transform(ST_SetSRID(ST_MakePoint($1, $2), 4326), 3035) AS g), \
         near AS ( \
             SELECT {SUMMARY_COLUMNS}, ST_Distance(geom_m, p.g) AS distance_m \
             FROM routes, p \
             WHERE ST_DWithin(geom_m, p.g, $3)) \
         SELECT * FROM near \
         ORDER BY distance_m > $4, duration_min NULLS LAST, length_m \
         LIMIT 50"
    )))
    .bind(point.0)
    .bind(point.1)
    .bind(radius)
    .bind(REACH_M)
    .fetch_all(&pool)
    .await
    .map_err(database_error)?;

    let routes = rows
        .iter()
        .map(|row| {
            let distance: f64 = row.try_get("distance_m")?;
            Ok(NearbyRoute {
                summary: summary(row)?,
                relation: if distance <= REACH_M {
                    Relation::Reaches
                } else {
                    Relation::Nearby
                },
                distance_m: distance.round(),
            })
        })
        .collect::<Result<Vec<NearbyRoute>, sqlx::Error>>()
        .map_err(database_error)?;
    Ok(Json(RoutesNearAnswer {
        place,
        radius_m: radius,
        routes,
        data,
    }))
}

/// `GET /v1/routes/{osm_id}`: summary, all fields, geometry (GeoJSON) and elevation profiles.
#[utoipa::path(get, path = "/v1/routes/{osm_id}", tag = "routes",
    params(("osm_id" = i64, Path, description = "OpenStreetMap relation id")),
    responses(
        (status = 200, description = "The route", body = RouteDetailAnswer),
        (status = 404, description = "No such route", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "The catalogue is still loading", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn route_detail(
    State(pool): State<PgPool>,
    Path(osm_id): Path<i64>,
) -> Result<Json<RouteDetailAnswer>, ApiError> {
    use sqlx::Row;

    let data = data_info(&pool).await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SUMMARY_COLUMNS}, operator, difficulty_source, from_name, to_name, osmc_symbol, \
            pieces, missing_ways, has_sub_routes, descent_m, ele_min, ele_end, profiles, \
            ST_AsGeoJSON(geom, 6)::jsonb AS geometry \
         FROM routes WHERE osm_id = $1"
    )))
    .bind(osm_id)
    .fetch_optional(&pool)
    .await
    .map_err(database_error)?
    .ok_or_else(|| ApiError::not_found("no such route"))?;

    let detail = |row: &sqlx::postgres::PgRow| -> Result<RouteDetail, sqlx::Error> {
        // Stored as JSON in the database: decode into the documented shapes
        let decode = |error: serde_json::Error| sqlx::Error::Decode(Box::new(error));
        let geometry: Value = row.try_get("geometry")?;
        let profiles: Option<Value> = row.try_get("profiles")?;
        Ok(RouteDetail {
            summary: summary(row)?,
            operator: row.try_get("operator")?,
            difficulty_source: row.try_get("difficulty_source")?,
            from: row.try_get("from_name")?,
            to: row.try_get("to_name")?,
            osmc_symbol: row.try_get("osmc_symbol")?,
            pieces: row.try_get("pieces")?,
            missing_ways: row.try_get("missing_ways")?,
            has_sub_routes: row.try_get("has_sub_routes")?,
            ele_min: row.try_get("ele_min")?,
            ele_end: row.try_get("ele_end")?,
            profiles: profiles
                .map(serde_json::from_value)
                .transpose()
                .map_err(decode)?,
            geometry: serde_json::from_value(geometry).map_err(decode)?,
            osm_url: format!("https://www.openstreetmap.org/relation/{osm_id}"),
        })
    };
    let route = detail(&row).map_err(database_error)?;
    Ok(Json(RouteDetailAnswer { route, data }))
}

/// `GET /v1/routes/{osm_id}/gpx`: one track, one segment per line (a route with gaps keeps them).
#[utoipa::path(get, path = "/v1/routes/{osm_id}/gpx", tag = "routes",
    params(("osm_id" = i64, Path, description = "OpenStreetMap relation id")),
    responses(
        (status = 200, description = "GPX 1.1 file (attachment)", body = String, content_type = "application/gpx+xml"),
        (status = 404, description = "No such route", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn route_gpx(
    State(pool): State<PgPool>,
    Path(osm_id): Path<i64>,
) -> Result<impl IntoResponse, ApiError> {
    data_info(&pool).await?;
    let row: Option<(Option<String>, Option<String>, Value)> = sqlx::query_as(
        "SELECT name, ref, ST_AsGeoJSON(geom, 6)::jsonb FROM routes WHERE osm_id = $1",
    )
    .bind(osm_id)
    .fetch_optional(&pool)
    .await
    .map_err(database_error)?;
    let Some((name, reference, geometry)) = row else {
        return Err(ApiError::not_found("no such route"));
    };
    let title = name.unwrap_or_else(|| {
        reference.map_or_else(|| format!("Route {osm_id}"), |r| format!("CAI {r}"))
    });
    let bytes = gpx_bytes(&title, osm_id, &geometry).map_err(|error| {
        tracing::error!(%error, osm_id, "writing GPX failed");
        ApiError::internal()
    })?;
    Ok((
        [
            (CONTENT_TYPE, "application/gpx+xml".to_owned()),
            (
                CONTENT_DISPOSITION,
                format!("attachment; filename=\"aret-route-{osm_id}.gpx\""),
            ),
        ],
        bytes,
    ))
}

/// GPX 1.1 for a MultiLineString, with the OpenStreetMap credit.
fn gpx_bytes(title: &str, osm_id: i64, geometry: &Value) -> Result<Vec<u8>, String> {
    use gpx::{Gpx, GpxVersion, Link, Metadata, Track, TrackSegment, Waypoint};

    let lines = geometry["coordinates"]
        .as_array()
        .ok_or("geometry without coordinates")?;
    let mut track = Track::new();
    track.name = Some(title.to_owned());
    for line in lines {
        let mut segment = TrackSegment::new();
        for coordinate in line.as_array().ok_or("line without points")? {
            let (Some(lon), Some(lat)) = (coordinate[0].as_f64(), coordinate[1].as_f64()) else {
                return Err("point without longitude/latitude".to_owned());
            };
            segment
                .points
                .push(Waypoint::new(geo_types::Point::new(lon, lat)));
        }
        track.segments.push(segment);
    }
    let osm_url = format!("https://www.openstreetmap.org/relation/{osm_id}");
    let file = Gpx {
        version: GpxVersion::Gpx11,
        creator: Some("Aret".to_owned()),
        metadata: Some(Metadata {
            name: Some(title.to_owned()),
            description: Some(format!(
                "{ATTRIBUTION}, {LICENSE} (https://www.openstreetmap.org/copyright). \
                 Route from OpenStreetMap relation {osm_id}."
            )),
            links: vec![Link {
                href: osm_url,
                text: Some("OpenStreetMap".to_owned()),
                ..Link::default()
            }],
            ..Metadata::default()
        }),
        tracks: vec![track],
        ..Gpx::default()
    };
    let mut bytes = Vec::new();
    gpx::write(&file, &mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes)
}

/// Query of `GET /v1/tours`.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ToursQuery {
    /// The place to reach, e.g. `node/3140315349`.
    pub to: String,
    /// At most this many tours, 1–10 (default 6).
    pub limit: Option<usize>,
    /// When no tour reaches the place: `true` lists the tours that come closest to it instead
    /// (network points within 3 km), each with `approach_m` and `approach`; otherwise none.
    pub closest: Option<bool>,
}

/// Query of `GET /v1/tours/detail` and `GET /v1/tours/gpx`: one tour, named by its place and start
/// (the `to` and `start.id` of a tour in the list).
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TourQuery {
    /// The place to reach, e.g. `node/3140315349`.
    pub to: String,
    /// The tour's start (car park or village), e.g. `way/123`.
    pub from: String,
}

/// The tours to a place, with what the answers share.
struct FoundTours {
    place: TargetPlace,
    place_name: String,
    index: std::sync::Arc<TourIndex>,
    tours: Vec<crate::tours::Tour>,
    /// The tours reach the place (else they only come close, or there are none).
    reaches: bool,
    data: DataInfo,
}

/// What to list when no tour reaches the place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WhenNoneReaches {
    /// Nothing.
    Nothing,
    /// The tours coming closest to it ([`crate::tours::tours_near`]).
    Closest,
}

/// At most this many tours to a place.
const MAX_TOURS: usize = 10;

async fn find_tours(
    pool: &PgPool,
    cache: &TourCache,
    to: &str,
    limit: usize,
    when_none_reaches: WhenNoneReaches,
) -> Result<FoundTours, ApiError> {
    let data = data_info(pool).await?;
    let place: Option<PlaceTarget> = sqlx::query_as(PLACE_TARGET)
        .bind(to)
        .fetch_optional(pool)
        .await
        .map_err(database_error)?;
    let Some((lon, lat, name, kind, ele, comune, province, code, region)) = place else {
        return Err(ApiError::not_found("no such place"));
    };
    let index = cache.get(pool).await?;
    // Network searches take CPU for a while: off the async workers (2 on the server), so a slow
    // search never holds up other requests
    let searched = std::sync::Arc::clone(&index);
    let (tours, reaches) = tokio::task::spawn_blocking(move || {
        let (network, starts) = (&searched.network, &searched.starts);
        let tours = crate::tours::tours(network, starts, (lon, lat), REACH_M, limit);
        if !tours.is_empty() {
            return (tours, true);
        }
        let near = match when_none_reaches {
            WhenNoneReaches::Closest => {
                crate::tours::tours_near(network, starts, (lon, lat), limit)
            }
            WhenNoneReaches::Nothing => tours,
        };
        (near, false)
    })
    .await
    .map_err(|error| {
        tracing::error!(%error, "tour search failed");
        ApiError::internal()
    })?;
    Ok(FoundTours {
        place_name: name.clone().unwrap_or_else(|| "the place".to_owned()),
        place: TargetPlace {
            id: to.to_owned(),
            name,
            kind,
            ele,
            position: [lon, lat],
            area: area(comune, province, code, region),
        },
        index,
        tours,
        reaches,
        data,
    })
}

/// "<place> from <start>"; "Towards <place> from <start>" for a tour that doesn't reach the place
/// (the app translates both). Also the GPX track's name.
fn tour_title(tour: &crate::tours::Tour, place_name: &str) -> String {
    let start = &tour.start.name;
    match tour.approach {
        Some(_) => format!("Towards {place_name} from {start}"),
        None => format!("{place_name} from {start}"),
    }
}

/// A tour's summary, as listed by `GET /v1/tours`.
fn tour_summary(tour: &crate::tours::Tour, place_id: &str, place_name: &str) -> TourSummary {
    use crate::tours::{AccessKind, Shape};

    let mut lines = vec![rounded(&tour.up.line)];
    let mut route_ids = tour.up.route_ids.clone();
    // The way down: the loop's other way (walked backwards), or the way up again
    let via_down: Vec<String> = match &tour.down {
        Some(down) => {
            lines.push(rounded(
                &down.line.iter().rev().copied().collect::<Vec<_>>(),
            ));
            route_ids.extend(down.route_ids.iter().rev());
            down.via.iter().rev().cloned().collect()
        }
        None => tour.up.via.iter().rev().cloned().collect(),
    };
    TourSummary {
        id: format!("{place_id}~{}", tour.start.id),
        shape: match tour.shape {
            Shape::OutAndBack => TourShape::OutAndBack,
            Shape::Loop => TourShape::Loop,
        },
        title: tour_title(tour, place_name),
        start: TourStart {
            id: tour.start.id.clone(),
            name: tour.start.name.clone(),
            kind: match tour.start.kind {
                AccessKind::CarPark => StartKind::CarPark,
                AccessKind::Village => StartKind::Village,
            },
            position: [tour.start.position.0, tour.start.position.1],
            ele: tour.up.start_ele.round(),
        },
        via_up: tour.up.via.clone(),
        via_down,
        route_ids,
        length_m: tour.length_m.round(),
        ascent_m: tour.ascent_m.round(),
        descent_m: tour.descent_m.round(),
        duration_min: tour.duration_min,
        difficulty: tour.difficulty.clone(),
        ele_max: tour.max_ele.round(),
        geometry: MultiLineString {
            kind: "MultiLineString".to_owned(),
            coordinates: lines,
        },
        approach_m: tour.approach.map(|a| a.offset_m.round()),
        approach: tour.approach.map(|a| PointOnTrack {
            ele: a.ele.round(),
            distance_m: a.distance_m.round(),
            position: rounded(&[a.position])[0],
        }),
    }
}

/// `GET /v1/tours?to=`: round trips from a car park or village to the place and back, through the
/// network of marked trails, with totals ([`crate::tours`]).
#[utoipa::path(get, path = "/v1/tours", tag = "tours", params(ToursQuery),
    description = "Ready-to-walk round trips to a place from car parks and villages, over marked \
        trails joined only where they really meet; quickest first.",
    responses(
        (status = 200, description = "Quickest first; empty when no start reaches the place (unless \
            `closest=true`: then the tours coming closest, with `reaches: false`)", body = ToursAnswer),
        (status = 404, description = "No such place", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "The catalogue is still loading", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn tours_to(
    State(pool): State<PgPool>,
    State(cache): State<std::sync::Arc<TourCache>>,
    Query(query): Query<ToursQuery>,
) -> Result<Json<ToursAnswer>, ApiError> {
    let limit = query.limit.unwrap_or(6).clamp(1, MAX_TOURS);
    let when_none_reaches = if query.closest == Some(true) {
        WhenNoneReaches::Closest
    } else {
        WhenNoneReaches::Nothing
    };
    let found = find_tours(&pool, &cache, &query.to, limit, when_none_reaches).await?;
    let tours: Vec<TourSummary> = found
        .tours
        .iter()
        .map(|tour| tour_summary(tour, &query.to, &found.place_name))
        .collect();
    Ok(Json(ToursAnswer {
        place: found.place,
        reaches: found.reaches,
        tours,
        data: found.data,
    }))
}

/// The tour from `from` to `to`, or 404.
async fn find_tour(
    pool: &PgPool,
    cache: &TourCache,
    query: &TourQuery,
) -> Result<(FoundTours, crate::tours::Tour), ApiError> {
    // Tours are picked greedily, quickest first: the longest list contains every shorter one. A
    // place no tour reaches has the tours coming closest (listed with `closest=true`)
    let mut found = find_tours(pool, cache, &query.to, MAX_TOURS, WhenNoneReaches::Closest).await?;
    let position = found
        .tours
        .iter()
        .position(|tour| tour.start.id == query.from)
        .ok_or_else(|| ApiError::not_found("no tour from this start to this place"))?;
    let tour = found.tours.swap_remove(position);
    Ok((found, tour))
}

/// `GET /v1/tours/detail?to=&from=`: everything a tour's detail card shows, only numbers and data
/// (no generated text). The summary of the list plus [`track_card`]. Also for the tours coming
/// closest to a place no tour reaches.
#[utoipa::path(get, path = "/v1/tours/detail", tag = "tours", params(TourQuery),
    responses(
        (status = 200, description = "The tour with its detail card", body = TourDetailAnswer),
        (status = 404, description = "No such place, or no tour from this start", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "The catalogue is still loading", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn tour_detail(
    State(pool): State<PgPool>,
    State(cache): State<std::sync::Arc<TourCache>>,
    Query(query): Query<TourQuery>,
) -> Result<Json<TourDetailAnswer>, ApiError> {
    let (found, tour) = find_tour(&pool, &cache, &query).await?;
    let track = crate::detail::track(&tour);
    let detail = TourDetail {
        summary: tour_summary(&tour, &query.to, &found.place_name),
        card: track_card(&track, &found.index.landmarks),
        gpx: format!("v1/tours/gpx?to={}&from={}", query.to, query.from),
    };
    Ok(Json(TourDetailAnswer {
        place: found.place,
        tour: detail,
        data: found.data,
    }))
}

/// The detail of a walked line, shared by tours and planned routes: the elevation profile every
/// 50 m with the position of each sample (`[distance_m, ele, lon, lat]`: hovering the chart can mark
/// the spot on the map), the difficulty stretch by stretch, highest and lowest points, the long
/// climbs and descents, and the named places passed.
pub(crate) fn track_card(
    track: &crate::detail::Track,
    landmarks: &crate::detail::Landmarks,
) -> TrackCard {
    use crate::detail;

    let samples = detail::samples(track);
    let (climbs, descents) = detail::slopes(&samples);
    let round_1 = |v: f64| (v * 10.0).round() / 10.0;
    let round_6 = |v: f64| (v * 1e6).round() / 1e6;
    let point = |sample: &detail::Sample| PointOnTrack {
        ele: sample.ele.round(),
        distance_m: sample.distance_m.round(),
        position: [round_6(sample.position.0), round_6(sample.position.1)],
    };
    let slope = |slope: &detail::Slope| Slope {
        from_m: slope.from_m.round(),
        to_m: slope.to_m.round(),
        change_m: slope.change_m.round(),
        gradient_pct: round_1(slope.gradient_pct),
        max_gradient_pct: round_1(slope.max_gradient_pct),
    };
    let extremes = detail::extremes(&samples);
    TrackCard {
        difficulties: detail::difficulties(track)
            .iter()
            .map(|g| GradedStretch {
                from_m: g.from_m.round(),
                to_m: g.to_m.round(),
                difficulty: g.difficulty.clone(),
            })
            .collect(),
        profile: Profile {
            step_m: detail::SAMPLE_STEP_M,
            columns: ["distance_m", "ele", "lon", "lat"]
                .map(str::to_owned)
                .to_vec(),
            samples: samples
                .iter()
                .map(|s| {
                    [
                        s.distance_m.round(),
                        round_1(s.ele),
                        round_6(s.position.0),
                        round_6(s.position.1),
                    ]
                })
                .collect(),
        },
        climbs: climbs.iter().map(slope).collect(),
        descents: descents.iter().map(slope).collect(),
        waypoints: detail::waypoints(&samples, landmarks)
            .into_iter()
            .map(|w| PlacePassed {
                id: w.landmark.id,
                name: w.landmark.name,
                kind: w.landmark.kind,
                ele: w.landmark.ele.map(f64::round),
                distance_m: w.distance_m.round(),
                position: [w.landmark.position.0, w.landmark.position.1],
            })
            .collect(),
        highest: extremes.map(|(highest, _)| point(&highest)),
        lowest: extremes.map(|(_, lowest)| point(&lowest)),
    }
}

/// `GET /v1/tours/gpx?to=&from=`: the round trip as GPX 1.1, one track with elevations, the named
/// places passed as waypoints, and the OpenStreetMap credit.
#[utoipa::path(get, path = "/v1/tours/gpx", tag = "tours", params(TourQuery),
    responses(
        (status = 200, description = "GPX 1.1 file (attachment)", body = String, content_type = "application/gpx+xml"),
        (status = 404, description = "No such place, or no tour from this start", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn tour_gpx(
    State(pool): State<PgPool>,
    State(cache): State<std::sync::Arc<TourCache>>,
    Query(query): Query<TourQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let (found, tour) = find_tour(&pool, &cache, &query).await?;
    let title = tour_title(&tour, &found.place_name);
    let track = crate::detail::track(&tour);
    let file_name: String = format!("{}-{}", query.to, query.from)
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    gpx_response(
        &title,
        &track,
        &found.index.landmarks,
        &format!("aret-tour-{file_name}.gpx"),
    )
}

/// A walked line as a GPX 1.1 download: one track with elevations, the named places passed as
/// waypoints, the OpenStreetMap and TINITALY credits.
pub(crate) fn gpx_response(
    title: &str,
    track: &crate::detail::Track,
    landmarks: &crate::detail::Landmarks,
    file_name: &str,
) -> Result<impl IntoResponse + use<>, ApiError> {
    use crate::detail;
    use gpx::{Gpx, GpxVersion, Link, Metadata, Track, TrackSegment, Waypoint};

    let samples = detail::samples(track);
    let elevations = detail::elevations(track);
    let mut segment = TrackSegment::new();
    for (&(lon, lat), &ele) in track.line.iter().zip(&elevations) {
        let mut point = Waypoint::new(geo_types::Point::new(lon, lat));
        point.elevation = ele.map(|e| (e * 10.0).round() / 10.0);
        segment.points.push(point);
    }
    let mut gpx_track = Track::new();
    gpx_track.name = Some(title.to_owned());
    gpx_track.segments.push(segment);
    let waypoints = detail::waypoints(&samples, landmarks)
        .into_iter()
        .map(|w| {
            let mut point = Waypoint::new(geo_types::Point::new(
                w.landmark.position.0,
                w.landmark.position.1,
            ));
            point.name = Some(w.landmark.name);
            point.elevation = w.landmark.ele;
            point.type_ = Some(w.landmark.kind);
            point
        })
        .collect();
    let file = Gpx {
        version: GpxVersion::Gpx11,
        creator: Some("Aret".to_owned()),
        metadata: Some(Metadata {
            name: Some(title.to_owned()),
            description: Some(format!(
                "{ATTRIBUTION}, {LICENSE} (https://www.openstreetmap.org/copyright). Elevation \
                 TINITALY/INGV, CC BY 4.0."
            )),
            links: vec![Link {
                href: "https://www.openstreetmap.org/copyright".to_owned(),
                text: Some("OpenStreetMap".to_owned()),
                ..Link::default()
            }],
            ..Metadata::default()
        }),
        waypoints,
        tracks: vec![gpx_track],
        ..Gpx::default()
    };
    let mut bytes = Vec::new();
    gpx::write(&file, &mut bytes).map_err(|error| {
        tracing::error!(%error, "writing GPX failed");
        ApiError::internal()
    })?;
    Ok((
        [
            (CONTENT_TYPE, "application/gpx+xml".to_owned()),
            (
                CONTENT_DISPOSITION,
                format!("attachment; filename=\"{file_name}\""),
            ),
        ],
        bytes,
    ))
}

/// longitude, latitude, name, kind, elevation of a place by id, and its area's columns
/// ([`PLACE_TARGET`]).
type PlaceTarget = (
    f64,
    f64,
    Option<String>,
    String,
    Option<f64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// One place by id (`$1`), as a [`PlaceTarget`].
const PLACE_TARGET: &str = "SELECT ST_X(geom), ST_Y(geom), name, kind, ele, comune, province, \
    province_code, region FROM places WHERE id = $1";

fn rounded(line: &[(f64, f64)]) -> Vec<[f64; 2]> {
    let round = |v: f64| (v * 1e6).round() / 1e6;
    line.iter()
        .map(|&(lon, lat)| [round(lon), round(lat)])
        .collect()
}

/// The trail network and the tour starts for one catalogue version, built on first use.
pub struct TourIndex {
    version: String,
    /// Marked trails joined where they meet.
    pub network: crate::network::Network,
    /// Car parks and villages attached to the network.
    pub starts: Vec<crate::tours::Access>,
    /// Named peaks, passes, huts and villages a tour can pass.
    pub landmarks: crate::detail::Landmarks,
}

/// Keeps the [`TourIndex`] of the loaded catalogue; rebuilt when a new catalogue is loaded.
#[derive(Default)]
pub struct TourCache {
    index: tokio::sync::Mutex<Option<std::sync::Arc<TourIndex>>>,
    /// Where the network is saved ([`crate::saved`]), if anywhere.
    saved: Option<std::path::PathBuf>,
}

/// Car parks attach to a junction or route end within this distance; villages within the second.
const CAR_PARK_REACH_M: f64 = 300.0;
const VILLAGE_REACH_M: f64 = 800.0;

impl TourCache {
    /// An empty cache that saves the network in `saved` and loads it from there.
    pub fn new(saved: Option<std::path::PathBuf>) -> Self {
        Self {
            index: tokio::sync::Mutex::default(),
            saved,
        }
    }

    /// Builds the network for the loaded catalogue if it isn't built yet (cheap when it's current),
    /// so the build after a new catalogue never falls on a user's request.
    pub async fn warm(&self, pool: &PgPool) {
        let loaded: Option<bool> = sqlx::query_scalar("SELECT true FROM catalogue")
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
        if loaded.is_some() && self.get(pool).await.is_err() {
            tracing::warn!("building the trail network failed; a search will retry");
        }
    }

    pub(crate) async fn get(&self, pool: &PgPool) -> Result<std::sync::Arc<TourIndex>, ApiError> {
        let version: String =
            sqlx::query_scalar("SELECT routes_sha256 || places_sha256 FROM catalogue")
                .fetch_one(pool)
                .await
                .map_err(database_error)?;
        let mut slot = self.index.lock().await;
        if let Some(index) = slot.as_ref().filter(|index| index.version == version) {
            return Ok(std::sync::Arc::clone(index));
        }
        // Released before building the new one: holding both doubles the memory (all of Italy is
        // ~1.6 GB). The catalogue it's built from is already safe in the database, so a failed build
        // is simply tried again by the next request.
        slot.take();
        let index = std::sync::Arc::new(
            build_index(pool, version, self.saved.as_deref())
                .await
                .map_err(database_error)?,
        );
        *slot = Some(std::sync::Arc::clone(&index));
        Ok(index)
    }
}

/// Route lines and profiles, car parks and villages from the database, as a [`TourIndex`]. The
/// network itself comes from `saved` when it was saved there for this catalogue version, and is
/// saved there after building it.
async fn build_index(
    pool: &PgPool,
    version: String,
    saved: Option<&std::path::Path>,
) -> Result<TourIndex, sqlx::Error> {
    use crate::network::{Network, RouteInput};
    use crate::tours::{Access, AccessKind};

    use futures_util::TryStreamExt;

    let fetched = std::time::Instant::now();
    let loaded_network: Option<Network> = match saved {
        Some(folder) => {
            let (folder, wanted) = (folder.to_owned(), version.clone());
            tokio::task::spawn_blocking(move || crate::saved::load(&folder, &wanted))
                .await
                .ok()
                .flatten()
        }
        None => None,
    };
    if loaded_network.is_some() {
        tracing::info!(
            seconds = fetched.elapsed().as_secs_f64(),
            "saved trail network loaded"
        );
    }
    // Only without a saved network. One route at a time, converted at once, instead of every
    // route's JSON first. With the compact junction search in `Network::build`, the peak while
    // building went from 326 to 159 MB for the pilot region (measured on a 4 GB home server,
    // 2026-12-03)
    let mut routes: Vec<RouteInput> = Vec::new();
    if loaded_network.is_none() {
        let mut rows = sqlx::query_as::<_, RouteRow>(
            "SELECT osm_id, name, ref, coalesce(cai, false), difficulty, ST_AsGeoJSON(geom, 7)::jsonb, profiles \
             FROM routes \
             WHERE profiles IS NOT NULL",
        )
        .fetch(pool);
        while let Some(row) = rows.try_next().await? {
            routes.extend(route_input(row));
        }
    }
    let places: Vec<(String, Option<String>, String, f64, f64)> = sqlx::query_as(
        "SELECT id, name, kind, ST_X(geom), ST_Y(geom) FROM places \
         WHERE kind = 'trailhead' OR (kind IN ('settlement', 'peak', 'pass', 'hut') AND searchable)",
    )
    .fetch_all(pool)
    .await?;
    // Named peaks, passes, huts and villages (never water: Aret doesn't point hikers to drinking water)
    let landmark_rows: Vec<LandmarkRow> = sqlx::query_as(
        "SELECT id, name, kind, ele, ST_X(geom), ST_Y(geom) FROM places \
         WHERE kind IN ('settlement', 'peak', 'pass', 'hut') AND name IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;

    tracing::info!(
        seconds = fetched.elapsed().as_secs_f64(),
        "routes and places read for the network"
    );
    let loaded = std::time::Instant::now();
    let saved = saved.map(std::path::Path::to_owned);
    let index = tokio::task::spawn_blocking(move || {
        let network = loaded_network.unwrap_or_else(|| {
            let built = std::time::Instant::now();
            let network = Network::build(&routes);
            drop(routes);
            tracing::info!(
                seconds = built.elapsed().as_secs_f64(),
                "network graph built"
            );
            if let Some(folder) = &saved {
                match crate::saved::save(folder, &version, &network) {
                    Ok(()) => tracing::info!("trail network saved"),
                    Err(error) => tracing::warn!(%error, "saving the trail network failed"),
                }
            }
            network
        });

        // Names for unnamed car parks: the closest village (within 3 km) or named peak, pass or
        // hut (within 800 m), e.g. "car park near Piglionico"
        let landmarks: Vec<(&str, f64, (f64, f64))> = places
            .iter()
            .filter(|(_, name, kind, _, _)| kind != "trailhead" && name.is_some())
            .map(|(_, name, kind, lon, lat)| {
                let within = if kind == "settlement" { 3_000.0 } else { 800.0 };
                (name.as_deref().unwrap_or_default(), within, (*lon, *lat))
            })
            .collect();
        // A quick flat-earth distance is plenty to pick a name (thousands of car parks × places)
        let approx_m = |a: (f64, f64), b: (f64, f64)| {
            let dx = (a.0 - b.0) * 111_320.0 * a.1.to_radians().cos();
            let dy = (a.1 - b.1) * 110_540.0;
            (dx * dx + dy * dy).sqrt()
        };
        let near_village = |point: (f64, f64)| {
            landmarks
                .iter()
                .filter(|&&(_, _, at)| {
                    (at.0 - point.0).abs() < 0.05 && (at.1 - point.1).abs() < 0.03
                })
                .map(|&(name, within, at)| (name, within, approx_m(point, at)))
                .filter(|&(_, within, d)| d <= within)
                .min_by(|a, b| a.2.total_cmp(&b.2))
                .map(|(name, _, _)| name.to_owned())
        };
        let starts: Vec<Access> = places
            .iter()
            .filter(|(_, _, kind, _, _)| kind == "trailhead" || kind == "settlement")
            .filter_map(|(id, name, kind, lon, lat)| {
                let position = (*lon, *lat);
                let (access_kind, reach) = if kind == "trailhead" {
                    (AccessKind::CarPark, CAR_PARK_REACH_M)
                } else {
                    (AccessKind::Village, VILLAGE_REACH_M)
                };
                let (node, _) = network.nearest_node(position, reach)?;
                let name = match (name, access_kind) {
                    (Some(name), _) => name.clone(),
                    (None, AccessKind::CarPark) => near_village(position)
                        .map_or_else(|| "a car park".to_owned(), |v| format!("car park near {v}")),
                    (None, AccessKind::Village) => return None,
                };
                Some(Access {
                    id: id.clone(),
                    name,
                    kind: access_kind,
                    position,
                    node,
                })
            })
            .collect();
        let landmarks = crate::detail::Landmarks::new(
            landmark_rows
                .into_iter()
                .map(|(id, name, kind, ele, lon, lat)| crate::detail::Landmark {
                    name,
                    id,
                    kind,
                    ele,
                    position: (lon, lat),
                })
                .collect(),
        );
        TourIndex {
            version,
            network,
            starts,
            landmarks,
        }
    })
    .await
    .map_err(|error| sqlx::Error::Protocol(format!("building the trail network: {error}")))?;
    tracing::info!(
        nodes = index.network.nodes.len(),
        edges = index.network.edges.len(),
        starts = index.starts.len(),
        seconds = loaded.elapsed().as_secs_f64(),
        "trail network built"
    );
    Ok(index)
}

/// id, name, kind, elevation, longitude, latitude of a landmark.
type LandmarkRow = (String, String, String, Option<f64>, f64, f64);

/// osm_id, name, ref, CAI trail, difficulty, geometry (GeoJSON), profiles.
type RouteRow = (
    i64,
    Option<String>,
    Option<String>,
    bool,
    String,
    Value,
    Option<Value>,
);

/// `[[a, b], …]` as pairs, or `None` if malformed.
/// A route row as the network's input: its lines, its elevation profiles and a label.
fn route_input(
    (osm_id, name, reference, cai, difficulty, geometry, profiles): RouteRow,
) -> Option<crate::network::RouteInput> {
    let lines: Vec<Vec<(f64, f64)>> = geometry["coordinates"]
        .as_array()?
        .iter()
        .map(pairs)
        .collect::<Option<_>>()?;
    let profiles: Vec<Vec<(f64, f64)>> = profiles?
        .as_array()?
        .iter()
        .map(pairs)
        .collect::<Option<_>>()?;
    // "CAI 126" only for CAI trails; another network's number alone says little ("FM6"), so its
    // name comes first
    let label = match (&reference, &name) {
        (Some(r), _) if cai => format!("CAI {r}"),
        (_, Some(n)) => n.clone(),
        (Some(r), None) => r.clone(),
        (None, None) => format!("route {osm_id}"),
    };
    Some(crate::network::RouteInput {
        osm_id,
        label,
        difficulty,
        lines,
        profiles,
    })
}

fn pairs(value: &Value) -> Option<Vec<(f64, f64)>> {
    value
        .as_array()?
        .iter()
        .map(|pair| Some((pair.get(0)?.as_f64()?, pair.get(1)?.as_f64()?)))
        .collect()
}

//! Planning your own route: from a start through waypoints to a destination, or
//! back to the start, over **every path, track and road** in OpenStreetMap, with the routing engine
//! Valhalla (ADR-0006). The answer has the same detail as a tour ([`crate::api::track_card`]):
//! elevation profile with positions, difficulty stretch by stretch, climbs, places passed, GPX.
//!
//! - **Difficulty:** OSM's `sac_scale` (T1 hiking … T6 difficult alpine hiking). **No limit by
//!   default**: like avoiding tolls in a car navigator, the hiker may set the hardest allowed
//!   (`max_sac`) and Valhalla then never routes over harder paths. The answer always says the
//!   hardest grade met (`difficulty`). Stretches without a grade are labelled by what they are:
//!   `road`, `track` or `path`.
//! - **Elevation:** TINITALY (10 m) from aret-maps' terrain tiles ([`crate::terrain`]), smoothed
//!   over 30 m with a 3 m threshold like the catalogue, so a planned route and a tour over the same
//!   trail climb the same metres. Walking time: DIN 33466.
//! - **Round trip:** back from the last point to the start, by the alternative that shares the
//!   least of the way out.
//! - **Along a trace** (`POST /v1/plan/trace`): a line the hiker walked is matched to the paths
//!   and roads with Valhalla's map matching, so repeating a hike follows the same way, loops
//!   included; then the same detail as any plan.

use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use aret_common::error::{ApiError, ProblemDetails};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::api::TourCache;
use crate::detail::Track;
use crate::network::{cumulative, distance};
use crate::schema::{LineString, PlanAnswer, PlannedRoute};
use crate::terrain::Terrain;
use crate::tours::Graded;

/// Environment variable: Valhalla's base URL, e.g. `http://routing:8002/`.
pub const ROUTING_ENV: &str = "ROUTING_URL";
/// Most points (start, waypoints, destination) in one plan.
pub const MAX_POINTS: usize = 8;
/// Most points in a trace (`POST /v1/plan/trace`): one every 25 m over 125 km.
pub const MAX_TRACE_POINTS: usize = 5_000;
/// Longest trace in metres (Valhalla matches up to 200 km, `service_limits.trace.max_distance`).
pub const MAX_TRACE_M: f64 = 150_000.0;
/// Longitudes served: Italy with a margin (the routing graph and the elevation cover no more).
pub(crate) const SERVED_LON: RangeInclusive<f64> = 6.0..=19.0;
/// Latitudes served (as [`SERVED_LON`]).
pub(crate) const SERVED_LAT: RangeInclusive<f64> = 35.0..=47.5;
/// Hardest SAC grade there is: asking Valhalla for it means no limit.
const NO_LIMIT_SAC: u8 = 6;
/// A point must be this close to a path or road.
const SNAP_M: u32 = 500;
/// Elevation is read every this many metres along the route.
const DENSIFY_M: f64 = 10.0;
/// ... and smoothed over this length (as the catalogue, aret-maps#5).
const SMOOTH_M: f64 = 30.0;

/// The routing engine could not answer.
#[must_use]
#[derive(Debug, thiserror::Error)]
pub enum RoutingError {
    /// Not reachable or failing.
    #[error("routing service: {0}")]
    Unavailable(String),
    /// A point is too far from any path, or no route joins the points.
    #[error("{0}")]
    NoRoute(String),
    /// An answer we don't understand.
    #[error("routing service answer: {0}")]
    Format(String),
}

impl From<RoutingError> for ApiError {
    fn from(error: RoutingError) -> Self {
        match error {
            RoutingError::NoRoute(detail) => {
                ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, &detail)
            }
            other => {
                tracing::warn!(error = %other, "route planning failed");
                ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "route planning is unavailable right now; try again later",
                )
            }
        }
    }
}

/// Client for Valhalla's HTTP API.
#[derive(Debug, Clone)]
pub struct Routing {
    base: String,
    client: reqwest::Client,
}

impl Routing {
    /// For a Valhalla at `url`.
    pub fn new(url: &str) -> Result<Self, RoutingError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|error| RoutingError::Unavailable(error.to_string()))?;
        let base = if url.ends_with('/') {
            url.to_owned()
        } else {
            format!("{url}/")
        };
        Ok(Self { base, client })
    }

    async fn call(&self, action: &str, body: &Value) -> Result<Value, RoutingError> {
        let response = self
            .client
            .post(format!("{}{action}", self.base))
            .json(body)
            .send()
            .await
            .map_err(|error| RoutingError::Unavailable(error.to_string()))?;
        let status = response.status();
        let answer: Value = response
            .json()
            .await
            .map_err(|error| RoutingError::Format(error.to_string()))?;
        if status.is_success() {
            return Ok(answer);
        }
        // Valhalla's own codes: 171 no path or road near a point, 442 no route between points
        match answer["error_code"].as_i64() {
            Some(170 | 171) => Err(RoutingError::NoRoute(format!(
                "no path or road within {SNAP_M} m of one of the points"
            ))),
            Some(442 | 443) => Err(RoutingError::NoRoute(
                "no route joins these points within the allowed difficulty".to_owned(),
            )),
            Some(444) => Err(RoutingError::NoRoute(
                "the trace could not be matched to paths and roads".to_owned(),
            )),
            _ => Err(RoutingError::Unavailable(format!("{status}: {answer}"))),
        }
    }

    /// Routes through `points` in order; each candidate is one way, as a list of legs. With
    /// `alternates`, also Valhalla's alternative routes (only between two points).
    async fn routes(
        &self,
        points: &[(f64, f64)],
        max_sac: u8,
        alternates: u8,
    ) -> Result<Vec<Vec<Leg>>, RoutingError> {
        let locations: Vec<Value> = points
            .iter()
            .map(|&(lon, lat)| json!({ "lon": lon, "lat": lat, "type": "break", "search_cutoff": SNAP_M }))
            .collect();
        let mut request = json!({
            "locations": locations,
            "costing": "pedestrian",
            "costing_options": { "pedestrian": { "max_hiking_difficulty": max_sac } },
            "directions_type": "none",
            "units": "kilometers",
        });
        if alternates > 0 {
            request["alternates"] = Value::from(alternates);
        }
        let answer = self.call("route", &request).await?;
        let trips = std::iter::once(&answer["trip"]).chain(
            answer["alternates"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|a| &a["trip"]),
        );
        let mut candidates = Vec::new();
        for trip in trips {
            let mut legs = Vec::new();
            for leg in trip["legs"]
                .as_array()
                .ok_or_else(|| RoutingError::Format("no legs".to_owned()))?
            {
                let shape = leg["shape"]
                    .as_str()
                    .ok_or_else(|| RoutingError::Format("no shape".to_owned()))?;
                legs.push(self.attributes(&Line::Routed(shape), max_sac).await?);
            }
            candidates.push(legs);
        }
        Ok(candidates)
    }

    /// A line with the grade and OSM way of each stretch.
    async fn attributes(&self, line: &Line<'_>, max_sac: u8) -> Result<Leg, RoutingError> {
        let answer = self
            .call("trace_attributes", &attributes_request(line, max_sac))
            .await?;
        // Asked for in the filters; a routed shape is its own match
        let shape = match (answer["shape"].as_str(), *line) {
            (Some(shape), _) | (None, Line::Routed(shape)) => shape,
            (None, Line::Walked(_)) => return Err(RoutingError::Format("no shape".to_owned())),
        };
        Ok(leg(shape, &answer))
    }
}

/// A line to look up on the network.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Line<'a> {
    /// Valhalla's own shape of a route (polyline, 6 decimals): followed edge by edge.
    Routed(&'a str),
    /// [longitude, latitude] points a hiker walked: matched to the likeliest paths and roads.
    Walked(&'a [(f64, f64)]),
}

/// Valhalla's `trace_attributes` request for `line`.
fn attributes_request(line: &Line<'_>, max_sac: u8) -> Value {
    let mut request = json!({
        "costing": "pedestrian",
        "costing_options": { "pedestrian": { "max_hiking_difficulty": max_sac } },
        "filters": {
            "attributes": ["edge.sac_scale", "edge.use", "edge.way_id", "edge.begin_shape_index",
                           "edge.end_shape_index", "shape"],
            "action": "include",
        },
    });
    match line {
        Line::Routed(shape) => {
            request["encoded_polyline"] = Value::from(*shape);
            request["shape_match"] = Value::from("edge_walk");
        }
        Line::Walked(points) => {
            request["shape"] = points
                .iter()
                .map(|&(lon, lat)| json!({ "lon": lon, "lat": lat }))
                .collect();
            request["shape_match"] = Value::from("map_snap");
        }
    }
    request
}

/// The leg of a `trace_attributes` answer whose line is `shape`.
fn leg(shape: &str, answer: &Value) -> Leg {
    let line = decode_polyline6(shape);
    let along = cumulative(&line);
    let at = |index: &Value| index.as_u64().and_then(|i| along.get(i as usize)).copied();
    let mut stretches = Vec::new();
    for edge in answer["edges"].as_array().into_iter().flatten() {
        let (Some(from_m), Some(to_m)) =
            (at(&edge["begin_shape_index"]), at(&edge["end_shape_index"]))
        else {
            continue;
        };
        stretches.push(Stretch {
            from_m,
            to_m,
            grade: grade(
                edge["sac_scale"].as_u64().unwrap_or(0),
                edge["use"].as_str().unwrap_or(""),
            ),
            way_id: edge["way_id"].as_i64().unwrap_or(0),
        });
    }
    Leg { line, stretches }
}

/// One routed leg: points and what each stretch is.
#[derive(Debug, Clone, PartialEq)]
struct Leg {
    line: Vec<(f64, f64)>,
    stretches: Vec<Stretch>,
}

#[derive(Debug, Clone, PartialEq)]
struct Stretch {
    from_m: f64,
    to_m: f64,
    grade: String,
    way_id: i64,
}

/// What a stretch is: its SAC grade (T1–T6), else a road, a track or an ungraded path.
fn grade(sac: u64, use_: &str) -> String {
    match sac {
        1..=6 => format!("T{sac}"),
        _ => match use_ {
            "track" => "track",
            "path" | "footway" | "steps" | "bridleway" | "cycleway" | "pedestrian" | "sidewalk" => {
                "path"
            }
            _ => "road",
        }
        .to_owned(),
    }
}

/// The hardest SAC grade among stretches, or `None` if none is graded.
fn hardest(stretches: &[Graded]) -> Option<String> {
    stretches
        .iter()
        .filter_map(|g| g.difficulty.strip_prefix('T')?.parse::<u8>().ok())
        .max()
        .map(|n| format!("T{n}"))
}

/// Body of `POST /v1/plan` and `POST /v1/plan/gpx`.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[schema(example = json!({"points": [[10.342544, 44.052598], [10.324105, 44.034456]], "round_trip": true}))]
pub struct PlanRequest {
    /// [longitude, latitude] of the start, the waypoints in order, and the destination (for a round
    /// trip, the last point is where you turn back): 2 to 8 points.
    #[schema(value_type = Vec<Vec<f64>>)]
    pub points: Vec<[f64; 2]>,
    /// Come back to the start.
    #[serde(default)]
    pub round_trip: bool,
    /// Hardest SAC grade allowed, 1–6; absent or `null`: no limit (any path may be used).
    pub max_sac: Option<u8>,
}

/// Body of `POST /v1/plan/trace` and `POST /v1/plan/trace/gpx`.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[schema(example = json!({"trace": [[10.342544, 44.052598], [10.342301, 44.052412], [10.341987, 44.052300]]}))]
pub struct TraceRequest {
    /// [longitude, latitude] of a line the hiker walked, in the direction walked: 2 to 5,000
    /// points (one every ~25 m is plenty), at most 150 km long, in Italy.
    #[schema(value_type = Vec<Vec<f64>>)]
    pub trace: Vec<[f64; 2]>,
}

/// A planned route.
#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    /// Points, profile and grades, ready for [`crate::detail`].
    pub track: Track,
    /// Total length in metres.
    pub length_m: f64,
    /// Climbing and descending.
    pub ascent_m: f64,
    /// Descending.
    pub descent_m: f64,
    /// For a round trip, the share of the way back on the same OSM ways as the way out.
    pub shared_back: Option<f64>,
}

/// What a plan request asks for, once checked: its points and the hardest grade allowed.
struct Asked {
    points: Vec<(f64, f64)>,
    max_sac: u8,
}

/// Checks `request` before anything else (400 whatever the routing engine's state).
fn check(request: &PlanRequest) -> Result<Asked, ApiError> {
    let max_sac = request.max_sac.unwrap_or(NO_LIMIT_SAC);
    if !(1..=NO_LIMIT_SAC).contains(&max_sac) {
        return Err(ApiError::bad_request("max_sac must be 1–6 (SAC T1–T6)"));
    }
    if request.points.len() < 2 || request.points.len() > MAX_POINTS {
        return Err(ApiError::bad_request(&format!(
            "give 2 to {MAX_POINTS} points: start, waypoints, destination"
        )));
    }
    let valid =
        |&[lon, lat]: &[f64; 2]| (-180.0..=180.0).contains(&lon) && (-90.0..=90.0).contains(&lat);
    if !request.points.iter().all(valid) {
        return Err(ApiError::bad_request(
            "points are [longitude, latitude] in degrees",
        ));
    }
    let points: Vec<(f64, f64)> = request
        .points
        .iter()
        .map(|&[lon, lat]| (lon, lat))
        .collect();
    Ok(Asked { points, max_sac })
}

/// Checks a trace before anything else (400 whatever the routing engine's state).
fn check_trace(request: &TraceRequest) -> Result<Vec<(f64, f64)>, ApiError> {
    if request.trace.len() < 2 || request.trace.len() > MAX_TRACE_POINTS {
        return Err(ApiError::bad_request(&format!(
            "give a trace of 2 to {MAX_TRACE_POINTS} points"
        )));
    }
    let served = |&[lon, lat]: &[f64; 2]| SERVED_LON.contains(&lon) && SERVED_LAT.contains(&lat);
    if !request.trace.iter().all(served) {
        return Err(ApiError::bad_request(
            "the trace must be [longitude, latitude] points in Italy",
        ));
    }
    let trace: Vec<(f64, f64)> = request.trace.iter().map(|&[lon, lat]| (lon, lat)).collect();
    if cumulative(&trace)
        .last()
        .is_some_and(|&length| length > MAX_TRACE_M)
    {
        return Err(ApiError::bad_request(&format!(
            "the trace must be at most {} km long",
            MAX_TRACE_M / 1000.0
        )));
    }
    Ok(trace)
}

/// Plans the checked route `asked` (a round trip when `round_trip`).
async fn plan(
    routing: &Routing,
    terrain: &Terrain,
    asked: &Asked,
    round_trip: bool,
) -> Result<Planned, ApiError> {
    let Asked { points, max_sac } = asked;
    let (points, max_sac) = (points.as_slice(), *max_sac);
    let mut legs = routing.routes(points, max_sac, 0).await?.swap_remove(0);
    let mut shared_back = None;
    if round_trip {
        let (first, last) = (points[0], points[points.len() - 1]);
        let out_ways: HashMap<i64, f64> = legs
            .iter()
            .flat_map(|leg| leg.stretches.iter())
            .map(|s| (s.way_id, s.to_m - s.from_m))
            .collect();
        let shared = |leg: &Leg| {
            let length = leg.stretches.last().map_or(0.0, |s| s.to_m);
            let on_same: f64 = leg
                .stretches
                .iter()
                .filter(|s| out_ways.contains_key(&s.way_id))
                .map(|s| s.to_m - s.from_m)
                .sum();
            if length > 0.0 { on_same / length } else { 1.0 }
        };
        let back = routing
            .routes(&[last, first], max_sac, 2)
            .await?
            .into_iter()
            .filter_map(|mut candidate| candidate.pop())
            .min_by(|a, b| shared(a).total_cmp(&shared(b)))
            .ok_or_else(|| RoutingError::Format("no way back".to_owned()))?;
        shared_back = Some(shared(&back));
        legs.push(back);
    }
    planned(terrain, &legs, shared_back).await
}

/// Plans along the checked `trace`: the paths and roads it was walked on, in the same order.
async fn plan_trace(
    routing: &Routing,
    terrain: &Terrain,
    trace: &[(f64, f64)],
) -> Result<Planned, ApiError> {
    // No difficulty limit: it was walked
    let leg = routing
        .attributes(&Line::Walked(trace), NO_LIMIT_SAC)
        .await?;
    if leg.line.len() < 2 {
        return Err(RoutingError::NoRoute(
            "the trace could not be matched to paths and roads".to_owned(),
        )
        .into());
    }
    planned(terrain, &[leg], None).await
}

/// The planned route over `legs` in order, with its elevation.
async fn planned(
    terrain: &Terrain,
    legs: &[Leg],
    shared_back: Option<f64>,
) -> Result<Planned, ApiError> {
    // One line; stretches shifted by the legs before them
    let mut line: Vec<(f64, f64)> = Vec::new();
    let mut grades: Vec<Graded> = Vec::new();
    let mut offset = 0.0;
    for leg in legs {
        line.extend(leg.line.iter().skip(usize::from(!line.is_empty())));
        for stretch in &leg.stretches {
            let (from_m, to_m) = (offset + stretch.from_m, offset + stretch.to_m);
            match grades.last_mut() {
                Some(last) if last.difficulty == stretch.grade => last.to_m = to_m,
                _ => grades.push(Graded {
                    from_m,
                    to_m,
                    difficulty: stretch.grade.clone(),
                }),
            }
        }
        offset += cumulative(&leg.line).last().copied().unwrap_or(0.0);
    }

    // Elevation every 10 m, smoothed, then climbing with the catalogue's 3 m threshold
    let dense = densify(&line, DENSIFY_M);
    let along = cumulative(&dense);
    let heights = terrain.heights(&dense).await.map_err(|error| {
        tracing::warn!(%error, "terrain tiles");
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "elevation is unavailable right now; try again later",
        )
    })?;
    let heights = fill_gaps(&heights).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "no elevation data for this area",
        )
    })?;
    let smoothed = smooth(&along, &heights, SMOOTH_M);
    let (ascent_m, descent_m) = crate::network::climb(&smoothed);
    let profile: Vec<(f64, f64)> = along.iter().copied().zip(smoothed).collect();
    let length_m = along.last().copied().unwrap_or(0.0);
    Ok(Planned {
        track: Track {
            line: dense,
            profile,
            grades,
        },
        length_m,
        ascent_m,
        descent_m,
        shared_back,
    })
}

/// The JSON answer for a planned route.
fn planned_route(
    planned: &Planned,
    request: &PlanRequest,
    landmarks: &crate::detail::Landmarks,
) -> PlannedRoute {
    let round_6 = |v: f64| (v * 1e6).round() / 1e6;
    PlannedRoute {
        points: request.points.clone(),
        round_trip: request.round_trip,
        max_sac: request.max_sac,
        length_m: planned.length_m.round(),
        ascent_m: planned.ascent_m.round(),
        descent_m: planned.descent_m.round(),
        duration_min: crate::tours::walking_minutes(
            planned.length_m,
            planned.ascent_m,
            planned.descent_m,
        ),
        difficulty: hardest(&planned.track.grades),
        shared_back_pct: planned.shared_back.map(|s| (s * 100.0).round()),
        geometry: LineString {
            kind: "LineString".to_owned(),
            coordinates: planned
                .track
                .line
                .iter()
                .map(|&(x, y)| [round_6(x), round_6(y)])
                .collect(),
        },
        card: crate::api::track_card(&planned.track, landmarks),
    }
}

/// `POST /v1/plan`: a route through the given points over every path, track and road, with the
/// same detail as a tour. 422 when a point is far from any path or nothing joins the points.
#[utoipa::path(post, path = "/v1/plan", tag = "planning", request_body = PlanRequest,
    description = "Plans a route from the first point through the others to the last (or back to \
        the start) over every path, track and road; with `max_sac`, never over harder paths (no \
        limit by default).",
    responses(
        (status = 200, description = "The route with its detail card", body = PlanAnswer),
        (status = 400, description = "Bad points or max_sac", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "A point is far from any path, or nothing joins the points within the grade", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 429, description = "Too many plans from this address (gateway)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "Route planning unavailable", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn plan_route(
    State(pool): State<PgPool>,
    State(cache): State<Arc<TourCache>>,
    State(routing): State<Option<Arc<Routing>>>,
    State(terrain): State<Arc<Terrain>>,
    Json(request): Json<PlanRequest>,
) -> Result<Json<PlanAnswer>, ApiError> {
    let asked = check(&request)?;
    let routing = routing.ok_or_else(not_configured)?;
    let mut data = crate::api::data_info(&pool).await?;
    data.elevation =
        Some("TINITALY/INGV, CC BY 4.0 (https://doi.org/10.13127/tinitaly/1.1)".to_owned());
    let index = cache.get(&pool).await?;
    let planned = plan(&routing, &terrain, &asked, request.round_trip).await?;
    Ok(Json(PlanAnswer {
        route: planned_route(&planned, &request, &index.landmarks),
        data,
    }))
}

/// `POST /v1/plan/gpx`: the same route as a GPX 1.1 download.
#[utoipa::path(post, path = "/v1/plan/gpx", tag = "planning", request_body = PlanRequest,
    responses(
        (status = 200, description = "GPX 1.1 file (attachment)", body = String, content_type = "application/gpx+xml"),
        (status = 422, description = "A point is far from any path, or nothing joins the points within the grade", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "Route planning unavailable", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn plan_gpx(
    State(pool): State<PgPool>,
    State(cache): State<Arc<TourCache>>,
    State(routing): State<Option<Arc<Routing>>>,
    State(terrain): State<Arc<Terrain>>,
    Json(request): Json<PlanRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let asked = check(&request)?;
    let routing = routing.ok_or_else(not_configured)?;
    crate::api::data_info(&pool).await?;
    let index = cache.get(&pool).await?;
    let planned = plan(&routing, &terrain, &asked, request.round_trip).await?;
    crate::api::gpx_response(
        "Planned route",
        &planned.track,
        &index.landmarks,
        "aret-planned-route.gpx",
    )
}

/// The answer's request for a plan along `trace`: its start and end, one way, no limit.
fn traced_request(trace: &[(f64, f64)]) -> PlanRequest {
    let ends = [trace.first(), trace.last()];
    PlanRequest {
        points: ends
            .into_iter()
            .flatten()
            .map(|&(lon, lat)| [lon, lat])
            .collect(),
        round_trip: false,
        max_sac: None,
    }
}

/// `POST /v1/plan/trace`: a route along a line the hiker walked, on the paths and roads it was
/// walked on, with the same detail as a tour. 422 when the trace matches no path or road.
#[utoipa::path(post, path = "/v1/plan/trace", tag = "planning", request_body = TraceRequest,
    description = "Plans a route along a walked line (e.g. a recorded hike, to repeat it): the \
        trace is matched to the paths, tracks and roads it was walked on, in the same direction and \
        loops included, with no difficulty limit. The answer is the same as `POST /v1/plan`'s; its \
        `points` are the start and end of the trace.",
    responses(
        (status = 200, description = "The route with its detail card", body = PlanAnswer),
        (status = 400, description = "Not 2 to 5,000 points, outside Italy, or longer than 150 km", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "The trace matches no path or road", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 429, description = "Too many plans from this address (gateway)", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "Route planning unavailable", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn plan_trace_route(
    State(pool): State<PgPool>,
    State(cache): State<Arc<TourCache>>,
    State(routing): State<Option<Arc<Routing>>>,
    State(terrain): State<Arc<Terrain>>,
    Json(request): Json<TraceRequest>,
) -> Result<Json<PlanAnswer>, ApiError> {
    let trace = check_trace(&request)?;
    let routing = routing.ok_or_else(not_configured)?;
    let mut data = crate::api::data_info(&pool).await?;
    data.elevation =
        Some("TINITALY/INGV, CC BY 4.0 (https://doi.org/10.13127/tinitaly/1.1)".to_owned());
    let index = cache.get(&pool).await?;
    let planned = plan_trace(&routing, &terrain, &trace).await?;
    Ok(Json(PlanAnswer {
        route: planned_route(&planned, &traced_request(&trace), &index.landmarks),
        data,
    }))
}

/// `POST /v1/plan/trace/gpx`: the same route along a trace as a GPX 1.1 download.
#[utoipa::path(post, path = "/v1/plan/trace/gpx", tag = "planning", request_body = TraceRequest,
    responses(
        (status = 200, description = "GPX 1.1 file (attachment)", body = String, content_type = "application/gpx+xml"),
        (status = 400, description = "Not 2 to 5,000 points, outside Italy, or longer than 150 km", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 422, description = "The trace matches no path or road", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "Route planning unavailable", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn plan_trace_gpx(
    State(pool): State<PgPool>,
    State(cache): State<Arc<TourCache>>,
    State(routing): State<Option<Arc<Routing>>>,
    State(terrain): State<Arc<Terrain>>,
    Json(request): Json<TraceRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let trace = check_trace(&request)?;
    let routing = routing.ok_or_else(not_configured)?;
    crate::api::data_info(&pool).await?;
    let index = cache.get(&pool).await?;
    let planned = plan_trace(&routing, &terrain, &trace).await?;
    crate::api::gpx_response(
        "Planned route",
        &planned.track,
        &index.landmarks,
        "aret-planned-route.gpx",
    )
}

fn not_configured() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "route planning is not set up on this server",
    )
}

/// The line with extra points so no two are more than `step` metres apart.
fn densify(line: &[(f64, f64)], step: f64) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = line.first().copied().into_iter().collect();
    for pair in line.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let pieces = (distance(a, b) / step).ceil().max(1.0) as usize;
        for i in 1..=pieces {
            let t = i as f64 / pieces as f64;
            out.push((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t));
        }
    }
    out
}

/// Missing heights (outside the tiles) from their neighbours; `None` if all are missing.
fn fill_gaps(heights: &[Option<f64>]) -> Option<Vec<f64>> {
    let mut last = heights.iter().flatten().next().copied()?;
    Some(
        heights
            .iter()
            .map(|h| {
                if let Some(h) = h {
                    last = *h;
                }
                last
            })
            .collect(),
    )
}

/// Moving average over `window` metres.
fn smooth(along: &[f64], heights: &[f64], window: f64) -> Vec<f64> {
    let half = window / 2.0;
    let (mut start, mut end, mut sum) = (0, 0, 0.0);
    along
        .iter()
        .map(|&d| {
            while end < along.len() && along[end] <= d + half {
                sum += heights[end];
                end += 1;
            }
            while along[start] < d - half {
                sum -= heights[start];
                start += 1;
            }
            sum / (end - start) as f64
        })
        .collect()
}

/// Points of a Valhalla shape (Google's polyline encoding with 6 decimals).
fn decode_polyline6(encoded: &str) -> Vec<(f64, f64)> {
    let mut points = Vec::new();
    let (mut lat, mut lon) = (0_i64, 0_i64);
    let mut bytes = encoded.bytes().peekable();
    let next = |bytes: &mut std::iter::Peekable<std::str::Bytes<'_>>| -> Option<i64> {
        let (mut result, mut shift) = (0_i64, 0);
        loop {
            let b = i64::from(bytes.next()?) - 63;
            result |= (b & 0x1f) << shift;
            shift += 5;
            if b < 0x20 {
                break;
            }
        }
        Some(if result & 1 == 1 {
            !(result >> 1)
        } else {
            result >> 1
        })
    };
    while bytes.peek().is_some() {
        let (Some(dlat), Some(dlon)) = (next(&mut bytes), next(&mut bytes)) else {
            break;
        };
        lat += dlat;
        lon += dlon;
        points.push((lon as f64 / 1e6, lat as f64 / 1e6));
    }
    points
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Google's polyline encoding with 6 decimals (the reference algorithm), for the test.
    fn encode(points: &[(f64, f64)]) -> String {
        let mut out = String::new();
        let (mut last_lat, mut last_lon) = (0_i64, 0_i64);
        for &(lon, lat) in points {
            let (lat, lon) = ((lat * 1e6).round() as i64, (lon * 1e6).round() as i64);
            for delta in [lat - last_lat, lon - last_lon] {
                let mut value = if delta < 0 { !(delta << 1) } else { delta << 1 };
                while value >= 0x20 {
                    out.push(char::from(((0x20 | (value & 0x1f)) + 63) as u8));
                    value >>= 5;
                }
                out.push(char::from((value + 63) as u8));
            }
            (last_lat, last_lon) = (lat, lon);
        }
        out
    }

    #[test]
    fn decodes_valhalla_shapes() {
        let points = vec![
            (10.342544, 44.052598),
            (10.3427, 44.0526),
            (10.324105, 44.034456),
        ];
        let decoded = decode_polyline6(&encode(&points));
        assert_eq!(decoded.len(), 3);
        for (a, b) in points.iter().zip(&decoded) {
            assert!(
                (a.0 - b.0).abs() < 1e-6 && (a.1 - b.1).abs() < 1e-6,
                "{a:?} {b:?}"
            );
        }
    }

    #[test]
    fn grades_by_sac_else_by_kind_of_way() {
        assert_eq!(grade(3, "path"), "T3");
        assert_eq!(grade(0, "track"), "track");
        assert_eq!(grade(0, "footway"), "path");
        assert_eq!(grade(0, "road"), "road");
        let stretches = vec![
            Graded {
                from_m: 0.0,
                to_m: 1.0,
                difficulty: "road".into(),
            },
            Graded {
                from_m: 1.0,
                to_m: 2.0,
                difficulty: "T2".into(),
            },
            Graded {
                from_m: 2.0,
                to_m: 3.0,
                difficulty: "T4".into(),
            },
        ];
        assert_eq!(hardest(&stretches).as_deref(), Some("T4"));
        assert_eq!(hardest(&stretches[..1]), None);
    }

    #[test]
    fn densifies_and_smooths() {
        let line = vec![(10.0, 44.0), (10.0, 44.001)]; // ~111 m
        let dense = densify(&line, 10.0);
        assert_eq!(dense.len(), 13, "12 pieces of ~9.3 m");
        let along = cumulative(&dense);
        // A 10 m spike on one sample is spread over the 30 m window
        let mut heights = vec![100.0; dense.len()];
        heights[6] = 110.0;
        let smoothed = smooth(&along, &heights, 30.0);
        assert!(
            smoothed[6] < 104.0 && smoothed[6] > 101.0,
            "{}",
            smoothed[6]
        );
        assert_eq!(
            fill_gaps(&[None, Some(5.0), None]),
            Some(vec![5.0, 5.0, 5.0])
        );
        assert_eq!(fill_gaps(&[None, None]), None);
    }

    fn trace(points: &[[f64; 2]]) -> TraceRequest {
        TraceRequest {
            trace: points.to_vec(),
        }
    }

    #[test]
    fn checks_traces_before_anything_else() {
        let near = [[10.342544, 44.052598], [10.3427, 44.0526]];
        assert_eq!(
            check_trace(&trace(&near)).ok(),
            Some(vec![(10.342544, 44.052598), (10.3427, 44.0526)])
        );
        let refused = |points: &[[f64; 2]]| check_trace(&trace(points)).is_err();
        assert!(refused(&near[..1]), "one point");
        assert!(refused(&vec![near[0]; MAX_TRACE_POINTS + 1]), "too many");
        assert!(
            !refused(&vec![near[0]; MAX_TRACE_POINTS]),
            "as many as allowed"
        );
        assert!(refused(&[near[0], [f64::NAN, 44.0]]), "not a number");
        assert!(refused(&[near[0], [f64::INFINITY, 44.0]]), "infinite");
        assert!(refused(&[[2.35, 48.85], [2.36, 48.85]]), "Paris");
        assert!(refused(&[[44.05, 10.34], [44.05, 10.35]]), "latitude first");
        // Milan to Rome and back: in Italy, but over 150 km
        assert!(
            refused(&[[9.19, 45.46], [12.49, 41.89], [9.19, 45.46]]),
            "too long"
        );
    }

    #[test]
    fn matches_walked_points_and_follows_routed_shapes() {
        let walked = [(10.342544, 44.052598), (10.3427, 44.0526)];
        let request = attributes_request(&Line::Walked(&walked), NO_LIMIT_SAC);
        assert_eq!(request["shape_match"], "map_snap");
        assert_eq!(
            request["shape"],
            json!([{"lon": 10.342544, "lat": 44.052598}, {"lon": 10.3427, "lat": 44.0526}])
        );
        assert_eq!(
            request["costing_options"]["pedestrian"]["max_hiking_difficulty"],
            6
        );
        assert!(request.get("encoded_polyline").is_none());

        let request = attributes_request(&Line::Routed("abc"), 3);
        assert_eq!(request["shape_match"], "edge_walk");
        assert_eq!(request["encoded_polyline"], "abc");
        assert!(request.get("shape").is_none());
        assert_eq!(
            request["costing_options"]["pedestrian"]["max_hiking_difficulty"],
            3
        );
    }

    #[test]
    fn reads_the_stretches_of_a_matched_line() {
        // ~111 m north, then ~111 m more: a road, then a T3 path
        let line = [(10.0, 44.0), (10.0, 44.001), (10.0, 44.002)];
        let answer = json!({
            "shape": encode(&line),
            "edges": [
                {"begin_shape_index": 0, "end_shape_index": 1, "use": "road", "way_id": 7},
                {"begin_shape_index": 1, "end_shape_index": 2, "use": "path", "sac_scale": 3,
                 "way_id": 8},
                {"begin_shape_index": 2, "end_shape_index": 9, "way_id": 9},
            ],
        });
        let leg = leg(answer["shape"].as_str().expect("shape"), &answer);
        assert_eq!(leg.line.len(), 3);
        let grades: Vec<(&str, i64)> = leg
            .stretches
            .iter()
            .map(|s| (s.grade.as_str(), s.way_id))
            .collect();
        assert_eq!(
            grades,
            [("road", 7), ("T3", 8)],
            "an index past the line is skipped"
        );
        assert!(
            (leg.stretches[1].to_m - 222.4).abs() < 1.0,
            "{:?}",
            leg.stretches[1]
        );
    }

    #[test]
    fn a_traced_plan_answers_with_its_start_and_end() {
        let request = traced_request(&[(10.0, 44.0), (10.1, 44.1), (10.0, 44.0)]);
        assert_eq!(request.points, [[10.0, 44.0], [10.0, 44.0]]);
        assert!(!request.round_trip);
        assert_eq!(request.max_sac, None);
    }
}

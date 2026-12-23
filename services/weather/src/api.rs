//! The weather API handlers. Public, no login; every answer carries its source's credit.

use aret_common::error::{ApiError, ProblemDetails};
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use time::OffsetDateTime;
use utoipa::IntoParams;

use crate::AppState;
use crate::forecast::Grid;
use crate::radar::{self, PRODUCT};
use crate::region::TileId;
use crate::route;
use crate::schema::{
    Credit, ForecastAnswer, ForecastHour, LegendStep, RadarAnswer, RadarFrame, RouteRainAnswer,
    RouteRainRequest,
};

/// Hours of forecast returned by `GET /v1/forecast`.
const FORECAST_HOURS: usize = 24;

/// `GET /v1/radar`: the radar frames of the last two hours, with their tile URLs.
#[utoipa::path(get, path = "/v1/radar", tag = "weather",
    description = "Rain radar frames of the last two hours (one every 5 minutes), oldest first, as \
        map tiles over the region. Show the credit with the overlay and the frame's time. Answers \
        at once with the frames at hand: after a pause the last hour is fetched in the background \
        within seconds, so while `stale` ask again shortly.",
    responses((status = 200, description = "Frames, possibly none yet; cached 60 seconds on the device", body = RadarAnswer)))]
pub async fn radar(State(state): State<AppState>) -> impl IntoResponse {
    // Keeps the frames coming; after a pause, wakes the fetcher without waiting for it
    if !state.demo {
        state.radar.look(OffsetDateTime::now_utc());
    }
    let frames = state
        .radar
        .times()
        .into_iter()
        .map(|time| {
            let id = radar::frame_id(time);
            RadarFrame {
                tiles: format!("v1/radar/{id}/{{z}}/{{x}}/{{y}}"),
                id,
                time,
            }
        })
        .collect();
    let answer = Json(RadarAnswer {
        frames,
        product: if state.demo {
            "DEMO: made-up rain cells, not real weather".to_owned()
        } else {
            format!("{PRODUCT}: surface rainfall intensity, from radar and rain gauges")
        },
        min_zoom: *radar::ZOOMS.start(),
        max_zoom: *radar::ZOOMS.end(),
        bounds: state.region.bounds(),
        stale: state.radar.is_stale(OffsetDateTime::now_utc()),
        legend: LegendStep::scale(),
        data: radar_credit(&state),
    });
    // Short-lived, so new frames show up; private, as for the tiles
    ([(header::CACHE_CONTROL, "private, max-age=60")], answer)
}

/// `GET /v1/radar/{frame}/{z}/{x}/{y}`: one PNG tile of one frame.
#[utoipa::path(get, path = "/v1/radar/{frame}/{z}/{x}/{y}", tag = "weather",
    params(
        ("frame" = String, Path, description = "Frame id from the frame list (YYYYMMDDhhmm, UTC)"),
        ("z" = u8, Path, description = "Zoom"),
        ("x" = u32, Path, description = "Column"),
        ("y" = u32, Path, description = "Row (from the north)"),
    ),
    responses(
        (status = 200, description = "256-pixel PNG; never changes (an observation, named by its frame id), cached for 2 hours on the device", body = Vec<u8>, content_type = "image/png"),
        (status = 204, description = "No tile there: outside the region or the zooms"),
        (status = 404, description = "No such frame (older than 2 hours)", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn radar_tile(
    State(state): State<AppState>,
    Path((frame, zoom, x, y)): Path<(String, u8, u32, u32)>,
) -> Result<Response, ApiError> {
    match state.radar.tile(&frame, TileId { zoom, x, y }) {
        None => Err(ApiError::not_found("no such radar frame")),
        Some(None) => Ok(StatusCode::NO_CONTENT.into_response()),
        Some(Some(png)) => Ok((
            [
                (header::CONTENT_TYPE, "image/png"),
                // Private: for logged-in users only, so no shared cache (e.g. Cloudflare) may keep it
                (header::CACHE_CONTROL, "private, max-age=7200, immutable"),
            ],
            Body::from(png),
        )
            .into_response()),
    }
}

/// Query of `GET /v1/forecast`.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ForecastQuery {
    /// Latitude.
    pub lat: f64,
    /// Longitude.
    pub lon: f64,
}

/// `GET /v1/forecast?lat=&lon=`: hourly rain at the grid point nearest to a place.
#[utoipa::path(get, path = "/v1/forecast", tag = "weather", params(ForecastQuery),
    description = "Hourly rain for the next 24 hours at the forecast grid point on land (0.15°, about 15 km) nearest to \
        the place. Values cover the hour before each time.",
    responses(
        (status = 200, description = "The forecast", body = ForecastAnswer),
        (status = 404, description = "Outside the covered region", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "No forecast fetched yet", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn forecast(
    State(state): State<AppState>,
    Query(query): Query<ForecastQuery>,
) -> Result<Json<ForecastAnswer>, ApiError> {
    if !state.region.contains(query.lon, query.lat) {
        return Err(ApiError::not_found("outside the region with weather data"));
    }
    let grid = grid(&state)?;
    let point = grid
        .nearest(query.lon, query.lat)
        .ok_or_else(|| ApiError::not_found("outside the region with weather data"))?;
    let now = OffsetDateTime::now_utc();
    let first = grid.hour_index(now).unwrap_or(grid.times.len());
    let hours = grid.hours[point.index]
        .iter()
        .zip(&grid.times)
        .skip(first)
        .take(FORECAST_HOURS)
        .map(|(hour, &end)| ForecastHour {
            time: OffsetDateTime::from_unix_timestamp(end).unwrap_or(now),
            precipitation_mm: hour.precipitation_mm.map(f64::from),
            probability_pct: hour.probability_pct.map(f64::from),
            storm: hour.storm(),
        })
        .collect();
    Ok(Json(ForecastAnswer {
        lon: point.lon,
        lat: point.lat,
        hours,
        fetched_at: grid.fetched_at,
        stale: state.forecast.is_stale(&grid, now),
        data: forecast_credit(&state),
    }))
}

/// `POST /v1/route`: when the hiker reaches each point of a route, and the forecast there then.
#[utoipa::path(post, path = "/v1/route", tag = "weather", request_body = RouteRainRequest,
    description = "Arrival times every 500 m along the route (DIN 33466 times scaled by the \
        hiker's pace) with the forecast for each hour of arrival, and the Protezione Civile alerts \
        on the zones it crosses or passes within 5 km of on the day of the hike. Absence of rain or of alerts in the answer \
        never means it will stay dry or safe.",
    responses(
        (status = 200, description = "Samples along the route", body = RouteRainAnswer),
        (status = 400, description = "Bad points, pace, walking time or length", body = ProblemDetails, content_type = "application/problem+json"),
        (status = 503, description = "No forecast fetched yet", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn route_rain(
    State(state): State<AppState>,
    Json(request): Json<RouteRainRequest>,
) -> Result<Json<RouteRainAnswer>, ApiError> {
    let points = route::parse_points(&request.points).map_err(|e| ApiError::bad_request(&e))?;
    let pace = request.pace.unwrap_or(1.0);
    if !route::PACE_RANGE.contains(&pace) {
        return Err(ApiError::bad_request("pace must be between 0.5 and 3"));
    }
    if request
        .walking_min
        .is_some_and(|minutes| !(1..=6000).contains(&minutes))
    {
        return Err(ApiError::bad_request(
            "walking_min must be between 1 and 6000",
        ));
    }
    if request
        .length_m
        .is_some_and(|metres| !(1.0..=route::MAX_LENGTH_M).contains(&metres))
    {
        return Err(ApiError::bad_request(
            "length_m must be between 1 and 500000",
        ));
    }
    // Far-off starts can't have a forecast, and near the year 9999 the arrival times overflow
    if (request.start - OffsetDateTime::now_utc()).abs() > time::Duration::days(366) {
        return Err(ApiError::bad_request(
            "start must be within a year from now",
        ));
    }
    let grid = grid(&state)?;
    let walk = route::Walk {
        start: request.start,
        pace,
        walking_min: request.walking_min,
        length_m: request.length_m,
    };
    let (mut samples, duration_min) = route::samples(&points, walk, &grid);
    // Forecasts go 24 hours ahead: arrivals later have no values, whatever the grid holds
    let horizon = OffsetDateTime::now_utc() + time::Duration::hours(FORECAST_HOURS as i64);
    for sample in samples.iter_mut().filter(|sample| sample.arrival > horizon) {
        sample.precipitation_mm = None;
        sample.probability_pct = None;
        sample.storm = false;
    }
    let beyond_forecast = samples
        .last()
        .is_some_and(|sample| sample.arrival > horizon);
    let end = request.start + time::Duration::minutes(i64::from(duration_min));
    let (alerts, alerts_checked) = state.alerts.on_route(&points, request.start, end);
    Ok(Json(RouteRainAnswer {
        rain_likely_from: route::rain_likely_from(&samples),
        storm_risk_from: route::storm_risk_from(&samples),
        samples,
        duration_min,
        beyond_forecast,
        fetched_at: grid.fetched_at,
        stale: state.forecast.is_stale(&grid, OffsetDateTime::now_utc()),
        data: forecast_credit(&state),
        alerts,
        alerts_checked,
        alerts_data: Credit::alerts(),
    }))
}

fn radar_credit(state: &AppState) -> Credit {
    if state.demo {
        Credit::demo()
    } else {
        Credit::radar()
    }
}

fn forecast_credit(state: &AppState) -> Credit {
    if state.demo {
        Credit::demo()
    } else {
        Credit::forecast()
    }
}

fn grid(state: &AppState) -> Result<std::sync::Arc<Grid>, ApiError> {
    state.forecast.get().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "the forecast is still loading",
        )
    })
}

//! The weather API handlers. Public, no login; every answer carries its source's credit.

use aret_auth::AuthenticatedUser;
use aret_common::error::{ApiError, ProblemDetails};
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use time::OffsetDateTime;
use utoipa::IntoParams;

use crate::AppState;
use crate::cache::{self, CacheUsage, Forecasts};
use crate::forecast::Cell;
use crate::radar::{self, PRODUCT};
use crate::region::TileId;
use crate::route::{self, Route, Walk};
use crate::schema::{
    CellCentre, Credit, ForecastAnswer, ForecastHour, ForecastStatus, LegendStep, RadarAnswer,
    RadarFrame, RouteDay, RouteDaysAnswer, RouteDaysRequest, RouteDeparture, RouteRainAnswer,
    RouteRainRequest, RouteSample, UnavailableReason,
};

/// Planning departures: the first, in Italian time.
const FIRST_DEPARTURE: time::Time = time::macros::time!(06:00);
/// Planning departures: one every this many minutes, up to [`LAST_DEPARTURE`].
const DEPARTURE_STEP_MIN: i64 = 30;
/// Planning departures: the last, in Italian time.
const LAST_DEPARTURE: time::Time = time::macros::time!(14:00);
/// Planning days: today and the next four.
const PLANNING_DAYS: i64 = 5;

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

/// `GET /v1/forecast?lat=&lon=`: the hourly forecast of the cell holding a place.
#[utoipa::path(get, path = "/v1/forecast", tag = "weather", params(ForecastQuery),
    description = "Hourly forecast (rain, storms, temperature, wind, freezing level, cloud, \
        visibility, snow) from the current hour to the end of the forecast (about 5 to 6 days, \
        `until`), for the forecast cell holding the place: cells are about 7 km across, so the \
        place is at most 5 km from the cell's centre, where Open-Meteo is asked. Values cover the \
        hour before each time. `status` says whether there is data: `unavailable` (with an empty \
        list) is never \"no rain\".",
    responses(
        (status = 200, description = "The forecast, or why there is none", body = ForecastAnswer),
        (status = 404, description = "Outside the area with weather data (the region, on Italian land or coasts)", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn forecast(
    State(state): State<AppState>,
    Extension(user): Extension<AuthenticatedUser>,
    Query(query): Query<ForecastQuery>,
) -> Result<Json<ForecastAnswer>, ApiError> {
    let cell = Cell::containing(query.lon, query.lat);
    if !state.region.contains(query.lon, query.lat) || !cell.on_land() {
        return Err(ApiError::not_found("outside the area with weather data"));
    }
    let now = OffsetDateTime::now_utc();
    let forecasts = state.forecast.get(&[cell], now, Some(&user.id)).await;
    let (lon, lat) = cell.centre();
    let found = forecasts.cells.get(&cell);
    let hours: Vec<ForecastHour> = found.map_or_else(Vec::new, |forecast| {
        let first = forecast.hour_index(now).unwrap_or(forecast.times.len());
        forecast
            .hours
            .iter()
            .zip(&forecast.times)
            .skip(first)
            .map(|(hour, &end)| {
                let value = |v: Option<f32>| v.map(f64::from);
                ForecastHour {
                    time: OffsetDateTime::from_unix_timestamp(end).unwrap_or(now),
                    precipitation_mm: value(hour.precipitation_mm),
                    probability_pct: value(hour.probability_pct),
                    storm: hour.storm(),
                    weather_code: hour.weather_code,
                    temperature_c: value(hour.temperature_c),
                    wind_kmh: value(hour.wind_kmh),
                    gusts_kmh: value(hour.gusts_kmh),
                    freezing_level_m: value(hour.freezing_level_m),
                    cloud_cover_pct: value(hour.cloud_cover_pct),
                    visibility_m: value(hour.visibility_m),
                    snowfall_cm: value(hour.snowfall_cm),
                }
            })
            .collect()
    });
    let (status, reason) = status(!hours.is_empty(), true, &forecasts, now);
    let found = found.filter(|_| !hours.is_empty());
    Ok(Json(ForecastAnswer {
        lon,
        lat,
        status,
        reason,
        fetched_at: found.map(|f| f.fetched_at),
        until: found.and_then(|f| f.until()),
        elevation_m: found
            .and_then(|f| f.elevation_m)
            .map(|e| f64::from(e).round()),
        stale: status == ForecastStatus::Stale,
        hours,
        data: forecast_credit(&state),
    }))
}

/// `GET /v1/forecast/usage`: Open-Meteo calls spent against our limits, and the cells kept.
#[utoipa::path(get, path = "/v1/forecast/usage", tag = "weather",
    description = "Open-Meteo calls spent in the last day, hour and minute against our caps (9,000, \
        4,500 and 500 by default, under the free plan's 10,000, 5,000 and 600), the pause after a \
        429, and the forecast cells kept and hot. For monitoring.",
    responses((status = 200, description = "Counters", body = CacheUsage)))]
pub async fn forecast_usage(State(state): State<AppState>) -> Json<CacheUsage> {
    Json(state.forecast.usage().await)
}

/// The answer's status: `unavailable` without values, else `stale` when a cell used is old. The
/// reason says why values are missing: no data for some cells, else past the horizon.
fn status(
    has_values: bool,
    all_values: bool,
    forecasts: &Forecasts,
    now: OffsetDateTime,
) -> (ForecastStatus, Option<UnavailableReason>) {
    let why = forecasts
        .missing
        .map_or(UnavailableReason::BeyondHorizon, UnavailableReason::from);
    if !has_values {
        return (ForecastStatus::Unavailable, Some(why));
    }
    let stale = forecasts
        .cells
        .values()
        .any(|forecast| cache::is_stale(forecast, now));
    (
        if stale {
            ForecastStatus::Stale
        } else {
            ForecastStatus::Ok
        },
        (!all_values).then_some(why),
    )
}

/// Whether any and every sample has a forecast.
fn coverage(samples: &[RouteSample]) -> (bool, bool) {
    (
        samples.iter().any(|s| s.probability_pct.is_some()),
        samples.iter().all(|s| s.probability_pct.is_some()),
    )
}

/// The oldest fetch and the earliest end of the forecasts used.
fn fetched_and_until(forecasts: &Forecasts) -> (Option<OffsetDateTime>, Option<OffsetDateTime>) {
    (
        forecasts.cells.values().map(|f| f.fetched_at).min(),
        forecasts.cells.values().filter_map(|f| f.until()).min(),
    )
}

fn centres(cells: &[Cell]) -> Vec<CellCentre> {
    cells
        .iter()
        .map(|cell| {
            let (lon, lat) = cell.centre();
            CellCentre { lon, lat }
        })
        .collect()
}

/// The route of a request, checked.
fn checked_route(
    points: &[Vec<f64>],
    pace: f64,
    walking_min: Option<u32>,
    length_m: Option<f64>,
) -> Result<Route, ApiError> {
    let points = route::parse_points(points).map_err(|e| ApiError::bad_request(&e))?;
    if !route::PACE_RANGE.contains(&pace) {
        return Err(ApiError::bad_request("pace must be between 0.5 and 3"));
    }
    if walking_min.is_some_and(|minutes| !(1..=6000).contains(&minutes)) {
        return Err(ApiError::bad_request(
            "walking_min must be between 1 and 6000",
        ));
    }
    if length_m.is_some_and(|metres| !(1.0..=route::MAX_LENGTH_M).contains(&metres)) {
        return Err(ApiError::bad_request(
            "length_m must be between 1 and 500000",
        ));
    }
    Ok(Route::new(
        points,
        Walk {
            pace,
            walking_min,
            length_m,
        },
    ))
}

/// `POST /v1/route`: when the hiker reaches each point of a route, and the forecast there then.
#[utoipa::path(post, path = "/v1/route", tag = "weather", request_body = RouteRainRequest,
    description = "Arrival times every 500 m along the route (DIN 33466 times scaled by the \
        hiker's pace) with the forecast for each hour of arrival, from the forecast cell holding \
        each sample (about 7 km across, at most 5 km from its centre), and the Protezione Civile \
        alerts on the zones it crosses or passes within 5 km of on the day of the hike. Arrivals \
        past the end of the forecast have no values. `status` says whether there is data. Absence \
        of rain or of alerts in the answer never means it will stay dry or safe.",
    responses(
        (status = 200, description = "Samples along the route", body = RouteRainAnswer),
        (status = 400, description = "Bad points, pace, walking time or length", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn route_rain(
    State(state): State<AppState>,
    Extension(user): Extension<AuthenticatedUser>,
    Json(request): Json<RouteRainRequest>,
) -> Result<Json<RouteRainAnswer>, ApiError> {
    let route = checked_route(
        &request.points,
        request.pace.unwrap_or(1.0),
        request.walking_min,
        request.length_m,
    )?;
    let now = OffsetDateTime::now_utc();
    // Far-off starts can't have a forecast, and near the year 9999 the arrival times overflow
    if (request.start - now).abs() > time::Duration::days(366) {
        return Err(ApiError::bad_request(
            "start must be within a year from now",
        ));
    }
    let cells = route.cells(&state.region);
    let forecasts = state.forecast.get(&cells, now, Some(&user.id)).await;
    let samples = route.samples(request.start, &forecasts);
    let (fetched_at, forecast_until) = fetched_and_until(&forecasts);
    let (any, all) = coverage(&samples);
    let (status, reason) = status(any, all, &forecasts, now);
    let beyond_forecast = samples
        .last()
        .is_some_and(|sample| forecast_until.is_none_or(|until| sample.arrival > until));
    let (alerts, alerts_checked) =
        state
            .alerts
            .on_route(route.points(), request.start, route.end(request.start));
    Ok(Json(RouteRainAnswer {
        rain_likely_from: route::rain_likely_from(&samples),
        storm_risk_from: route::storm_risk_from(&samples),
        samples,
        duration_min: route.duration_min(),
        beyond_forecast,
        status,
        reason,
        fetched_at,
        forecast_until,
        stale: status == ForecastStatus::Stale,
        cells: centres(&cells),
        data: forecast_credit(&state),
        alerts,
        alerts_checked,
        alerts_data: Credit::alerts(),
    }))
}

/// `POST /v1/route/days`: the route for every departure of today and the next four days.
#[utoipa::path(post, path = "/v1/route/days", tag = "weather", request_body = RouteDaysRequest,
    description = "For today and the next four days (in Italy), every 30 minutes from 06:00 to \
        14:00 (today: those still ahead), the walk at the standard CAI pace (DIN 33466 times, as \
        on the route card): where rain becomes likely or a storm is a risk, the peaks, and the \
        conditions at the start, the high point and the end (temperature corrected to each \
        place's elevation with 0.65 °C per 100 m, wind and gusts, cloud, visibility, freezing \
        level against the place's elevation). One request: computed from cached forecast cells \
        (about 7 km across, every place at most 5 km from its cell's centre). A cell covers valley \
        and peak alike: only the temperature is corrected for height, so wind on ridges and \
        conditions on summits can be much worse. Departures past the end of the forecast have no \
        values (`status` `unavailable`, reason `beyond_horizon`). Numbers only: never present an \
        answer as a promise of dry or safe weather.",
    responses(
        (status = 200, description = "Days and departures", body = RouteDaysAnswer),
        (status = 400, description = "Bad points, walking time or length", body = ProblemDetails, content_type = "application/problem+json"),
    ))]
pub async fn route_days(
    State(state): State<AppState>,
    Extension(user): Extension<AuthenticatedUser>,
    Json(request): Json<RouteDaysRequest>,
) -> Result<Json<RouteDaysAnswer>, ApiError> {
    let route = checked_route(&request.points, 1.0, request.walking_min, request.length_m)?;
    let now = OffsetDateTime::now_utc();
    let cells = route.cells(&state.region);
    let forecasts = state.forecast.get(&cells, now, Some(&user.id)).await;
    let today = crate::alerts::italian_date(now);
    let mut days = Vec::new();
    let mut any_values = false;
    for offset in 0..PLANNING_DAYS {
        let Some(date) = today.checked_add(time::Duration::days(offset)) else {
            break;
        };
        let local =
            crate::alerts::italian_offset(date.midnight().assume_utc() + time::Duration::hours(12));
        let at = |time: time::Time| {
            date.with_time(time)
                .assume_offset(local)
                .to_offset(time::UtcOffset::UTC)
        };
        let (first, last) = (at(FIRST_DEPARTURE), at(LAST_DEPARTURE));
        let mut departures = Vec::new();
        let mut start = first;
        while start <= last {
            if start > now {
                let samples = route.samples(start, &forecasts);
                let (any, all) = coverage(&samples);
                any_values |= any;
                let (status, reason) = status(any, all, &forecasts, now);
                let max = |values: Vec<f64>| values.into_iter().reduce(f64::max);
                departures.push(RouteDeparture {
                    start,
                    end: route.end(start),
                    status,
                    reason,
                    covered: all,
                    rain_likely_from: route::rain_likely_from(&samples),
                    storm_risk_from: route::storm_risk_from(&samples),
                    max_probability_pct: max(samples
                        .iter()
                        .filter_map(|s| s.probability_pct)
                        .collect()),
                    max_precipitation_mm: max(samples
                        .iter()
                        .filter_map(|s| s.precipitation_mm)
                        .collect()),
                    places: route.places(start, &forecasts),
                });
            }
            start += time::Duration::minutes(DEPARTURE_STEP_MIN);
        }
        let (alerts, alerts_checked) =
            state
                .alerts
                .on_route(route.points(), first, route.end(last));
        days.push(RouteDay {
            date: date.to_string(),
            departures,
            alerts,
            alerts_checked,
        });
    }
    let (fetched_at, forecast_until) = fetched_and_until(&forecasts);
    let (status, reason) = status(any_values, forecasts.missing.is_none(), &forecasts, now);
    Ok(Json(RouteDaysAnswer {
        days,
        duration_min: route.duration_min(),
        status,
        reason,
        fetched_at,
        forecast_until,
        stale: status == ForecastStatus::Stale,
        cells: centres(&cells),
        data: forecast_credit(&state),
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

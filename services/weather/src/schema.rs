//! Answers of the weather API (OpenAPI schemas). Numbers only: wording is the app's job, and it
//! must never claim it will stay dry (design doc).

use serde::Deserialize;
use serde::Serialize;
use time::OffsetDateTime;
use utoipa::ToSchema;

/// Credit and licence of a data source; shown wherever its data appears.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Credit {
    /// Credit to show.
    pub attribution: String,
    /// Licence of the data.
    pub license: String,
    /// Link to show with the credit.
    pub url: String,
}

impl Credit {
    /// Radar-DPC, the national radar mosaic of the Protezione Civile.
    pub fn radar() -> Self {
        Self {
            attribution: "Radar-DPC, Dipartimento della Protezione Civile; colours adapted by Aret"
                .to_owned(),
            license: "CC BY-SA".to_owned(),
            url: "https://radar.protezionecivile.it/".to_owned(),
        }
    }

    /// Made-up weather (`WEATHER_DEMO`), for testing on a dry day.
    pub fn demo() -> Self {
        Self {
            attribution: "DEMO: made-up weather, not real data".to_owned(),
            license: "none".to_owned(),
            url: "https://github.com/aret-app/aret-backend#weather-aret-weather".to_owned(),
        }
    }

    /// Open-Meteo forecasts.
    pub fn forecast() -> Self {
        Self {
            attribution: "Weather data by Open-Meteo.com".to_owned(),
            license: "CC BY 4.0".to_owned(),
            url: "https://open-meteo.com/".to_owned(),
        }
    }
}

/// Protezione Civile's credit for the alert bulletin.
impl Credit {
    /// The national bulletin of hydrogeological and hydraulic criticality.
    pub fn alerts() -> Self {
        Self {
            attribution: "Bollettino di criticità nazionale, Dipartimento della Protezione Civile"
                .to_owned(),
            license: "CC BY 4.0".to_owned(),
            url: "https://github.com/pcm-dpc/DPC-Bollettini-Criticita-Idrogeologica-Idraulica"
                .to_owned(),
        }
    }
}

/// A Protezione Civile alert level ("allerta"), lowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum AlertLevel {
    /// Allerta gialla.
    Yellow,
    /// Allerta arancione.
    Orange,
    /// Allerta rossa.
    Red,
}

/// An alert zone the route crosses, with its alert on a day of the hike.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RouteAlert {
    /// The day, in Italy (`YYYY-MM-DD`).
    pub date: String,
    /// The alert zone, e.g. "Serchio-Garfagnana-Lima".
    pub zone: String,
    /// The highest of its levels.
    pub level: AlertLevel,
    /// For storms (temporali), if any.
    pub storms: Option<AlertLevel>,
    /// For floods (idraulico), if any.
    pub floods: Option<AlertLevel>,
    /// For landslides and flash floods (idrogeologico), if any.
    pub landslides: Option<AlertLevel>,
    /// How far the route passes from the zone, metres (rounded to 100): 0 when it enters it.
    /// Zones up to 5 km away are listed, as storms don't stop at a zone's border.
    pub distance_m: f64,
}

/// One radar picture.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RadarFrame {
    /// Frame id (`YYYYMMDDhhmm`, UTC), part of the tile URLs. A frame's tiles never change: a
    /// device may keep them as long as the frame is listed.
    #[schema(example = "202612231430")]
    pub id: String,
    /// The radar's observation time (RFC 3339, on a 5-minute step), as Radar-DPC stamps it.
    #[serde(with = "time::serde::rfc3339")]
    pub time: OffsetDateTime,
    /// Tile URL template relative to the API root, with `{z}`, `{x}` and `{y}`: 256-pixel PNG tiles.
    pub tiles: String,
}

/// One step of the radar's colour scale.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct LegendStep {
    /// Rain rate where the step starts, mm/h.
    pub from_mm_h: f64,
    /// `#RRGGBB`.
    pub color: String,
    /// 0 to 1.
    pub opacity: f64,
}

impl LegendStep {
    /// Aret's rain scale ([`crate::palette::RAIN_SCALE`]).
    pub fn scale() -> Vec<Self> {
        crate::palette::RAIN_SCALE
            .iter()
            .map(|step| Self {
                from_mm_h: step.from_mm_h,
                color: crate::palette::hex(step.rgba),
                opacity: (f64::from(step.rgba[3]) / 255.0 * 100.0).round() / 100.0,
            })
            .collect()
    }
}

/// `GET /v1/radar`: the frames of the last two hours.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RadarAnswer {
    /// Oldest first, 5 minutes apart except where Radar-DPC has no picture; once fetching has
    /// run, they span at least the last hour. Empty until the first fetch.
    pub frames: Vec<RadarFrame>,
    /// What the pictures show.
    #[schema(example = "SRI: surface rainfall intensity, from radar and rain gauges")]
    pub product: String,
    /// Lowest zoom with tiles.
    pub min_zoom: u8,
    /// Highest zoom with tiles; the map scales them up beyond it (the radar sees about 1 km).
    pub max_zoom: u8,
    /// Area with tiles, `[west, south, east, north]`.
    #[schema(value_type = Vec<f64>)]
    pub bounds: [f64; 4],
    /// True when the newest frame is more than 15 minutes old: show it as outdated.
    pub stale: bool,
    /// The colours: rain rate (mm/h) from which each applies. Below the first, nothing is drawn.
    pub legend: Vec<LegendStep>,
    /// Source credit.
    pub data: Credit,
}

/// Whether an answer has forecast data. Never read `unavailable` or `stale` as "no rain".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ForecastStatus {
    /// Current data (fetched within the last 3 hours).
    Ok,
    /// Older data: Open-Meteo or our call limits didn't allow a refresh. Show its `fetched_at`.
    Stale,
    /// No data: see `reason`. Say the forecast is unavailable, never that it will stay dry.
    Unavailable,
}

/// Why there is no forecast.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReason {
    /// Our caps on Open-Meteo calls are reached: try again later.
    Budget,
    /// Open-Meteo failed or asked us to wait: try again later.
    Provider,
    /// The times asked are past the end of the forecast.
    BeyondHorizon,
}

impl From<crate::cache::Unavailable> for UnavailableReason {
    fn from(why: crate::cache::Unavailable) -> Self {
        match why {
            crate::cache::Unavailable::Budget => Self::Budget,
            crate::cache::Unavailable::Provider => Self::Provider,
        }
    }
}

/// The weather expected in one hour at one forecast cell. Every value may be null (missing):
/// missing never means zero.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ForecastHour {
    /// End of the hour (RFC 3339): the values cover the hour before it.
    #[serde(with = "time::serde::rfc3339")]
    pub time: OffsetDateTime,
    /// Expected rain, showers and snow (water) in that hour, mm.
    pub precipitation_mm: Option<f64>,
    /// Chance of more than 0.1 mm in that hour, percent.
    pub probability_pct: Option<f64>,
    /// A thunderstorm is forecast (WMO weather codes 95–99).
    pub storm: bool,
    /// WMO weather code.
    pub weather_code: Option<u8>,
    /// Air temperature at 2 m at the cell's `elevation_m`, °C (not corrected to any place).
    pub temperature_c: Option<f64>,
    /// Wind at 10 m, km/h.
    pub wind_kmh: Option<f64>,
    /// Gusts at 10 m, km/h.
    pub gusts_kmh: Option<f64>,
    /// Altitude of the 0 °C level, metres above sea level.
    pub freezing_level_m: Option<f64>,
    /// Cloud cover, percent.
    pub cloud_cover_pct: Option<f64>,
    /// Visibility, metres.
    pub visibility_m: Option<f64>,
    /// Snowfall in that hour, cm.
    pub snowfall_cm: Option<f64>,
}

/// `GET /v1/forecast`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ForecastAnswer {
    /// Longitude of the centre of the forecast cell used (about 7 km across; the place is at most
    /// 5 km from it).
    pub lon: f64,
    /// Latitude of the cell's centre.
    pub lat: f64,
    /// From the current hour to the end of the forecast (about 5 to 6 days); empty when
    /// `status` is `unavailable`.
    pub hours: Vec<ForecastHour>,
    /// `ok`, `stale` or `unavailable` (then `hours` is empty: say so, never "no rain").
    pub status: ForecastStatus,
    /// Why it is `unavailable`.
    pub reason: Option<UnavailableReason>,
    /// When weather-svc fetched the forecast (RFC 3339); null when unavailable.
    #[serde(with = "time::serde::rfc3339::option")]
    pub fetched_at: Option<OffsetDateTime>,
    /// End of the last hour forecast (RFC 3339): nothing is served past it.
    #[serde(with = "time::serde::rfc3339::option")]
    pub until: Option<OffsetDateTime>,
    /// Elevation the temperatures are for (the cell's centre), metres.
    pub elevation_m: Option<f64>,
    /// True when `status` is `stale`: older than 3 hours.
    pub stale: bool,
    /// Source credit.
    pub data: Credit,
}

/// A forecast cell's centre: `GET /v1/forecast` there returns that cell.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
pub struct CellCentre {
    /// Longitude.
    pub lon: f64,
    /// Latitude.
    pub lat: f64,
}

/// Body of `POST /v1/route`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct RouteRainRequest {
    /// The route as `[lon, lat]` or `[lon, lat, ele]` points in walking order (e.g. a tour's
    /// profile samples). With elevations, walking times follow DIN 33466; without, 4 km/h.
    #[schema(value_type = Vec<Vec<f64>>)]
    pub points: Vec<Vec<f64>>,
    /// When the hiker sets off (RFC 3339).
    #[serde(with = "time::serde::rfc3339")]
    pub start: OffsetDateTime,
    /// The hiker's pace against the DIN 33466 times: 1.2 means 20 % slower. Computed on the phone
    /// from the hiker's own tracks; 1 by default, from 0.5 to 3.
    #[serde(default)]
    pub pace: Option<f64>,
    /// The route's DIN 33466 walking time in minutes, e.g. its card's `duration_min`: arrivals are
    /// scaled to it (then to the pace), so they agree with the card. Without it, computed from the
    /// points.
    #[serde(default)]
    pub walking_min: Option<u32>,
    /// The route's length in metres, e.g. its card's `length_m`: distances are scaled to it, as
    /// straight lines between sampled points cut the corners of switchbacks.
    #[serde(default)]
    pub length_m: Option<f64>,
}

/// Where and when on the route.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RouteMoment {
    /// Distance from the start, metres.
    pub distance_m: f64,
    /// Expected arrival there (RFC 3339).
    #[serde(with = "time::serde::rfc3339")]
    pub arrival: OffsetDateTime,
}

/// The forecast at one point of the route, at the time the hiker gets there.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RouteSample {
    /// Distance from the start, metres.
    pub distance_m: f64,
    /// Expected arrival (RFC 3339).
    #[serde(with = "time::serde::rfc3339")]
    pub arrival: OffsetDateTime,
    /// Expected rain in the hour of arrival, mm; absent outside the region or the forecast's range.
    pub precipitation_mm: Option<f64>,
    /// Chance of more than 0.1 mm in that hour, percent.
    pub probability_pct: Option<f64>,
    /// A thunderstorm is forecast for that hour.
    pub storm: bool,
}

/// `POST /v1/route`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RouteRainAnswer {
    /// Every 500 m, plus the end.
    pub samples: Vec<RouteSample>,
    /// Walking time at the given pace, minutes.
    pub duration_min: u32,
    /// First point where rain is likely (a chance of 50 % or more), if any. Absent does **not**
    /// mean dry: summer storms form within minutes.
    pub rain_likely_from: Option<RouteMoment>,
    /// First point where a thunderstorm is forecast, if any.
    pub storm_risk_from: Option<RouteMoment>,
    /// Arrivals past the end of the forecast have no values.
    pub beyond_forecast: bool,
    /// `ok` or `stale` when samples have values (some may still be missing: `beyond_forecast`),
    /// `unavailable` when none has: say so, never "no rain".
    pub status: ForecastStatus,
    /// Why it is `unavailable`, or why some samples have no values.
    pub reason: Option<UnavailableReason>,
    /// When weather-svc fetched the oldest forecast used (RFC 3339); null when none.
    #[serde(with = "time::serde::rfc3339::option")]
    pub fetched_at: Option<OffsetDateTime>,
    /// End of the forecast for the route (the earliest of its cells', RFC 3339).
    #[serde(with = "time::serde::rfc3339::option")]
    pub forecast_until: Option<OffsetDateTime>,
    /// True when a forecast used is older than 3 hours (`status` is `stale`).
    pub stale: bool,
    /// The forecast cells the route crosses: `GET /v1/forecast` at each gives the hours for
    /// working the answer out again on the phone, for the nearest cell to each point.
    pub cells: Vec<CellCentre>,
    /// Source credit.
    pub data: Credit,
    /// Protezione Civile alerts (yellow or higher) on the zones the route crosses or passes within
    /// 5 km of, for each day of the hike. Show every one; an empty list never means safe weather.
    pub alerts: Vec<RouteAlert>,
    /// Whether a bulletin covers every day of the hike. False (after tomorrow, or none fetched
    /// yet): the absence of alerts says nothing, so say the alerts aren't known yet.
    pub alerts_checked: bool,
    /// Credit for the alerts.
    pub alerts_data: Credit,
}

/// Body of `POST /v1/route/days`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct RouteDaysRequest {
    /// The route as `[lon, lat]` or `[lon, lat, ele]` points in walking order (e.g. a tour's
    /// profile samples). With elevations, walking times follow DIN 33466 and temperatures are
    /// corrected to each place's elevation.
    #[schema(value_type = Vec<Vec<f64>>)]
    pub points: Vec<Vec<f64>>,
    /// The route's DIN 33466 walking time in minutes (its card's `duration_min`).
    #[serde(default)]
    pub walking_min: Option<u32>,
    /// The route's length in metres (its card's `length_m`).
    #[serde(default)]
    pub length_m: Option<f64>,
}

/// One of the places whose conditions are given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlaceKind {
    /// The start.
    Start,
    /// The highest point (only when the points have elevations).
    HighPoint,
    /// The end (the finish, or back at the start on a loop).
    End,
}

/// The forecast at one place of the route when the hiker gets there. Values are the cell's
/// (about 7 km, at most 5 km away), except the temperature, corrected to the place's elevation.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RoutePlace {
    /// Which place.
    pub place: PlaceKind,
    /// Distance from the start, metres.
    pub distance_m: f64,
    /// The place's elevation, metres.
    pub elevation_m: Option<f64>,
    /// Expected arrival (RFC 3339).
    #[serde(with = "time::serde::rfc3339")]
    pub arrival: OffsetDateTime,
    /// Expected rain, showers and snow (water) in the hour of arrival, mm.
    pub precipitation_mm: Option<f64>,
    /// Chance of more than 0.1 mm in that hour, percent.
    pub probability_pct: Option<f64>,
    /// A thunderstorm is forecast for that hour.
    pub storm: bool,
    /// WMO weather code.
    pub weather_code: Option<u8>,
    /// Air temperature, °C, moved from the cell's elevation to the place's with the standard
    /// lapse rate (0.65 °C per 100 m): an estimate, not a forecast for the summit.
    pub temperature_c: Option<f64>,
    /// Wind at 10 m in the cell, km/h (ridges can be much windier).
    pub wind_kmh: Option<f64>,
    /// Gusts at 10 m in the cell, km/h.
    pub gusts_kmh: Option<f64>,
    /// Cloud cover in the cell, percent.
    pub cloud_cover_pct: Option<f64>,
    /// Visibility in the cell, metres.
    pub visibility_m: Option<f64>,
    /// Altitude of the 0 °C level, metres: compare with `elevation_m`.
    pub freezing_level_m: Option<f64>,
    /// Snowfall in that hour, cm.
    pub snowfall_cm: Option<f64>,
    /// Elevation of the cell's forecast, metres: the temperature was corrected from it.
    pub forecast_elevation_m: Option<f64>,
}

/// One departure time on one day.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RouteDeparture {
    /// Setting off (RFC 3339).
    #[serde(with = "time::serde::rfc3339")]
    pub start: OffsetDateTime,
    /// Arriving at the end at the CAI pace (RFC 3339).
    #[serde(with = "time::serde::rfc3339")]
    pub end: OffsetDateTime,
    /// `ok` or `stale` when samples have values, `unavailable` when none has.
    pub status: ForecastStatus,
    /// Why it is `unavailable`, or why `covered` is false.
    pub reason: Option<UnavailableReason>,
    /// Every sample of the walk has a forecast: only then compare it with others.
    pub covered: bool,
    /// First point where rain is likely (a chance of 50 % or more), if any. Absent does **not**
    /// mean dry.
    pub rain_likely_from: Option<RouteMoment>,
    /// First point where a thunderstorm is forecast, if any.
    pub storm_risk_from: Option<RouteMoment>,
    /// Highest chance of rain over the samples that have one, percent.
    pub max_probability_pct: Option<f64>,
    /// Most rain in an hour over the samples that have it, mm.
    pub max_precipitation_mm: Option<f64>,
    /// Conditions at the start, the high point and the end.
    pub places: Vec<RoutePlace>,
}

/// One day of `POST /v1/route/days`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RouteDay {
    /// The day, in Italy (`YYYY-MM-DD`).
    pub date: String,
    /// Every 30 minutes from 05:00 to 20:00 Italian time, 31 a day; today only those after now
    /// (from the next half hour), so none late in the evening.
    pub departures: Vec<RouteDeparture>,
    /// Protezione Civile alerts (yellow or higher) on the zones the route crosses or passes
    /// within 5 km of, that day. An empty list never means safe weather.
    pub alerts: Vec<RouteAlert>,
    /// Whether a bulletin covers that day (today and tomorrow at most). False: alerts unknown.
    pub alerts_checked: bool,
}

/// `POST /v1/route/days`: the route for each departure of today and the next four days.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RouteDaysAnswer {
    /// Today and the next four days, in Italy.
    pub days: Vec<RouteDay>,
    /// Walking time at the standard CAI pace, minutes.
    pub duration_min: u32,
    /// `ok`, `stale` (some cell older than 3 hours) or `unavailable` (no departure has data).
    pub status: ForecastStatus,
    /// Why it is `unavailable`, or why some cells have no forecast.
    pub reason: Option<UnavailableReason>,
    /// When weather-svc fetched the oldest forecast used (RFC 3339).
    #[serde(with = "time::serde::rfc3339::option")]
    pub fetched_at: Option<OffsetDateTime>,
    /// End of the forecast for the route (RFC 3339): departures later have no values.
    #[serde(with = "time::serde::rfc3339::option")]
    pub forecast_until: Option<OffsetDateTime>,
    /// True when a forecast used is older than 3 hours.
    pub stale: bool,
    /// The forecast cells the route crosses.
    pub cells: Vec<CellCentre>,
    /// Forecast credit.
    pub data: Credit,
    /// Alerts credit.
    pub alerts_data: Credit,
}

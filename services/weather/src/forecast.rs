//! Forecast: Open-Meteo (CC BY 4.0, free for non-commercial use under 10,000 calls a day), per
//! cell of a fixed grid, fetched only for the cells hikers ask about and cached ([`crate::cache`]).
//!
//! **Cells:** rows of 0.063° latitude (7.0 km); each row's columns are 7.0 km wide at its edge
//! nearer the equator (0.087° of longitude around 44° N), so **no place is more than 5 km from its
//! cell's centre**, where the forecast is asked. Only the cells on Italian land and coasts are valid
//! ([`LAND_POINTS`]: 6,832 for all of Italy).
//!
//! **Request:** the 10 hourly [`VARIABLES`] for [`FORECAST_DAYS`] days from midnight in Italy, so
//! one location is one weighted call (Open-Meteo counts more only beyond 10 variables or 14 days),
//! and many cells go in one request. Open-Meteo's models (ICON-D2/EU, ECMWF IFS and others, blended
//! by `best_match`) give every variable for every hour of the 6 days; the answers end where the
//! data ends, never later. The values are hourly: finer steps would only be interpolation.
//!
//! **Elevation:** Open-Meteo corrects its temperatures to the 90 m elevation model at the cell's
//! centre and returns that elevation; [`crate::route`] then corrects temperatures to each route
//! point's own elevation with the standard lapse rate. A cell covers valley and peak alike, so the
//! other values (rain, wind, cloud) are the cell's, not the point's.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// Environment variable: Open-Meteo's base URL, for tests or a self-hosted copy.
pub const FORECAST_ENV: &str = "OPEN_METEO_URL";
/// Open-Meteo's public API.
pub const DEFAULT_FORECAST: &str = "https://api.open-meteo.com";
/// Height of a cell, degrees of latitude (7.0 km).
pub const LAT_STEP: f64 = 0.063;
/// Width of a cell at its edge nearer the equator, km.
pub const CELL_KM: f64 = 7.0;
/// Farthest a place is from its cell's centre, km.
pub const MAX_DISTANCE_KM: f64 = 5.0;
/// Kilometres in a degree of longitude at the equator.
const KM_PER_DEGREE: f64 = 111.32;
/// The hourly variables asked: 10, so a location stays one weighted call.
pub const VARIABLES: [&str; 10] = [
    "precipitation",
    "precipitation_probability",
    "weather_code",
    "temperature_2m",
    "wind_speed_10m",
    "wind_gusts_10m",
    "freezing_level_height",
    "cloud_cover",
    "visibility",
    "snowfall",
];
/// Days asked, from midnight in Italy: today and the next four (the planning days), plus one so a
/// hike on the fifth day can return after midnight.
pub const FORECAST_DAYS: u8 = 6;
/// Cells per request.
pub const BATCH: usize = 100;

/// Fetching the forecast failed.
#[must_use]
#[derive(Debug, thiserror::Error)]
pub enum ForecastError {
    /// Network failure or an error status.
    #[error("forecast: {0}")]
    Fetch(String),
    /// An answer we can't read.
    #[error("forecast answer: {0}")]
    Format(String),
    /// Open-Meteo answered 429 Too Many Requests, maybe saying how long to wait.
    #[error("forecast: Open-Meteo says too many requests")]
    RateLimited(Option<Duration>),
}

/// The longitude step of the cells in `row`: [`CELL_KM`] at the row's edge nearer the equator,
/// rounded to 0.0001° (as `data/italy-land-points.py`).
pub fn lon_step(row: i64) -> f64 {
    let south = row as f64 * LAT_STEP;
    let north = (row + 1) as f64 * LAT_STEP;
    let edge = if south < 0.0 && north > 0.0 {
        0.0
    } else {
        south.abs().min(north.abs())
    };
    (CELL_KM / (KM_PER_DEGREE * edge.to_radians().cos()) * 1e4).round() / 1e4
}

/// A forecast cell: the cache key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Cell {
    /// Column in its row, from longitude 0 eastwards.
    pub column: i64,
    /// Row, from the equator northwards.
    pub row: i64,
}

impl Cell {
    /// The cell holding `lon`, `lat`.
    pub fn containing(lon: f64, lat: f64) -> Self {
        let row = (lat / LAT_STEP).floor() as i64;
        Self {
            column: (lon / lon_step(row)).floor() as i64,
            row,
        }
    }

    /// Longitude and latitude of the centre, where the forecast is asked (to 0.0001°).
    pub fn centre(self) -> (f64, f64) {
        let round = |value: f64| (value * 1e4).round() / 1e4;
        (
            round((self.column as f64 + 0.5) * lon_step(self.row)),
            round((self.row as f64 + 0.5) * LAT_STEP),
        )
    }

    /// Whether the cell is on Italian land or a coast ([`LAND_POINTS`]): only those are fetched.
    pub fn on_land(self) -> bool {
        land().contains(&(self.column, self.row))
    }
}

/// The cells on Italian land, and those holding a corner of a coastline (so coasts and islands of
/// any size have one), as `column row` lines. Made by `data/italy-land-points.py` from the
/// Protezione Civile's alert zones.
pub const LAND_POINTS: &str = include_str!("../data/italy-land-points.txt");

fn land() -> &'static std::collections::HashSet<(i64, i64)> {
    static LAND: std::sync::OnceLock<std::collections::HashSet<(i64, i64)>> =
        std::sync::OnceLock::new();
    LAND.get_or_init(|| {
        LAND_POINTS
            .lines()
            .filter_map(|line| {
                let (column, row) = line.split_once(' ')?;
                Some((column.parse().ok()?, row.parse().ok()?))
            })
            .collect()
    })
}

/// One hour's forecast at a cell. Every value may be missing: missing is never zero.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Hour {
    /// Rain, showers and snow (water) in the hour, mm.
    pub precipitation_mm: Option<f32>,
    /// Chance of more than 0.1 mm in the hour, percent.
    pub probability_pct: Option<f32>,
    /// WMO weather code.
    pub weather_code: Option<u8>,
    /// Air temperature at 2 m at the cell's elevation, °C.
    #[serde(default)]
    pub temperature_c: Option<f32>,
    /// Wind at 10 m, km/h.
    #[serde(default)]
    pub wind_kmh: Option<f32>,
    /// Gusts at 10 m in the hour, km/h.
    #[serde(default)]
    pub gusts_kmh: Option<f32>,
    /// Altitude of the 0 °C level, metres above sea level.
    #[serde(default)]
    pub freezing_level_m: Option<f32>,
    /// Cloud cover, percent.
    #[serde(default)]
    pub cloud_cover_pct: Option<f32>,
    /// Visibility, metres.
    #[serde(default)]
    pub visibility_m: Option<f32>,
    /// Snowfall in the hour, cm.
    #[serde(default)]
    pub snowfall_cm: Option<f32>,
}

impl Hour {
    /// A thunderstorm (WMO codes 95–99).
    pub fn storm(&self) -> bool {
        self.weather_code.is_some_and(|code| code >= 95)
    }

    /// Whether the rain values are there: an hour without them counts as no forecast.
    pub fn has_rain_values(&self) -> bool {
        self.probability_pct.is_some() && self.precipitation_mm.is_some()
    }
}

/// The forecast of one cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CellForecast {
    /// The cell.
    pub cell: Cell,
    /// Elevation the temperatures are for (Open-Meteo's, at the cell's centre), metres.
    pub elevation_m: Option<f32>,
    /// End of each hour (unix seconds): the values cover the hour before it.
    pub times: Vec<i64>,
    /// Per hour.
    pub hours: Vec<Hour>,
    /// When it was fetched.
    #[serde(with = "time::serde::rfc3339")]
    pub fetched_at: OffsetDateTime,
}

impl CellForecast {
    /// The hour holding `time` (values cover the hour before each time), if forecast.
    pub fn hour_index(&self, time: OffsetDateTime) -> Option<usize> {
        let seconds = time.unix_timestamp();
        let index = self.times.partition_point(|&end| end < seconds);
        let first_start = self.times.first()? - 3600;
        (index < self.times.len() && seconds > first_start).then_some(index)
    }

    /// The forecast for the hour holding `time`.
    pub fn at(&self, time: OffsetDateTime) -> Option<Hour> {
        self.hours.get(self.hour_index(time)?).copied()
    }

    /// End of the last hour forecast: the real horizon.
    pub fn until(&self) -> Option<OffsetDateTime> {
        OffsetDateTime::from_unix_timestamp(*self.times.last()?).ok()
    }

    /// Drops the hours already past at `now` (the one holding `now` stays).
    pub fn drop_past(&mut self, now: OffsetDateTime) {
        let past = self
            .times
            .partition_point(|&end| end < now.unix_timestamp());
        self.times.drain(..past);
        self.hours.drain(..past.min(self.hours.len()));
    }
}

/// Open-Meteo's answer for one location (only what we read).
#[derive(Debug, Deserialize)]
struct Location {
    elevation: Option<f32>,
    hourly: Hourly,
}

#[derive(Debug, Deserialize)]
struct Hourly {
    time: Vec<i64>,
    #[serde(default)]
    precipitation: Vec<Option<f32>>,
    #[serde(default)]
    precipitation_probability: Vec<Option<f32>>,
    #[serde(default)]
    weather_code: Vec<Option<f32>>,
    #[serde(default)]
    temperature_2m: Vec<Option<f32>>,
    #[serde(default)]
    wind_speed_10m: Vec<Option<f32>>,
    #[serde(default)]
    wind_gusts_10m: Vec<Option<f32>>,
    #[serde(default)]
    freezing_level_height: Vec<Option<f32>>,
    #[serde(default)]
    cloud_cover: Vec<Option<f32>>,
    #[serde(default)]
    visibility: Vec<Option<f32>>,
    #[serde(default)]
    snowfall: Vec<Option<f32>>,
}

impl Location {
    /// The cell's forecast, ending with the last hour that has rain values.
    fn into_forecast(self, cell: Cell, fetched_at: OffsetDateTime) -> CellForecast {
        let h = self.hourly;
        let value = |values: &[Option<f32>], i: usize| values.get(i).copied().flatten();
        let mut hours: Vec<Hour> = (0..h.time.len())
            .map(|i| Hour {
                precipitation_mm: value(&h.precipitation, i),
                probability_pct: value(&h.precipitation_probability, i),
                weather_code: value(&h.weather_code, i).map(|code| code as u8),
                temperature_c: value(&h.temperature_2m, i),
                wind_kmh: value(&h.wind_speed_10m, i),
                gusts_kmh: value(&h.wind_gusts_10m, i),
                freezing_level_m: value(&h.freezing_level_height, i),
                cloud_cover_pct: value(&h.cloud_cover, i),
                visibility_m: value(&h.visibility, i),
                snowfall_cm: value(&h.snowfall, i),
            })
            .collect();
        // The horizon is where the data ends, not where we asked it to
        let last = hours
            .iter()
            .rposition(Hour::has_rain_values)
            .map_or(0, |i| i + 1);
        hours.truncate(last);
        let mut times = h.time;
        times.truncate(last);
        CellForecast {
            cell,
            elevation_m: self.elevation,
            times,
            hours,
            fetched_at,
        }
    }
}

/// Downloads forecasts from Open-Meteo.
#[derive(Debug, Clone)]
pub struct ForecastSource {
    client: reqwest::Client,
    base: String,
}

impl ForecastSource {
    /// A source at `base` (e.g. `https://api.open-meteo.com`).
    pub fn try_new(base: &str) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: crate::http_client()?,
            base: base.trim_end_matches('/').to_owned(),
        })
    }

    /// The forecasts of `cells` (at most [`BATCH`]) in one request. The caller has already counted
    /// the calls ([`crate::budget`]).
    pub async fn fetch(&self, cells: &[Cell]) -> Result<Vec<CellForecast>, ForecastError> {
        let centres: Vec<(f64, f64)> = cells.iter().map(|cell| cell.centre()).collect();
        let join = |values: Vec<String>| values.join(",");
        let longitudes = join(centres.iter().map(|c| c.0.to_string()).collect());
        let latitudes = join(centres.iter().map(|c| c.1.to_string()).collect());
        let url = format!(
            "{}/v1/forecast?latitude={latitudes}&longitude={longitudes}&hourly={}\
             &forecast_days={FORECAST_DAYS}&timezone=Europe%2FRome&timeformat=unixtime",
            self.base,
            VARIABLES.join(",")
        );
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| ForecastError::Fetch(e.to_string()))?;
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let wait = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            return Err(ForecastError::RateLimited(wait));
        }
        if !response.status().is_success() {
            return Err(ForecastError::Fetch(format!("HTTP {}", response.status())));
        }
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|e| ForecastError::Format(e.to_string()))?;
        // One location comes back as an object, several as a list in the order asked
        let list = match body {
            serde_json::Value::Array(list) => list,
            single => vec![single],
        };
        if list.len() != cells.len() {
            return Err(ForecastError::Format(format!(
                "{} cells asked, {} answered",
                cells.len(),
                list.len()
            )));
        }
        let now = OffsetDateTime::now_utc();
        list.into_iter()
            .zip(cells)
            .map(|(location, &cell)| {
                let location: Location = serde_json::from_value(location)
                    .map_err(|e| ForecastError::Format(e.to_string()))?;
                Ok(location.into_forecast(cell, now))
            })
            .collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use geo::Distance;
    use geo::Haversine;
    use time::macros::datetime;

    /// A forecast for the cell holding 10.1 E, 44.0 N with `hours` ending 12:00, 13:00, … UTC.
    pub(crate) fn cell_forecast(hours: Vec<Hour>) -> CellForecast {
        let noon = datetime!(2026-08-01 12:00 UTC).unix_timestamp();
        CellForecast {
            cell: Cell::containing(10.1, 44.0),
            elevation_m: Some(1000.0),
            times: (0..hours.len() as i64).map(|i| noon + i * 3600).collect(),
            hours,
            fetched_at: datetime!(2026-08-01 09:00 UTC),
        }
    }

    #[test]
    fn every_place_in_italy_is_within_5_km_of_its_cell_centre() {
        // Every row from Lampedusa to the Alps: the far corner of a cell is under 5 km away
        for row in (35.0 / LAT_STEP) as i64..=(47.5 / LAT_STEP) as i64 {
            let step = lon_step(row);
            let cell = Cell { column: 150, row };
            let (lon, lat) = cell.centre();
            let corner = (
                cell.column as f64 * step,
                if row as f64 * LAT_STEP < 0.0 {
                    (row + 1) as f64 * LAT_STEP
                } else {
                    row as f64 * LAT_STEP
                },
            );
            let km = Haversine.distance(
                geo::Point::new(lon, lat),
                geo::Point::new(corner.0, corner.1),
            ) / 1000.0;
            assert!(km <= MAX_DISTANCE_KM, "row {row}: {km} km");
            assert!(km > 4.8, "cells as big as allowed: row {row}, {km} km");
            assert_eq!(
                Cell::containing(lon, lat),
                cell,
                "the centre is in its cell"
            );
            // The step's rounding is far from a tie, so Python and Rust agree on it
            let exact = CELL_KM / (KM_PER_DEGREE * (row as f64 * LAT_STEP).to_radians().cos());
            assert!(((exact * 1e4).fract() - 0.5).abs() > 1e-6, "row {row}");
        }
        // Around 44° N: 0.087° of longitude
        assert!((lon_step(698) - 0.087).abs() < 0.001, "{}", lon_step(698));
    }

    #[test]
    fn finds_the_cell_and_whether_it_is_on_land() {
        // Castelnuovo di Garfagnana (10.41 E, 44.12 N): on land, its cell's centre within 5 km
        let cell = Cell::containing(10.41, 44.12);
        assert!(cell.on_land());
        let (lon, lat) = cell.centre();
        let km = Haversine.distance(geo::Point::new(lon, lat), geo::Point::new(10.41, 44.12));
        assert!(km < 5000.0, "{km}");
        // The open Tyrrhenian Sea and Milan's neighbour Lugano (Switzerland): no cell
        assert!(!Cell::containing(11.0, 42.0).on_land());
        assert!(!Cell::containing(8.95, 46.0).on_land());
        // Lampedusa and Capri, small islands: a cell each
        assert!(Cell::containing(12.6, 35.51).on_land());
        assert!(Cell::containing(14.24, 40.55).on_land());
        assert_eq!(land().len(), 6_832);
    }

    #[test]
    fn finds_the_hour_and_drops_the_past() {
        let mut forecast = cell_forecast(vec![Hour::default(); 3]);
        // Values cover the hour before each time
        assert_eq!(
            forecast.hour_index(datetime!(2026-08-01 11:00:01 UTC)),
            Some(0)
        );
        assert_eq!(
            forecast.hour_index(datetime!(2026-08-01 12:00 UTC)),
            Some(0)
        );
        assert_eq!(
            forecast.hour_index(datetime!(2026-08-01 12:30 UTC)),
            Some(1)
        );
        assert_eq!(
            forecast.hour_index(datetime!(2026-08-01 14:00 UTC)),
            Some(2)
        );
        assert_eq!(forecast.hour_index(datetime!(2026-08-01 14:01 UTC)), None);
        assert_eq!(forecast.hour_index(datetime!(2026-08-01 10:59 UTC)), None);
        assert_eq!(forecast.until(), Some(datetime!(2026-08-01 14:00 UTC)));
        forecast.drop_past(datetime!(2026-08-01 12:30 UTC));
        assert_eq!(forecast.times.len(), 2);
        assert_eq!(forecast.hours.len(), 2);
        assert_eq!(
            forecast.hour_index(datetime!(2026-08-01 12:30 UTC)),
            Some(0)
        );
    }

    #[test]
    fn the_horizon_is_where_the_data_ends() {
        let location: Location = serde_json::from_value(serde_json::json!({
            "elevation": 938.0,
            "hourly": {
                "time": [3600, 7200, 10800, 14400],
                "precipitation": [0.0, 1.2, null, null],
                "precipitation_probability": [5, 60, 70, null],
                "weather_code": [3, 95, null, null],
                "temperature_2m": [3.5, 2.0, 1.0, 0.5],
            }
        }))
        .expect("an answer");
        let forecast =
            location.into_forecast(Cell { column: 1, row: 1 }, OffsetDateTime::UNIX_EPOCH);
        // The last two hours have no rain values: never served, whatever the other variables say
        assert_eq!(forecast.times, vec![3600, 7200]);
        assert!(forecast.hours[1].storm());
        assert_eq!(forecast.hours[0].temperature_c, Some(3.5));
        assert_eq!(forecast.hours[0].wind_kmh, None, "missing stays missing");
        assert_eq!(forecast.elevation_m, Some(938.0));
    }

    #[test]
    fn reads_storms_from_weather_codes() {
        let storm = Hour {
            weather_code: Some(95),
            ..Hour::default()
        };
        let showers = Hour {
            weather_code: Some(81),
            ..Hour::default()
        };
        assert!(storm.storm() && !showers.storm() && !Hour::default().storm());
    }
}

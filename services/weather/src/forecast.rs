//! Rain forecast: Open-Meteo (CC BY 4.0, free for non-commercial use under 10,000 calls a day).
//!
//! weather-svc fetches hourly rain for a 0.1° grid over the region every 3 hours (one call per grid
//! point: about 300 points, 2,400 calls a day) and answers every question from that copy, so no
//! hiker's position ever reaches Open-Meteo (ADR-0017, ADR-0018). The models behind it compute
//! hourly values, so the answers are hourly too: finer steps would only be interpolation.

use std::sync::RwLock;
use std::time::Duration;

use serde::Deserialize;
use time::OffsetDateTime;

use crate::region::Region;

/// Environment variable: Open-Meteo's base URL, for tests or a self-hosted copy.
pub const FORECAST_ENV: &str = "OPEN_METEO_URL";
/// Open-Meteo's public API.
pub const DEFAULT_FORECAST: &str = "https://api.open-meteo.com";
/// Grid spacing in degrees: about 8 km east–west and 11 km north–south here.
pub const GRID_STEP: f64 = 0.1;
/// How often the grid is fetched again: the models behind it run every 3 to 12 hours.
pub const REFRESH: Duration = Duration::from_secs(3 * 60 * 60);
/// Wait after a failed fetch.
const RETRY: Duration = Duration::from_secs(10 * 60);
/// Grid points per request.
const BATCH: usize = 100;
/// Days asked for, from midnight UTC: three, so even late in the day 48 hours lie ahead.
const FORECAST_DAYS: u8 = 3;
/// A forecast older than this is shown as outdated.
const STALE_AFTER: time::Duration = time::Duration::hours(6);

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
}

/// One hour's forecast at a grid point.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Hour {
    /// Rain in the hour, mm.
    pub precipitation_mm: Option<f32>,
    /// Chance of more than 0.1 mm, percent.
    pub probability_pct: Option<f32>,
    /// WMO weather code.
    pub weather_code: Option<u8>,
}

impl Hour {
    /// A thunderstorm (WMO codes 95–99).
    pub fn storm(&self) -> bool {
        self.weather_code.is_some_and(|code| code >= 95)
    }
}

/// The forecast for the whole grid.
#[derive(Debug, Clone, PartialEq)]
pub struct Grid {
    /// Longitude of the first column.
    pub lon0: f64,
    /// Latitude of the first row.
    pub lat0: f64,
    /// Columns.
    pub columns: usize,
    /// Rows.
    pub rows: usize,
    /// End of each hour (unix seconds); the same for every point.
    pub times: Vec<i64>,
    /// Per point (row by row from the south-west), per hour.
    pub hours: Vec<Vec<Hour>>,
    /// When it was fetched.
    pub fetched_at: OffsetDateTime,
}

/// A grid point: which one, and where.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridPoint {
    /// Index into [`Grid::hours`].
    pub index: usize,
    /// Its longitude.
    pub lon: f64,
    /// Its latitude.
    pub lat: f64,
}

impl Grid {
    /// The points of a grid over `region`, row by row from the south-west.
    pub fn points(region: &Region) -> (f64, f64, usize, usize) {
        let lon0 = (region.west / GRID_STEP).floor() * GRID_STEP;
        let lat0 = (region.south / GRID_STEP).floor() * GRID_STEP;
        let columns = ((region.east - lon0) / GRID_STEP).ceil() as usize + 1;
        let rows = ((region.north - lat0) / GRID_STEP).ceil() as usize + 1;
        (lon0, lat0, columns, rows)
    }

    /// The grid point nearest to `lon`, `lat`, if inside the grid.
    pub fn nearest(&self, lon: f64, lat: f64) -> Option<GridPoint> {
        let column = ((lon - self.lon0) / GRID_STEP).round();
        let row = ((lat - self.lat0) / GRID_STEP).round();
        if column < 0.0 || row < 0.0 {
            return None;
        }
        let (column, row) = (column as usize, row as usize);
        if column >= self.columns || row >= self.rows {
            return None;
        }
        Some(GridPoint {
            index: row * self.columns + column,
            lon: round_3(self.lon0 + column as f64 * GRID_STEP),
            lat: round_3(self.lat0 + row as f64 * GRID_STEP),
        })
    }

    /// The hour holding `time` (values cover the hour before each time), if forecast.
    pub fn hour_index(&self, time: OffsetDateTime) -> Option<usize> {
        let seconds = time.unix_timestamp();
        let index = self.times.partition_point(|&end| end < seconds);
        let first_start = self.times.first()? - 3600;
        (index < self.times.len() && seconds > first_start).then_some(index)
    }

    /// The forecast at `point` for the hour holding `time`.
    pub fn at(&self, point: GridPoint, time: OffsetDateTime) -> Option<Hour> {
        let hour = self.hour_index(time)?;
        self.hours.get(point.index)?.get(hour).copied()
    }

    /// Whether the forecast is outdated at `now`.
    pub fn is_stale(&self, now: OffsetDateTime) -> bool {
        now - self.fetched_at > STALE_AFTER
    }
}

fn round_3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// The latest forecast grid.
#[derive(Debug, Default)]
pub struct ForecastCache {
    grid: RwLock<Option<std::sync::Arc<Grid>>>,
}

impl ForecastCache {
    /// Replaces the grid.
    pub fn set(&self, grid: Grid) {
        *self.grid.write().expect("forecast lock poisoned") = Some(std::sync::Arc::new(grid));
    }

    /// The grid, once fetched.
    pub fn get(&self) -> Option<std::sync::Arc<Grid>> {
        self.grid.read().expect("forecast lock poisoned").clone()
    }
}

/// Open-Meteo's answer for one location (only what we read).
#[derive(Debug, Deserialize)]
struct Location {
    hourly: Hourly,
}

#[derive(Debug, Deserialize)]
struct Hourly {
    time: Vec<i64>,
    precipitation: Vec<Option<f32>>,
    precipitation_probability: Vec<Option<f32>>,
    weather_code: Vec<Option<f32>>,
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

    /// The whole grid over `region`.
    pub async fn grid(&self, region: &Region) -> Result<Grid, ForecastError> {
        let (lon0, lat0, columns, rows) = Grid::points(region);
        let coordinates: Vec<(f64, f64)> = (0..rows)
            .flat_map(|row| {
                (0..columns).map(move |column| {
                    (
                        round_3(lon0 + column as f64 * GRID_STEP),
                        round_3(lat0 + row as f64 * GRID_STEP),
                    )
                })
            })
            .collect();
        let mut times: Option<Vec<i64>> = None;
        let mut hours = Vec::with_capacity(coordinates.len());
        for batch in coordinates.chunks(BATCH) {
            for location in self.batch(batch).await? {
                let Hourly {
                    time,
                    precipitation,
                    precipitation_probability,
                    weather_code,
                } = location.hourly;
                match &times {
                    None => times = Some(time.clone()),
                    Some(first) if *first != time => {
                        return Err(ForecastError::Format(
                            "grid points with different hours".to_owned(),
                        ));
                    }
                    Some(_) => {}
                }
                hours.push(
                    (0..time.len())
                        .map(|i| Hour {
                            precipitation_mm: precipitation.get(i).copied().flatten(),
                            probability_pct: precipitation_probability.get(i).copied().flatten(),
                            weather_code: weather_code
                                .get(i)
                                .copied()
                                .flatten()
                                .map(|code| code as u8),
                        })
                        .collect(),
                );
            }
        }
        if hours.len() != coordinates.len() {
            return Err(ForecastError::Format(format!(
                "{} grid points asked, {} answered",
                coordinates.len(),
                hours.len()
            )));
        }
        Ok(Grid {
            lon0,
            lat0,
            columns,
            rows,
            times: times.unwrap_or_default(),
            hours,
            fetched_at: OffsetDateTime::now_utc(),
        })
    }

    async fn batch(&self, points: &[(f64, f64)]) -> Result<Vec<Location>, ForecastError> {
        let join = |values: Vec<String>| values.join(",");
        let longitudes = join(points.iter().map(|p| p.0.to_string()).collect());
        let latitudes = join(points.iter().map(|p| p.1.to_string()).collect());
        let url = format!(
            "{}/v1/forecast?latitude={latitudes}&longitude={longitudes}\
             &hourly=precipitation,precipitation_probability,weather_code\
             &forecast_days={FORECAST_DAYS}&timezone=GMT&timeformat=unixtime",
            self.base
        );
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| ForecastError::Fetch(e.to_string()))?;
        if !response.status().is_success() {
            return Err(ForecastError::Fetch(format!("HTTP {}", response.status())));
        }
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|e| ForecastError::Format(e.to_string()))?;
        // One location comes back as an object, several as a list
        let list = match body {
            serde_json::Value::Array(list) => list,
            single => vec![single],
        };
        list.into_iter()
            .map(|location| {
                serde_json::from_value(location).map_err(|e| ForecastError::Format(e.to_string()))
            })
            .collect()
    }
}

/// Fetches the grid now and every [`REFRESH`], forever; retries after [`RETRY`] when it fails.
pub async fn run_updates(
    source: ForecastSource,
    region: Region,
    cache: std::sync::Arc<ForecastCache>,
) {
    loop {
        let wait = match source.grid(&region).await {
            Ok(grid) => {
                tracing::info!(
                    points = grid.hours.len(),
                    hours = grid.times.len(),
                    "forecast fetched"
                );
                cache.set(grid);
                REFRESH
            }
            Err(error) => {
                tracing::warn!(%error, "forecast fetch failed");
                RETRY
            }
        };
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use time::macros::datetime;

    /// A 3 × 2 grid from 10.0 E, 44.0 N with three hours ending 12:00, 13:00, 14:00 UTC.
    pub(crate) fn grid(hours: Vec<Vec<Hour>>) -> Grid {
        let noon = datetime!(2026-08-01 12:00 UTC).unix_timestamp();
        Grid {
            lon0: 10.0,
            lat0: 44.0,
            columns: 3,
            rows: 2,
            times: vec![noon, noon + 3600, noon + 7200],
            hours,
            fetched_at: datetime!(2026-08-01 09:00 UTC),
        }
    }

    #[test]
    fn the_pilot_grid_covers_the_region() {
        let (lon0, lat0, columns, rows) = Grid::points(&Region::default());
        assert!((lon0 - 9.2).abs() < 1e-9 && (lat0 - 43.3).abs() < 1e-9);
        assert!(lon0 + (columns - 1) as f64 * GRID_STEP >= 11.38);
        assert!(lat0 + (rows - 1) as f64 * GRID_STEP >= 44.45);
        assert!(
            columns * rows * 8 < 3_000,
            "calls a day stay far below 10,000"
        );
    }

    #[test]
    fn finds_the_nearest_point_and_the_hour() {
        let grid = grid(vec![vec![Hour::default(); 3]; 6]);
        let point = grid.nearest(10.14, 44.06).expect("inside");
        assert_eq!((point.index, point.lon, point.lat), (4, 10.1, 44.1));
        assert_eq!(grid.nearest(9.9, 44.0), None);
        assert_eq!(grid.nearest(10.0, 44.2), None);

        // Values cover the hour before each time
        assert_eq!(grid.hour_index(datetime!(2026-08-01 11:00:01 UTC)), Some(0));
        assert_eq!(grid.hour_index(datetime!(2026-08-01 12:00 UTC)), Some(0));
        assert_eq!(grid.hour_index(datetime!(2026-08-01 12:30 UTC)), Some(1));
        assert_eq!(grid.hour_index(datetime!(2026-08-01 14:00 UTC)), Some(2));
        assert_eq!(grid.hour_index(datetime!(2026-08-01 14:01 UTC)), None);
        assert_eq!(grid.hour_index(datetime!(2026-08-01 10:59 UTC)), None);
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

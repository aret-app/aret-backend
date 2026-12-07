//! Rain forecast: Open-Meteo (CC BY 4.0, free for non-commercial use under 10,000 calls a day).
//!
//! weather-svc fetches hourly rain for a 0.15° grid (about 15 km) over the region every 6 hours,
//! only at the points on Italian land ([`LAND_POINTS`]: one call each, 1,810 for all of Italy, 7,240
//! calls a day) and answers every question from that copy, 24 hours ahead, so no hiker's position
//! ever reaches Open-Meteo (ADR-0017, ADR-0018). The models behind it compute hourly values, so the
//! answers are hourly too: finer steps would only be interpolation.
//!
//! The number of calls never depends on the number of hikers, and three safeguards keep it down
//! when things go wrong:
//! - a hard cap over any 24 hours, counted before sending and kept on disk ([`crate::budget`]);
//! - after a failure, waits that double from 10 minutes up to the refresh interval, and at least
//!   as long as Open-Meteo's `Retry-After` when it answers 429;
//! - the grid is kept on disk, so a restart reuses it instead of fetching again.

use std::sync::RwLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::budget::CallBudget;
use crate::region::Region;
use crate::store::Store;

/// Environment variable: Open-Meteo's base URL, for tests or a self-hosted copy.
pub const FORECAST_ENV: &str = "OPEN_METEO_URL";
/// Open-Meteo's public API.
pub const DEFAULT_FORECAST: &str = "https://api.open-meteo.com";
/// Grid spacing in degrees: about 8 km east–west and 11 km north–south here.
pub const GRID_STEP: f64 = 0.15;
/// Environment variable: hours between fetches (1–24).
pub const REFRESH_ENV: &str = "WEATHER_FORECAST_REFRESH_HOURS";
/// How often the grid is fetched again by default: the models behind it run every 3 to 12 hours.
pub const DEFAULT_REFRESH: Duration = Duration::from_secs(6 * 60 * 60);
/// First wait after a failed fetch; it doubles with each failure in a row.
const RETRY: Duration = Duration::from_secs(10 * 60);
/// Grid points per request.
const BATCH: usize = 100;
/// At most this many locations a minute: Open-Meteo's free plan allows 600 calls a minute (and 5,000
/// an hour, 10,000 a day). All of Italy (1,810 points) then takes 4 minutes; the pilot region, one.
const PER_MINUTE: usize = 500;

/// For batches of `sizes` locations, the minute (from the start) each may be sent in, so that no
/// minute holds more than [`PER_MINUTE`] locations.
fn minutes(sizes: &[usize]) -> Vec<u32> {
    let (mut minute, mut in_minute) = (0, 0);
    sizes
        .iter()
        .map(|&size| {
            if in_minute > 0 && in_minute + size > PER_MINUTE {
                minute += 1;
                in_minute = 0;
            }
            in_minute += size;
            minute
        })
        .collect()
}
/// Days asked for, from midnight UTC: three, so 24 hours lie ahead even from a grid fetched late in
/// the evening and a refresh or two old.
const FORECAST_DAYS: u8 = 3;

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
    /// The fetch would pass our own daily cap.
    #[error("forecast: {needed} calls would pass the cap of {limit} a day ({used} used)")]
    OverBudget {
        /// Calls the fetch needs.
        needed: u32,
        /// Calls spent in the last 24 hours.
        used: u32,
        /// The cap.
        limit: u32,
    },
}

/// One hour's forecast at a grid point.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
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

/// The grid points on Italian land, and the nearest one to every corner of its coastline (so coasts and
/// islands of any size have one), as `i j` lines: the point at `i` × [`GRID_STEP`] E, `j` × it N.
/// Made by `data/italy-land-points.py` from the Protezione Civile's alert zones.
pub const LAND_POINTS: &str = include_str!("../data/italy-land-points.txt");

/// [`LAND_POINTS`] as grid indices.
fn land() -> &'static std::collections::HashSet<(i64, i64)> {
    static LAND: std::sync::OnceLock<std::collections::HashSet<(i64, i64)>> =
        std::sync::OnceLock::new();
    LAND.get_or_init(|| {
        LAND_POINTS
            .lines()
            .filter_map(|line| {
                let (i, j) = line.split_once(' ')?;
                Some((i.parse().ok()?, j.parse().ok()?))
            })
            .collect()
    })
}

/// The forecast for the whole grid.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// Per point (row by row from the south-west), per hour; empty at the points not fetched (sea,
    /// neighbouring countries).
    pub hours: Vec<Vec<Hour>>,
    /// When it was fetched.
    #[serde(with = "time::serde::rfc3339")]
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
    /// The points of a grid over `region`: first longitude and latitude, columns, rows.
    pub fn points(region: &Region) -> (f64, f64, usize, usize) {
        let lon0 = (region.west / GRID_STEP).floor() * GRID_STEP;
        let lat0 = (region.south / GRID_STEP).floor() * GRID_STEP;
        let columns = ((region.east - lon0) / GRID_STEP).ceil() as usize + 1;
        let rows = ((region.north - lat0) / GRID_STEP).ceil() as usize + 1;
        (lon0, lat0, columns, rows)
    }

    /// Which points of the grid over `region` are fetched: those on Italian land ([`LAND_POINTS`]).
    /// A region with none of them (outside Italy) has every point fetched.
    pub fn fetched(region: &Region) -> Vec<bool> {
        let (lon0, lat0, columns, rows) = Self::points(region);
        let (i0, j0) = (
            (lon0 / GRID_STEP).round() as i64,
            (lat0 / GRID_STEP).round() as i64,
        );
        let land = land();
        let mask: Vec<bool> = (0..rows)
            .flat_map(|row| {
                (0..columns)
                    .map(move |column| land.contains(&(i0 + column as i64, j0 + row as i64)))
            })
            .collect();
        if mask.contains(&true) {
            mask
        } else {
            vec![true; mask.len()]
        }
    }

    /// The grid point nearest to `lon`, `lat` that has a forecast: the nearest point, or on a coast
    /// the nearest of its neighbours on land. `None` outside the grid or far out at sea.
    pub fn nearest(&self, lon: f64, lat: f64) -> Option<GridPoint> {
        let column = ((lon - self.lon0) / GRID_STEP).round() as i64;
        let row = ((lat - self.lat0) / GRID_STEP).round() as i64;
        let mut candidates: Vec<(f64, usize, usize)> = Vec::new();
        for (d_column, d_row) in [
            (0, 0),
            (-1, 0),
            (1, 0),
            (0, -1),
            (0, 1),
            (-1, -1),
            (-1, 1),
            (1, -1),
            (1, 1),
        ] {
            let (c, r) = (column + d_column, row + d_row);
            if c < 0 || r < 0 || c as usize >= self.columns || r as usize >= self.rows {
                continue;
            }
            let (c, r) = (c as usize, r as usize);
            if self
                .hours
                .get(r * self.columns + c)
                .is_some_and(Vec::is_empty)
            {
                continue; // not fetched: sea
            }
            let (x, y) = (
                self.lon0 + c as f64 * GRID_STEP,
                self.lat0 + r as f64 * GRID_STEP,
            );
            candidates.push(((x - lon).powi(2) + (y - lat).powi(2), c, r));
        }
        let (_, column, row) = candidates.into_iter().min_by(|a, b| a.0.total_cmp(&b.0))?;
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

    /// Whether this grid covers `region` (a saved grid may be from another region). Coordinates
    /// are compared to a millionth of a degree: read back from JSON they may differ in the last bit.
    pub fn covers(&self, region: &Region) -> bool {
        let (lon0, lat0, columns, rows) = Self::points(region);
        (lon0 - self.lon0).abs() < 1e-6
            && (lat0 - self.lat0).abs() < 1e-6
            && (columns, rows) == (self.columns, self.rows)
    }

    /// Calls a fetch over `region` costs: one per point fetched ([`Self::fetched`]).
    pub fn cost(region: &Region) -> u32 {
        Self::fetched(region)
            .iter()
            .filter(|&&fetched| fetched)
            .count() as u32
    }
}

fn round_3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// The latest forecast grid.
#[derive(Debug)]
pub struct ForecastCache {
    grid: RwLock<Option<std::sync::Arc<Grid>>>,
    stale_after: time::Duration,
}

impl Default for ForecastCache {
    /// For the default refresh interval.
    fn default() -> Self {
        Self::new(DEFAULT_REFRESH)
    }
}

impl ForecastCache {
    /// Empty; a grid counts as outdated after two refresh intervals.
    pub fn new(refresh: Duration) -> Self {
        Self {
            grid: RwLock::default(),
            stale_after: time::Duration::try_from(refresh * 2).unwrap_or(time::Duration::DAY),
        }
    }

    /// Whether `grid` is outdated at `now`.
    pub fn is_stale(&self, grid: &Grid, now: OffsetDateTime) -> bool {
        now - grid.fetched_at > self.stale_after
    }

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

    /// The whole grid over `region`, spending calls from `calls`; refused up front if they don't
    /// fit under the cap.
    pub async fn grid(&self, region: &Region, calls: &mut Calls) -> Result<Grid, ForecastError> {
        calls.check(Grid::cost(region))?;
        let (lon0, lat0, columns, rows) = Grid::points(region);
        let fetched = Grid::fetched(region);
        let coordinates: Vec<(f64, f64)> = (0..rows)
            .flat_map(|row| {
                (0..columns).map(move |column| {
                    (
                        round_3(lon0 + column as f64 * GRID_STEP),
                        round_3(lat0 + row as f64 * GRID_STEP),
                    )
                })
            })
            .zip(&fetched)
            .filter_map(|(point, &fetched)| fetched.then_some(point))
            .collect();
        let mut times: Option<Vec<i64>> = None;
        let mut hours = Vec::with_capacity(coordinates.len());
        let batches: Vec<&[(f64, f64)]> = coordinates.chunks(BATCH).collect();
        let sizes: Vec<usize> = batches.iter().map(|batch| batch.len()).collect();
        let started = tokio::time::Instant::now();
        for (batch, minute) in batches.into_iter().zip(minutes(&sizes)) {
            // Open-Meteo's per-minute limit: wait for this batch's minute
            tokio::time::sleep_until(started + Duration::from_secs(60 * u64::from(minute))).await;
            calls.spend(batch.len() as u32).await?;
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
        // Back on the whole grid: the points not fetched stay empty
        let mut answered = hours.into_iter();
        let hours: Vec<Vec<Hour>> = fetched
            .iter()
            .map(|&fetched| {
                if fetched {
                    answered.next().unwrap_or_default()
                } else {
                    Vec::new()
                }
            })
            .collect();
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

/// The Open-Meteo calls ledger: the daily cap, saved to disk before every call is sent.
#[derive(Debug)]
pub struct Calls {
    budget: CallBudget,
    store: Option<Store>,
}

impl Calls {
    /// A ledger over `budget`, saved in `store` if given.
    pub fn new(budget: CallBudget, store: Option<Store>) -> Self {
        Self { budget, store }
    }

    /// Whether `needed` calls fit under the cap now.
    fn check(&mut self, needed: u32) -> Result<(), ForecastError> {
        let now = OffsetDateTime::now_utc();
        if self.budget.allows(now, needed) {
            Ok(())
        } else {
            Err(ForecastError::OverBudget {
                needed,
                used: self.budget.used(now),
                limit: self.budget.limit(),
            })
        }
    }

    /// Records `calls` about to be sent, on disk first; refuses if they don't fit.
    async fn spend(&mut self, calls: u32) -> Result<(), ForecastError> {
        self.check(calls)?;
        self.budget.spend(OffsetDateTime::now_utc(), calls);
        if let Some(store) = &self.store
            && let Err(error) = store.save_calls(&self.budget.spent()).await
        {
            tracing::warn!(%error, "could not save the forecast call record");
        }
        Ok(())
    }

    /// When `needed` calls fit under the cap again.
    pub fn room_at(&mut self, needed: u32) -> Option<OffsetDateTime> {
        self.budget.room_at(OffsetDateTime::now_utc(), needed)
    }
}

/// How long to wait after `failures` failures in a row: 10 minutes, doubling, at most `refresh`;
/// never less than what Open-Meteo asked for.
pub fn retry_wait(failures: u32, refresh: Duration, asked: Option<Duration>) -> Duration {
    let doubled = RETRY.saturating_mul(1 << failures.saturating_sub(1).min(16));
    doubled.min(refresh).max(asked.unwrap_or_default())
}

/// Keeps the grid fresh, forever: reuses a saved grid younger than `refresh`, then fetches every
/// `refresh`; after failures waits as [`retry_wait`] says, and when over the cap until there is
/// room again.
pub async fn run_updates(
    source: ForecastSource,
    region: Region,
    cache: std::sync::Arc<ForecastCache>,
    refresh: Duration,
    mut calls: Calls,
    store: Option<Store>,
) {
    let mut next = OffsetDateTime::now_utc();
    if let Some(store) = &store
        && let Some(grid) = store.load_grid().await
        && grid.covers(&region)
    {
        next = grid.fetched_at + refresh;
        tracing::info!(fetched_at = %grid.fetched_at, "saved forecast reused");
        cache.set(grid);
    }
    let mut failures = 0;
    loop {
        let wait = next - OffsetDateTime::now_utc();
        if wait.is_positive() {
            tokio::time::sleep(wait.unsigned_abs()).await;
        }
        let now = OffsetDateTime::now_utc();
        next = match source.grid(&region, &mut calls).await {
            Ok(grid) => {
                tracing::info!(
                    points = grid.hours.len(),
                    hours = grid.times.len(),
                    "forecast fetched"
                );
                if let Some(store) = &store
                    && let Err(error) = store.save_grid(&grid).await
                {
                    tracing::warn!(%error, "could not save the forecast");
                }
                cache.set(grid);
                failures = 0;
                now + refresh
            }
            Err(error @ ForecastError::OverBudget { .. }) => {
                let room = calls.room_at(Grid::cost(&region)).unwrap_or(now + refresh);
                tracing::error!(%error, retry_at = %room, "forecast fetch skipped: daily cap");
                room.max(now + RETRY)
            }
            Err(error) => {
                failures += 1;
                let asked = match error {
                    ForecastError::RateLimited(asked) => asked,
                    _ => None,
                };
                let wait = retry_wait(failures, refresh, asked);
                tracing::warn!(%error, failures, retry_in_s = wait.as_secs(), "forecast fetch failed");
                now + wait
            }
        };
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use time::macros::datetime;

    /// A 3 × 2 grid from 9.9 E, 44.1 N (0.15° apart) with three hours ending 12:00, 13:00, 14:00 UTC.
    pub(crate) fn grid(hours: Vec<Vec<Hour>>) -> Grid {
        let noon = datetime!(2026-08-01 12:00 UTC).unix_timestamp();
        Grid {
            lon0: 9.9,
            lat0: 44.1,
            columns: 3,
            rows: 2,
            times: vec![noon, noon + 3600, noon + 7200],
            hours,
            fetched_at: datetime!(2026-08-01 09:00 UTC),
        }
    }

    #[test]
    fn never_more_than_500_locations_a_minute() {
        // All of Italy: 18 batches of 100 and one of 10, five a minute
        let italy: Vec<usize> = [vec![100; 18], vec![10]].concat();
        assert_eq!(
            minutes(&italy),
            [0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 3, 3, 3, 3]
        );
        // The pilot region (109 points) goes at once
        assert_eq!(minutes(&[100, 9]), [0, 0]);
        // A batch never waits alone: an odd size still starts a minute
        assert_eq!(minutes(&[450, 100, 100]), [0, 1, 1]);
    }

    #[test]
    fn waits_longer_after_each_failure() {
        let refresh = DEFAULT_REFRESH;
        let minutes = |failures| retry_wait(failures, refresh, None).as_secs() / 60;
        assert_eq!([1, 2, 3, 4, 5, 20].map(minutes), [10, 20, 40, 80, 160, 360]);
        // Open-Meteo's Retry-After wins when longer
        assert_eq!(
            retry_wait(1, refresh, Some(Duration::from_secs(3600))),
            Duration::from_secs(3600)
        );
        assert_eq!(
            retry_wait(3, refresh, Some(Duration::from_secs(60))),
            RETRY * 4
        );
    }

    #[test]
    fn the_pilot_grid_covers_the_region() {
        let (lon0, lat0, columns, rows) = Grid::points(&Region::default());
        assert!((lon0 - 9.15).abs() < 1e-9 && (lat0 - 43.35).abs() < 1e-9);
        assert!(lon0 + (columns - 1) as f64 * GRID_STEP >= 11.38);
        assert!(lat0 + (rows - 1) as f64 * GRID_STEP >= 44.45);
        assert_eq!(columns * rows, 144);
        // The Ligurian Sea off Livorno isn't fetched
        let pilot = Grid::cost(&Region::default());
        assert!((100..144).contains(&pilot), "{pilot}");
        // All of Italy, its land and islands only, every 12 hours: under our daily cap
        let italy = Region {
            west: 6.6,
            south: 35.4,
            east: 18.6,
            north: 47.1,
        };
        let refreshes_a_day = 24 / (DEFAULT_REFRESH.as_secs() / 3600) as u32;
        assert_eq!(Grid::cost(&italy), 1_810);
        assert!(Grid::cost(&italy) * refreshes_a_day < crate::budget::DEFAULT_DAILY_CALLS);
        // Outside Italy (no land point): every point, so another region still works
        let elsewhere = Region {
            west: 0.0,
            south: 50.0,
            east: 0.5,
            north: 50.3,
        };
        assert!(Grid::fetched(&elsewhere).iter().all(|&fetched| fetched));

        let small = Region {
            west: 9.91,
            south: 44.11,
            east: 10.19,
            north: 44.24,
        };
        assert!(grid(vec![]).covers(&small));
        assert!(!grid(vec![]).covers(&Region::default()));
        // A grid saved with the 0.3° step (9 × 6 from 9.0 E, 43.2 N) is fetched again, not read
        // with the new step
        let old = Grid {
            lon0: 9.0,
            lat0: 43.2,
            columns: 9,
            rows: 6,
            ..grid(vec![])
        };
        assert!(!old.covers(&Region::default()));
    }

    #[test]
    fn finds_the_nearest_point_and_the_hour() {
        let full = grid(vec![vec![Hour::default(); 3]; 6]);
        let point = full.nearest(10.04, 44.27).expect("inside");
        assert_eq!((point.index, point.lon, point.lat), (4, 10.05, 44.25));
        assert_eq!(full.nearest(9.6, 44.1), None);
        assert_eq!(full.nearest(9.9, 44.6), None);

        // On a coast the nearest point is at sea (not fetched): the nearest neighbour on land
        let mut hours = vec![vec![Hour::default(); 3]; 6];
        hours[4] = Vec::new();
        let coast = grid(hours);
        let point = coast.nearest(10.04, 44.27).expect("a neighbour");
        assert_eq!((point.index, point.lon, point.lat), (3, 9.9, 44.25));
        // Far out at sea: nothing
        let sea = grid(vec![Vec::new(); 6]);
        assert_eq!(sea.nearest(10.04, 44.27), None);

        // Values cover the hour before each time
        let grid = full;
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

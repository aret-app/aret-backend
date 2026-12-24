//! Demo weather (`WEATHER_DEMO=1`): made-up rain, so the radar overlay and the rain warnings can be
//! seen and tested on a dry day, by us and by the app. Nothing is fetched and nothing is saved, and
//! every answer's credit says **DEMO**: never run it in production.
//!
//! - **Radar:** two rain cells cross the region from west to east every two hours: a thunderstorm
//!   with a 30 mm/h core in the north (the Apuane, Garfagnana) and a wide band of light rain in the
//!   south. The last two hours are filled in at start, so the animation plays at once.
//! - **Forecast:** every afternoon rain arrives between 12:00 and 14:00 UTC, later the further east,
//!   and lasts five hours; the chance rises from 20 % two hours before. Thunderstorms two hours
//!   after the rain starts, in the northern half, with strong gusts. Six days from midnight UTC, for
//!   any cell asked ([`crate::cache`] makes them on demand, free).

use std::collections::HashMap;
use std::f64::consts::PI;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use time::OffsetDateTime;

use crate::forecast::{self, CellForecast, FORECAST_DAYS, Hour};
use crate::radar::{self, Frame, RadarCache};
use crate::region::{Region, TileId};

/// Environment variable: `1` or `true` switches the demo on.
pub const DEMO_ENV: &str = "WEATHER_DEMO";
/// Time for a rain cell to cross the region.
const CROSSING: Duration = Duration::from_secs(2 * 60 * 60);
/// Tile side, pixels.
const TILE: u32 = 256;

/// A round patch of rain: strongest at the centre, fading out.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Cell {
    lon: f64,
    lat: f64,
    /// Radius where the rain is down to a third, km.
    radius_km: f64,
    /// Rain at the centre, mm/h.
    peak_mm_h: f64,
}

impl Cell {
    /// Rain at a place, mm/h.
    fn rain_at(&self, lon: f64, lat: f64) -> f64 {
        let dx = (lon - self.lon) * 111.32 * lat.to_radians().cos();
        let dy = (lat - self.lat) * 110.57;
        let d = (dx * dx + dy * dy).sqrt() / self.radius_km;
        self.peak_mm_h * (-d * d).exp()
    }
}

/// The two rain cells at `time`.
fn cells(region: &Region, time: OffsetDateTime) -> [Cell; 2] {
    let crossing = CROSSING.as_secs() as i64;
    let phase = time.unix_timestamp().rem_euclid(crossing) as f64 / crossing as f64;
    let width = region.east - region.west;
    let middle = (region.south + region.north) / 2.0;
    let lon = region.west - 0.3 + phase * (width + 0.6);
    [
        Cell {
            lon,
            lat: middle + 0.2 + 0.08 * (2.0 * PI * phase).sin(),
            radius_km: 14.0,
            peak_mm_h: 30.0,
        },
        Cell {
            lon: lon - 0.6,
            lat: middle - 0.3,
            radius_km: 28.0,
            peak_mm_h: 5.0,
        },
    ]
}

/// Longitude and latitude of a pixel's centre.
fn pixel_position(tile: TileId, px: u32, py: u32) -> (f64, f64) {
    let tiles = f64::from(1_u32 << tile.zoom);
    let x = (f64::from(tile.x) + (f64::from(px) + 0.5) / f64::from(TILE)) / tiles;
    let y = (f64::from(tile.y) + (f64::from(py) + 0.5) / f64::from(TILE)) / tiles;
    let lon = x * 360.0 - 180.0;
    let lat = (PI * (1.0 - 2.0 * y)).sinh().atan().to_degrees();
    (lon, lat)
}

/// One 256-pixel PNG tile of the rain from `cells`.
fn tile_png(tile: TileId, cells: &[Cell]) -> Bytes {
    let mut pixels = Vec::with_capacity((TILE * TILE * 4) as usize);
    for py in 0..TILE {
        for px in 0..TILE {
            let (lon, lat) = pixel_position(tile, px, py);
            let rain: f64 = cells.iter().map(|cell| cell.rain_at(lon, lat)).sum();
            pixels.extend_from_slice(&crate::palette::rain_rgba(rain));
        }
    }
    crate::palette::encode_rgba(&pixels, TILE, TILE).expect("encoding a PNG in memory never fails")
}

/// A made-up radar frame at `time`.
pub fn radar_frame(region: &Region, time: OffsetDateTime) -> Frame {
    let cells = cells(region, time);
    let tiles: HashMap<TileId, Bytes> = radar::ZOOMS
        .flat_map(|zoom| region.tiles(zoom))
        .map(|tile| (tile, tile_png(tile, &cells)))
        .collect();
    Frame { time, tiles }
}

/// A made-up forecast for `cell`, for six days from midnight UTC before `now`.
pub fn cell_forecast(region: &Region, cell: forecast::Cell, now: OffsetDateTime) -> CellForecast {
    let midnight = now.unix_timestamp() - now.unix_timestamp().rem_euclid(86_400);
    let times: Vec<i64> = (1..=i64::from(FORECAST_DAYS) * 24)
        .map(|hour| midnight + hour * 3600)
        .collect();
    let middle = (region.south + region.north) / 2.0;
    let width = region.east - region.west;
    let (lon, lat) = cell.centre();
    // Rain arrives at 12:00 UTC in the west, 14:00 in the east, and lasts five hours
    let arrives = 12 + (2.0 * ((lon - region.west) / width).clamp(0.0, 1.0)).round() as i64;
    let hours = times
        .iter()
        .map(|&end| {
            // The hour ending at `end` starts at hour-of-day `start`
            let start = (end - midnight - 3600).rem_euclid(86_400) / 3600;
            let since = start - arrives;
            let (precipitation, probability, code) = match since {
                -2 => (0.0, 20.0, 3),
                -1 => (0.1, 40.0, 3),
                0 | 1 | 3 | 4 => (1.5, 85.0, 61),
                2 if lat > middle => (6.0, 90.0, 95),
                2 => (4.0, 90.0, 63),
                _ => (0.0, 5.0, 2),
            };
            let raining = precipitation > 0.5;
            Hour {
                precipitation_mm: Some(precipitation),
                probability_pct: Some(probability),
                weather_code: Some(code),
                // Mildest at 14:00, coldest at 02:00
                temperature_c: Some(
                    8.0 + 4.0 * ((start as f32 - 14.0) / 24.0 * std::f32::consts::TAU).cos(),
                ),
                wind_kmh: Some(if raining { 25.0 } else { 10.0 }),
                gusts_kmh: Some(if code == 95 {
                    70.0
                } else if raining {
                    45.0
                } else {
                    20.0
                }),
                freezing_level_m: Some(2_600.0),
                cloud_cover_pct: Some(if raining { 100.0 } else { 30.0 }),
                visibility_m: Some(if raining { 3_000.0 } else { 24_000.0 }),
                snowfall_cm: Some(0.0),
            }
        })
        .collect();
    CellForecast {
        cell,
        elevation_m: Some(1_000.0),
        times,
        hours,
        fetched_at: now,
    }
}

/// Fills the radar with made-up frames and keeps it current, forever: a frame every 5 minutes (the
/// last two hours at once at start). The forecast is made on demand by [`crate::cache`].
pub async fn run(region: Region, radar: Arc<RadarCache>) {
    tracing::warn!("WEATHER_DEMO: serving made-up weather, never real data");
    let now = radar::on_step(OffsetDateTime::now_utc());
    for steps_back in (0..radar::FRAMES_KEPT as u32).rev() {
        radar.push(radar_frame(&region, now - radar::STEP * steps_back));
    }
    loop {
        let next = radar::on_step(OffsetDateTime::now_utc()) + radar::STEP;
        let wait = next - OffsetDateTime::now_utc();
        if wait.is_positive() {
            tokio::time::sleep(wait.unsigned_abs()).await;
        }
        radar.push(radar_frame(&region, next));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use time::macros::datetime;

    use crate::cache::Forecasts;
    use crate::route::{self, Point, Route, Walk};

    #[test]
    fn draws_rain_cells_on_the_tiles() {
        let region = Region::default();
        let frame = radar_frame(&region, datetime!(2026-12-01 13:00 UTC));
        assert_eq!(frame.tiles.len(), 6, "zooms 5 to 7 over the pilot region");
        assert!(frame.tiles.values().all(|png| png.starts_with(b"\x89PNG")));

        // The tile with the storm cell's centre has rain; one far from both cells has none
        let [storm, _] = cells(&region, frame.time);
        let rainy = |tile: &TileId| {
            let png = &frame.tiles[tile];
            let decoder = png::Decoder::new(std::io::Cursor::new(png.as_ref()));
            let mut reader = decoder.read_info().expect("PNG");
            let mut pixels = vec![0; reader.output_buffer_size().expect("size")];
            reader.next_frame(&mut pixels).expect("pixels");
            pixels.chunks(4).filter(|p| p[3] > 0).count()
        };
        // At zoom 7 (the finest served), a quarter of the pixels zoom 8 had
        let x = ((storm.lon + 180.0) / 360.0 * 128.0) as u32;
        let lat = storm.lat.to_radians();
        let y = ((1.0 - lat.tan().asinh() / PI) / 2.0 * 128.0) as u32;
        assert!(rainy(&TileId { zoom: 7, x, y }) > 250);
        let tiles = region.tiles(7);
        let total: usize = tiles.iter().map(rainy).sum();
        assert!(total < tiles.len() * 256 * 256, "not everything is raining");
    }

    #[test]
    fn the_cells_cross_the_region_in_two_hours() {
        let region = Region::default();
        let start = datetime!(2026-12-01 12:00 UTC);
        let lon = |minutes: i64| cells(&region, start + time::Duration::minutes(minutes))[0].lon;
        assert!(lon(0) < region.west && lon(60) > region.west && lon(119) > region.east);
        assert!(
            (cells(&region, start)[0].rain_at(lon(0), cells(&region, start)[0].lat) - 30.0).abs()
                < 1e-9
        );
    }

    #[test]
    fn the_forecast_brings_rain_in_the_afternoon() {
        let region = Region::default();
        let now = datetime!(2026-12-01 09:10 UTC);
        let west = cell_forecast(&region, forecast::Cell::containing(9.4, 44.2), now);
        assert_eq!(west.times.len(), 144, "six days");

        // In the west: the chance rises from 11:00 UTC, rain from 12:00, a storm north of the middle
        // at 14:00, dry again from 17:00
        let at = |hour: u8| {
            west.at(datetime!(2026-12-01 00:00 UTC)
                + time::Duration::minutes(i64::from(hour) * 60 + 30))
                .expect("forecast")
        };
        assert_eq!(at(9).probability_pct, Some(5.0));
        assert_eq!(at(11).probability_pct, Some(40.0));
        assert_eq!(at(12).probability_pct, Some(85.0));
        assert!(at(14).storm());
        assert!(at(14).gusts_kmh > at(9).gusts_kmh);
        assert!(!at(18).storm() && at(18).probability_pct == Some(5.0));

        // The east gets it two hours later
        let east = cell_forecast(&region, forecast::Cell::containing(11.3, 44.2), now);
        let half_past_one = datetime!(2026-12-01 13:30 UTC);
        assert_eq!(
            east.at(half_past_one).and_then(|h| h.probability_pct),
            Some(40.0)
        );

        // A five-hour walk from 11:00 UTC near 10 E: rain likely partway, then a storm
        let points: Vec<Point> = (0..60)
            .map(|i| Point {
                lon: 10.0 + f64::from(i) * 0.002,
                lat: 44.1,
                ele: Some(800.0),
            })
            .collect();
        let walk = Walk {
            pace: 1.0,
            walking_min: Some(300),
            length_m: None,
        };
        let route = Route::new(points, walk);
        let forecasts = Forecasts {
            cells: route
                .cells(&region)
                .into_iter()
                .map(|cell| (cell, Arc::new(cell_forecast(&region, cell, now))))
                .collect(),
            missing: None,
        };
        let samples = route.samples(datetime!(2026-12-01 11:00 UTC), &forecasts);
        let likely = route::rain_likely_from(&samples).expect("rain in the demo");
        assert!(likely.distance_m > 0.0);
        assert!(route::storm_risk_from(&samples).is_some());
    }
}

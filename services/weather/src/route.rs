//! Weather along a route (aret-backend#27, #108): when the hiker reaches each point at their pace,
//! and the forecast there for that hour, from the cell holding the point (at most 5 km away).
//!
//! Arrival times share out the route's DIN 33466 walking time (the time on the route cards) by
//! each stretch's own DIN effort, so a climb takes longer than the same distance on the flat. The
//! hiker's pace factor scales it; the phone computes it from the hiker's own tracks, so the tracks
//! never leave the phone (design doc).

use geo::Distance;
use geo::Haversine;
use time::{Date, OffsetDateTime, PrimitiveDateTime};

use crate::cache::Forecasts;
use crate::forecast::Cell;
use crate::region::Region;
use crate::schema::{PlaceKind, RouteMoment, RoutePlace, RouteSample};

/// Distance between samples, metres.
pub const SAMPLE_STEP_M: f64 = 500.0;
/// Most points accepted.
pub const MAX_POINTS: usize = 20_000;
/// Longest route accepted, metres: bounds the samples (one every 500 m) a request can ask for.
pub const MAX_LENGTH_M: f64 = 500_000.0;
/// Accepted pace factors.
pub const PACE_RANGE: std::ops::RangeInclusive<f64> = 0.5..=3.0;
/// Rain counts as likely from this chance on, percent.
pub const LIKELY_PCT: f64 = 50.0;
/// Planning departures: the first of each day, Italian time.
pub const FIRST_DEPARTURE: time::Time = time::macros::time!(05:00);
/// Planning departures: the last of each day, Italian time (a short walk can still start then).
pub const LAST_DEPARTURE: time::Time = time::macros::time!(20:00);
/// Planning departures: one every this many minutes from [`FIRST_DEPARTURE`] to
/// [`LAST_DEPARTURE`], 31 a day.
pub const DEPARTURE_STEP_MIN: i64 = 30;
/// Elevation changes smaller than this are GPS or model noise, not climbing.
const CLIMB_THRESHOLD_M: f64 = 3.0;
/// Walking speed on the flat (DIN 33466), metres per hour.
const FLAT_M_PER_H: f64 = 4000.0;
/// Climbing speed (DIN 33466), metres per hour.
const UP_M_PER_H: f64 = 300.0;
/// Descending speed (DIN 33466), metres per hour.
const DOWN_M_PER_H: f64 = 500.0;

/// A route point: longitude, latitude, elevation if known.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    /// Longitude.
    pub lon: f64,
    /// Latitude.
    pub lat: f64,
    /// Elevation, metres.
    pub ele: Option<f64>,
}

/// Reads `[lon, lat]` / `[lon, lat, ele]` arrays.
pub fn parse_points(raw: &[Vec<f64>]) -> Result<Vec<Point>, String> {
    if !(2..=MAX_POINTS).contains(&raw.len()) {
        return Err(format!("a route needs between 2 and {MAX_POINTS} points"));
    }
    let points: Vec<Point> = raw
        .iter()
        .enumerate()
        .map(|(index, values)| {
            let point = match values[..] {
                [lon, lat] => Point {
                    lon,
                    lat,
                    ele: None,
                },
                [lon, lat, ele] => Point {
                    lon,
                    lat,
                    ele: Some(ele),
                },
                _ => {
                    return Err(format!(
                        "point {index} is not [lon, lat] or [lon, lat, ele]"
                    ));
                }
            };
            let valid = (-180.0..=180.0).contains(&point.lon)
                && (-90.0..=90.0).contains(&point.lat)
                && point.ele.is_none_or(|e| (-500.0..=9_000.0).contains(&e));
            if valid {
                Ok(point)
            } else {
                Err(format!("point {index} is out of range"))
            }
        })
        .collect::<Result<Vec<Point>, String>>()?;
    if timeline(&points)
        .last()
        .is_some_and(|&(metres, _)| metres > MAX_LENGTH_M)
    {
        return Err(format!(
            "a route can be at most {} km long",
            MAX_LENGTH_M / 1000.0
        ));
    }
    Ok(points)
}

/// DIN 33466: the longer of the horizontal and vertical times plus half the shorter, hours.
fn din_hours(length_m: f64, ascent_m: f64, descent_m: f64) -> f64 {
    let horizontal = length_m / FLAT_M_PER_H;
    let vertical = ascent_m / UP_M_PER_H + descent_m / DOWN_M_PER_H;
    horizontal.max(vertical) + horizontal.min(vertical) / 2.0
}

/// Per point: distance from the start (m) and hours from the start at DIN pace.
pub fn timeline(points: &[Point]) -> Vec<(f64, f64)> {
    // Climb and descent per stretch, counting only changes beyond the noise threshold
    let mut reference = points.first().and_then(|p| p.ele);
    let mut stretches = Vec::with_capacity(points.len());
    for pair in points.windows(2) {
        let length = Haversine.distance(
            geo::Point::new(pair[0].lon, pair[0].lat),
            geo::Point::new(pair[1].lon, pair[1].lat),
        );
        let (mut up, mut down) = (0.0, 0.0);
        if let (Some(from), Some(to)) = (reference, pair[1].ele) {
            let change = to - from;
            if change.abs() >= CLIMB_THRESHOLD_M {
                if change > 0.0 {
                    up = change;
                } else {
                    down = -change;
                }
                reference = Some(to);
            }
        }
        stretches.push((length, up, down));
    }
    let total_effort: f64 = stretches
        .iter()
        .map(|&(length, up, down)| din_hours(length, up, down))
        .sum();
    let (length, up, down) = stretches.iter().fold((0.0, 0.0, 0.0), |sum, s| {
        (sum.0 + s.0, sum.1 + s.1, sum.2 + s.2)
    });
    let total_hours = din_hours(length, up, down);

    let mut result = Vec::with_capacity(points.len());
    let (mut distance, mut effort) = (0.0, 0.0);
    result.push((0.0, 0.0));
    for &(length, up, down) in &stretches {
        distance += length;
        effort += din_hours(length, up, down);
        let hours = if total_effort > 0.0 {
            total_hours * effort / total_effort
        } else {
            0.0
        };
        result.push((distance, hours));
    }
    result
}

/// How the hiker walks the route.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Walk {
    /// Pace factor against DIN 33466 (1.2 = 20 % slower).
    pub pace: f64,
    /// The route's known DIN walking time in minutes (its card's), if given: arrivals are scaled to
    /// it, so they agree with the card even when the points are a simplified line.
    pub walking_min: Option<u32>,
    /// The route's known length in metres (its card's), if given: distances are scaled to it, as
    /// straight lines between sampled points cut the corners of switchbacks.
    pub length_m: Option<f64>,
}

/// A spot on the route: where, how high, and how many hours from the start.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Spot {
    distance_m: f64,
    lon: f64,
    lat: f64,
    ele: Option<f64>,
    hours: f64,
}

/// A route walked at a pace: its samples every [`SAMPLE_STEP_M`] and its start, high point and end,
/// with their times from the start. Built once, then asked for any departure: CPU only.
#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    points: Vec<Point>,
    samples: Vec<Spot>,
    places: Vec<(PlaceKind, Spot)>,
    hours: f64,
}

impl Route {
    /// `points` (at least two, as [`parse_points`] gives) walked as `walk` says.
    pub fn new(points: Vec<Point>, walk: Walk) -> Self {
        let mut timeline = timeline(&points);
        let din_h = timeline.last().map_or(0.0, |t| t.1);
        let scale = match walk.walking_min {
            Some(minutes) if din_h > 0.0 => f64::from(minutes) / 60.0 / din_h,
            _ => 1.0,
        } * walk.pace;
        let line_m = timeline.last().map_or(0.0, |t| t.0);
        let stretch = match walk.length_m {
            Some(length) if line_m > 0.0 => length / line_m,
            _ => 1.0,
        };
        for point in &mut timeline {
            point.0 *= stretch;
            point.1 *= scale;
        }
        let total_m = timeline.last().map_or(0.0, |t| t.0);
        let hours = timeline.last().map_or(0.0, |t| t.1);

        let mut wanted: Vec<f64> = (0..)
            .map(|i| f64::from(i) * SAMPLE_STEP_M)
            .take_while(|&d| d < total_m)
            .collect();
        wanted.push(total_m);
        let mut samples = Vec::with_capacity(wanted.len());
        let mut segment = 0;
        for distance in wanted {
            while segment + 2 < timeline.len() && timeline[segment + 1].0 < distance {
                segment += 1;
            }
            let (a, b) = (timeline[segment], timeline[segment + 1]);
            let share = if b.0 > a.0 {
                ((distance - a.0) / (b.0 - a.0)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let (from, to) = (points[segment], points[segment + 1]);
            samples.push(Spot {
                distance_m: distance.round(),
                lon: from.lon + (to.lon - from.lon) * share,
                lat: from.lat + (to.lat - from.lat) * share,
                ele: from.ele.zip(to.ele).map(|(x, y)| x + (y - x) * share),
                hours: a.1 + (b.1 - a.1) * share,
            });
        }

        let spot = |index: usize| Spot {
            distance_m: timeline[index].0.round(),
            lon: points[index].lon,
            lat: points[index].lat,
            ele: points[index].ele,
            hours: timeline[index].1,
        };
        let last = points.len() - 1;
        let mut places = vec![(PlaceKind::Start, spot(0))];
        // The highest point, when elevations are known (the first of equals)
        let high = points
            .iter()
            .enumerate()
            .filter_map(|(i, p)| Some((i, p.ele?)))
            .fold(None, |best: Option<(usize, f64)>, (i, ele)| match best {
                Some((_, top)) if top >= ele => best,
                _ => Some((i, ele)),
            });
        if let Some((index, _)) = high {
            places.push((PlaceKind::HighPoint, spot(index)));
        }
        places.push((PlaceKind::End, spot(last)));
        Self {
            points,
            samples,
            places,
            hours,
        }
    }

    /// The points.
    pub fn points(&self) -> &[Point] {
        &self.points
    }

    /// Walking time at the pace, minutes, rounded to 5.
    pub fn duration_min(&self) -> u32 {
        ((self.hours * 60.0 / 5.0).round() * 5.0) as u32
    }

    /// When a walk setting off at `start` ends.
    pub fn end(&self, start: OffsetDateTime) -> OffsetDateTime {
        start + time::Duration::seconds_f64(self.hours * 3600.0)
    }

    /// The forecast cells the route needs: those of its points and samples inside `region`, on
    /// land or a coast.
    pub fn cells(&self, region: &Region) -> Vec<Cell> {
        let places = self
            .points
            .iter()
            .map(|p| (p.lon, p.lat))
            .chain(self.samples.iter().map(|s| (s.lon, s.lat)));
        let cells: std::collections::BTreeSet<Cell> = places
            .filter(|&(lon, lat)| region.contains(lon, lat))
            .map(|(lon, lat)| Cell::containing(lon, lat))
            .filter(|cell| cell.on_land())
            .collect();
        cells.into_iter().collect()
    }

    /// Every [`SAMPLE_STEP_M`] and at the end, setting off at `start`: the arrival and the forecast
    /// then, from the cell holding the sample.
    pub fn samples(&self, start: OffsetDateTime, forecasts: &Forecasts) -> Vec<RouteSample> {
        self.samples
            .iter()
            .map(|spot| {
                let arrival = arrival(start, spot.hours);
                let hour = forecasts
                    .at_place(spot.lon, spot.lat)
                    .and_then(|forecast| forecast.at(arrival));
                RouteSample {
                    distance_m: spot.distance_m,
                    arrival,
                    precipitation_mm: hour.and_then(|h| h.precipitation_mm).map(f64::from),
                    probability_pct: hour.and_then(|h| h.probability_pct).map(f64::from),
                    storm: hour.is_some_and(|h| h.storm()),
                }
            })
            .collect()
    }

    /// The conditions at the start, the high point and the end, setting off at `start`, with the
    /// temperature corrected to each one's elevation ([`LAPSE_C_PER_M`]).
    pub fn places(&self, start: OffsetDateTime, forecasts: &Forecasts) -> Vec<RoutePlace> {
        self.places
            .iter()
            .map(|&(place, spot)| {
                let arrival = arrival(start, spot.hours);
                let forecast = forecasts.at_place(spot.lon, spot.lat);
                let hour = forecast.and_then(|f| f.at(arrival)).unwrap_or_default();
                let cell_ele = forecast.and_then(|f| f.elevation_m).map(f64::from);
                let value = |v: Option<f32>| v.map(|v| (f64::from(v) * 10.0).round() / 10.0);
                RoutePlace {
                    place,
                    distance_m: spot.distance_m,
                    elevation_m: spot.ele.map(f64::round),
                    arrival,
                    precipitation_mm: value(hour.precipitation_mm),
                    probability_pct: value(hour.probability_pct),
                    storm: hour.storm(),
                    weather_code: hour.weather_code,
                    temperature_c: hour
                        .temperature_c
                        .map(|t| at_elevation(f64::from(t), cell_ele, spot.ele)),
                    wind_kmh: value(hour.wind_kmh),
                    gusts_kmh: value(hour.gusts_kmh),
                    cloud_cover_pct: value(hour.cloud_cover_pct),
                    visibility_m: value(hour.visibility_m),
                    freezing_level_m: value(hour.freezing_level_m),
                    snowfall_cm: value(hour.snowfall_cm),
                    forecast_elevation_m: cell_ele.map(f64::round),
                }
            })
            .collect()
    }
}

/// Standard atmosphere lapse rate: the air cools 0.65 °C every 100 m up.
pub const LAPSE_C_PER_M: f64 = 0.0065;

/// `temperature` at `forecast_ele` moved to `ele` with [`LAPSE_C_PER_M`], to 0.1 °C; unchanged
/// when either elevation is unknown.
pub fn at_elevation(temperature: f64, forecast_ele: Option<f64>, ele: Option<f64>) -> f64 {
    let corrected = match (forecast_ele, ele) {
        (Some(from), Some(to)) => temperature - LAPSE_C_PER_M * (to - from),
        _ => temperature,
    };
    (corrected * 10.0).round() / 10.0
}

/// `time` on `date` in Italy, with the offset in force then: the clocks change at 02:00 or 03:00,
/// before any departure, so every departure of a DST day has its own day's right offset.
pub fn departure_at(date: Date, time: time::Time) -> OffsetDateTime {
    let local = PrimitiveDateTime::new(date, time);
    // The offset at that wall time read as UTC is off by at most the offset itself: ask again
    let guess = crate::alerts::italian_offset(local.assume_utc());
    local.assume_offset(crate::alerts::italian_offset(local.assume_offset(guess)))
}

/// The planning departures on `date` (in Italy) still ahead of `now`: every
/// [`DEPARTURE_STEP_MIN`] from [`FIRST_DEPARTURE`] to [`LAST_DEPARTURE`]. Today they begin at the
/// next half hour after `now` (14:46: from 15:00); after the last, there are none.
pub fn departures(date: Date, now: OffsetDateTime) -> Vec<OffsetDateTime> {
    let count = (LAST_DEPARTURE - FIRST_DEPARTURE).whole_minutes() / DEPARTURE_STEP_MIN;
    (0..=count)
        .map(|i| {
            departure_at(
                date,
                FIRST_DEPARTURE + time::Duration::minutes(i * DEPARTURE_STEP_MIN),
            )
        })
        .filter(|&start| start > now)
        .collect()
}

fn arrival(start: OffsetDateTime, hours: f64) -> OffsetDateTime {
    let arrival = start + time::Duration::seconds_f64(hours * 3600.0);
    arrival.replace_millisecond(0).unwrap_or(arrival)
}

/// The first sample where rain is likely.
pub fn rain_likely_from(samples: &[RouteSample]) -> Option<RouteMoment> {
    samples
        .iter()
        .find(|s| s.probability_pct.is_some_and(|p| p >= LIKELY_PCT))
        .map(moment)
}

/// The first sample with a thunderstorm forecast.
pub fn storm_risk_from(samples: &[RouteSample]) -> Option<RouteMoment> {
    samples.iter().find(|s| s.storm).map(moment)
}

fn moment(sample: &RouteSample) -> RouteMoment {
    RouteMoment {
        distance_m: sample.distance_m,
        arrival: sample.arrival,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use time::macros::datetime;

    use crate::forecast::Hour;
    use crate::forecast::tests::cell_forecast;

    /// Points every ~80 m due north from 10.1 E, 44.0 N, climbing `climb_per_point` metres each.
    fn north(count: usize, climb_per_point: f64) -> Vec<Point> {
        (0..count)
            .map(|i| Point {
                lon: 10.1,
                lat: 44.0 + i as f64 * 0.00072,
                ele: Some(500.0 + i as f64 * climb_per_point),
            })
            .collect()
    }

    #[test]
    fn walking_time_matches_din() {
        // 4 km on the flat: one hour
        let flat = north(51, 0.0);
        let (distance, hours) = *timeline(&flat).last().expect("points");
        assert!((distance - 4000.0).abs() < 20.0, "{distance}");
        assert!((hours - distance / 4000.0).abs() < 1e-9);

        // 4 km and 600 m up: 2 h climbing + 0.5 h = 2.5 h, and the climb is spread evenly
        let climb = north(51, 12.0);
        let line = timeline(&climb);
        let hours = line.last().expect("points").1;
        assert!((hours - (2.0 + line.last().expect("points").0 / 4000.0 / 2.0)).abs() < 1e-9);
        assert!((line[25].1 - hours / 2.0).abs() < 1e-9);
    }

    #[test]
    fn ignores_elevation_noise() {
        let mut points = north(51, 0.0);
        for (i, point) in points.iter_mut().enumerate() {
            point.ele = Some(500.0 + if i % 2 == 0 { 0.0 } else { 2.0 });
        }
        let hours = timeline(&points).last().expect("points").1;
        assert!((hours - 1.0).abs() < 0.01, "{hours}");
    }

    /// Forecasts with `forecast` for its cell.
    fn only(forecast: crate::forecast::CellForecast) -> Forecasts {
        Forecasts {
            cells: [(forecast.cell, std::sync::Arc::new(forecast))].into(),
            missing: None,
        }
    }

    #[test]
    fn finds_where_rain_becomes_likely() {
        // Dry first hour, rain likely in the second, a storm in the third
        let hour = |probability: f32, code: u8| Hour {
            precipitation_mm: Some(probability / 20.0),
            probability_pct: Some(probability),
            weather_code: Some(code),
            ..Hour::default()
        };
        let forecasts = only(cell_forecast(vec![
            hour(10.0, 2),
            hour(70.0, 61),
            hour(90.0, 95),
        ]));
        let points = parse_points(
            &(0..51)
                .map(|i| vec![10.1, 44.0 + f64::from(i) * 0.00072])
                .collect::<Vec<_>>(),
        )
        .expect("valid");
        let start = datetime!(2026-08-01 11:35 UTC);

        // Start 11:35, 4 km at 4 km/h: rain likely from the 2 km sample (12:05); slower, sooner
        let walk = |pace: f64, walking_min: Option<u32>| Walk {
            pace,
            walking_min,
            length_m: None,
        };
        let on_foot = Route::new(points.clone(), walk(1.0, None));
        assert_eq!(on_foot.duration_min(), 60);
        let samples = on_foot.samples(start, &forecasts);
        assert_eq!(samples.len(), 10, "every 500 m and the end");
        let likely = rain_likely_from(&samples).expect("rain");
        assert!((likely.distance_m - 2000.0).abs() < 1.0, "{likely:?}");
        assert_eq!(storm_risk_from(&samples), None);

        let slow = Route::new(points.clone(), walk(2.0, None));
        assert_eq!(slow.duration_min(), 120);
        let samples = slow.samples(start, &forecasts);
        assert!((rain_likely_from(&samples).expect("rain").distance_m - 1000.0).abs() < 1.0);
        let storm = storm_risk_from(&samples).expect("storm");
        assert!((storm.distance_m - 3000.0).abs() < 1.0, "{storm:?}");

        // The card says 90 minutes: arrivals follow it, then the pace
        let card = Route::new(points.clone(), walk(1.0, Some(90)));
        assert_eq!(card.duration_min(), 90);
        let same = Route::new(points.clone(), walk(1.5, None));
        assert_eq!(
            rain_likely_from(&card.samples(start, &forecasts)).map(|m| m.distance_m),
            rain_likely_from(&same.samples(start, &forecasts)).map(|m| m.distance_m),
            "60 min of DIN stretched to 90"
        );
        assert_eq!(
            Route::new(points.clone(), walk(1.2, Some(90))).duration_min(),
            110,
            "90 × 1.2 = 108, rounded to 5"
        );

        // The card says 5 km: samples run to 5 km, every 500 m of it
        let longer = Route::new(
            points.clone(),
            Walk {
                length_m: Some(5000.0),
                ..walk(1.0, Some(60))
            },
        )
        .samples(start, &forecasts);
        assert_eq!(longer.len(), 11);
        assert_eq!(longer.last().map(|s| s.distance_m), Some(5000.0));

        // Past the forecast: no values, never a "dry"
        let late = on_foot.samples(datetime!(2026-08-01 14:30 UTC), &forecasts);
        assert!(late.iter().all(|s| s.probability_pct.is_none() && !s.storm));
        // No forecast for the cell at all: the same
        let none = on_foot.samples(start, &Forecasts::default());
        assert!(none.iter().all(|s| s.probability_pct.is_none() && !s.storm));
    }

    #[test]
    fn corrects_temperatures_to_each_place_s_elevation() {
        // 0.65 °C colder every 100 m up, warmer down; unknown elevations change nothing
        assert_eq!(at_elevation(10.0, Some(1000.0), Some(2000.0)), 3.5);
        assert_eq!(at_elevation(10.0, Some(1000.0), Some(500.0)), 13.3);
        assert_eq!(at_elevation(10.0, None, Some(2000.0)), 10.0);
        assert_eq!(at_elevation(10.0, Some(1000.0), None), 10.0);

        // A 4 km climb from 600 m to 1,800 m and back down to 1,000 m; the cell is at 1,000 m, 5 °C
        let hour = Hour {
            precipitation_mm: Some(0.0),
            probability_pct: Some(10.0),
            weather_code: Some(3),
            temperature_c: Some(5.0),
            wind_kmh: Some(20.0),
            gusts_kmh: Some(50.0),
            freezing_level_m: Some(1500.0),
            ..Hour::default()
        };
        let forecasts = only(cell_forecast(vec![hour; 8]));
        let points: Vec<Point> = (0..51)
            .map(|i| Point {
                lon: 10.1,
                lat: 44.0 + f64::from(i) * 0.00072,
                ele: Some(if i <= 30 {
                    600.0 + f64::from(i) * 40.0
                } else {
                    1800.0 - f64::from(i - 30) * 40.0
                }),
            })
            .collect();
        let route = Route::new(
            points,
            Walk {
                pace: 1.0,
                walking_min: None,
                length_m: None,
            },
        );
        let places = route.places(datetime!(2026-08-01 11:30 UTC), &forecasts);
        let kinds: Vec<PlaceKind> = places.iter().map(|p| p.place).collect();
        assert_eq!(
            kinds,
            [PlaceKind::Start, PlaceKind::HighPoint, PlaceKind::End]
        );
        let [start, high, end] = &places[..] else {
            panic!("three places")
        };
        assert_eq!(
            (start.elevation_m, start.temperature_c),
            (Some(600.0), Some(7.6))
        );
        assert_eq!(
            (high.elevation_m, high.temperature_c),
            (Some(1800.0), Some(-0.2))
        );
        assert_eq!(
            (end.elevation_m, end.temperature_c),
            (Some(1000.0), Some(5.0))
        );
        // The high point is above the 0 °C level: both numbers are there to compare
        assert_eq!(high.freezing_level_m, Some(1500.0));
        assert_eq!(high.forecast_elevation_m, Some(1000.0));
        assert_eq!(high.gusts_kmh, Some(50.0));
        assert!(start.arrival < high.arrival && high.arrival < end.arrival);
        assert!(
            high.distance_m > 2000.0 && high.distance_m < 2600.0,
            "{}",
            high.distance_m
        );

        // Without elevations: no high point, the cell's own temperature
        let flat: Vec<Point> = (0..51)
            .map(|i| Point {
                lon: 10.1,
                lat: 44.0 + f64::from(i) * 0.00072,
                ele: None,
            })
            .collect();
        let places = Route::new(
            flat,
            Walk {
                pace: 1.0,
                walking_min: None,
                length_m: None,
            },
        )
        .places(datetime!(2026-08-01 11:30 UTC), &forecasts);
        assert_eq!(places.len(), 2);
        assert_eq!(places[0].temperature_c, Some(5.0));
    }

    /// `departures` as Italian wall-clock "HH:MM".
    fn local_times(departures: &[OffsetDateTime]) -> Vec<String> {
        departures
            .iter()
            .map(|d| {
                let local = d.to_offset(crate::alerts::italian_offset(*d));
                format!("{:02}:{:02}", local.hour(), local.minute())
            })
            .collect()
    }

    #[test]
    fn departs_every_half_hour_from_5_to_20() {
        let day = time::macros::date!(2026 - 12 - 27);
        let all = departures(day, datetime!(2026-12-25 10:00 UTC));
        assert_eq!(all.len(), 31);
        let times = local_times(&all);
        assert_eq!((times[0].as_str(), times[1].as_str()), ("05:00", "05:30"));
        assert_eq!(times.last().map(String::as_str), Some("20:00"));
        assert_eq!(all[0], datetime!(2026-12-27 04:00 UTC), "CET, +1");
        assert!(
            all.windows(2)
                .all(|w| w[1] - w[0] == time::Duration::minutes(30))
        );
    }

    #[test]
    fn today_starts_at_the_next_half_hour() {
        let day = time::macros::date!(2026 - 07 - 10);
        // 14:46 in Italy (CEST, +2): from 15:00 to 20:00
        let left = local_times(&departures(day, datetime!(2026-07-10 14:46 +2)));
        assert_eq!(left.len(), 11);
        assert_eq!(left.first().map(String::as_str), Some("15:00"));
        // On the half hour itself: that one has gone
        let left = local_times(&departures(day, datetime!(2026-07-10 15:00 +2)));
        assert_eq!(left.first().map(String::as_str), Some("15:30"));
        // Late evening: none left today, all of tomorrow
        assert!(departures(day, datetime!(2026-07-10 20:10 +2)).is_empty());
        let tomorrow = time::macros::date!(2026 - 07 - 11);
        assert_eq!(
            departures(tomorrow, datetime!(2026-07-10 20:10 +2)).len(),
            31
        );
    }

    #[test]
    fn dst_days_keep_italian_times() {
        let before = datetime!(2027-01-01 00:00 UTC);
        // Clocks forward on 28 March 2027 at 02:00: every departure in CEST (+2)
        let spring = departures(time::macros::date!(2027 - 03 - 28), before);
        assert_eq!(spring.len(), 31);
        assert_eq!(spring[0], datetime!(2027-03-28 03:00 UTC));
        assert_eq!(spring[30], datetime!(2027-03-28 18:00 UTC));
        // Clocks back on 31 October 2027 at 03:00: every departure in CET (+1)
        let autumn = departures(time::macros::date!(2027 - 10 - 31), before);
        assert_eq!(autumn.len(), 31);
        assert_eq!(autumn[0], datetime!(2027-10-31 04:00 UTC));
        assert_eq!(autumn[30], datetime!(2027-10-31 19:00 UTC));
        for day in [spring, autumn] {
            assert!(
                day.windows(2)
                    .all(|w| w[1] - w[0] == time::Duration::minutes(30))
            );
        }
    }

    #[test]
    fn refuses_bad_points() {
        assert!(parse_points(&[vec![10.0, 44.0]]).is_err());
        assert!(parse_points(&[vec![10.0, 44.0], vec![10.0]]).is_err());
        assert!(parse_points(&[vec![10.0, 44.0], vec![10.0, 95.0]]).is_err());
        assert!(parse_points(&[vec![10.0, 44.0, 900.0], vec![10.1, 44.0]]).is_ok());
        // Few points, but each hop half the globe: would ask for millions of samples
        let zigzag: Vec<Vec<f64>> = (0..20)
            .map(|i| vec![f64::from(i % 2) * 180.0, 0.0])
            .collect();
        assert!(parse_points(&zigzag).is_err());
    }
}
